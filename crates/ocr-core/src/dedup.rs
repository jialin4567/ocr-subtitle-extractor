use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

use crate::error::{OcrError, Result};
use crate::types::{DedupAction, DedupDecision, DedupMode, FrameEntry};

/// 去重内部相似度计算的降采样目标宽度上限（仅用于比较，落盘仍用原分辨率）。
pub const SIMILARITY_MAX_WIDTH: u32 = 320;
/// Otsu 阈值滑窗保留的有效样本数（≤5 帧的中位数）。
pub const OTSU_WINDOW: usize = 5;
/// 相似度分布分桶边界。
pub const SIM_BUCKET_LOW: f32 = 0.6;
pub const SIM_BUCKET_HIGH: f32 = 0.8;

/// 生产环境安全上限：关键帧超过 3000 张强制落盘（文档 §3 阶段二 4）。
pub const DEFAULT_MAX_IN_MEMORY_FRAMES: usize = 3000;
/// 空白帧判定的前景像素占比下限（宁松勿严）。
pub const DEFAULT_MIN_FG_RATIO: f32 = 0.0005;

// ---------------------------------------------------------------------------
// 灰度帧
// ---------------------------------------------------------------------------

/// 单帧灰度缓冲（裁剪后的 ROI）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrayFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl GrayFrame {
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Self {
        debug_assert_eq!(data.len(), (width as usize) * (height as usize));
        Self {
            width,
            height,
            data,
        }
    }

    /// 由 ffmpeg 管道输出的 rgb24 裸数据转换（BT.601 亮度权重）。
    pub fn from_rgb24(rgb: &[u8], width: u32, height: u32) -> Result<Self> {
        let expected = (width as usize) * (height as usize) * 3;
        if rgb.len() != expected {
            return Err(OcrError::Media(format!(
                "rgb24 帧长度不符：期望 {expected}，实际 {}",
                rgb.len()
            )));
        }
        let mut data = Vec::with_capacity((width as usize) * (height as usize));
        for px in rgb.chunks_exact(3) {
            let y =
                (px[0] as f32 * 0.299 + px[1] as f32 * 0.587 + px[2] as f32 * 0.114).round() as u8;
            data.push(y);
        }
        Ok(Self {
            width,
            height,
            data,
        })
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

// ---------------------------------------------------------------------------
// 配置与算法
// ---------------------------------------------------------------------------

/// 去重参数：`iou` 用「相似度 ≥ 阈值即重复」，`mad` 用「归一化差异 ≤ 阈值即重复」。
#[derive(Debug, Clone, Copy)]
pub struct DedupConfig {
    pub mode: DedupMode,
    /// 前景 IoU 相似度阈值（越大越严格）。
    pub iou_threshold: f32,
    /// 归一化灰度差均值上限（越大越宽松）。
    pub mad_threshold: f32,
    /// 空白帧前景占比下限。
    pub min_fg_ratio: f32,
    /// 连续多少帧空白才确认字幕结束（防单帧闪烁把一句拆碎）。
    pub blank_hold: u32,
}

impl Default for DedupConfig {
    fn default() -> Self {
        Self {
            mode: DedupMode::Iou,
            iou_threshold: 0.80,
            mad_threshold: 0.02,
            min_fg_ratio: DEFAULT_MIN_FG_RATIO,
            blank_hold: 2,
        }
    }
}

impl DedupConfig {
    /// 统一为「相似度分数 ≥ 阈值即判重」的语义，便于决策日志对比。
    pub fn similarity_threshold(&self) -> f32 {
        match self.mode {
            DedupMode::Iou => self.iou_threshold,
            DedupMode::Mad => 1.0 - self.mad_threshold,
        }
    }

    /// 双锚点中「与上一帧足够相似」的阈值（略高于段首阈值，避免链式漂移）。
    pub fn prev_similarity_threshold(&self) -> f32 {
        match self.mode {
            DedupMode::Iou => (self.iou_threshold + 0.08).min(0.95),
            DedupMode::Mad => 1.0 - (self.mad_threshold * 0.6),
        }
    }

    /// 双锚点中「与段首仍属于同一字幕」的下限阈值。
    pub fn floor_similarity_threshold(&self) -> f32 {
        match self.mode {
            DedupMode::Iou => (self.iou_threshold - 0.15).max(0.50),
            DedupMode::Mad => 1.0 - (self.mad_threshold * 2.0),
        }
    }
}

/// 一次流式去重的完整统计，供日志与报告消费。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DedupStats {
    /// 进入去重器的总帧数（含空白帧）。
    pub total_frames: u64,
    /// 保留为关键帧的帧数（即 NewSegment 次数）。
    pub kept_frames: u64,
    /// 仅含单帧的短字幕段数（含流结束时最后一段结算）。
    pub single_frame_segments: u64,
    pub sim_lt_06: u64,
    pub sim_06_08: u64,
    pub sim_ge_08: u64,
    pub elapsed_ms: u64,
}

impl DedupStats {
    pub fn kept_percent(&self) -> f32 {
        if self.total_frames == 0 {
            0.0
        } else {
            self.kept_frames as f32 * 100.0 / self.total_frames as f32
        }
    }

    pub fn single_percent(&self) -> f32 {
        if self.kept_frames == 0 {
            0.0
        } else {
            self.single_frame_segments as f32 * 100.0 / self.kept_frames as f32
        }
    }

    /// 单行诊断日志（桌面端 `task://log` 与 CLI 共用同一格式）。
    pub fn summary(&self) -> String {
        format!(
            "dedup 统计：总帧 {}，保留 {}（{:.1}%），单帧段 {}（{:.1}%），相似度分布 [<0.6: {} | 0.6-0.8: {} | >=0.8: {}]，耗时 {} ms",
            self.total_frames,
            self.kept_frames,
            self.kept_percent(),
            self.single_frame_segments,
            self.single_percent(),
            self.sim_lt_06,
            self.sim_06_08,
            self.sim_ge_08,
            self.elapsed_ms
        )
    }
}

/// Otsu 自适应阈值，返回使类间方差最大的阈值（0~255）。
///
/// 无有效双峰（纯色 / 均匀背景）时返回 255，与历史行为一致。
pub fn otsu_threshold(gray: &[u8]) -> u8 {
    if gray.is_empty() {
        return 0;
    }
    otsu_threshold_var(gray).unwrap_or(255)
}

/// Otsu 自适应阈值；仅当存在有效双峰（`best_var > 0`）时返回 `Some`。
///
/// 供流式去重的阈值滑窗过滤纯色帧，避免把 255 哨兵值混入中位数。
pub fn otsu_threshold_var(gray: &[u8]) -> Option<u8> {
    if gray.is_empty() {
        return None;
    }
    let mut hist = [0u32; 256];
    for &v in gray {
        hist[v as usize] += 1;
    }
    let total = gray.len() as f64;
    let sum_all: f64 = hist
        .iter()
        .enumerate()
        .map(|(i, &c)| i as f64 * c as f64)
        .sum();

    let (mut best_t, mut best_var) = (0u8, -1.0f64);
    let mut w_bg = 0f64;
    let mut sum_bg = 0f64;
    for (t, count) in hist.iter().enumerate() {
        w_bg += *count as f64;
        if w_bg == 0.0 {
            continue;
        }
        let w_fg = total - w_bg;
        if w_fg == 0.0 {
            break;
        }
        sum_bg += t as f64 * *count as f64;
        let m_bg = sum_bg / w_bg;
        let m_fg = (sum_all - sum_bg) / w_fg;
        let var = w_bg * w_fg * (m_bg - m_fg) * (m_bg - m_fg);
        if var > best_var {
            best_var = var;
            best_t = t as u8;
        }
    }
    // 无有效双峰（纯色 / 均匀 Y=16 / 纯灰 / 纯白）：返回 None，前景为空。
    if best_var <= 0.0 {
        None
    } else {
        Some(best_t)
    }
}

/// 按 Otsu 自适应阈值二值化：白字（高亮）前景记为 `true`。
pub fn binarize(gray: &GrayFrame) -> Vec<bool> {
    binarize_with(gray, otsu_threshold(&gray.data))
}

pub fn binarize_with(gray: &GrayFrame, threshold: u8) -> Vec<bool> {
    gray.data.iter().map(|&v| v > threshold).collect()
}

/// 前景像素 IoU（交并比），抵抗动态背景干扰。
///
/// 内部把二值掩码打包成 `u64` 位图，用 `(a & b).count_ones()` 与
/// `(a | b).count_ones()` 统计交集 / 并集，便于编译器生成位并行指令。
pub fn foreground_iou(a: &[bool], b: &[bool]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let ba = pack_bitmap(a);
    let bb = pack_bitmap(b);
    let mut inter = 0u64;
    let mut union = 0u64;
    for (x, y) in ba.iter().zip(&bb) {
        inter += (x & y).count_ones() as u64;
        union += (x | y).count_ones() as u64;
    }
    if union == 0 {
        1.0
    } else {
        inter as f32 / union as f32
    }
}

/// 将 `bool` 掩码按小端序打包为 `u64` 位图（每 64 像素一个字）。
fn pack_bitmap(bits: &[bool]) -> Vec<u64> {
    let mut words = vec![0u64; bits.len().div_ceil(64)];
    for (index, &bit) in bits.iter().enumerate() {
        if bit {
            words[index / 64] |= 1u64 << (index % 64);
        }
    }
    words
}

/// 灰度绝对差均值，归一化到 0~1（MAD 对照模式）。
///
/// 使用 `u8::abs_diff` 避免 `i32` 转换，便于 SIMD 自动向量化。
pub fn mad(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 1.0;
    }
    let sum: u64 = a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum();
    sum as f32 / (a.len() as f32 * 255.0)
}

/// 去重内部快速 2x 盒式降采样：仅在宽 `> 320` 且高 `> 16` 时逐级减半，
/// 直到宽度 `<= 320`。只用于相似度计算；原分辨率 RGB 帧保持不变用于落盘。
pub fn downsample_for_similarity(gray: GrayFrame) -> GrayFrame {
    if gray.width <= SIMILARITY_MAX_WIDTH || gray.height <= 16 {
        return gray;
    }
    let mut cur_w = gray.width;
    let mut cur_h = gray.height;
    let mut cur = gray.data;
    while cur_w > SIMILARITY_MAX_WIDTH {
        let next_w = cur_w / 2;
        let next_h = (cur_h / 2).max(1);
        let mut next = Vec::with_capacity((next_w * next_h) as usize);
        for y in 0..next_h {
            let sy0 = (y * 2).min(cur_h - 1);
            let sy1 = (y * 2 + 1).min(cur_h - 1);
            for x in 0..next_w {
                let sx0 = (x * 2).min(cur_w - 1);
                let sx1 = (x * 2 + 1).min(cur_w - 1);
                let sum = cur[(sy0 * cur_w + sx0) as usize] as u32
                    + cur[(sy0 * cur_w + sx1) as usize] as u32
                    + cur[(sy1 * cur_w + sx0) as usize] as u32
                    + cur[(sy1 * cur_w + sx1) as usize] as u32;
                next.push((sum / 4) as u8);
            }
        }
        cur = next;
        cur_w = next_w;
        cur_h = next_h;
    }
    GrayFrame::new(cur_w, cur_h, cur)
}

/// 相似度分数（0~1，越大越相似），供决策与日志。
pub fn similarity(prev: &GrayFrame, cur: &GrayFrame, cfg: &DedupConfig) -> f32 {
    match cfg.mode {
        DedupMode::Iou => {
            let a = binarize(prev);
            let b = binarize(cur);
            foreground_iou(&a, &b)
        }
        DedupMode::Mad => 1.0 - mad(&prev.data, &cur.data),
    }
}

/// 相似度分数（可指定统一 Otsu 阈值）。
///
/// 流式去重使用滑窗中位数阈值，使相邻帧二值化口径一致，降低背景瞬时闪烁
/// 造成的阈值抖动；`None` 时退化为逐帧 Otsu。
fn similarity_with_otsu(
    prev: &GrayFrame,
    cur: &GrayFrame,
    cfg: &DedupConfig,
    otsu: Option<u8>,
) -> f32 {
    match cfg.mode {
        DedupMode::Iou => {
            let (a, b) = match otsu {
                Some(t) => (binarize_with(prev, t), binarize_with(cur, t)),
                None => (binarize(prev), binarize(cur)),
            };
            foreground_iou(&a, &b)
        }
        DedupMode::Mad => 1.0 - mad(&prev.data, &cur.data),
    }
}

/// 空白帧过滤（宁松勿严）：仅剔除几乎无高亮像素的纯背景帧。
///
/// 额外亮度/对比度底限用于挡住暗场噪点与极低动态范围背景，避免 Otsu
/// 把微小噪声劈成「前景」；正常淡色小字（峰值高、范围足够）不会被误杀。
pub fn is_blank(gray: &GrayFrame, min_fg_ratio: f32) -> bool {
    if gray.is_empty() {
        return true;
    }
    let (mut min, mut max) = (255u8, 0u8);
    for &v in &gray.data {
        min = min.min(v);
        max = max.max(v);
    }
    // 全黑/暗场：没有可辨识的亮字。
    if max < 32 {
        return true;
    }
    // 极低动态范围：基本是均匀背景（含 limited-range Y=16 与纯灰）。
    if max.saturating_sub(min) < 12 {
        return true;
    }
    let t = otsu_threshold(&gray.data);
    let fg = gray.data.iter().filter(|&&v| v > t).count();
    (fg as f32 / gray.len() as f32) < min_fg_ratio
}

/// 输出该帧的保留/丢弃决策与可调参日志字段。
pub fn decide(
    frame_index: u32,
    prev: &GrayFrame,
    cur: &GrayFrame,
    cfg: &DedupConfig,
) -> DedupDecision {
    let score = similarity(prev, cur, cfg);
    let threshold = cfg.similarity_threshold();
    let is_dup = score >= threshold;
    DedupDecision {
        frame_index,
        score,
        threshold,
        action: if is_dup {
            DedupAction::Drop
        } else {
            DedupAction::Keep
        },
    }
}

// ---------------------------------------------------------------------------
// 流式去重（供 pipeline 逐帧调用）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameVerdict {
    /// 空白帧：直接跳过，不作为关键帧。
    Blank,
    /// 连续空白达到 `blank_hold`，字幕段在此刻（首帧空白时间）结束。
    SegmentEnd,
    /// 与当前字幕段首帧重合，丢弃。
    Duplicate,
    /// 新字幕段开始，需保留为关键帧。
    NewSegment,
}

#[derive(Debug, Clone, Copy)]
pub struct ScoredVerdict {
    pub verdict: FrameVerdict,
    pub score: f32,
    /// 该判定对应的帧时间戳（`SegmentEnd` 为首个空白帧的时间）。
    pub timestamp_ms: u64,
}

/// 有状态去重器：同时维护「段首锚点」与「上一帧」双锚点。
///
/// - 与段首 `sim_anchor >= threshold` 直接判重；
/// - 否则若与上一帧高度相似（缓动背景）且仍高于下限，仍判重，防止链式漂移；
/// - 任一条件不满足才切新段，并重置 `anchor = cur`。
pub struct DedupStream {
    cfg: DedupConfig,
    anchor: Option<GrayFrame>,
    /// 上一帧（非空白）的降采样灰度帧，用于防链式漂移。
    prev_frame: Option<GrayFrame>,
    /// 当前字幕段已持续的帧数（含段首帧）。
    current_segment_len: u32,
    blank_run: u32,
    first_blank_ms: u64,
    /// 当前字幕段是否已因确认空白而关闭。
    closed: bool,
    /// 最近至多 5 个有效 Otsu 阈值（仅 `best_var > 0` 的非纯色帧）。
    otsu_window: VecDeque<u8>,
    stats: DedupStats,
    started: Instant,
    finished: bool,
}

impl DedupStream {
    pub fn new(cfg: DedupConfig) -> Self {
        Self {
            cfg,
            anchor: None,
            prev_frame: None,
            current_segment_len: 0,
            blank_run: 0,
            first_blank_ms: 0,
            // 片头空白不应误发 SegmentEnd：初始视为「无未闭合字幕段」。
            closed: true,
            otsu_window: VecDeque::with_capacity(OTSU_WINDOW),
            stats: DedupStats::default(),
            started: Instant::now(),
            finished: false,
        }
    }

    pub fn config(&self) -> DedupConfig {
        self.cfg
    }

    /// 实时统计快照（`elapsed_ms` 随调用时刻更新，`finish` 后冻结）。
    pub fn stats(&self) -> DedupStats {
        let mut stats = self.stats;
        if !self.finished {
            stats.elapsed_ms = self.started.elapsed().as_millis() as u64;
        }
        stats
    }

    /// 流结束：结算最后一段（单帧段计入统计）并冻结耗时。
    pub fn finish(&mut self) -> DedupStats {
        if !self.finished {
            self.settle_segment();
            self.stats.elapsed_ms = self.started.elapsed().as_millis() as u64;
            self.finished = true;
        }
        self.stats
    }

    /// 当前 Otsu 阈值滑窗中位数（仅用于测试与诊断）。
    pub fn effective_otsu_threshold(&self) -> Option<u8> {
        self.median_otsu()
    }

    pub fn push(&mut self, frame: GrayFrame, timestamp_ms: u64) -> ScoredVerdict {
        self.stats.total_frames += 1;

        if is_blank(&frame, self.cfg.min_fg_ratio) {
            if self.blank_run == 0 {
                self.first_blank_ms = timestamp_ms;
            }
            self.blank_run += 1;
            // 空白帧不更新锚点/上一帧：防止字幕淡入淡出把同一句拆成多段。
            let verdict = if !self.closed && self.blank_run >= self.cfg.blank_hold.max(1) {
                self.closed = true;
                self.anchor = None;
                self.prev_frame = None;
                self.settle_segment();
                FrameVerdict::SegmentEnd
            } else {
                FrameVerdict::Blank
            };
            return ScoredVerdict {
                verdict,
                score: 0.0,
                timestamp_ms: self.first_blank_ms,
            };
        }

        self.blank_run = 0;
        // 仅在非空白帧上积累 Otsu 阈值，纯色帧不进入滑窗。
        self.update_otsu(&frame.data);
        // 只在去重内部降采样：原分辨率帧仍由 pipeline 用于落盘。
        let cur = downsample_for_similarity(frame);

        if self.closed || self.anchor.is_none() {
            self.anchor = Some(cur.clone());
            self.prev_frame = Some(cur);
            self.closed = false;
            self.current_segment_len = 1;
            self.stats.kept_frames += 1;
            return ScoredVerdict {
                verdict: FrameVerdict::NewSegment,
                score: 1.0,
                timestamp_ms,
            };
        }

        let otsu = self.median_otsu();
        let sim_anchor = {
            let anchor = self.anchor.as_ref().expect("anchor 已确认存在");
            similarity_with_otsu(anchor, &cur, &self.cfg, otsu)
        };
        self.record_similarity(sim_anchor);

        let threshold = self.cfg.similarity_threshold();
        let duplicate = if sim_anchor >= threshold {
            true
        } else if let Some(prev) = self.prev_frame.as_ref() {
            // 段首已偏离，但若与上一帧仍高度相似且未跌破下限，视为同一句的缓动背景。
            let sim_prev = similarity_with_otsu(prev, &cur, &self.cfg, otsu);
            sim_prev >= self.cfg.prev_similarity_threshold()
                && sim_anchor >= self.cfg.floor_similarity_threshold()
        } else {
            false
        };

        self.prev_frame = Some(cur.clone());
        if duplicate {
            self.current_segment_len += 1;
            ScoredVerdict {
                verdict: FrameVerdict::Duplicate,
                score: sim_anchor,
                timestamp_ms,
            }
        } else {
            self.settle_segment();
            self.anchor = Some(cur);
            self.current_segment_len = 1;
            self.stats.kept_frames += 1;
            ScoredVerdict {
                verdict: FrameVerdict::NewSegment,
                score: sim_anchor,
                timestamp_ms,
            }
        }
    }

    fn settle_segment(&mut self) {
        if self.current_segment_len > 0 {
            if self.current_segment_len == 1 {
                self.stats.single_frame_segments += 1;
            }
            self.current_segment_len = 0;
        }
    }

    fn update_otsu(&mut self, gray: &[u8]) {
        if let Some(threshold) = otsu_threshold_var(gray) {
            if self.otsu_window.len() >= OTSU_WINDOW {
                self.otsu_window.pop_front();
            }
            self.otsu_window.push_back(threshold);
        }
    }

    fn median_otsu(&self) -> Option<u8> {
        if self.otsu_window.is_empty() {
            return None;
        }
        let mut values: Vec<u8> = self.otsu_window.iter().copied().collect();
        values.sort_unstable();
        Some(values[values.len() / 2])
    }

    fn record_similarity(&mut self, score: f32) {
        if score < SIM_BUCKET_LOW {
            self.stats.sim_lt_06 += 1;
        } else if score < SIM_BUCKET_HIGH {
            self.stats.sim_06_08 += 1;
        } else {
            self.stats.sim_ge_08 += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// 关键帧存储（内存 / 磁盘切换）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum ImageRef {
    Memory(Vec<u8>),
    Disk(PathBuf),
}

#[derive(Debug, Clone)]
pub struct KeyframeMeta {
    pub id: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    image: ImageRef,
}

pub fn encode_jpeg(gray: &GrayFrame, quality: u8) -> Result<Vec<u8>> {
    let img = image::GrayImage::from_raw(gray.width, gray.height, gray.data.clone())
        .ok_or_else(|| OcrError::Media("灰度帧尺寸与数据长度不匹配".into()))?;
    let mut buf: Vec<u8> = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality.clamp(1, 100));
    encoder
        .encode_image(&img)
        .map_err(|e| OcrError::Media(format!("JPEG 编码失败：{e}")))?;
    Ok(buf)
}

/// 用原始 `rgb24` 像素编码彩色 JPEG（保留预览所见色彩）。
pub fn encode_rgb_jpeg(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    let expected = width as usize * height as usize * 3;
    if rgb.len() != expected {
        return Err(OcrError::Media(format!(
            "RGB 帧尺寸与数据长度不匹配：{} != {expected}",
            rgb.len()
        )));
    }
    let img = image::RgbImage::from_raw(width, height, rgb.to_vec())
        .ok_or_else(|| OcrError::Media("RGB 帧构造失败".into()))?;
    let mut buf: Vec<u8> = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality.clamp(1, 100));
    encoder
        .encode_image(&img)
        .map_err(|e| OcrError::Media(format!("JPEG 编码失败：{e}")))?;
    Ok(buf)
}

/// 关键帧缓冲区：默认驻留内存，超过上限后整体落盘到 `<任务目录>/frames/`。
pub struct KeyframeBuffer {
    task_dir: PathBuf,
    max_in_memory: usize,
    spilled: bool,
    metas: Vec<KeyframeMeta>,
}

impl KeyframeBuffer {
    pub fn new(task_dir: impl Into<PathBuf>) -> Self {
        Self::with_limit(task_dir, DEFAULT_MAX_IN_MEMORY_FRAMES)
    }

    pub fn with_limit(task_dir: impl Into<PathBuf>, max_in_memory: usize) -> Self {
        Self {
            task_dir: task_dir.into(),
            max_in_memory: max_in_memory.max(1),
            spilled: false,
            metas: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.metas.len()
    }

    pub fn is_empty(&self) -> bool {
        self.metas.is_empty()
    }

    pub fn is_spilled(&self) -> bool {
        self.spilled
    }

    pub fn frames_dir(&self) -> PathBuf {
        self.task_dir.join("frames")
    }

    fn relative_image_path(id: u32) -> PathBuf {
        PathBuf::from(format!("frames/{id:06}.jpg"))
    }

    /// 追加关键帧（JPEG 字节），返回全局 id。
    pub fn push(&mut self, start_ms: u64, jpeg: Vec<u8>) -> Result<u32> {
        let id = (self.metas.len() + 1) as u32;
        if !self.spilled && self.metas.len() >= self.max_in_memory {
            self.spill_all()?;
        }
        let image = if self.spilled {
            self.write_image(id, &jpeg)?;
            ImageRef::Disk(Self::relative_image_path(id))
        } else {
            ImageRef::Memory(jpeg)
        };
        self.metas.push(KeyframeMeta {
            id,
            start_ms,
            end_ms: start_ms,
            image,
        });
        Ok(id)
    }

    pub fn set_end(&mut self, id: u32, end_ms: u64) {
        if let Some(meta) = self.metas.iter_mut().find(|m| m.id == id) {
            meta.end_ms = end_ms.max(meta.start_ms);
        }
    }

    /// 将内存中的全部图片写入磁盘（拼图前或收尾时调用）。
    pub fn flush(&mut self) -> Result<()> {
        if self
            .metas
            .iter()
            .any(|m| matches!(m.image, ImageRef::Memory(_)))
        {
            self.spill_all()?;
        }
        Ok(())
    }

    fn spill_all(&mut self) -> Result<()> {
        std::fs::create_dir_all(self.frames_dir()).map_err(|e| {
            OcrError::Store(format!(
                "创建关键帧目录失败 {}：{e}",
                self.frames_dir().display()
            ))
        })?;
        let mut moved: Vec<(usize, PathBuf)> = Vec::new();
        for (idx, meta) in self.metas.iter().enumerate() {
            if let ImageRef::Memory(bytes) = &meta.image {
                let rel = Self::relative_image_path(meta.id);
                let abs = self.task_dir.join(&rel);
                let mut file = std::fs::File::create(&abs).map_err(|e| {
                    OcrError::Store(format!("写入关键帧失败 {}：{e}", abs.display()))
                })?;
                // 关键帧只做普通写；仅 manifest.json / results.jsonl 严控 fsync。
                file.write_all(bytes)?;
                moved.push((idx, rel));
            }
        }
        for (idx, rel) in moved {
            self.metas[idx].image = ImageRef::Disk(rel);
        }
        self.spilled = true;
        tracing::info!(frames = self.metas.len(), "关键帧已落盘至任务目录");
        Ok(())
    }

    fn write_image(&self, id: u32, jpeg: &[u8]) -> Result<()> {
        std::fs::create_dir_all(self.frames_dir())?;
        let path = self.task_dir.join(Self::relative_image_path(id));
        std::fs::write(&path, jpeg)
            .map_err(|e| OcrError::Store(format!("写入关键帧失败 {}：{e}", path.display())))
    }

    /// 读取关键帧 JPEG（内存或磁盘）。
    pub fn image_bytes(&self, id: u32) -> Result<Vec<u8>> {
        let meta = self
            .metas
            .iter()
            .find(|m| m.id == id)
            .ok_or_else(|| OcrError::Store(format!("关键帧 #{id} 不存在")))?;
        match &meta.image {
            ImageRef::Memory(bytes) => Ok(bytes.clone()),
            ImageRef::Disk(rel) => Ok(std::fs::read(self.task_dir.join(rel))?),
        }
    }

    pub fn entries(&self) -> Vec<FrameEntry> {
        self.metas
            .iter()
            .map(|m| FrameEntry {
                id: m.id,
                start_ms: m.start_ms,
                end_ms: m.end_ms,
                image: match &m.image {
                    ImageRef::Memory(_) => Self::relative_image_path(m.id),
                    ImageRef::Disk(p) => p.clone(),
                },
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// 关键帧收集器：把「新字幕段」事件整理为 start_ms / end_ms 区间
// ---------------------------------------------------------------------------

/// 消费去重判定结果，维护字幕段区间并写入关键帧缓冲区。
pub struct KeyframeCollector {
    buffer: KeyframeBuffer,
    current: Option<u32>,
    quality: u8,
    finished: bool,
}

impl KeyframeCollector {
    pub fn new(task_dir: impl Into<PathBuf>) -> Self {
        Self::with_limit(task_dir, DEFAULT_MAX_IN_MEMORY_FRAMES)
    }

    pub fn with_limit(task_dir: impl Into<PathBuf>, max_in_memory: usize) -> Self {
        Self {
            buffer: KeyframeBuffer::with_limit(task_dir, max_in_memory),
            current: None,
            quality: 90,
            finished: false,
        }
    }

    /// 字幕消失（连续空白确认）：以消除时刻收口当前段，避免把空白时间拉伸进上一句。
    pub fn close_segment(&mut self, end_ms: u64) {
        if let Some(id) = self.current.take() {
            self.buffer.set_end(id, end_ms);
        }
    }

    /// 新字幕段开始：以上一段的 `end_ms` 收口，并保留当前帧（灰度编码，供单测/兼容）。
    pub fn start_segment(&mut self, start_ms: u64, frame: &GrayFrame) -> Result<u32> {
        let jpeg = encode_jpeg(frame, self.quality)?;
        self.push_keyframe(start_ms, jpeg)
    }

    /// 新字幕段开始：使用原始彩色 RGB24 编码关键帧（生产路径）。
    pub fn start_segment_rgb(
        &mut self,
        start_ms: u64,
        rgb: &[u8],
        width: u32,
        height: u32,
    ) -> Result<u32> {
        let jpeg = encode_rgb_jpeg(rgb, width, height, self.quality)?;
        self.push_keyframe(start_ms, jpeg)
    }

    fn push_keyframe(&mut self, start_ms: u64, jpeg: Vec<u8>) -> Result<u32> {
        if self.finished {
            return Err(OcrError::Media("关键帧收集器已结束".into()));
        }
        if let Some(prev) = self.current.take() {
            self.buffer.set_end(prev, start_ms);
        }
        let id = self.buffer.push(start_ms, jpeg)?;
        self.current = Some(id);
        Ok(id)
    }

    /// 收尾：最后一段的 `end_ms` 取最后一帧的时间戳（或视频总时长）。
    pub fn finish(&mut self, end_ms: u64) -> Result<()> {
        if let Some(id) = self.current.take() {
            self.buffer.set_end(id, end_ms);
        }
        self.finished = true;
        Ok(())
    }

    pub fn buffer(&self) -> &KeyframeBuffer {
        &self.buffer
    }

    pub fn into_buffer(self) -> KeyframeBuffer {
        self.buffer
    }

    pub fn entries(&self) -> Vec<FrameEntry> {
        self.buffer.entries()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(pixels: &[u8]) -> GrayFrame {
        GrayFrame::new(pixels.len() as u32, 1, pixels.to_vec())
    }

    /// 构造「黑底 + 白条」字幕帧，bar_x 决定文字位置。
    fn bar_frame(width: u32, height: u32, bar_x: u32, bar_w: u32) -> GrayFrame {
        let mut data = vec![0u8; (width * height) as usize];
        for y in 0..height {
            for x in bar_x..(bar_x + bar_w).min(width) {
                data[(y * width + x) as usize] = 255;
            }
        }
        GrayFrame::new(width, height, data)
    }

    #[test]
    fn otsu_separates_two_clusters() {
        let data: Vec<u8> = std::iter::repeat(10)
            .take(50)
            .chain(std::iter::repeat(240).take(50))
            .collect();
        let t = otsu_threshold(&data);
        assert!((10..240).contains(&t));
    }

    #[test]
    fn identical_frames_are_duplicates() {
        let a = frame(&[0, 255, 0, 255, 200, 0, 0, 0]);
        let cfg = DedupConfig::default();
        let d = decide(1, &a, &a.clone(), &cfg);
        assert_eq!(d.action, DedupAction::Drop);
        assert!(d.score > 0.99);
    }

    #[test]
    fn different_frames_are_kept() {
        let a = bar_frame(40, 10, 0, 5);
        let b = bar_frame(40, 10, 30, 5);
        let cfg = DedupConfig::default();
        assert_eq!(decide(2, &a, &b, &cfg).action, DedupAction::Keep);
    }

    #[test]
    fn blank_frame_is_detected_and_not_anchor() {
        let black = bar_frame(40, 10, 0, 0);
        assert!(is_blank(&black, DEFAULT_MIN_FG_RATIO));
        assert!(!is_blank(&bar_frame(40, 10, 10, 4), DEFAULT_MIN_FG_RATIO));
    }

    #[test]
    fn uniform_frames_are_blank_and_have_no_foreground() {
        let y16 = GrayFrame::new(20, 10, vec![16; 200]);
        assert_eq!(otsu_threshold(&y16.data), 255);
        assert!(is_blank(&y16, DEFAULT_MIN_FG_RATIO));
        let gray = GrayFrame::new(20, 10, vec![128; 200]);
        assert_eq!(otsu_threshold(&gray.data), 255);
        assert!(is_blank(&gray, DEFAULT_MIN_FG_RATIO));
        let white = GrayFrame::new(20, 10, vec![255; 200]);
        assert_eq!(otsu_threshold(&white.data), 255);
        assert!(is_blank(&white, DEFAULT_MIN_FG_RATIO));
    }

    #[test]
    fn low_contrast_background_is_blank_but_faint_text_is_kept() {
        let mut low = vec![100u8; 400];
        for (i, v) in low.iter_mut().enumerate() {
            *v = if i % 3 == 0 { 103 } else { 98 };
        }
        assert!(is_blank(&GrayFrame::new(20, 20, low), DEFAULT_MIN_FG_RATIO));

        // 暗背景 + 正常亮字：不得误杀。
        let mut text = vec![20u8; 400];
        for v in text.iter_mut().skip(40).take(20) {
            *v = 200;
        }
        assert!(!is_blank(
            &GrayFrame::new(20, 20, text),
            DEFAULT_MIN_FG_RATIO
        ));
    }

    #[test]
    fn leading_blank_does_not_emit_segment_end() {
        let mut stream = DedupStream::new(DedupConfig::default());
        let blank = bar_frame(40, 10, 0, 0);
        let text = bar_frame(40, 10, 10, 5);
        assert_eq!(stream.push(blank.clone(), 0).verdict, FrameVerdict::Blank);
        assert_eq!(stream.push(blank, 200).verdict, FrameVerdict::Blank);
        assert_eq!(stream.push(text, 400).verdict, FrameVerdict::NewSegment);
    }

    #[test]
    fn rgb_jpeg_keeps_color() {
        let (w, h) = (8u32, 8u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for _ in 0..(w * h) {
            rgb.extend_from_slice(&[220, 20, 20]);
        }
        let jpeg = encode_rgb_jpeg(&rgb, w, h, 95).unwrap();
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        let img = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        let px = img.get_pixel(4, 4).0;
        assert!(px[0] > 180 && px[1] < 90 && px[2] < 90, "颜色丢失：{px:?}");
    }

    #[test]
    fn stream_closes_segment_on_confirmed_blank() {
        let mut stream = DedupStream::new(DedupConfig::default());
        let a = bar_frame(40, 10, 4, 6);
        let blank = bar_frame(40, 10, 0, 0);

        assert_eq!(stream.push(a.clone(), 0).verdict, FrameVerdict::NewSegment);
        assert_eq!(stream.push(a.clone(), 500).verdict, FrameVerdict::Duplicate);
        // 第一帧空白只记为候选，不关闭
        let v1 = stream.push(blank.clone(), 1000);
        assert_eq!(v1.verdict, FrameVerdict::Blank);
        // 连续第二帧空白确认字幕结束，end 回填为首个空白帧时间
        let v2 = stream.push(blank.clone(), 1500);
        assert_eq!(v2.verdict, FrameVerdict::SegmentEnd);
        assert_eq!(v2.timestamp_ms, 1000);
        // 空白后同句重新出现 → 新段（不并入旧段）
        assert_eq!(stream.push(a, 2000).verdict, FrameVerdict::NewSegment);
    }

    #[test]
    fn single_blank_flicker_does_not_fragment() {
        let mut stream = DedupStream::new(DedupConfig::default());
        let a = bar_frame(40, 10, 4, 6);
        let blank = bar_frame(40, 10, 0, 0);
        assert_eq!(stream.push(a.clone(), 0).verdict, FrameVerdict::NewSegment);
        assert_eq!(stream.push(blank, 500).verdict, FrameVerdict::Blank);
        assert_eq!(stream.push(a, 1000).verdict, FrameVerdict::Duplicate);
    }

    #[test]
    fn collector_closes_at_blank_instead_of_next_segment() {
        let dir = std::env::temp_dir().join(format!("ocr-kf-close-{}", std::process::id()));
        let mut collector = KeyframeCollector::new(&dir);
        let a = bar_frame(80, 20, 8, 16);
        let b = bar_frame(80, 20, 40, 16);

        collector.start_segment(1_000, &a).unwrap();
        collector.close_segment(1_800);
        collector.start_segment(5_000, &b).unwrap();
        collector.finish(6_000).unwrap();

        let entries = collector.entries();
        assert_eq!(entries[0].start_ms, 1_000);
        assert_eq!(entries[0].end_ms, 1_800, "空白段不应拉伸进上一句");
        assert_eq!(entries[1].start_ms, 5_000);
        assert_eq!(entries[1].end_ms, 6_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collector_tracks_intervals_and_ids() {
        let dir = std::env::temp_dir().join(format!("ocr-kf-{}", std::process::id()));
        let mut collector = KeyframeCollector::new(&dir);
        let a = bar_frame(80, 20, 8, 16);
        let b = bar_frame(80, 20, 40, 16);

        collector.start_segment(1000, &a).unwrap();
        collector.start_segment(3000, &b).unwrap();
        collector.finish(5000).unwrap();

        let entries = collector.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            (entries[0].id, entries[0].start_ms, entries[0].end_ms),
            (1, 1000, 3000)
        );
        assert_eq!(
            (entries[1].id, entries[1].start_ms, entries[1].end_ms),
            (2, 3000, 5000)
        );
        assert!(!collector.buffer().is_spilled());
        assert!(collector
            .buffer()
            .image_bytes(1)
            .unwrap()
            .starts_with(&[0xFF, 0xD8]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn buffer_spills_to_disk_past_limit() {
        let dir = std::env::temp_dir().join(format!("ocr-spill-{}", std::process::id()));
        let mut buf = KeyframeBuffer::with_limit(&dir, 2);
        let jpeg = encode_jpeg(&bar_frame(32, 8, 4, 8), 80).unwrap();

        buf.push(0, jpeg.clone()).unwrap();
        buf.push(500, jpeg.clone()).unwrap();
        assert!(!buf.is_spilled());
        assert!(!dir.join("frames/000001.jpg").exists());

        buf.push(1000, jpeg).unwrap();
        assert!(buf.is_spilled());
        for id in 1..=3 {
            let path = dir.join(format!("frames/{id:06}.jpg"));
            assert!(path.is_file(), "缺少 {}", path.display());
        }
        assert!(buf.image_bytes(3).unwrap().starts_with(&[0xFF, 0xD8]));
        let entries = buf.entries();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[2].image, PathBuf::from("frames/000003.jpg"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rgb24_is_converted_with_luma_weights() {
        let rgb = vec![255, 255, 255, 0, 0, 0];
        let gray = GrayFrame::from_rgb24(&rgb, 2, 1).unwrap();
        assert_eq!(gray.data, vec![255, 0]);
        assert!(GrayFrame::from_rgb24(&rgb, 3, 1).is_err());
    }

    #[test]
    fn mad_mode_uses_its_own_threshold() {
        let cfg = DedupConfig {
            mode: DedupMode::Mad,
            mad_threshold: 0.01,
            ..Default::default()
        };
        let a = frame(&[0, 0, 0, 0]);
        let b = frame(&[0, 0, 0, 10]);
        let d = decide(1, &a, &b, &cfg);
        assert_eq!(d.action, DedupAction::Drop);
    }

    /// 200x20 黑底、100px 宽白条；`offset` 为白条水平偏移（模拟同一句字幕的背景缓动）。
    fn drift_frame(offset: u32) -> GrayFrame {
        bar_frame(200, 20, offset, 100)
    }

    #[test]
    fn dual_anchor_prevents_chain_drift() {
        let mut stream = DedupStream::new(DedupConfig::default());
        // k=0 起段；k=1..=21 逐帧右移 1px。段首相似度在 k=12 已跌破 0.8，
        // 但与上一帧始终约 0.98，且未跌破下限 0.65，故必须继续判重。
        for k in 0..=21 {
            let verdict = stream.push(drift_frame(k), k as u64 * 500);
            if k == 0 {
                assert_eq!(verdict.verdict, FrameVerdict::NewSegment);
            } else {
                assert_eq!(
                    verdict.verdict,
                    FrameVerdict::Duplicate,
                    "k={k} 发生链式漂移切段，score={}",
                    verdict.score
                );
            }
        }
        // k=22：与段首 IoU≈0.639 跌破下限 0.65，应正确切段。
        let verdict = stream.push(drift_frame(22), 22 * 500);
        assert_eq!(verdict.verdict, FrameVerdict::NewSegment);
        assert!(verdict.score < 0.65, "score={}", verdict.score);
    }

    #[test]
    fn baseline_crossing_splits_segment_even_if_previous_is_similar() {
        let mut stream = DedupStream::new(DedupConfig::default());
        let left = bar_frame(200, 20, 0, 40);
        let right = bar_frame(200, 20, 160, 40);
        assert_eq!(
            stream.push(left.clone(), 0).verdict,
            FrameVerdict::NewSegment
        );
        assert_eq!(stream.push(left, 500).verdict, FrameVerdict::Duplicate);
        // 完全不同位置：段首与上一帧都远超下限 → 必须切段。
        assert_eq!(
            stream.push(right, 1000).verdict,
            FrameVerdict::NewSegment,
            "跨底线应切段"
        );
    }

    #[test]
    fn foreground_iou_bitmap_matches_naive_algorithm() {
        fn naive(a: &[bool], b: &[bool]) -> f32 {
            let mut inter = 0usize;
            let mut union = 0usize;
            for (x, y) in a.iter().zip(b) {
                if *x || *y {
                    union += 1;
                    if *x && *y {
                        inter += 1;
                    }
                }
            }
            if union == 0 {
                1.0
            } else {
                inter as f32 / union as f32
            }
        }

        assert_eq!(foreground_iou(&[], &[]), 0.0);
        assert_eq!(foreground_iou(&[false; 7], &[false; 7]), 1.0);
        assert_eq!(foreground_iou(&[true; 7], &[true; 7]), 1.0);
        assert_eq!(foreground_iou(&[true; 7], &[true; 6]), 0.0);

        for len in [1usize, 63, 64, 65, 127, 128, 129, 300] {
            let a: Vec<bool> = (0..len).map(|i| i % 3 != 0).collect();
            let b: Vec<bool> = (0..len).map(|i| (i + 1) % 5 != 0).collect();
            assert_eq!(
                foreground_iou(&a, &b),
                naive(&a, &b),
                "长度 {len} 的位图 IoU 与原算法不等价"
            );
        }
    }

    #[test]
    fn mad_uses_u8_abs_diff_and_handles_extremes() {
        // 0 与 255 的差用 u8::abs_diff 计算，不得经过 i32 溢出。
        assert_eq!(mad(&[0, 255], &[255, 0]), 1.0);
        assert_eq!(mad(&[10, 20], &[20, 10]), 20.0 / (2.0 * 255.0));
        assert_eq!(mad(&[0, 0], &[0, 0]), 0.0);
        assert_eq!(mad(&[1, 2, 3], &[1, 2]), 1.0);
    }

    #[test]
    fn dedup_stats_counts_single_frame_segments_and_similarity_buckets() {
        let mut stream = DedupStream::new(DedupConfig::default());
        // 段 1：k=0（段首）+ k=1（dup, ~0.98 → ge08）。
        assert_eq!(
            stream.push(drift_frame(0), 0).verdict,
            FrameVerdict::NewSegment
        );
        assert_eq!(
            stream.push(drift_frame(1), 500).verdict,
            FrameVerdict::Duplicate
        );
        // k=12：段首 ~0.786（mid），与上一帧（k=1）差距大 → 新段。
        assert_eq!(
            stream.push(drift_frame(12), 1000).verdict,
            FrameVerdict::NewSegment
        );
        // k=13：与段首（k=12）~0.98 → ge08 dup。
        assert_eq!(
            stream.push(drift_frame(13), 1500).verdict,
            FrameVerdict::Duplicate
        );
        // k=24：段首（k=12）~0.786（mid）→ 新段。
        assert_eq!(
            stream.push(drift_frame(24), 2000).verdict,
            FrameVerdict::NewSegment
        );
        // k=50：段首（k=24）~0.587（lt06）→ 新段。
        assert_eq!(
            stream.push(drift_frame(50), 2500).verdict,
            FrameVerdict::NewSegment
        );

        let stats = stream.finish();
        assert_eq!(stats.total_frames, 6);
        assert_eq!(stats.kept_frames, 4);
        // k=24 段（len=1）在 k=50 切段时结算；k=50 段（len=1）在 finish 结算。
        assert_eq!(stats.single_frame_segments, 2);
        assert_eq!(stats.sim_lt_06, 1);
        assert_eq!(stats.sim_06_08, 2);
        assert_eq!(stats.sim_ge_08, 2);
        // finish 后统计快照应保持稳定（elapsed_ms 已冻结）。
        let again = stream.finish();
        assert_eq!(stats.elapsed_ms, again.elapsed_ms);
    }

    #[test]
    fn dedup_stats_summary_matches_required_log_format() {
        let stats = DedupStats {
            total_frames: 100,
            kept_frames: 80,
            single_frame_segments: 10,
            sim_lt_06: 3,
            sim_06_08: 5,
            sim_ge_08: 7,
            elapsed_ms: 250,
        };
        assert_eq!(
            stats.summary(),
            "dedup 统计：总帧 100，保留 80（80.0%），单帧段 10（12.5%），相似度分布 [<0.6: 3 | 0.6-0.8: 5 | >=0.8: 7]，耗时 250 ms"
        );
    }

    #[test]
    fn similarity_downsample_caps_width_and_preserves_uniform_frames() {
        let wide = GrayFrame::new(1280, 100, vec![200; 1280 * 100]);
        let reduced = downsample_for_similarity(wide);
        assert!(reduced.width <= SIMILARITY_MAX_WIDTH, "{}", reduced.width);
        assert_eq!(reduced.height, 25);
        assert_eq!(
            reduced.data.len(),
            (reduced.width * reduced.height) as usize
        );
        assert!(reduced.data.iter().all(|&v| v == 200));

        // 窄帧/矮帧保持原样（不触发降采样）。
        let small = GrayFrame::new(100, 20, vec![10; 2000]);
        assert_eq!(downsample_for_similarity(small.clone()), small);
        let short = GrayFrame::new(1280, 16, vec![10; 1280 * 16]);
        assert_eq!(downsample_for_similarity(short.clone()), short);
    }

    #[test]
    fn otsu_var_rejects_uniform_frames_and_accepts_bimodal() {
        assert!(otsu_threshold_var(&[128; 64]).is_none());
        assert_eq!(otsu_threshold(&[128; 64]), 255);
        let bimodal: Vec<u8> = std::iter::repeat(10)
            .take(50)
            .chain(std::iter::repeat(240).take(50))
            .collect();
        assert!(otsu_threshold_var(&bimodal).is_some());
    }

    #[test]
    fn otsu_window_keeps_at_most_five_valid_thresholds() {
        let mut stream = DedupStream::new(DedupConfig::default());
        for k in 0..8u32 {
            // 每一帧都是非纯色，滑窗应始终只保留最近 5 个有效阈值。
            let _ = stream.push(drift_frame(k), k as u64 * 100);
            let len = stream.otsu_window.len();
            assert!(len <= OTSU_WINDOW, "滑窗长度越界：{len}");
        }
        assert!(stream.effective_otsu_threshold().is_some());
    }
}
