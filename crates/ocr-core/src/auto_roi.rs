//! 平台无关的自动字幕框选（Auto-ROI）。
//!
//! 模块只负责「文本检测结果 → 稳定字幕带 → ROI」的时空聚类，不绑定具体推理后端：
//! - macOS 可用 Apple Vision 实现 [`TextDetector`]；
//! - Windows/Linux 可用 `tract-onnx` / `ort` 跑 PaddleOCR `det` 实现同一 trait；
//! - 单元测试用 Mock 检测器即可完整覆盖聚类、过滤与 ROI 生成。
//!
//! 坐标约定：对外 [`TextBox`] / [`DetectedSampleBox`] 均为 `0..1` 归一化坐标
//! （左上原点）；[`dbnet_postprocess`] 负责把 DBNet 概率图（含 letterbox）
//! 还原为同一套归一化坐标。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::dedup::GrayFrame;
use crate::error::{OcrError, Result};
use crate::ffmpeg::{self, FfmpegTools};
use crate::lang_classifier::{
    aggregate_band_script, LineScript, TextLineClassifier, TractLineClassifier,
};
use crate::types::{
    OcrMode, Roi, SubtitleAlignment, SubtitleAnchorLine, VideoMeta, DEFAULT_ANCHOR_EXPAND_X,
    DEFAULT_ANCHOR_EXPAND_Y, MAX_SUBTITLE_REGIONS,
};
use crate::vad::{sample_timestamps_in_speech, SpeechSegment};

// ---------------------------------------------------------------------------
// Spike 0 实测默认参数
// ---------------------------------------------------------------------------

/// DBNet 概率图二值化阈值（Spike 0 实测）。
pub const DB_THRESH: f32 = 0.30;
/// 连通域平均概率下限（Spike 0 实测）。
pub const DB_BOX_THRESH: f32 = 0.55;
/// Vatti 近似外扩比例（Spike 0 实测）。
pub const DB_UNCLIP_RATIO: f32 = 1.6;
/// 连通域最小面积（概率图像素）。
pub const DB_MIN_AREA: f32 = 30.0;
/// 连通域最小边长（概率图像素）。
pub const DB_MIN_SIDE: f32 = 8.0;

/// 静态水印判定的跨帧平均灰度 MAD 阈值。
pub const STATIC_MAD_THRESHOLD: f32 = 0.0015;
/// 命中静态水印后的分数衰减系数。
pub const STATIC_SCORE_FACTOR: f32 = 0.20;
/// 降权后低于该分数的候选带直接剔除。
pub const STATIC_DROP_SCORE: f32 = 0.30;

/// 低频字幕带在抽样帧较少时的最小出现帧占比。
pub const MIN_BAND_OCCURRENCE_RATIO: f32 = 0.20;
/// 抽样帧充足（`>= 8`）时低频字幕带的最小出现帧占比。
pub const MIN_BAND_OCCURRENCE_RATIO_SAMPLED: f32 = 0.08;
/// 聚类时垂直中心容差相对行高的比例。
pub const VERTICAL_CENTER_TOLERANCE: f32 = 0.5;
/// 同一字幕带允许的行高偏差。
pub const HEIGHT_TOLERANCE: f32 = 0.35;
/// 第一阶段达到该有效帧数即可提前结束。
pub const EARLY_STOP_VALID_FRAMES: usize = 8;

// ---------------------------------------------------------------------------
// 核心类型
// ---------------------------------------------------------------------------

/// 单帧文本行框（归一化坐标，左上原点）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TextBox {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub confidence: f32,
}

impl TextBox {
    pub fn new(x: f32, y: f32, w: f32, h: f32, confidence: f32) -> Self {
        Self {
            x,
            y,
            w,
            h,
            confidence,
        }
    }

    fn cx(&self) -> f32 {
        self.x + self.w * 0.5
    }

    fn cy(&self) -> f32 {
        self.y + self.h * 0.5
    }

    fn right(&self) -> f32 {
        self.x + self.w
    }

    fn bottom(&self) -> f32 {
        self.y + self.h
    }
}

/// 单个抽样帧中的检测框；`band_index` 指向最终 [`DetectedBand`]。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DetectedSampleBox {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub confidence: f32,
    pub band_index: Option<usize>,
}

impl From<TextBox> for DetectedSampleBox {
    fn from(b: TextBox) -> Self {
        Self {
            x: b.x,
            y: b.y,
            w: b.w,
            h: b.h,
            confidence: b.confidence,
            band_index: None,
        }
    }
}

/// 聚类后的一条稳定字幕带。
#[derive(Debug, Clone, PartialEq)]
pub struct DetectedBand {
    pub roi: Roi,
    pub score: f32,
    pub alignment_hint: SubtitleAlignment,
    pub detected_language: Option<String>,
    pub sample_count: usize,
}

/// 一个抽样时间点上的全部检测框。
#[derive(Debug, Clone, PartialEq)]
pub struct AutoRoiSample {
    pub time_ms: u64,
    pub boxes: Vec<DetectedSampleBox>,
}

/// 自动框选的完整结果。
#[derive(Debug, Clone, PartialEq)]
pub struct AutoRoiResult {
    pub bands: Vec<DetectedBand>,
    pub samples: Vec<AutoRoiSample>,
    pub backend: String,
    pub elapsed_ms: u64,
    /// 命中最终字幕带最稳定/最清晰的抽样帧时间戳（全空时为 `None`）。
    pub representative_time_ms: Option<u64>,
}

impl AutoRoiResult {
    /// 主 ROI（默认底部字幕带）；无结果时为 `None`。
    pub fn primary_roi(&self) -> Option<Roi> {
        self.bands.first().map(|b| b.roi)
    }
}

/// 自动框选参数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoRoiOptions {
    /// 最多保留的字幕带数量，默认 4，硬上限 6。
    pub max_regions: usize,
    /// 第一阶段抽样帧数，默认 24。
    pub initial_samples: usize,
    /// 两阶段抽样总上限，默认 36。
    pub max_samples: usize,
    /// 避开片头片尾的比例，默认 0.02。
    pub trim_edge_ratio: f32,
    /// 目标识别模式（用于按单行语种过滤候选带），默认 `OcrMode::Auto`。
    pub mode: OcrMode,
}

impl Default for AutoRoiOptions {
    fn default() -> Self {
        Self {
            max_regions: 4,
            initial_samples: 24,
            max_samples: 36,
            trim_edge_ratio: 0.02,
            mode: OcrMode::Auto,
        }
    }
}

impl AutoRoiOptions {
    fn region_limit(&self) -> usize {
        self.max_regions.clamp(1, MAX_SUBTITLE_REGIONS)
    }
}

/// 平台检测器契约：只做单帧检测，不做任何聚类。
pub trait TextDetector: Send + Sync {
    /// 后端固定名称，用于结果展示与日志。
    fn name(&self) -> &'static str;

    /// 框的松紧补偿（Vision 偏紧、DBNet 偏松），单位为行高比例。
    fn padding_bias(&self) -> f32 {
        0.0
    }

    /// 输入 RGB24 裸数据，输出归一化文本框。
    fn detect(&self, rgb: &[u8], width: u32, height: u32) -> Result<Vec<TextBox>>;

    /// 高召回检测路径；默认复用常规 [`TextDetector::detect`]。
    ///
    /// 支持高分辨率/更宽松阈值的后端（如 `TractTextDetector`）可覆写此方法，
    /// 供锚点分析第一轮命中不足时二次复扫。
    fn detect_high_res(&self, rgb: &[u8], width: u32, height: u32) -> Result<Vec<TextBox>> {
        self.detect(rgb, width, height)
    }
}

/// 抽帧回调返回的单帧数据。
#[derive(Debug, Clone, PartialEq)]
pub struct AutoRoiFrame {
    pub time_ms: u64,
    pub rgb: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

// ---------------------------------------------------------------------------
// DBNet 概率图后处理
// ---------------------------------------------------------------------------

/// DBNet 后处理参数；默认值来自 Spike 0 实测。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DbPostProcessParams {
    pub thresh: f32,
    pub box_thresh: f32,
    pub unclip_ratio: f32,
    pub min_area: f32,
    pub min_side: f32,
}

impl Default for DbPostProcessParams {
    fn default() -> Self {
        Self {
            thresh: DB_THRESH,
            box_thresh: DB_BOX_THRESH,
            unclip_ratio: DB_UNCLIP_RATIO,
            min_area: DB_MIN_AREA,
            min_side: DB_MIN_SIDE,
        }
    }
}

/// DBNet 概率图后处理（兼容入口）：以有效尺寸同时作为扫描边界与精确映射分母。
///
/// - `prob_map`：`map_w * map_h` 的概率图（行优先）；
/// - `valid_w` / `valid_h`：letterbox 左上对齐后的有效区域尺寸；
/// - `orig_w` / `orig_h`：原视频帧尺寸，仅用于保持参数兼容。
#[allow(clippy::too_many_arguments)]
pub fn dbnet_postprocess(
    prob_map: &[f32],
    map_w: usize,
    map_h: usize,
    valid_w: usize,
    valid_h: usize,
    orig_w: u32,
    orig_h: u32,
    params: &DbPostProcessParams,
) -> Vec<TextBox> {
    if orig_w == 0 || orig_h == 0 {
        return Vec::new();
    }
    let scan_w = valid_w.min(map_w);
    let scan_h = valid_h.min(map_h);
    dbnet_postprocess_exact(
        prob_map,
        map_w,
        map_h,
        scan_w,
        scan_h,
        scan_w as f32,
        scan_h as f32,
        params,
    )
}

/// DBNet 概率图后处理：4 邻域连通域 → 平均概率过滤 → Vatti 近似外扩 → 归一化。
///
/// - `valid_scan_w` / `valid_scan_h`：整数扫描上界，限制连通域扫描与邻域范围（排除右侧/底部补零）；
/// - `valid_exact_w` / `valid_exact_h`：浮点有效长度，用于把外扩框边缘精确回映射为
///   归一化坐标 `edge / valid_exact_*` 并 clamp 到 `[0.0, 1.0]`。
#[allow(clippy::too_many_arguments)]
pub(crate) fn dbnet_postprocess_exact(
    prob_map: &[f32],
    map_w: usize,
    map_h: usize,
    valid_scan_w: usize,
    valid_scan_h: usize,
    valid_exact_w: f32,
    valid_exact_h: f32,
    params: &DbPostProcessParams,
) -> Vec<TextBox> {
    if map_w == 0 || map_h == 0 {
        return Vec::new();
    }
    if prob_map.len() < map_w * map_h {
        return Vec::new();
    }
    let valid_scan_w = valid_scan_w.min(map_w);
    let valid_scan_h = valid_scan_h.min(map_h);
    if valid_scan_w == 0
        || valid_scan_h == 0
        || !valid_exact_w.is_finite()
        || !valid_exact_h.is_finite()
        || valid_exact_w <= 0.0
        || valid_exact_h <= 0.0
    {
        return Vec::new();
    }

    let thresh = params.thresh.clamp(0.0, 1.0);
    let mut visited = vec![false; map_w * map_h];
    let mut boxes = Vec::new();

    for start_y in 0..valid_scan_h {
        for start_x in 0..valid_scan_w {
            let start = start_y * map_w + start_x;
            if visited[start] || prob_map[start] < thresh {
                continue;
            }
            visited[start] = true;
            let mut queue = VecDeque::new();
            queue.push_back((start_x, start_y));
            let (mut min_x, mut max_x, mut min_y, mut max_y) = (start_x, start_x, start_y, start_y);
            let mut count = 0usize;
            let mut prob_sum = 0.0f32;
            let (mut sum_x, mut sum_y) = (0.0f64, 0.0f64);
            let (mut sum_xx, mut sum_yy, mut sum_xy) = (0.0f64, 0.0f64, 0.0f64);

            while let Some((x, y)) = queue.pop_front() {
                count += 1;
                prob_sum += prob_map[y * map_w + x];
                let fx = x as f64;
                let fy = y as f64;
                sum_x += fx;
                sum_y += fy;
                sum_xx += fx * fx;
                sum_yy += fy * fy;
                sum_xy += fx * fy;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                let neighbors = [
                    (x.wrapping_sub(1), y),
                    (x + 1, y),
                    (x, y.wrapping_sub(1)),
                    (x, y + 1),
                ];
                for (nx, ny) in neighbors {
                    if nx >= valid_scan_w || ny >= valid_scan_h {
                        continue;
                    }
                    let idx = ny * map_w + nx;
                    if visited[idx] || prob_map[idx] < thresh {
                        continue;
                    }
                    visited[idx] = true;
                    queue.push_back((nx, ny));
                }
            }

            if count == 0 {
                continue;
            }
            let area = count as f32;
            let avg_prob = prob_sum / area;
            if avg_prob < params.box_thresh {
                continue;
            }
            let bw = (max_x - min_x + 1) as f32;
            let bh = (max_y - min_y + 1) as f32;
            if area < params.min_area || bw.min(bh) < params.min_side {
                continue;
            }

            // 连通域 PCA 倾角过滤：拉长且明显倾斜/竖排（如病历单、手机屏、竖排文字）直接丢弃。
            let n = count as f64;
            let mean_x = sum_x / n;
            let mean_y = sum_y / n;
            let mu20 = (sum_xx / n - mean_x * mean_x).max(0.0);
            let mu02 = (sum_yy / n - mean_y * mean_y).max(0.0);
            let mu11 = sum_xy / n - mean_x * mean_y;
            let half_diff = (mu20 - mu02) * 0.5;
            let disc = (half_diff * half_diff + mu11 * mu11).sqrt();
            let trace_half = (mu20 + mu02) * 0.5;
            let lambda1 = trace_half + disc;
            let lambda2 = (trace_half - disc).max(0.0);
            let aspect = bw.max(bh) / bw.min(bh).max(1.0);
            let elongated = aspect >= 1.8 || lambda1 > 3.0 * lambda2.max(1e-6);
            if elongated {
                let mut angle_deg = 0.5 * (2.0 * mu11).atan2(mu20 - mu02).to_degrees();
                while angle_deg > 90.0 {
                    angle_deg -= 180.0;
                }
                while angle_deg < -90.0 {
                    angle_deg += 180.0;
                }
                if lambda1 > 3.0 * lambda2.max(1e-6) && angle_deg.abs() > 11.0 {
                    continue;
                }
            }

            // 过滤极稀疏大空框（如被误检的大块纸面/背景）。
            let aabb_area = bw * bh;
            if aabb_area >= 400.0 && area / aabb_area < 0.22 {
                continue;
            }

            // Vatti 近似：d = area * unclip_ratio / perimeter。
            let perimeter = (2.0 * (bw + bh)).max(1.0);
            let d_map = area * params.unclip_ratio.max(0.0) / perimeter;
            let nx0 = ((min_x as f32 - d_map) / valid_exact_w).clamp(0.0, 1.0);
            let ny0 = ((min_y as f32 - d_map) / valid_exact_h).clamp(0.0, 1.0);
            let nx1 = (((max_x + 1) as f32 + d_map) / valid_exact_w).clamp(0.0, 1.0);
            let ny1 = (((max_y + 1) as f32 + d_map) / valid_exact_h).clamp(0.0, 1.0);

            let nw = (nx1 - nx0).clamp(0.0, 1.0 - nx0);
            let nh = (ny1 - ny0).clamp(0.0, 1.0 - ny0);
            if nw <= 0.0 || nh <= 0.0 {
                continue;
            }
            boxes.push(TextBox {
                x: nx0,
                y: ny0,
                w: nw,
                h: nh,
                confidence: avg_prob.clamp(0.0, 1.0),
            });
        }
    }
    boxes
}

// ---------------------------------------------------------------------------
// 两阶段抽样规划
// ---------------------------------------------------------------------------

fn trimmed_bounds(duration_ms: u64, trim_edge_ratio: f32) -> (u64, u64) {
    let trim = trim_edge_ratio.clamp(0.0, 0.45) as f64;
    let duration = duration_ms as f64;
    let start = (duration * trim).round() as u64;
    let end = (duration * (1.0 - trim)).round() as u64;
    let end = end.min(duration_ms);
    (start.min(end), end)
}

/// 第一阶段：在避开片头片尾的区间内均匀取 `count` 个时间点。
///
/// 取每个等分区间中点，保证结果稳定、可复现且不贴边。
pub fn plan_sample_timestamps(duration_ms: u64, count: usize, trim_edge_ratio: f32) -> Vec<u64> {
    if count == 0 || duration_ms == 0 {
        return Vec::new();
    }
    let (start, end) = trimmed_bounds(duration_ms, trim_edge_ratio);
    let span = end.saturating_sub(start);
    if span == 0 {
        return vec![start.min(duration_ms.saturating_sub(1))];
    }
    let last = duration_ms.saturating_sub(1);
    (0..count)
        .map(|i| {
            let ratio = (i as f64 + 0.5) / count as f64;
            let t = start + (span as f64 * ratio).round() as u64;
            t.min(last)
        })
        .collect()
}

/// 第二阶段：在未命中间隙补抽。
///
/// 以已抽时间点为分割，反复选择最大间隙的中点，最多补 `want` 个时间点。
/// 返回的时间点按时间升序排列，且不会与 `existing` 重复。
pub fn plan_refinement_timestamps(
    duration_ms: u64,
    existing: &[u64],
    want: usize,
    trim_edge_ratio: f32,
) -> Vec<u64> {
    if want == 0 || duration_ms == 0 {
        return Vec::new();
    }
    let (start, end) = trimmed_bounds(duration_ms, trim_edge_ratio);
    let mut points: Vec<u64> = Vec::with_capacity(existing.len() + 2);
    points.push(start);
    for &t in existing {
        if t > start && t < end {
            points.push(t);
        }
    }
    points.push(end);
    points.sort_unstable();
    points.dedup();

    let existing_set: HashSet<u64> = existing.iter().copied().collect();
    let mut added = Vec::with_capacity(want);
    for _ in 0..want {
        let mut best: Option<(usize, u64)> = None;
        for (index, window) in points.windows(2).enumerate() {
            let (a, b) = (window[0], window[1]);
            if b.saturating_sub(a) < 2 {
                continue;
            }
            let gap = b - a;
            if best.map(|(_, g)| gap > g).unwrap_or(true) {
                best = Some((index, gap));
            }
        }
        let Some((idx, _)) = best else {
            break;
        };
        let a = points[idx];
        let b = points[idx + 1];
        let mid = a + (b - a) / 2;
        if mid <= start || mid >= end || existing_set.contains(&mid) {
            // 中点被占用时轻微偏移，仍落在开区间内。
            let alt = if mid + 1 < b {
                mid + 1
            } else {
                mid.saturating_sub(1)
            };
            if alt <= start || alt >= end || existing_set.contains(&alt) {
                break;
            }
            if points.contains(&alt) {
                break;
            }
            points.push(alt);
            added.push(alt);
        } else if !points.contains(&mid) {
            points.push(mid);
            added.push(mid);
        } else {
            break;
        }
        points.sort_unstable();
    }
    added.sort_unstable();
    added
}

// ---------------------------------------------------------------------------
// 几何工具
// ---------------------------------------------------------------------------

fn median_f32(values: &mut [f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f32::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 0 {
        (values[mid - 1] + values[mid]) * 0.5
    } else {
        values[mid]
    }
}

fn quantile_f32(values: &mut [f32], q: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f32::total_cmp);
    let pos = q.clamp(0.0, 1.0) * (values.len() - 1) as f32;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f32;
    values[lo] * (1.0 - frac) + values[hi] * frac
}

fn sanitize_box(b: &TextBox) -> Option<TextBox> {
    if !b.x.is_finite()
        || !b.y.is_finite()
        || !b.w.is_finite()
        || !b.h.is_finite()
        || b.w <= 0.0
        || b.h <= 0.0
    {
        return None;
    }
    let x = b.x.clamp(0.0, 1.0);
    let y = b.y.clamp(0.0, 1.0);
    let w = b.w.clamp(0.0, 1.0 - x);
    let h = b.h.clamp(0.0, 1.0 - y);
    if w < 0.002 || h < 0.002 {
        return None;
    }
    let confidence = if b.confidence.is_finite() {
        b.confidence.clamp(0.0, 1.0)
    } else {
        0.0
    };
    Some(TextBox {
        x,
        y,
        w,
        h,
        confidence,
    })
}

/// 顶部贴边细长台标/压制组条：仅覆盖偏角且不跨越中心线的极薄窄条，
/// 避免误杀居中顶部字幕、正常行高字幕与较宽的贴边歌词。
fn is_top_edge_slim_logo(x: f32, y: f32, w: f32, h: f32) -> bool {
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    if cy >= 0.18 {
        return false;
    }
    let touches_edge = x < 0.08 || x + w > 0.92;
    let off_center = cx < 0.28 || cx > 0.72;
    let crosses_center = x <= 0.5 && x + w >= 0.5;
    if !touches_edge || !off_center || crosses_center {
        return false;
    }
    // 极薄条带才按疑似台标处理：正常字幕行高通常 >= 0.04，避免误删贴边真实字幕行。
    if h >= 0.04 || w >= 0.32 {
        return false;
    }
    // 细长条或较宽的贴边误检才拦截；保留现有紧凑右上角小角标（如 w=0.14, h=0.04）。
    w >= 0.18 || w >= h * 4.0
}

/// 位于四角且宽度窄小的台标/水印块。
///
/// 只拦截四角窄小方块（`w < 0.14 && h < 0.06`）以及顶部贴边细长台标/压制组条；
/// 左上角宽行歌词/注释与居中顶部字幕不会命中。
fn is_corner_logo_rect(x: f32, y: f32, w: f32, h: f32) -> bool {
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let in_corner = (cx < 0.30 || cx > 0.70) && (cy < 0.22 || cy > 0.78);
    if in_corner && w < 0.14 && h < 0.06 {
        return true;
    }
    is_top_edge_slim_logo(x, y, w, h)
}

/// 常规四角极小水印块（如右下角「小玩剧」）。
fn is_regular_corner_watermark(b: &TextBox) -> bool {
    let cx = b.cx();
    let cy = b.cy();
    let in_corner = (cx < 0.22 || cx > 0.78) && (cy < 0.18 || cy > 0.82);
    in_corner && b.w < 0.12 && b.h <= 0.065
}

/// 同一水平行的兼容判定：高度相近、垂直中心接近、水平间距受控，
/// 并拒绝显著水平重叠且纵向错位的上下双语行。同行合并与此处的近邻判定共用。
fn same_line_compatible(a: &TextBox, b: &TextBox) -> bool {
    let max_h = a.h.max(b.h);
    let min_h = a.h.min(b.h);
    if max_h <= 0.0 || min_h <= 0.0 || min_h / max_h < 0.45 {
        return false;
    }
    let cy_diff = (a.cy() - b.cy()).abs();
    if cy_diff > max_h * 0.55 {
        return false;
    }
    // 两框水平显著重叠且纵向已明显错位时，更可能是紧邻的上下双语行而非同行碎片，
    // 必须保持独立行框；同行左右碎片通常水平重叠很低。
    let overlap_x = (a.right().min(b.right()) - a.x.max(b.x)).max(0.0);
    let min_w = a.w.min(b.w).max(1e-6);
    if overlap_x / min_w >= 0.30 && cy_diff > max_h * 0.25 {
        return false;
    }
    let gap = b.x.max(a.x) - a.right().min(b.right());
    gap <= max_h * 3.2
}

/// 硬过滤：清洗坐标并只保留硬高度范围内的框，供后续分类与邻域判定共用，
/// 杜绝被硬过滤的框继续给别人充当同行近邻。
fn hard_valid_boxes(boxes: &[TextBox], max_height: Option<f32>) -> Vec<TextBox> {
    let max_h = max_height.map(|limit| limit.min(0.35)).unwrap_or(0.35);
    boxes
        .iter()
        .filter_map(sanitize_box)
        .filter(|b| b.h >= 0.010 && b.h <= max_h)
        .collect()
}

/// 碎片框：常规角落水印或极窄框；只能单向附着到独立 primary 正文行，
/// 不得互相豁免，也不得在无 primary 支撑时单独输出。
fn is_attachable_fragment(b: &TextBox) -> bool {
    b.w < 0.008 || is_regular_corner_watermark(b)
}

fn fragment_compatible_with_line(fragment: &TextBox, line: &TextBox) -> bool {
    let max_h = fragment.h.max(line.h);
    max_h > 0.0 && fragment.h.min(line.h) / max_h >= 0.65 && same_line_compatible(fragment, line)
}

fn unite_boxes(a: TextBox, b: TextBox) -> TextBox {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = a.right().max(b.right());
    let y1 = a.bottom().max(b.bottom());
    TextBox {
        x: x0,
        y: y0,
        w: (x1 - x0).max(0.0),
        h: (y1 - y0).max(0.0),
        confidence: a.confidence.max(b.confidence),
    }
}

/// 紧贴四角且极窄小的台标/水印块（如右下角「小玩剧」），以及顶部贴边细长台标。
///
/// 常规角落水印拦截 `w < 0.12 && h <= 0.065`；顶部贴边细长条由
/// [`is_top_edge_slim_logo`] 处理，居中顶部字幕/注释与宽行歌词不会命中。
fn is_small_corner_watermark(b: &TextBox) -> bool {
    is_regular_corner_watermark(b) || is_top_edge_slim_logo(b.x, b.y, b.w, b.h)
}

/// 过滤极微噪点与全图超巨型误检框（不再误杀贴左字幕片段）。
fn is_edge_noise(b: &TextBox) -> bool {
    b.h < 0.010 || b.w < 0.008 || b.h > 0.35
}

/// 同一帧内处于同一水平线且间距合理的文本框合并为一条完整行框。
fn merge_same_line_boxes(mut boxes: Vec<TextBox>) -> Vec<TextBox> {
    if boxes.len() < 2 {
        return boxes;
    }
    boxes.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.cy().total_cmp(&b.cy())));

    loop {
        let mut merged_any = false;
        let mut i = 0;
        while i < boxes.len() {
            let mut j = i + 1;
            while j < boxes.len() {
                if same_line_compatible(&boxes[i], &boxes[j]) {
                    let b = boxes.remove(j);
                    let a = boxes.remove(i);
                    let united = unite_boxes(a, b);
                    boxes.insert(i, united);
                    merged_any = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
        if !merged_any {
            break;
        }
        boxes.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.cy().total_cmp(&b.cy())));
    }
    boxes
}

/// 先只合并 primary 独立正文框，再把 attachable 碎片单向附着到唯一兼容的 primary 行：
/// - 碎片之间绝不互相豁免；
/// - 同时兼容 >=2 条独立 primary 行时视为归属不明，拒绝附着；
/// - 附着后若破坏与其他行的分行关系则放弃附着；
/// - 未附着到任何 primary 行的碎片绝不单独输出。
fn merge_line_boxes_with_attachments<F>(hard_valid: &[TextBox], merge_primary: F) -> Vec<TextBox>
where
    F: FnOnce(Vec<TextBox>) -> Vec<TextBox>,
{
    let mut primary = Vec::new();
    let mut attachable = Vec::new();
    for b in hard_valid {
        if is_attachable_fragment(b) {
            attachable.push(*b);
        } else {
            primary.push(*b);
        }
    }
    let mut lines = merge_primary(primary);
    attachable.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.cy().total_cmp(&b.cy())));
    for fragment in attachable {
        let mut compatible_index = None;
        let mut compatible_count = 0usize;
        for (index, line) in lines.iter().enumerate() {
            if fragment_compatible_with_line(&fragment, line) {
                compatible_count += 1;
                compatible_index = Some(index);
                if compatible_count > 1 {
                    break;
                }
            }
        }
        let Some(target_index) = compatible_index.filter(|_| compatible_count == 1) else {
            continue;
        };
        let united = unite_boxes(lines[target_index], fragment);
        let breaks_other_lines = lines
            .iter()
            .enumerate()
            .any(|(index, other)| index != target_index && same_line_compatible(&united, other));
        if breaks_other_lines {
            continue;
        }
        lines[target_index] = united;
    }
    lines.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.cy().total_cmp(&b.cy())));
    lines
}

/// 仅匹配由单个原始框形成的孤立顶部细长台标；多个同行碎片合并出的真实字幕行
/// 即使整体几何接近细长条也必须保留，避免整行被误删。
fn is_isolated_top_edge_slim_logo(b: &TextBox, source_boxes: &[TextBox]) -> bool {
    if !is_top_edge_slim_logo(b.x, b.y, b.w, b.h) {
        return false;
    }
    const EPS: f32 = 1e-4;
    let covering_sources = source_boxes
        .iter()
        .filter(|source| {
            source.x >= b.x - EPS
                && source.right() <= b.right() + EPS
                && source.y >= b.y - EPS
                && source.bottom() <= b.bottom() + EPS
        })
        .count();
    covering_sources <= 1
}

fn filtered_merged_boxes(boxes: &[TextBox]) -> Vec<TextBox> {
    let hard_valid = hard_valid_boxes(boxes, None);
    merge_line_boxes_with_attachments(&hard_valid, merge_same_line_boxes)
        .into_iter()
        .filter(|b| {
            !is_regular_corner_watermark(b) && !is_isolated_top_edge_slim_logo(b, &hard_valid)
        })
        .collect()
}

fn alignment_for_center(cy: f32) -> SubtitleAlignment {
    if cy < 0.35 {
        SubtitleAlignment::An8
    } else if cy > 0.60 {
        SubtitleAlignment::An2
    } else {
        SubtitleAlignment::An5
    }
}

fn crop_gray(gray: &GrayFrame, roi: &Roi) -> Vec<u8> {
    let width = gray.width as usize;
    let height = gray.height as usize;
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let x = (roi.x * width as f32).round() as usize;
    let y = (roi.y * height as f32).round() as usize;
    let w = (roi.w * width as f32).round().max(1.0) as usize;
    let h = (roi.h * height as f32).round().max(1.0) as usize;
    let x = x.min(width.saturating_sub(1));
    let y = y.min(height.saturating_sub(1));
    let w = w.min(width - x);
    let h = h.min(height - y);
    let mut out = Vec::with_capacity(w * h);
    for row in y..y + h {
        let start = row * width + x;
        out.extend_from_slice(&gray.data[start..start + w]);
    }
    out
}

// ---------------------------------------------------------------------------
// 时空聚类
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct BoxRef {
    frame: usize,
    b: TextBox,
}

#[derive(Debug, Clone, Default)]
struct Cluster {
    refs: Vec<BoxRef>,
}

impl Cluster {
    fn mean_cy(&self) -> f32 {
        if self.refs.is_empty() {
            return 0.0;
        }
        self.refs.iter().map(|r| r.b.cy()).sum::<f32>() / self.refs.len() as f32
    }

    fn median_h(&self) -> f32 {
        let mut heights: Vec<f32> = self.refs.iter().map(|r| r.b.h).collect();
        median_f32(&mut heights)
    }
}

/// 顶部左右分居两端且水平完全不重叠的两个框不应进入同一 cluster：
/// 避免左上角歌词与右上角时间/角标被混聚成一个居中宽框。
fn top_side_split(a: &TextBox, b: &TextBox) -> bool {
    if a.cy() > 0.25 || b.cy() > 0.25 {
        return false;
    }
    let opposite_sides = (a.cx() < 0.38 && b.cx() > 0.65) || (a.cx() > 0.65 && b.cx() < 0.38);
    if !opposite_sides {
        return false;
    }
    a.x >= b.right() || b.x >= a.right()
}

/// 底部角落贴边框与居中字幕水平完全无重叠且中心距离极大时禁止同簇：
/// 避免右下角水印/台标与底部居中字幕被混聚成一个贴边宽框。
fn corner_side_split(a: &TextBox, b: &TextBox) -> bool {
    if a.cy() < 0.75 || b.cy() < 0.75 {
        return false;
    }
    if !(a.x >= b.right() || b.x >= a.right()) {
        return false;
    }
    let corner_edge = |r: &TextBox| -> bool {
        let cx = r.cx();
        let near_edge = cx > 0.80 || cx < 0.20;
        let covers_center = r.x <= 0.5 && r.right() >= 0.5;
        near_edge && !covers_center
    };
    let centered = |r: &TextBox| -> bool {
        let cx = r.cx();
        (0.30..=0.70).contains(&cx)
    };
    let corner_centered = (corner_edge(a) && centered(b)) || (corner_edge(b) && centered(a));
    corner_centered && (a.cx() - b.cx()).abs() >= 0.35
}

fn build_clusters(nodes: &[BoxRef], global_median_h: f32) -> Vec<Cluster> {
    let mut clusters: Vec<Cluster> = Vec::new();
    let center_tol = (VERTICAL_CENTER_TOLERANCE * global_median_h).max(0.008);
    for node in nodes {
        let cy = node.b.cy();
        let h = node.b.h;
        let mut best: Option<(usize, f32)> = None;
        for (index, cluster) in clusters.iter().enumerate() {
            let median_h = cluster.median_h().max(0.001);
            if (h - median_h).abs() > HEIGHT_TOLERANCE * median_h {
                continue;
            }
            if cluster
                .refs
                .iter()
                .any(|r| top_side_split(&node.b, &r.b) || corner_side_split(&node.b, &r.b))
            {
                continue;
            }
            let dist = (cy - cluster.mean_cy()).abs();
            if dist <= center_tol && best.map(|(_, d)| dist < d).unwrap_or(true) {
                best = Some((index, dist));
            }
        }
        match best {
            Some((index, _)) => clusters[index].refs.push(node.clone()),
            None => clusters.push(Cluster {
                refs: vec![node.clone()],
            }),
        }
    }
    clusters
}

fn cluster_to_band(
    cluster: &Cluster,
    total_frames: usize,
    padding_bias: f32,
) -> Option<DetectedBand> {
    if cluster.refs.is_empty() {
        return None;
    }
    let mut heights: Vec<f32> = cluster.refs.iter().map(|r| r.b.h).collect();
    let mut centers_x: Vec<f32> = cluster.refs.iter().map(|r| r.b.cx()).collect();
    let mut centers_y: Vec<f32> = cluster.refs.iter().map(|r| r.b.cy()).collect();
    let mut tops: Vec<f32> = cluster.refs.iter().map(|r| r.b.y).collect();
    let mut bottoms: Vec<f32> = cluster.refs.iter().map(|r| r.b.bottom()).collect();
    let mut widths: Vec<f32> = cluster.refs.iter().map(|r| r.b.w).collect();
    let mut lefts: Vec<f32> = cluster.refs.iter().map(|r| r.b.x).collect();
    let mut rights: Vec<f32> = cluster.refs.iter().map(|r| r.b.right()).collect();
    let mut confidences: Vec<f32> = cluster.refs.iter().map(|r| r.b.confidence).collect();

    let median_h = median_f32(&mut heights).max(0.001);
    let median_cx = median_f32(&mut centers_x);
    let median_cy = median_f32(&mut centers_y);
    let median_top = median_f32(&mut tops);
    let median_bottom = median_f32(&mut bottoms);
    let median_w = median_f32(&mut widths);
    let median_conf = median_f32(&mut confidences);

    // 跨帧左右边界用高分位外包络，避免中位数截断长句。
    let p10_left = quantile_f32(&mut lefts, 0.10);
    let p90_right = quantile_f32(&mut rights, 0.90);
    let envelope_w = (p90_right - p10_left).max(0.0);
    let envelope_cx = (p10_left + p90_right) * 0.5;

    let unique_frames: HashSet<usize> = cluster.refs.iter().map(|r| r.frame).collect();
    let sample_count = unique_frames.len();
    let ratio = sample_count as f32 / total_frames.max(1) as f32;

    // 画面中部（非字幕区）严格门槛：彻底剔除偶发杂框。
    let in_middle = median_cy > 0.25 && median_cy < 0.72;
    // 低频偶现文字：手写纸条、画面路牌、换台瞬间的杂字。
    // 抽样帧充足时放宽占比门槛，避免只占全片 8%～15% 的顶部/底部歌词注释被误杀。
    // 顶部非居中偏角候选带（疑似台标/压制组条）提高最低支持门槛，居中顶部字幕不受影响。
    let non_centered_top = median_cy < 0.22 && !(0.35..=0.65).contains(&median_cx);
    if total_frames >= 8 {
        if in_middle {
            if sample_count < 4 || ratio < 0.25 || envelope_w < 0.20 {
                return None;
            }
        } else if non_centered_top {
            if ratio < 0.10 || sample_count < 3 {
                return None;
            }
        } else if ratio < MIN_BAND_OCCURRENCE_RATIO_SAMPLED || sample_count < 2 {
            return None;
        }
    } else {
        if ratio < MIN_BAND_OCCURRENCE_RATIO {
            return None;
        }
        if sample_count < 2 && total_frames > 3 {
            return None;
        }
    }

    // 几何过滤四角窄小台标/水印：宽行歌词/注释不会被误杀。
    let band_w_logo = envelope_w.max(median_w);
    if is_corner_logo_rect(p10_left, median_top, band_w_logo, median_h) {
        return None;
    }

    let bias = padding_bias.clamp(-0.05, 0.20);
    let vertical_pad = median_h * (0.25 + bias.max(0.0));
    let top = (median_top - vertical_pad).max(0.0);
    let bottom = (median_bottom + vertical_pad).min(1.0);
    let band_h = (bottom - top).max(median_h * 1.15).min(1.0);
    let band_y = top.min(1.0 - band_h);

    // 居中主字幕带按外包络对称展开并保证 0.76~0.92 最小宽度；
    // 偏左/偏右辅助带按实际外包络贴合，避免右漂或强行铺满全宽。
    let centered_envelope = (envelope_cx - 0.5).abs() <= 0.14;
    let centered_main =
        centered_envelope && (median_cy >= 0.70 || median_cy <= 0.25 || envelope_w >= 0.28);
    let (band_x, band_w) = if centered_main {
        // 居中主字幕纳入所有跨越中心区或足够宽的长句端点，不按单框中心偏移阈值裁包络；
        // 仅剔除靠边、未跨中心区且仅单帧出现的孤立角落异常框，避免单侧边界被拉满贴边。
        let centered_refs: Vec<&BoxRef> = cluster
            .refs
            .iter()
            .filter(|r| {
                let b = &r.b;
                let near_horizontal_edge =
                    b.x <= 0.06 || b.right() >= 0.94 || b.cx() < 0.18 || b.cx() > 0.82;
                let intersects_center_zone = b.right() >= 0.35 && b.x <= 0.65;
                let wide_enough = b.w >= 0.40;
                if !near_horizontal_edge || intersects_center_zone || wide_enough {
                    return true;
                }
                let side_left = b.cx() < 0.5;
                let similar_support_frames: HashSet<usize> = cluster
                    .refs
                    .iter()
                    .filter_map(|other| {
                        let ob = &other.b;
                        let same_side = if side_left {
                            ob.cx() < 0.5
                        } else {
                            ob.cx() >= 0.5
                        };
                        if !same_side {
                            return None;
                        }
                        let overlap_x = (ob.right().min(b.right()) - ob.x.max(b.x)).max(0.0);
                        let narrower_w = ob.w.min(b.w).max(1e-6);
                        let overlaps = overlap_x / narrower_w >= 0.35;
                        let center_close = (ob.cx() - b.cx()).abs() <= 0.15;
                        (overlaps || center_close).then_some(other.frame)
                    })
                    .collect();
                similar_support_frames.len() > 1
            })
            .collect();
        let (envelope_left, envelope_right, envelope_span) = if centered_refs.is_empty() {
            (p10_left, p90_right, envelope_w)
        } else {
            let mut lefts: Vec<f32> = centered_refs.iter().map(|r| r.b.x).collect();
            let mut rights: Vec<f32> = centered_refs.iter().map(|r| r.b.right()).collect();
            let left = quantile_f32(&mut lefts, 0.10);
            let right = quantile_f32(&mut rights, 0.90);
            (left, right, (right - left).max(0.0))
        };
        let w = (envelope_span + 0.16).clamp(0.76, 0.92);
        let x = (0.5 - w * 0.5).max(0.0);
        let w = w.min(1.0 - x);
        let x1 = x.min((envelope_left - 0.02).max(0.0));
        let x2 = (x + w).max((envelope_right + 0.02).min(1.0));
        let band_x = x1.min(0.999);
        let band_w = (x2 - band_x).max(0.001).min(1.0 - band_x);
        (band_x, band_w)
    } else {
        let x1 = (p10_left - 0.02).max(0.0);
        let x2 = (p90_right + 0.04).min(1.0);
        let band_x = x1.min(0.999);
        let band_w = (x2 - band_x).max(0.001).min(1.0 - band_x);
        (band_x, band_w)
    };

    let centered = 1.0 - (2.0 * (median_cx - 0.5).abs()).min(1.0);
    let height_var = {
        let mean = median_h;
        let variance = cluster
            .refs
            .iter()
            .map(|r| {
                let d = r.b.h - mean;
                d * d
            })
            .sum::<f32>()
            / cluster.refs.len().max(1) as f32;
        variance.sqrt()
    };
    let height_consistency = 1.0 - (height_var / median_h).min(1.0);
    let score =
        (0.40 * ratio.min(1.0) + 0.35 * centered + 0.15 * height_consistency + 0.10 * median_conf)
            .clamp(0.0, 1.0);

    Some(DetectedBand {
        roi: Roi::new(band_x, band_y, band_w, band_h),
        score,
        alignment_hint: alignment_for_center(median_cy),
        detected_language: None,
        sample_count,
    })
}

fn roi_centered(roi: &Roi) -> bool {
    let cx = roi.x + roi.w * 0.5;
    (0.38..=0.62).contains(&cx)
}

fn bands_should_merge(a: &DetectedBand, b: &DetectedBand) -> bool {
    let a_bottom = a.roi.y + a.roi.h;
    let b_bottom = b.roi.y + b.roi.h;
    // 1. 竖直紧贴或相交。
    let gap = b.roi.y - a_bottom;
    if gap > a.roi.h.max(b.roi.h) * 0.85 {
        return false;
    }
    // 2. 合并后总高度不超过 0.28（可容纳底部双语 2 行或顶部 3 行注释）。
    let y1 = a.roi.y.min(b.roi.y);
    let y2 = a_bottom.max(b_bottom).clamp(0.0, 1.0);
    if y2 - y1 > 0.28 {
        return false;
    }
    // 3. 同水平区域：显著重叠、左对齐或同为居中。
    let a_right = a.roi.x + a.roi.w;
    let b_right = b.roi.x + b.roi.w;
    let overlap = (a_right.min(b_right) - a.roi.x.max(b.roi.x)).max(0.0);
    let narrower = a.roi.w.min(b.roi.w).max(1e-6);
    let overlap_ratio = overlap / narrower;
    let both_left_aligned = (a.roi.x - b.roi.x).abs() <= 0.08;
    let both_centered = roi_centered(&a.roi) && roi_centered(&b.roi);
    overlap_ratio >= 0.35 || both_left_aligned || both_centered
}

/// 合并两个候选带的语种标签：相同则保留，单侧为 `None` 取另一侧，两侧冲突（中+外混合）则置 `None`。
fn merge_detected_language(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(la), Some(lb)) => {
            if la == lb {
                Some(la)
            } else {
                None
            }
        }
        (Some(la), None) => Some(la),
        (None, Some(lb)) => Some(lb),
        (None, None) => None,
    }
}

/// 合并竖直紧贴的同区域相邻字幕带（如底部双语两行、左上角多行注释）。
///
/// 遍历所有已合并候选而非仅比对最后一个，并反复扫描至不再发生合并，
/// 以处理左右交错的相邻行（如左侧第 1 行 A、右侧 B、左侧第 2 行 C）。
pub fn merge_adjacent_bands(mut bands: Vec<DetectedBand>) -> Vec<DetectedBand> {
    if bands.len() < 2 {
        return bands;
    }
    bands.sort_by(|a, b| a.roi.y.total_cmp(&b.roi.y));
    let mut merged = bands;
    loop {
        let mut changed = false;
        let mut i = 0;
        while i < merged.len() {
            let mut j = i + 1;
            while j < merged.len() {
                if !bands_should_merge(&merged[i], &merged[j]) {
                    j += 1;
                    continue;
                }
                let band = merged.remove(j);
                let target = &mut merged[i];
                let x1 = target.roi.x.min(band.roi.x).clamp(0.0, 1.0);
                let y1 = target.roi.y.min(band.roi.y).clamp(0.0, 1.0);
                let x2 = (target.roi.x + target.roi.w)
                    .max(band.roi.x + band.roi.w)
                    .clamp(0.0, 1.0);
                let y2 = (target.roi.y + target.roi.h)
                    .max(band.roi.y + band.roi.h)
                    .clamp(0.0, 1.0);
                let w = (x2 - x1).max(0.001).min(1.0 - x1);
                let h = (y2 - y1).max(0.001).min(1.0 - y1);
                target.roi = Roi::new(x1, y1, w, h);
                target.sample_count = target.sample_count.max(band.sample_count);
                target.score = target.score.max(band.score);
                target.alignment_hint = alignment_for_center(y1 + h * 0.5);
                target.detected_language = merge_detected_language(
                    target.detected_language.take(),
                    band.detected_language,
                );
                changed = true;
            }
            i += 1;
        }
        if !changed {
            break;
        }
    }
    merged
}

fn filtered_single_frame_boxes(boxes: &[TextBox]) -> Vec<TextBox> {
    let hard_valid = hard_valid_boxes(boxes, Some(0.16));
    merge_line_boxes_with_attachments(&hard_valid, merge_same_line_boxes)
        .into_iter()
        .filter(|b| {
            !is_regular_corner_watermark(b) && !is_isolated_top_edge_slim_logo(b, &hard_valid)
        })
        .collect()
}

/// 单帧相邻行合并：只合并竖直紧贴、水平明显对齐且总高受控的行，
/// 避免大框滚雪球吞并远处行或跨列吞并。
fn single_frame_bands_should_merge(a: &DetectedBand, b: &DetectedBand) -> bool {
    let a_bottom = a.roi.y + a.roi.h;
    let b_bottom = b.roi.y + b.roi.h;
    let gap = if b.roi.y >= a_bottom {
        b.roi.y - a_bottom
    } else if a.roi.y >= b_bottom {
        a.roi.y - b_bottom
    } else {
        0.0
    };
    let min_h = a.roi.h.min(b.roi.h).max(1e-6);
    if gap > min_h * 0.75 {
        return false;
    }
    let y1 = a.roi.y.min(b.roi.y);
    let y2 = a_bottom.max(b_bottom).clamp(0.0, 1.0);
    if y2 - y1 > 0.22 {
        return false;
    }
    let a_right = a.roi.x + a.roi.w;
    let b_right = b.roi.x + b.roi.w;
    let overlap = (a_right.min(b_right) - a.roi.x.max(b.roi.x)).max(0.0);
    let narrower = a.roi.w.min(b.roi.w).max(1e-6);
    let overlap_ratio = overlap / narrower;
    let both_left_aligned = (a.roi.x - b.roi.x).abs() <= 0.08;
    let a_cx = a.roi.x + a.roi.w * 0.5;
    let b_cx = b.roi.x + b.roi.w * 0.5;
    let both_centered = (a_cx - 0.5).abs() <= 0.08 && (b_cx - 0.5).abs() <= 0.08;
    overlap_ratio >= 0.35 || both_left_aligned || both_centered
}

fn merge_single_frame_bands(mut bands: Vec<DetectedBand>) -> Vec<DetectedBand> {
    if bands.len() < 2 {
        return bands;
    }
    bands.sort_by(|a, b| a.roi.y.total_cmp(&b.roi.y));
    loop {
        let mut changed = false;
        let mut i = 0;
        while i < bands.len() {
            let mut j = i + 1;
            while j < bands.len() {
                if !single_frame_bands_should_merge(&bands[i], &bands[j]) {
                    j += 1;
                    continue;
                }
                let band = bands.remove(j);
                let target = &mut bands[i];
                let x1 = target.roi.x.min(band.roi.x).clamp(0.0, 1.0);
                let y1 = target.roi.y.min(band.roi.y).clamp(0.0, 1.0);
                let x2 = (target.roi.x + target.roi.w)
                    .max(band.roi.x + band.roi.w)
                    .clamp(0.0, 1.0);
                let y2 = (target.roi.y + target.roi.h)
                    .max(band.roi.y + band.roi.h)
                    .clamp(0.0, 1.0);
                let w = (x2 - x1).max(0.001).min(1.0 - x1);
                let h = (y2 - y1).max(0.001).min(1.0 - y1);
                target.roi = Roi::new(x1, y1, w, h);
                target.sample_count = target.sample_count.max(band.sample_count);
                target.score = target.score.max(band.score);
                target.alignment_hint = alignment_for_center(y1 + h * 0.5);
                target.detected_language = merge_detected_language(
                    target.detected_language.take(),
                    band.detected_language,
                );
                changed = true;
            }
            i += 1;
        }
        if !changed {
            break;
        }
    }
    bands
}

/// 单帧字幕检测结果：同时包含合并排序后的候选带 `bands` 与语种模式过滤后的
/// 紧贴行框 `line_boxes`（按 `y` 排序），避免对合并后的 `bands` 事后几何反推引发偏差。
#[derive(Debug, Clone, PartialEq)]
pub struct SingleFrameDetectionResult {
    pub bands: Vec<DetectedBand>,
    pub line_boxes: Vec<Roi>,
}

/// 单帧文本框 → 噪声过滤后贴合边界的候选带（相邻行自动合并）。
///
/// 供后端「框选当前帧」直接复用，并优先返回底部主字幕带。
pub fn detect_single_frame_bands(boxes: &[TextBox]) -> Vec<DetectedBand> {
    detect_single_frame_bands_and_lines(boxes).bands
}

/// 单帧紧贴行框：先清洗边缘噪声与角落水印/台标，再把同一行碎片合并为每行一个
/// 紧贴文字的 [`Roi`]（仅做合法 `[0, 1]` clamp，不横向扩成全宽），按 `y` 排序输出。
pub fn detect_single_frame_line_boxes(boxes: &[TextBox]) -> Vec<Roi> {
    detect_single_frame_bands_and_lines(boxes).line_boxes
}

/// 单帧文本框 → 同时产出合并后的候选带 `bands` 与每条有效字幕行的紧贴 `line_boxes`。
pub fn detect_single_frame_bands_and_lines(boxes: &[TextBox]) -> SingleFrameDetectionResult {
    detect_single_frame_bands_impl(boxes, None)
}

struct SingleFrameClassifyCtx<'a> {
    rgb: &'a [u8],
    width: u32,
    height: u32,
    mode: OcrMode,
    classifier: &'a dyn TextLineClassifier,
}

/// 单帧文本框按识别模式过滤后生成候选带：
/// 在同行合并/去噪（`filtered_single_frame_boxes`）之后、跨行合并（`merge_single_frame_bands`）之前
/// 调用行级语种分类器按 `mode` 过滤单行并填充 `detected_language`。
pub fn detect_single_frame_bands_with_mode(
    boxes: &[TextBox],
    rgb: &[u8],
    width: u32,
    height: u32,
    mode: OcrMode,
    classifier: &dyn TextLineClassifier,
) -> Vec<DetectedBand> {
    detect_single_frame_bands_and_lines_with_mode(boxes, rgb, width, height, mode, classifier).bands
}

/// 单帧文本框按识别模式过滤后，在同一处语种过滤后、跨行合并前直接产出
/// 紧贴每条有效字幕行的 `line_boxes`，并产出合并排序后的候选带 `bands`。
pub fn detect_single_frame_bands_and_lines_with_mode(
    boxes: &[TextBox],
    rgb: &[u8],
    width: u32,
    height: u32,
    mode: OcrMode,
    classifier: &dyn TextLineClassifier,
) -> SingleFrameDetectionResult {
    detect_single_frame_bands_impl(
        boxes,
        Some(SingleFrameClassifyCtx {
            rgb,
            width,
            height,
            mode,
            classifier,
        }),
    )
}

fn detect_single_frame_bands_impl(
    boxes: &[TextBox],
    classify_ctx: Option<SingleFrameClassifyCtx<'_>>,
) -> SingleFrameDetectionResult {
    let mut merged = filtered_single_frame_boxes(boxes);
    merged.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));
    let mut bands = Vec::new();
    let mut line_boxes = Vec::new();
    for b in merged {
        let (detected_language, keep) = if let Some(ctx) = classify_ctx.as_ref() {
            match ctx
                .classifier
                .classify_line(ctx.rgb, ctx.width, ctx.height, &b)
            {
                Ok(res) => (
                    res.script.as_detected_language().map(str::to_string),
                    res.script.matches_mode(ctx.mode),
                ),
                // 单个 crop 分类异常时保守保留，避免误杀有效字幕。
                Err(_) => (None, true),
            }
        } else {
            (None, true)
        };
        if !keep {
            continue;
        }

        let line_x = b.x.clamp(0.0, 1.0);
        let line_y = b.y.clamp(0.0, 1.0);
        let line_w = b.w.clamp(0.0, (1.0 - line_x).max(0.0));
        let line_h = b.h.clamp(0.0, (1.0 - line_y).max(0.0));
        if line_w <= 0.0 || line_h <= 0.0 {
            continue;
        }
        line_boxes.push(Roi::new(line_x, line_y, line_w, line_h));

        let vertical_pad = b.h * 0.20;
        let top = (b.y - vertical_pad).max(0.0);
        let bottom = (b.bottom() + vertical_pad).min(1.0);
        let x1 = (b.x - 0.02).clamp(0.0, 1.0);
        // 右侧只留约 1 个字符宽的安全边距，避免偏左/非居中单帧框右侧显松散。
        let x2 = (b.right() + 0.02).clamp(0.0, 1.0);
        let band_x = x1.min(0.999);
        let band_w = (x2 - band_x).max(0.001).min(1.0 - band_x);
        let band_h = (bottom - top).max(0.002).min(1.0 - top);
        bands.push(DetectedBand {
            roi: Roi::new(band_x, top, band_w, band_h),
            score: b.confidence.clamp(0.0, 1.0),
            alignment_hint: alignment_for_center(b.cy()),
            detected_language,
            sample_count: 1,
        });
    }
    let mut bands = merge_single_frame_bands(bands);
    // 排序优先级：底部主字幕区优先 → 顶部字幕区次之 → 其余按置信度降序。
    bands.sort_by(|a, b| {
        let zone = |band: &DetectedBand| {
            let cy = band.roi.y + band.roi.h * 0.5;
            if cy >= 0.72 {
                0u8
            } else if cy <= 0.25 {
                1u8
            } else {
                2u8
            }
        };
        zone(a)
            .cmp(&zone(b))
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.roi.y.total_cmp(&b.roi.y))
    });
    if bands.is_empty() {
        line_boxes.clear();
    }
    SingleFrameDetectionResult { bands, line_boxes }
}

fn select_bands(mut bands: Vec<DetectedBand>, max_regions: usize) -> Vec<DetectedBand> {
    bands.sort_by(|a, b| b.score.total_cmp(&a.score));
    bands.truncate(max_regions.clamp(1, MAX_SUBTITLE_REGIONS));
    // 页面习惯：底部主字幕优先（y 大者在前），同位置再按分数稳定排序。
    bands.sort_by(|a, b| {
        b.roi
            .y
            .total_cmp(&a.roi.y)
            .then_with(|| b.score.total_cmp(&a.score))
    });
    bands
}

/// 选择全片自动框选的代表帧：优先命中 `bands[0]` 主字幕带，其次命中最终 band 数更多、
/// 主带框置信度/覆盖率更高；若最终无 band 但有有效检测框则退而选取非空帧，全空返回 `None`。
fn select_representative_time_ms(bands: &[DetectedBand], samples: &[AutoRoiSample]) -> Option<u64> {
    let mut best_main: Option<(usize, f32, f32, u64)> = None;
    let mut best_any_band: Option<(usize, f32, u64)> = None;
    let mut best_nonempty: Option<(f32, usize, u64)> = None;
    for sample in samples {
        if sample.boxes.is_empty() {
            continue;
        }
        let mut hit_flags = vec![false; bands.len()];
        let mut main_quality = 0.0f32;
        let mut total_conf = 0.0f32;
        for b in &sample.boxes {
            let conf = if b.confidence.is_finite() {
                b.confidence.clamp(0.0, 1.0)
            } else {
                0.0
            };
            total_conf += conf;
            let Some(index) = b.band_index else {
                continue;
            };
            if index >= bands.len() {
                continue;
            }
            hit_flags[index] = true;
            if index == 0 {
                let band_w = bands[0].roi.w.max(1e-3);
                let coverage = (b.w / band_w).clamp(0.0, 1.0);
                main_quality += conf * coverage;
            }
        }
        let hit_band_count = hit_flags.iter().filter(|hit| **hit).count();
        if !bands.is_empty() && hit_flags.first().copied().unwrap_or(false) {
            let candidate = (hit_band_count, main_quality, total_conf, sample.time_ms);
            let better = match best_main {
                None => true,
                Some(current) => {
                    candidate.0 > current.0
                        || (candidate.0 == current.0 && candidate.1 > current.1)
                        || (candidate.0 == current.0
                            && candidate.1 == current.1
                            && candidate.2 > current.2)
                }
            };
            if better {
                best_main = Some(candidate);
            }
        }
        if hit_band_count > 0 {
            let candidate = (hit_band_count, total_conf, sample.time_ms);
            let better = match best_any_band {
                None => true,
                Some(current) => {
                    candidate.0 > current.0 || (candidate.0 == current.0 && candidate.1 > current.1)
                }
            };
            if better {
                best_any_band = Some(candidate);
            }
        }
        let candidate = (total_conf, sample.boxes.len(), sample.time_ms);
        let better = match best_nonempty {
            None => true,
            Some(current) => {
                candidate.0 > current.0 || (candidate.0 == current.0 && candidate.1 > current.1)
            }
        };
        if better {
            best_nonempty = Some(candidate);
        }
    }
    best_main
        .map(|(_, _, _, time)| time)
        .or_else(|| best_any_band.map(|(_, _, time)| time))
        .or_else(|| best_nonempty.map(|(_, _, time)| time))
}

const CLUSTER_CLASSIFY_MAX_K: usize = 5;

fn box_classify_priority(b: &TextBox) -> f32 {
    b.confidence.clamp(0.0, 1.0) * (0.35 + 0.65 * b.w.clamp(0.0, 1.0))
}

/// 从单行候选簇中挑选至多 `K = 5` 个代表框（优先不同采样帧、高置信度、较宽的同行合并后框）。
fn select_representative_boxes<'a>(
    cluster: &'a Cluster,
    frames: &[AutoRoiFrame],
    max_k: usize,
) -> Vec<&'a BoxRef> {
    if max_k == 0 || cluster.refs.is_empty() || frames.is_empty() {
        return Vec::new();
    }
    let mut ranked: Vec<&BoxRef> = cluster
        .refs
        .iter()
        .filter(|r| r.frame < frames.len())
        .collect();
    ranked.sort_by(|a, b| {
        box_classify_priority(&b.b)
            .total_cmp(&box_classify_priority(&a.b))
            .then_with(|| b.b.confidence.total_cmp(&a.b.confidence))
            .then_with(|| b.b.w.total_cmp(&a.b.w))
    });

    let mut selected = Vec::with_capacity(max_k.min(ranked.len()));
    let mut used = vec![false; ranked.len()];
    let mut seen_frames = HashSet::new();

    for (idx, item) in ranked.iter().enumerate() {
        if seen_frames.insert(item.frame) {
            selected.push(*item);
            used[idx] = true;
            if selected.len() >= max_k {
                return selected;
            }
        }
    }

    for (idx, item) in ranked.iter().enumerate() {
        if !used[idx] {
            selected.push(*item);
            if selected.len() >= max_k {
                break;
            }
        }
    }
    selected
}

/// 对单个未合并字幕带抽样至多 `K = 5` 帧进行行级语种分类与投票聚合。
/// 若所有样本均分类失败则返回 `None`（调用方保守保留该 band）。
fn classify_cluster_band<C: TextLineClassifier + ?Sized>(
    cluster: &Cluster,
    frames: &[AutoRoiFrame],
    classifier: &C,
) -> Option<LineScript> {
    let reps = select_representative_boxes(cluster, frames, CLUSTER_CLASSIFY_MAX_K);
    if reps.is_empty() {
        return None;
    }
    let mut results = Vec::with_capacity(reps.len());
    for rep in reps {
        let frame = &frames[rep.frame];
        if let Ok(res) = classifier.classify_line(&frame.rgb, frame.width, frame.height, &rep.b) {
            results.push(res);
        }
    }
    if results.is_empty() {
        return None;
    }
    let (script, _conf) = aggregate_band_script(&results);
    Some(script)
}

/// 望言同款时空聚类：多帧文本框 → 稳定字幕带 + 可直接叠加展示的样本框。
pub fn cluster_text_boxes(
    samples: &[(u64, Vec<TextBox>)],
    opts: &AutoRoiOptions,
    padding_bias: f32,
) -> (Vec<DetectedBand>, Vec<AutoRoiSample>) {
    cluster_text_boxes_with_classifier(samples, None, opts, padding_bias, None)
}

/// 带行级语种分类器的时空聚类：
/// 在 `cluster_to_band` 生成单行候选 band 之后、`merge_adjacent_bands` 之前执行语种投票与模式过滤。
pub fn cluster_text_boxes_with_classifier(
    samples: &[(u64, Vec<TextBox>)],
    frames: Option<&[AutoRoiFrame]>,
    opts: &AutoRoiOptions,
    padding_bias: f32,
    classifier: Option<&dyn TextLineClassifier>,
) -> (Vec<DetectedBand>, Vec<AutoRoiSample>) {
    let total_frames = samples.len();
    if total_frames == 0 {
        return (Vec::new(), Vec::new());
    }

    let merged_frames: Vec<Vec<TextBox>> = samples
        .iter()
        .map(|(_, boxes)| filtered_merged_boxes(boxes))
        .collect();
    let mut nodes: Vec<BoxRef> = Vec::new();
    for (frame, boxes) in merged_frames.iter().enumerate() {
        for b in boxes {
            nodes.push(BoxRef { frame, b: *b });
        }
    }
    if nodes.is_empty() {
        return (
            Vec::new(),
            samples
                .iter()
                .map(|(time_ms, _)| AutoRoiSample {
                    time_ms: *time_ms,
                    boxes: Vec::new(),
                })
                .collect(),
        );
    }

    let mut all_heights: Vec<f32> = nodes.iter().map(|n| n.b.h).collect();
    let global_median_h = median_f32(&mut all_heights).max(0.005);
    let clusters = build_clusters(&nodes, global_median_h);
    let mut candidates: Vec<DetectedBand> = Vec::with_capacity(clusters.len());
    for cluster in &clusters {
        let Some(mut band) = cluster_to_band(cluster, total_frames, padding_bias) else {
            continue;
        };
        if let (Some(clf), Some(frames)) = (classifier, frames) {
            if let Some(script) = classify_cluster_band(cluster, frames, clf) {
                band.detected_language = script.as_detected_language().map(str::to_string);
                if !script.matches_mode(opts.mode) {
                    continue;
                }
            }
        }
        candidates.push(band);
    }
    let candidates = merge_adjacent_bands(candidates);
    let bands = select_bands(candidates, opts.region_limit());

    let auto_samples = samples
        .iter()
        .zip(merged_frames.iter())
        .map(|((time_ms, _), boxes)| {
            let mut frame_boxes = Vec::new();
            for b in boxes.iter().copied() {
                let band_index = bands
                    .iter()
                    .enumerate()
                    .filter_map(|(index, band)| {
                        let band_bottom = band.roi.y + band.roi.h;
                        let band_right = band.roi.x + band.roi.w;
                        let inside = b.cy() >= band.roi.y - 0.02
                            && b.cy() <= band_bottom + 0.02
                            && b.cx() >= band.roi.x - 0.02
                            && b.cx() <= band_right + 0.02;
                        if !inside {
                            return None;
                        }
                        let vertical = (b.cy() - (band.roi.y + band.roi.h * 0.5)).abs();
                        Some((index, vertical))
                    })
                    .min_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|(index, _)| index);
                let mut out = DetectedSampleBox::from(b);
                out.band_index = band_index;
                frame_boxes.push(out);
            }
            AutoRoiSample {
                time_ms: *time_ms,
                boxes: frame_boxes,
            }
        })
        .collect();

    (bands, auto_samples)
}

/// 静态水印/台标过滤：对候选带做跨抽样帧灰度 MAD 校验。
///
/// 字幕内容逐句变化，MAD 通常明显大于阈值；静止台标几乎完全不变。
/// 命中静态水印的带会被大幅降权，降权后分数过低的直接剔除。
pub fn filter_static_watermarks(bands: &mut Vec<DetectedBand>, frame_crops_gray: &[GrayFrame]) {
    if bands.is_empty() || frame_crops_gray.len() < 2 {
        return;
    }
    let mut keep = Vec::with_capacity(bands.len());
    for mut band in bands.drain(..) {
        let crops: Vec<Vec<u8>> = frame_crops_gray
            .iter()
            .map(|gray| crop_gray(gray, &band.roi))
            .collect();
        let mut total = 0.0f32;
        let mut pairs = 0usize;
        for window in crops.windows(2) {
            if window[0].len() != window[1].len() || window[0].is_empty() {
                continue;
            }
            total += crate::dedup::mad(&window[0], &window[1]);
            pairs += 1;
        }
        if pairs > 0 {
            let avg = total / pairs as f32;
            if avg < STATIC_MAD_THRESHOLD {
                band.score *= STATIC_SCORE_FACTOR;
                if band.score < STATIC_DROP_SCORE {
                    continue;
                }
            }
        }
        keep.push(band);
    }
    *bands = keep;
}

// ---------------------------------------------------------------------------
// 端到端编排
// ---------------------------------------------------------------------------

fn frame_has_text(boxes: &[TextBox]) -> bool {
    boxes.iter().any(|raw| {
        sanitize_box(raw)
            .map(|b| !is_edge_noise(&b))
            .unwrap_or(false)
    })
}

fn detect_one(
    detector: &dyn TextDetector,
    frame: &AutoRoiFrame,
) -> Result<(Vec<TextBox>, GrayFrame)> {
    let boxes = detector.detect(&frame.rgb, frame.width, frame.height)?;
    let gray = GrayFrame::from_rgb24(&frame.rgb, frame.width, frame.height)?;
    Ok((boxes, gray))
}

fn is_cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

/// 端到端自动框选：两阶段抽样 → 单帧检测 → 时空聚类 → 静止水印过滤。
///
/// - `extract_frame`：按时间点抽 RGB 帧（由调用方复用现有 ffmpeg 管道）；
/// - `progress`：`(已完成抽样数, 计划上界)`；
/// - `cancel`：协作式取消，返回 [`OcrError::Cancelled`]。
pub fn run_auto_roi_with_detector<F, P>(
    duration_ms: u64,
    opts: &AutoRoiOptions,
    detector: &dyn TextDetector,
    extract_frame: F,
    progress: P,
    cancel: &AtomicBool,
) -> Result<AutoRoiResult>
where
    F: FnMut(u64) -> Result<AutoRoiFrame>,
    P: FnMut(u32, u32),
{
    run_auto_roi_with_detector_and_classifier(
        duration_ms,
        opts,
        detector,
        None,
        extract_frame,
        progress,
        cancel,
    )
}

/// 可注入行级语种分类器的端到端自动框选入口。
pub fn run_auto_roi_with_detector_and_classifier<F, P>(
    duration_ms: u64,
    opts: &AutoRoiOptions,
    detector: &dyn TextDetector,
    classifier: Option<&dyn TextLineClassifier>,
    mut extract_frame: F,
    mut progress: P,
    cancel: &AtomicBool,
) -> Result<AutoRoiResult>
where
    F: FnMut(u64) -> Result<AutoRoiFrame>,
    P: FnMut(u32, u32),
{
    let started = Instant::now();
    let initial = plan_sample_timestamps(
        duration_ms,
        opts.initial_samples.max(1),
        opts.trim_edge_ratio,
    );
    let max_samples = opts.max_samples.max(initial.len()).max(1);
    let mut samples: Vec<(u64, Vec<TextBox>)> = Vec::new();
    let mut frames: Vec<AutoRoiFrame> = Vec::new();
    let mut gray_frames: Vec<GrayFrame> = Vec::new();
    let mut valid_frames = 0usize;

    for time in initial {
        if is_cancelled(cancel) {
            return Err(OcrError::Cancelled);
        }
        let frame = extract_frame(time)?;
        let (boxes, gray) = detect_one(detector, &frame)?;
        if frame_has_text(&boxes) {
            valid_frames += 1;
        }
        gray_frames.push(gray);
        frames.push(frame);
        samples.push((time, boxes));
        progress(samples.len() as u32, max_samples as u32);
    }

    let padding = detector.padding_bias();
    let (mut bands, _) =
        cluster_text_boxes_with_classifier(&samples, Some(&frames), opts, padding, classifier);
    let converged = !bands.is_empty() && bands.first().map(|b| b.score >= 0.45).unwrap_or(false);
    let needs_refinement = valid_frames < EARLY_STOP_VALID_FRAMES || !converged;
    if needs_refinement && samples.len() < max_samples {
        let existing: Vec<u64> = samples.iter().map(|(time, _)| *time).collect();
        let want = max_samples.saturating_sub(samples.len());
        for time in plan_refinement_timestamps(duration_ms, &existing, want, opts.trim_edge_ratio) {
            if is_cancelled(cancel) {
                return Err(OcrError::Cancelled);
            }
            if samples.iter().any(|(t, _)| *t == time) {
                continue;
            }
            let frame = extract_frame(time)?;
            let (boxes, gray) = detect_one(detector, &frame)?;
            if frame_has_text(&boxes) {
                valid_frames += 1;
            }
            gray_frames.push(gray);
            frames.push(frame);
            samples.push((time, boxes));
            progress(samples.len() as u32, max_samples as u32);
            if valid_frames >= EARLY_STOP_VALID_FRAMES {
                break;
            }
        }
        let mut combined: Vec<_> = samples
            .drain(..)
            .zip(frames.drain(..))
            .zip(gray_frames.drain(..))
            .map(|((s, f), g)| (s, f, g))
            .collect();
        combined.sort_by_key(|((time, _), _, _)| *time);
        for (s, f, g) in combined {
            samples.push(s);
            frames.push(f);
            gray_frames.push(g);
        }
        let (refined, _) =
            cluster_text_boxes_with_classifier(&samples, Some(&frames), opts, padding, classifier);
        bands = refined;
    }

    filter_static_watermarks(&mut bands, &gray_frames);
    // 静水印剔除后重新保证 max_regions 上限与底部优先顺序。
    let bands = select_bands(bands, opts.region_limit());
    // 重新按最终 band 下标生成样本（静态水印剔除会改变下标）。
    let (bands, samples) = {
        let mut out_samples = Vec::with_capacity(samples.len());
        for (time, boxes) in &samples {
            let mut frame_boxes = Vec::new();
            for b in filtered_merged_boxes(boxes) {
                let band_index = bands
                    .iter()
                    .enumerate()
                    .filter_map(|(index, band)| {
                        let band_bottom = band.roi.y + band.roi.h;
                        let band_right = band.roi.x + band.roi.w;
                        let inside = b.cy() >= band.roi.y - 0.02
                            && b.cy() <= band_bottom + 0.02
                            && b.cx() >= band.roi.x - 0.02
                            && b.cx() <= band_right + 0.02;
                        if !inside {
                            return None;
                        }
                        let vertical = (b.cy() - (band.roi.y + band.roi.h * 0.5)).abs();
                        Some((index, vertical))
                    })
                    .min_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|(index, _)| index);
                let mut out = DetectedSampleBox::from(b);
                out.band_index = band_index;
                frame_boxes.push(out);
            }
            out_samples.push(AutoRoiSample {
                time_ms: *time,
                boxes: frame_boxes,
            });
        }
        (bands, out_samples)
    };

    let representative_time_ms = select_representative_time_ms(&bands, &samples);
    Ok(AutoRoiResult {
        bands,
        samples,
        backend: detector.name().to_string(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        representative_time_ms,
    })
}

/// 视频级高层入口：探测视频元数据，按 [`run_auto_roi_with_detector_and_classifier`] 的两阶段
/// 时间点逐帧抽取整帧 `rgb24` 并送入检测器，默认接入 [`TractLineClassifier::global`] 完成单行语种过滤、聚类与静态水印过滤。
///
/// 抽帧复用 [`ffmpeg::extract_frame_rgb24`]；`progress` 回调语义同
/// [`run_auto_roi_with_detector`]，`cancel` 可在任意抽样帧间协作式取消。
pub fn auto_detect_video_rois<P>(
    tools: &FfmpegTools,
    input: &Path,
    opts: &AutoRoiOptions,
    detector: &dyn TextDetector,
    progress: P,
    cancel: &AtomicBool,
) -> Result<AutoRoiResult>
where
    P: FnMut(u32, u32),
{
    let meta = ffmpeg::probe_video(tools, input)?;
    if meta.duration_ms == 0 {
        return Err(OcrError::Config(format!(
            "无法获取视频时长，无法自动框选：{}",
            input.display()
        )));
    }
    let (width, height) = (meta.width, meta.height);
    let classifier = TractLineClassifier::global()
        .ok()
        .map(|c| c as &dyn TextLineClassifier);
    run_auto_roi_with_detector_and_classifier(
        meta.duration_ms,
        opts,
        detector,
        classifier,
        |time_ms| {
            let rgb = ffmpeg::extract_frame_rgb24(tools, input, time_ms, width, height)?;
            Ok(AutoRoiFrame {
                time_ms,
                rgb,
                width,
                height,
            })
        },
        progress,
        cancel,
    )
}

// ---------------------------------------------------------------------------
// 工字锚点行探测 / 双轨防切字 / VAD 引导一键分析
// ---------------------------------------------------------------------------

/// 锚点行探测结果：去重紧贴框 + 送 VLM 防切字安全框 + 命中的同行文本框。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnchorProbeResult {
    pub dedup_roi: Roi,
    pub ocr_roi: Roi,
    pub matched_boxes: Vec<TextBox>,
}

/// 一键分析结果：独立字幕行锚点 + 抽样/回退诊断标记。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnchorAnalysisResult {
    pub lines: Vec<SubtitleAnchorLine>,
    pub sampled_frames: usize,
    pub used_vad_guidance: bool,
    pub used_high_recall_fallback: bool,
    pub low_confidence: bool,
    /// 命中最终保留锚点行数最多、其次综合置信度最高的抽样帧时间戳（无命中时为 `None`）。
    #[serde(default)]
    pub representative_time_ms: Option<u64>,
}

/// 以 f64 端点向外取整构造 ROI：保证 f32 写回后
/// `x <= x0`、`x + w >= x1`（y 轴同理）且严格 `<= 1.0`、通过 [`Roi::validate`]。
fn roi_from_f64_bounds_covering(x0: f64, y0: f64, x1: f64, y1: f64) -> Option<Roi> {
    if ![x0, y0, x1, y1].iter().all(|v| v.is_finite()) {
        return None;
    }
    let x0 = x0.clamp(0.0, 1.0);
    let y0 = y0.clamp(0.0, 1.0);
    let x1 = x1.clamp(0.0, 1.0);
    let y1 = y1.clamp(0.0, 1.0);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }

    let cover_axis = |lo: f64, hi: f64| -> Option<(f32, f32)> {
        let floor_f32 = |v: f64| -> f32 {
            let cast = v as f32;
            if cast.is_finite() && cast as f64 <= v {
                cast
            } else {
                f32::from_bits(cast.to_bits().saturating_sub(1))
            }
        };
        let ceil_f32 = |v: f64| -> f32 {
            let cast = v as f32;
            if cast.is_finite() && cast as f64 >= v {
                cast
            } else {
                f32::from_bits(cast.to_bits().saturating_add(1))
            }
        };
        let mut pos = floor_f32(lo);
        if !pos.is_finite() || f64::from(pos) > lo || pos < 0.0 {
            return None;
        }
        if f64::from(pos) < 0.5 {
            // 对齐到 2^-24 网格，保证 `1.0 - pos` 是精确可表示的 f32，
            // 从而上界向外取整时不会越过 1.0 或漏盖 hi。
            const GRID: f64 = 1.0 / 16_777_216.0;
            pos = ((f64::from(pos) / GRID).floor() * GRID) as f32;
        }
        let span = hi - f64::from(pos);
        if span <= 0.0 {
            return None;
        }
        let mut len = ceil_f32(span);
        if len <= 0.0 {
            len = f32::from_bits(1);
        }
        let mut guard = 0usize;
        while f64::from(pos) + f64::from(len) < hi && guard < 64 {
            let next = f32::from_bits(len.to_bits().saturating_add(1));
            if !next.is_finite() {
                return None;
            }
            len = next;
            guard += 1;
        }
        guard = 0;
        while f64::from(pos) + f64::from(len) > 1.0 && guard < 64 {
            if len <= 0.0 {
                break;
            }
            let prev = f32::from_bits(len.to_bits().saturating_sub(1));
            if f64::from(pos) + f64::from(prev) < hi {
                return None;
            }
            len = prev;
            guard += 1;
        }
        let end = f64::from(pos) + f64::from(len);
        if !len.is_finite() || len <= 0.0 || end < hi || end > 1.0 {
            return None;
        }
        Some((pos, len))
    };

    let (x, w) = cover_axis(x0, x1)?;
    let (y, h) = cover_axis(y0, y1)?;
    let roi = Roi::new(x, y, w, h);
    roi.validate().ok()?;
    Some(roi)
}

/// 判断文本框是否与锚点行在垂直方向候选兼容（高度比例、中心范围与行带重叠）。
fn candidate_box_matches_anchor_row(b: &TextBox, cy: f64, h: f64) -> bool {
    let b_h = f64::from(b.h);
    if b_h < 0.30 * h || b_h > 2.4 * h {
        return false;
    }
    let b_top = f64::from(b.y);
    let b_bottom = b_top + b_h;
    let b_cy = b_top + b_h * 0.5;
    if b_cy < cy - 0.75 * h || b_cy > cy + 0.75 * h {
        return false;
    }
    let band_top = cy - h * 0.65;
    let band_bottom = cy + h * 0.65;
    let overlap = (b_bottom.min(band_bottom) - b_top.max(band_top)).max(0.0);
    let denom = b_h.min(h).max(1e-12);
    overlap / denom >= 0.35
}

/// 围绕工字锚点行做左右链式探测，产出双轨框（去重紧贴 + 送 VLM 防切字）。
///
/// - 仅保留垂直显著重叠、中心落在锚点带内、行高在 `[0.30h, 2.4h]` 的框；
/// - 按 `x0` 升序构造区间连通分量（最大间隙 `2.8h`），优先选择直接覆盖
///   `anchor.cx` 的分量，否则选择距 `anchor.cx` 不超过 `3.0h` 的最近分量；
/// - 配置了 `vlm_safe_roi` 时，先将安全带端点 clamp 到合法画面 `[0.0, 1.0]`
///   得到有效安全带，再与当前检测框（`dedup_roi`）求并集；`ocr_roi` 完整覆盖
///   “裁剪到 `[0.0, 1.0]` 内的有效安全带 ∪ 当前检测框”，且严格不越界。
pub fn probe_anchor_line_box(
    anchor: &SubtitleAnchorLine,
    frame_boxes: &[TextBox],
) -> Option<AnchorProbeResult> {
    if anchor.validate().is_err() {
        return None;
    }
    let cx = anchor.cx;
    let cy = anchor.cy;
    let h = anchor.height;

    let mut candidates: Vec<TextBox> = hard_valid_boxes(frame_boxes, None)
        .into_iter()
        .filter(|b| candidate_box_matches_anchor_row(b, cy, h))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by(|a, b| {
        a.x.total_cmp(&b.x)
            .then_with(|| (a.x + a.w).total_cmp(&(b.x + b.w)))
            .then_with(|| a.cy().total_cmp(&b.cy()))
    });

    // 对称区间连通分量：按 x0 升序扫描，若下一框左缘不超过当前分量最远右缘
    // 加 max_gap 则并入并更新最远右缘，否则开启新分量。避免单侧扫描漏掉
    // 包住种子左侧的嵌套/重叠框。
    let max_gap = 2.8 * h;
    let mut components: Vec<(Vec<TextBox>, f64, f64)> = Vec::new();
    for cand in candidates {
        let x0 = f64::from(cand.x);
        let x1 = f64::from(cand.x) + f64::from(cand.w);
        if let Some((boxes, _, max_x1)) = components.last_mut() {
            if x0 <= *max_x1 + max_gap {
                boxes.push(cand);
                *max_x1 = (*max_x1).max(x1);
                continue;
            }
        }
        components.push((vec![cand], x0, x1));
    }

    // 按未扩边原始检测框外包几何复核分量：纯角落水印分量、或合并后外包框仍命中
    // 常规角落水印的分量一律拒绝；同一锚点下的其他有效分量继续参与选择。
    components.retain(|(boxes, _, _)| !anchor_component_is_corner_watermark(anchor, boxes));
    if components.is_empty() {
        return None;
    }

    let selected_idx = if let Some((index, _)) = components
        .iter()
        .enumerate()
        .find(|(_, (_, min_x0, max_x1))| *min_x0 <= cx && cx <= *max_x1)
    {
        index
    } else {
        let nearest = components
            .iter()
            .enumerate()
            .map(|(index, (_, min_x0, max_x1))| {
                let dist = if cx < *min_x0 {
                    *min_x0 - cx
                } else {
                    cx - *max_x1
                };
                (index, dist)
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))?;
        if nearest.1 > 3.0 * h {
            return None;
        }
        nearest.0
    };

    let mut matched = components.swap_remove(selected_idx).0;
    matched.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.cy().total_cmp(&b.cy())));

    let min_x = matched
        .iter()
        .map(|b| f64::from(b.x))
        .fold(f64::INFINITY, f64::min);
    let max_x = matched
        .iter()
        .map(|b| f64::from(b.x) + f64::from(b.w))
        .fold(f64::NEG_INFINITY, f64::max);
    let min_y = matched
        .iter()
        .map(|b| f64::from(b.y))
        .fold(f64::INFINITY, f64::min);
    let max_y = matched
        .iter()
        .map(|b| f64::from(b.y) + f64::from(b.h))
        .fold(f64::NEG_INFINITY, f64::max);

    let expand_x = anchor.dedup_expand_x * h;
    let expand_y = anchor.dedup_expand_y * h;
    let dedup_roi = roi_from_f64_bounds_covering(
        min_x - expand_x,
        min_y - expand_y,
        max_x + expand_x,
        max_y + expand_y,
    )?;

    let ocr_roi = if let Some(safe) = anchor.vlm_safe_roi {
        let dx0 = f64::from(dedup_roi.x);
        let dy0 = f64::from(dedup_roi.y);
        let dx1 = f64::from(dedup_roi.x) + f64::from(dedup_roi.w);
        let dy1 = f64::from(dedup_roi.y) + f64::from(dedup_roi.h);
        // 有效安全带契约：先把端点裁剪到合法画面 [0.0, 1.0]，再与当前检测框求并集。
        let sx0 = f64::from(safe.x).clamp(0.0, 1.0);
        let sy0 = f64::from(safe.y).clamp(0.0, 1.0);
        let sx1 = (f64::from(safe.x) + f64::from(safe.w)).clamp(0.0, 1.0);
        let sy1 = (f64::from(safe.y) + f64::from(safe.h)).clamp(0.0, 1.0);
        roi_from_f64_bounds_covering(sx0.min(dx0), sy0.min(dy0), sx1.max(dx1), sy1.max(dy1))?
    } else {
        let centered = (cx - 0.5).abs() <= 0.12;
        let (mut bx0, mut bx1) = (min_x, max_x);
        if centered {
            let half_w = (cx - min_x).max(max_x - cx).max(0.0);
            bx0 = cx - half_w;
            bx1 = cx + half_w;
        }
        let ocr_expand_x = 1.5f64.max(anchor.dedup_expand_x) * h;
        let ocr_expand_y = 0.15f64.max(anchor.dedup_expand_y) * h;
        roi_from_f64_bounds_covering(
            bx0 - ocr_expand_x,
            min_y - ocr_expand_y,
            bx1 + ocr_expand_x,
            max_y + ocr_expand_y,
        )?
    };

    dedup_roi.validate().ok()?;
    ocr_roi.validate().ok()?;
    Some(AnchorProbeResult {
        dedup_roi,
        ocr_roi,
        matched_boxes: matched,
    })
}

/// 锚点水平连通分量复核：纯常规角落水印分量、合并外包框仍命中常规角落水印的分量，
/// 或没有任何 primary 正文框支撑的纯碎片分量都拒绝。
/// 若锚点显式配置了 `vlm_safe_roi` 且分量完全落在该安全带给定范围内，则视为可信正文种子。
fn anchor_component_is_corner_watermark(
    anchor: &SubtitleAnchorLine,
    component: &[TextBox],
) -> bool {
    let Some(first) = component.first() else {
        return true;
    };
    let union = component
        .iter()
        .skip(1)
        .fold(*first, |acc, b| unite_boxes(acc, *b));
    let all_regular_watermarks = component.iter().all(is_regular_corner_watermark);
    let union_is_regular_watermark = is_regular_corner_watermark(&union);
    let has_primary_support = component.iter().any(|b| !is_attachable_fragment(b));
    if has_primary_support && !all_regular_watermarks && !union_is_regular_watermark {
        return false;
    }
    if let Some(safe) = anchor.vlm_safe_roi {
        let sx0 = safe.x as f64;
        let sy0 = safe.y as f64;
        let sx1 = sx0 + safe.w as f64;
        let sy1 = sy0 + safe.h as f64;
        let ux0 = union.x as f64;
        let uy0 = union.y as f64;
        let ux1 = ux0 + union.w as f64;
        let uy1 = uy0 + union.h as f64;
        if ux0 >= sx0 && uy0 >= sy0 && ux1 <= sx1 && uy1 <= sy1 {
            return false;
        }
    }
    true
}

/// 帧内多锚点独占探测：先仅做硬高度过滤（`hard_valid_boxes`），
/// 不做同行预合并；再按垂直中心最近原则把每个原始候选框独占分配给合法且垂直候选兼容的
/// 唯一锚点（相邻双语行按中分线归属），最后对每个锚点仅用其归属框调用
/// [`probe_anchor_line_box`] 由区间连通分量完成行内合并，防止上下行互相吸框串行。
pub fn probe_anchor_lines_in_frame(
    anchors: &[SubtitleAnchorLine],
    frame_boxes: &[TextBox],
) -> Vec<Option<AnchorProbeResult>> {
    let cleaned: Vec<TextBox> = hard_valid_boxes(frame_boxes, None);
    let mut owned: Vec<Vec<TextBox>> = vec![Vec::new(); anchors.len()];
    let valid: Vec<bool> = anchors.iter().map(|a| a.validate().is_ok()).collect();
    for b in cleaned {
        let b_cy = f64::from(b.y) + f64::from(b.h) * 0.5;
        let mut best: Option<(usize, f64)> = None;
        for (index, anchor) in anchors.iter().enumerate() {
            if !valid[index] || !candidate_box_matches_anchor_row(&b, anchor.cy, anchor.height) {
                continue;
            }
            let dist = (b_cy - anchor.cy).abs();
            match best {
                Some((_, best_dist)) if best_dist <= dist => {}
                _ => best = Some((index, dist)),
            }
        }
        if let Some((index, _)) = best {
            owned[index].push(b);
        }
    }
    owned
        .into_iter()
        .enumerate()
        .map(|(index, boxes)| {
            if boxes.is_empty() {
                None
            } else {
                probe_anchor_line_box(&anchors[index], &boxes)
            }
        })
        .collect()
}

struct AnchorDraft {
    anchor: SubtitleAnchorLine,
    frame_indices: Vec<usize>,
    score: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum NormalizedLanguage {
    Zh,
    Foreign,
    Neutral,
    Unknown,
}

/// 将外部/分类器语种标签归一化：中文、外语（含 ko/ja/en/foreign 等）、中性、未知。
///
/// 容错大小写、空白及 `zh-CN` / `en_US` 等区域后缀，统一按主语言标签归类。
fn normalize_language(language: &str) -> NormalizedLanguage {
    let normalized = language.trim().to_ascii_lowercase();
    let primary = normalized
        .split(['-', '_', '.', '/', ' '])
        .next()
        .unwrap_or(normalized.as_str());
    match primary {
        "zh" | "cn" | "chs" | "cht" | "chi" | "zho" | "cmn" | "chinese" => NormalizedLanguage::Zh,
        "en" | "eng" | "english" | "ko" | "kor" | "korean" | "ja" | "jp" | "jpn" | "japanese"
        | "foreign" | "fr" | "fra" | "french" | "de" | "deu" | "german" | "es" | "spa"
        | "spanish" | "ru" | "rus" | "russian" | "th" | "tha" | "thai" | "vi" | "vie"
        | "vietnamese" => NormalizedLanguage::Foreign,
        "neutral" | "digit" | "digits" | "punct" | "punctuation" | "number" | "numeric" => {
            NormalizedLanguage::Neutral
        }
        _ => NormalizedLanguage::Unknown,
    }
}

/// 将逐帧语种提示票归一化为规范语种标签：先按 [`normalize_language`] 分类，
/// 再忽略大小写与 `_US` / `-GB` 等区域后缀，保留可区分的主语种标签。
fn normalize_language_vote(language: &str) -> Option<String> {
    let trimmed = language.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.to_ascii_lowercase();
    let primary = normalized
        .split(['-', '_', '.', '/', ' '])
        .next()
        .filter(|value| !value.is_empty())?;
    let canonical = match normalize_language(trimmed) {
        NormalizedLanguage::Zh => "zh",
        NormalizedLanguage::Foreign => match primary {
            "eng" | "english" | "en" => "en",
            "kor" | "korean" | "ko" => "ko",
            "jpn" | "japanese" | "jp" | "ja" => "ja",
            "fra" | "french" | "fr" => "fr",
            "deu" | "german" | "de" => "de",
            "spa" | "spanish" | "es" => "es",
            "rus" | "russian" | "ru" => "ru",
            "tha" | "thai" | "th" => "th",
            "vie" | "vietnamese" | "vi" => "vi",
            _ => primary,
        },
        NormalizedLanguage::Neutral => "neutral",
        NormalizedLanguage::Unknown => primary,
    };
    Some(canonical.to_string())
}

fn language_matches_mode(language: Option<&str>, mode: OcrMode) -> bool {
    let Some(language) = language else {
        return true;
    };
    match mode {
        OcrMode::Auto | OcrMode::Bilingual => true,
        OcrMode::Zh => !matches!(
            normalize_language(language),
            NormalizedLanguage::Foreign | NormalizedLanguage::Neutral
        ),
        // 单语外语模式下明确的中性行剔除；未知/None 保守保留。
        OcrMode::En => !matches!(
            normalize_language(language),
            NormalizedLanguage::Zh | NormalizedLanguage::Neutral
        ),
    }
}

/// 显式区分逐行与逐帧语种提示，避免按长度猜测产生歧义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorLanguageHints<'a> {
    None,
    PerLine(&'a [Option<String>]),
    PerFrame(&'a [Vec<Option<String>>]),
}

/// 建锚专用同行合并：局部行高相近、垂直重叠充分且中心差受控才并入同一水平行。
fn merge_anchor_same_line_boxes(mut boxes: Vec<TextBox>) -> Vec<TextBox> {
    if boxes.len() < 2 {
        return boxes;
    }
    boxes.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.cy().total_cmp(&b.cy())));
    let compatible = |a: &TextBox, b: &TextBox| -> bool {
        let max_h = a.h.max(b.h);
        let min_h = a.h.min(b.h);
        if max_h <= 0.0 || min_h <= 0.0 || min_h / max_h < 0.55 {
            return false;
        }
        let overlap = (a.bottom().min(b.bottom()) - a.y.max(b.y)).max(0.0);
        if overlap / min_h < 0.50 {
            return false;
        }
        let a_cy = f64::from(a.y) + f64::from(a.h) * 0.5;
        let b_cy = f64::from(b.y) + f64::from(b.h) * 0.5;
        if (a_cy - b_cy).abs() > 0.35 * f64::from(min_h) {
            return false;
        }
        let gap = f64::from(b.x.max(a.x)) - f64::from(a.right().min(b.right()));
        gap <= f64::from(max_h) * 3.2
    };
    let unite = |a: TextBox, b: TextBox| -> TextBox {
        let x0 = a.x.min(b.x);
        let y0 = a.y.min(b.y);
        let x1 = a.right().max(b.right());
        let y1 = a.bottom().max(b.bottom());
        TextBox {
            x: x0,
            y: y0,
            w: (x1 - x0).max(0.0),
            h: (y1 - y0).max(0.0),
            confidence: a.confidence.max(b.confidence),
        }
    };
    loop {
        let mut merged_any = false;
        let mut i = 0;
        while i < boxes.len() {
            let mut j = i + 1;
            while j < boxes.len() {
                if compatible(&boxes[i], &boxes[j]) {
                    let b = boxes.remove(j);
                    let a = boxes.remove(i);
                    let united = unite(a, b);
                    boxes.insert(i, united);
                    merged_any = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
        if !merged_any {
            break;
        }
        boxes.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.cy().total_cmp(&b.cy())));
    }
    boxes
}

fn filtered_anchor_frame_boxes(boxes: &[TextBox]) -> Vec<TextBox> {
    let hard_valid = hard_valid_boxes(boxes, Some(0.16));
    // 锚点抽样清洗只前置过滤常规角落小水印，不对顶部贴边碎片调用细长台标判定，
    // 避免删除由多碎片组成的顶部真实字幕左/右半段。
    merge_line_boxes_with_attachments(&hard_valid, merge_anchor_same_line_boxes)
        .into_iter()
        .filter(|b| !is_regular_corner_watermark(b))
        .collect()
}

impl Cluster {
    fn median_cy(&self) -> f32 {
        if self.refs.is_empty() {
            return 0.0;
        }
        let mut centers: Vec<f32> = self.refs.iter().map(|r| r.b.cy()).collect();
        median_f32(&mut centers)
    }
}

/// 建锚专用跨帧聚类：按簇自身局部中位行高匹配，且严禁同帧不同纵行并入同簇。
fn build_anchor_clusters(nodes: &[BoxRef]) -> Vec<Cluster> {
    let mut clusters: Vec<Cluster> = Vec::new();
    for node in nodes {
        let h = f64::from(node.b.h);
        let cy = f64::from(node.b.y) + h * 0.5;
        let mut best: Option<(usize, f64)> = None;
        for (index, cluster) in clusters.iter().enumerate() {
            // 同一帧内已按水平行合并，残留的其它框属于不同纵行，绝不并轨。
            if cluster.refs.iter().any(|r| r.frame == node.frame) {
                continue;
            }
            if cluster.refs.iter().any(|r| top_side_split(&node.b, &r.b)) {
                continue;
            }
            let cluster_h = f64::from(cluster.median_h());
            if cluster_h <= 0.0 {
                continue;
            }
            let max_h = h.max(cluster_h);
            let min_h = h.min(cluster_h);
            if min_h / max_h < 0.55 {
                continue;
            }
            let cluster_cy = f64::from(cluster.median_cy());
            let dist = (cy - cluster_cy).abs();
            if dist <= 0.45 * min_h && best.map(|(_, best_dist)| dist < best_dist).unwrap_or(true) {
                best = Some((index, dist));
            }
        }
        match best {
            Some((index, _)) => clusters[index].refs.push(node.clone()),
            None => clusters.push(Cluster {
                refs: vec![node.clone()],
            }),
        }
    }
    clusters
}

/// 先硬排除四角台标/水印框；若硬排除后样本为空，直接返回 `None` 放弃该纯角标簇
/// （绝不回退放回原角标簇）。仅在后续中心/宽度统计离群过滤把非角标样本全滤空时，
/// 才回退到已通过硬排除的非角标样本，再取其全包络。
fn anchor_safe_roi(cluster: &Cluster, height: f64) -> Option<Roi> {
    let source: Vec<&BoxRef> = cluster
        .refs
        .iter()
        .filter(|r| {
            !is_small_corner_watermark(&r.b) && !is_corner_logo_rect(r.b.x, r.b.y, r.b.w, r.b.h)
        })
        .collect();
    if source.is_empty() {
        return None;
    }
    let mut centers_x: Vec<f32> = source.iter().map(|r| r.b.cx()).collect();
    let mut widths: Vec<f32> = source.iter().map(|r| r.b.w).collect();
    let median_cx = f64::from(median_f32(&mut centers_x));
    let median_w = f64::from(median_f32(&mut widths)).max(1e-4);
    let mut cx_devs: Vec<f32> = source
        .iter()
        .map(|r| (f64::from(r.b.cx()) - median_cx).abs() as f32)
        .collect();
    let mut w_devs: Vec<f32> = source
        .iter()
        .map(|r| (f64::from(r.b.w) - median_w).abs() as f32)
        .collect();
    let cx_mad = f64::from(median_f32(&mut cx_devs));
    let w_mad = f64::from(median_f32(&mut w_devs));
    let cx_limit = (cx_mad * 6.0).max(0.30);
    let min_w = median_w * 0.20;
    let max_w = (w_mad * 8.0).max(median_w * 3.0);

    let credible: Vec<&BoxRef> = source
        .iter()
        .copied()
        .filter(|r| {
            let cx = f64::from(r.b.x) + f64::from(r.b.w) * 0.5;
            let w = f64::from(r.b.w);
            (cx - median_cx).abs() <= cx_limit && w >= min_w && w <= max_w
        })
        .collect();
    let samples: Vec<&BoxRef> = if credible.is_empty() {
        source
    } else {
        credible
    };
    let min_x = samples
        .iter()
        .map(|r| f64::from(r.b.x))
        .fold(f64::INFINITY, f64::min);
    let max_x = samples
        .iter()
        .map(|r| f64::from(r.b.x) + f64::from(r.b.w))
        .fold(f64::NEG_INFINITY, f64::max);
    let min_y = samples
        .iter()
        .map(|r| f64::from(r.b.y))
        .fold(f64::INFINITY, f64::min);
    let max_y = samples
        .iter()
        .map(|r| f64::from(r.b.y) + f64::from(r.b.h))
        .fold(f64::NEG_INFINITY, f64::max);
    let pad_x = height;
    let pad_y = height * 0.15;
    roi_from_f64_bounds_covering(min_x - pad_x, min_y - pad_y, max_x + pad_x, max_y + pad_y)
}

/// 逐帧提示：每帧按上到下顺序给出该帧各行语种（单行帧允许只给 1 个标签），
/// 每票先经 [`normalize_language_vote`] 归一化（忽略大小写与区域后缀），
/// 再按归一化结果对各锚点自身帧支持计票。
fn apply_per_frame_language_hints(
    drafts: &mut [AnchorDraft],
    frame_languages: &[Vec<Option<String>>],
) {
    if drafts.is_empty() {
        return;
    }
    let mut frame_drafts: HashMap<usize, Vec<usize>> = HashMap::new();
    for (index, draft) in drafts.iter().enumerate() {
        for &frame in &draft.frame_indices {
            frame_drafts.entry(frame).or_default().push(index);
        }
    }
    for members in frame_drafts.values_mut() {
        members.sort_by(|&a, &b| {
            drafts[a]
                .anchor
                .cy
                .total_cmp(&drafts[b].anchor.cy)
                .then_with(|| drafts[a].anchor.cx.total_cmp(&drafts[b].anchor.cx))
                .then_with(|| drafts[a].anchor.height.total_cmp(&drafts[b].anchor.height))
                .then_with(|| a.cmp(&b))
        });
    }
    let mut counts: Vec<HashMap<String, usize>> = vec![HashMap::new(); drafts.len()];
    for (frame, members) in &frame_drafts {
        let Some(labels) = frame_languages.get(*frame) else {
            continue;
        };
        for (rank, &draft_index) in members.iter().enumerate() {
            let label = if labels.len() == members.len() {
                labels.get(rank).and_then(Option::as_deref)
            } else {
                None
            };
            if let Some(label) = label {
                if let Some(language) = normalize_language_vote(label) {
                    *counts[draft_index].entry(language).or_insert(0) += 1;
                }
            }
        }
    }
    for (draft, labels) in drafts.iter_mut().zip(counts) {
        if let Some((language, _)) = labels
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        {
            draft.anchor.language = Some(language);
        }
    }
}

fn build_anchor_drafts<C: TextLineClassifier + ?Sized>(
    samples: &[Vec<TextBox>],
    frames: Option<&[AutoRoiFrame]>,
    ocr_mode: OcrMode,
    classifier: Option<&C>,
) -> Vec<AnchorDraft> {
    if samples.is_empty() {
        return Vec::new();
    }
    let total_frames = samples.len();
    let merged_frames: Vec<Vec<TextBox>> = samples
        .iter()
        .map(|boxes| filtered_anchor_frame_boxes(boxes))
        .collect();
    let mut nodes: Vec<BoxRef> = Vec::new();
    for (frame, boxes) in merged_frames.iter().enumerate() {
        for b in boxes {
            nodes.push(BoxRef { frame, b: *b });
        }
    }
    if nodes.is_empty() {
        return Vec::new();
    }
    let clusters = build_anchor_clusters(&nodes);
    let mut drafts = Vec::new();
    for cluster in &clusters {
        if cluster.refs.is_empty() {
            continue;
        }
        let Some(band) = cluster_to_band(cluster, total_frames, 0.0) else {
            continue;
        };
        let mut language = None;
        if let (Some(clf), Some(frames)) = (classifier, frames) {
            if let Some(script) = classify_cluster_band(cluster, frames, clf) {
                if !script.matches_mode(ocr_mode) {
                    continue;
                }
                language = script.as_detected_language().map(str::to_string);
            }
        }

        let mut heights: Vec<f32> = cluster.refs.iter().map(|r| r.b.h).collect();
        let mut centers_x: Vec<f32> = cluster.refs.iter().map(|r| r.b.cx()).collect();
        let mut centers_y: Vec<f32> = cluster.refs.iter().map(|r| r.b.cy()).collect();

        let median_h = median_f32(&mut heights);
        if !median_h.is_finite() || median_h <= 0.0 || median_h > 1.0 {
            continue;
        }
        let median_cx = median_f32(&mut centers_x).clamp(0.0, 1.0) as f64;
        let median_cy = median_f32(&mut centers_y).clamp(0.0, 1.0) as f64;

        let height = median_h as f64;
        let Some(safe) = anchor_safe_roi(cluster, height) else {
            continue;
        };

        let anchor = SubtitleAnchorLine {
            id: 1,
            cx: median_cx,
            cy: median_cy,
            height,
            language,
            dedup_expand_x: DEFAULT_ANCHOR_EXPAND_X,
            dedup_expand_y: DEFAULT_ANCHOR_EXPAND_Y,
            vlm_safe_roi: Some(safe),
        };
        if anchor.validate().is_err() {
            continue;
        }
        let mut frame_indices: Vec<usize> = cluster.refs.iter().map(|r| r.frame).collect();
        frame_indices.sort_unstable();
        frame_indices.dedup();
        drafts.push(AnchorDraft {
            anchor,
            frame_indices,
            score: band.score,
        });
    }
    drafts.sort_by(|a, b| {
        a.anchor
            .cy
            .total_cmp(&b.anchor.cy)
            .then_with(|| a.anchor.cx.total_cmp(&b.anchor.cx))
            .then_with(|| a.anchor.height.total_cmp(&b.anchor.height))
    });
    drafts
}

fn finalize_anchor_drafts(
    mut drafts: Vec<AnchorDraft>,
    ocr_mode: OcrMode,
    language_hints: AnchorLanguageHints<'_>,
) -> (Vec<SubtitleAnchorLine>, Option<f32>, Vec<usize>) {
    match language_hints {
        AnchorLanguageHints::None => {}
        AnchorLanguageHints::PerLine(line_languages) => {
            if !drafts.is_empty() && line_languages.len() == drafts.len() {
                for (index, draft) in drafts.iter_mut().enumerate() {
                    if let Some(language) = line_languages.get(index).cloned().flatten() {
                        draft.anchor.language = Some(language);
                    }
                }
            }
        }
        AnchorLanguageHints::PerFrame(frame_languages) => {
            apply_per_frame_language_hints(&mut drafts, frame_languages);
        }
    }
    drafts.retain(|draft| language_matches_mode(draft.anchor.language.as_deref(), ocr_mode));
    let max_score = drafts
        .iter()
        .map(|draft| draft.score)
        .fold(None, |acc: Option<f32>, score| {
            Some(acc.map_or(score, |prev| prev.max(score)))
        });
    let frame_supports: Vec<usize> = drafts
        .iter()
        .map(|draft| draft.frame_indices.len())
        .collect();
    for (index, draft) in drafts.iter_mut().enumerate() {
        draft.anchor.id = index as u32 + 1;
    }
    (
        drafts.into_iter().map(|draft| draft.anchor).collect(),
        max_score,
        frame_supports,
    )
}

/// 从多帧文本框样本构建独立字幕行锚点。
///
/// 复用单帧清洗、台标过滤与同行碎片合并，但使用建锚专用局部行高同行合并与
/// 跨帧聚类（按簇自身局部中位行高匹配、同帧不同纵行严禁并轨），并跳过跨行合并
/// `merge_adjacent_bands`，因此底部双语两行会保留为两条独立锚点行；
/// 结果按 `cy` 从上到下排序并分配 `id = 1, 2, ...`，每行附带 `vlm_safe_roi`
/// （过滤离群框后的全部可信样本全包络 + 安全留白）。
///
/// `language_hints` 显式区分逐行或逐帧提示（不再按长度猜测），用于按
/// `ocr_mode` 过滤（未知/`None` 保守保留，`Neutral` 在单语模式下剔除）。
pub fn build_anchor_lines_from_samples(
    samples: &[Vec<TextBox>],
    ocr_mode: OcrMode,
    language_hints: AnchorLanguageHints<'_>,
) -> Vec<SubtitleAnchorLine> {
    let drafts = build_anchor_drafts::<dyn TextLineClassifier>(samples, None, ocr_mode, None);
    finalize_anchor_drafts(drafts, ocr_mode, language_hints).0
}

struct BuiltAnchorLines {
    lines: Vec<SubtitleAnchorLine>,
    max_score: Option<f32>,
    frame_supports: Vec<usize>,
}

/// 带时间戳的单帧检测框：`(时间戳毫秒, 该帧文本框列表)`。
type FrameTextBoxes = (u64, Vec<TextBox>);

/// 高召回复扫结果：`(锚点行结果, 实际抽样帧数, 代表性样本集合)`。
type AnchorLinesWithFrameBoxes = (BuiltAnchorLines, usize, Vec<FrameTextBoxes>);

fn build_anchor_lines_with_classifier<C: TextLineClassifier + ?Sized>(
    samples: &[Vec<TextBox>],
    frames: &[AutoRoiFrame],
    ocr_mode: OcrMode,
    classifier: Option<&C>,
) -> BuiltAnchorLines {
    let drafts = build_anchor_drafts::<C>(samples, Some(frames), ocr_mode, classifier);
    let (lines, max_score, frame_supports) =
        finalize_anchor_drafts(drafts, ocr_mode, AnchorLanguageHints::None);
    BuiltAnchorLines {
        lines,
        max_score,
        frame_supports,
    }
}

/// 在手动粗框内保留中心落入框内的检测框，收紧并拆分为独立工字锚点行。
///
/// 手动框语义为**选行范围**：仅保留中心点落在闭区间 `[x0, x1] × [y0, y1]`
/// 内的检测框；框体本身即使与手动框相交，只要中心在框外也会被排除。
pub fn tighten_roi_to_anchor_lines(
    manual_roi: &Roi,
    frame_samples: &[Vec<TextBox>],
) -> Result<Vec<SubtitleAnchorLine>> {
    manual_roi.validate()?;
    let x0 = f64::from(manual_roi.x);
    let y0 = f64::from(manual_roi.y);
    let x1_raw = x0 + f64::from(manual_roi.w);
    let y1_raw = y0 + f64::from(manual_roi.h);
    let f32_eps = f64::from(f32::EPSILON);
    if ![x0, y0, x1_raw, y1_raw].iter().all(|v| v.is_finite())
        || x0 < 0.0
        || y0 < 0.0
        || x1_raw > 1.0 + f32_eps
        || y1_raw > 1.0 + f32_eps
        || x1_raw <= x0
        || y1_raw <= y0
    {
        return Err(OcrError::Config(format!(
            "手动 ROI 非法：需在 [0.0, 1.0] 内，实际 bounds=({x0},{y0})-({x1_raw},{y1_raw})"
        )));
    }
    let x1 = x1_raw.min(1.0);
    let y1 = y1_raw.min(1.0);
    let filtered: Vec<Vec<TextBox>> = frame_samples
        .iter()
        .map(|boxes| {
            boxes
                .iter()
                .filter_map(sanitize_box)
                .filter(|b| {
                    let cx = f64::from(b.x) + f64::from(b.w) * 0.5;
                    let cy = f64::from(b.y) + f64::from(b.h) * 0.5;
                    cx >= x0 && cx <= x1 && cy >= y0 && cy <= y1
                })
                .collect()
        })
        .collect();
    Ok(build_anchor_lines_from_samples(
        &filtered,
        OcrMode::Auto,
        AnchorLanguageHints::None,
    ))
}

/// 建锚目标行的最小有效帧支持度；任一保留目标行低于此值即判低置信并触发高召回复扫。
const ANCHOR_MIN_LINE_FRAME_SUPPORT: usize = 4;

/// 清洗人声区间：裁剪到片长、剔除空段并合并重叠/相邻区间。
fn clean_speech_segments(
    segments: Option<&[SpeechSegment]>,
    duration_ms: u64,
) -> Vec<SpeechSegment> {
    if duration_ms == 0 {
        return Vec::new();
    }
    let mut clipped: Vec<SpeechSegment> = segments
        .unwrap_or(&[])
        .iter()
        .filter_map(|seg| {
            let start = seg.start_ms;
            let end = seg.end_ms.min(duration_ms);
            (end > start && start < duration_ms).then_some(SpeechSegment {
                start_ms: start,
                end_ms: end,
            })
        })
        .collect();
    clipped.sort_by_key(|seg| seg.start_ms);
    let mut merged: Vec<SpeechSegment> = Vec::with_capacity(clipped.len());
    for seg in clipped {
        if let Some(last) = merged.last_mut() {
            if seg.start_ms <= last.end_ms {
                last.end_ms = last.end_ms.max(seg.end_ms);
                continue;
            }
        }
        merged.push(seg);
    }
    merged
}

/// 判断是否满足 VAD 引导抽样前置条件：片长非零、清洗后人声段非空且覆盖率达标。
///
/// 与 `sample_timestamps_in_speech` 的最小覆盖率门槛保持一致；不满足时（含 `None`、
/// `Some(&[])`、清洗后全空与覆盖不足）统一走 `plan_sample_timestamps` 并共用同一
/// `trim_edge_ratio`，同时置 `used_vad_guidance = false`。
fn vad_guidance_is_eligible(segments: &[SpeechSegment], duration_ms: u64) -> bool {
    if duration_ms == 0 || segments.is_empty() {
        return false;
    }
    let speech_total: u64 = segments
        .iter()
        .map(|seg| seg.end_ms.saturating_sub(seg.start_ms))
        .sum();
    (speech_total as f64) >= duration_ms as f64 * 0.10
}

fn boxes_intersection_over_union(a: &TextBox, b: &TextBox) -> f32 {
    let ix0 = a.x.max(b.x);
    let iy0 = a.y.max(b.y);
    let ix1 = a.right().min(b.right());
    let iy1 = a.bottom().min(b.bottom());
    let iw = (ix1 - ix0).max(0.0);
    let ih = (iy1 - iy0).max(0.0);
    let inter = iw * ih;
    if inter <= 0.0 {
        return 0.0;
    }
    let union = a.w * a.h + b.w * b.h - inter;
    if union <= 0.0 {
        0.0
    } else {
        inter / union
    }
}

/// 按帧合并首轮检测框与高召回检测框并去重，保留首轮几何（仅提升置信度），
/// 确保高召回退化为空或更弱时不会丢掉首轮有效结果。
fn merge_anchor_detection_boxes(primary: &[TextBox], high_recall: &[TextBox]) -> Vec<TextBox> {
    let mut merged: Vec<TextBox> = Vec::with_capacity(primary.len() + high_recall.len());
    for raw in primary.iter().chain(high_recall.iter()) {
        let Some(b) = sanitize_box(raw) else {
            continue;
        };
        if let Some(existing) = merged
            .iter_mut()
            .find(|existing| boxes_intersection_over_union(existing, &b) >= 0.75)
        {
            existing.confidence = existing.confidence.max(b.confidence);
            continue;
        }
        merged.push(b);
    }
    merged
}

/// 基于最终保留目标行各自有效帧支持度的低置信判定。
fn anchor_lines_low_confidence(built: &BuiltAnchorLines, ocr_mode: OcrMode) -> bool {
    built.lines.is_empty()
        || built.frame_supports.len() != built.lines.len()
        || built
            .frame_supports
            .iter()
            .any(|&support| support < ANCHOR_MIN_LINE_FRAME_SUPPORT)
        || (ocr_mode == OcrMode::Bilingual && built.lines.len() < 2)
}

/// 选择锚点分析代表帧：命中最终保留锚点行数最多、其次各行综合置信度最高；
/// 无任何命中帧返回 `None`。
fn select_representative_anchor_time_ms(
    lines: &[SubtitleAnchorLine],
    samples: &[(u64, Vec<TextBox>)],
) -> Option<u64> {
    if lines.is_empty() {
        return None;
    }
    let mut best: Option<(usize, f32, u64)> = None;
    for (time, boxes) in samples {
        let probes = probe_anchor_lines_in_frame(lines, boxes);
        let mut hit_lines = 0usize;
        let mut confidence_sum = 0.0f32;
        for probe in probes.into_iter().flatten() {
            hit_lines += 1;
            let line_conf = probe
                .matched_boxes
                .iter()
                .map(|b| {
                    if b.confidence.is_finite() {
                        b.confidence.clamp(0.0, 1.0)
                    } else {
                        0.0
                    }
                })
                .fold(0.0f32, f32::max);
            confidence_sum += line_conf;
        }
        if hit_lines == 0 {
            continue;
        }
        let confidence = confidence_sum / hit_lines as f32;
        let candidate = (hit_lines, confidence, *time);
        let better = match best {
            None => true,
            Some(current) => {
                candidate.0 > current.0 || (candidate.0 == current.0 && candidate.1 > current.1)
            }
        };
        if better {
            best = Some(candidate);
        }
    }
    best.map(|(_, _, time)| time)
}

/// 判断首轮与复扫锚点行是否对应同一目标行：尺度相近、中心位置相邻且已知语种不冲突。
fn anchor_lines_correspond(a: &SubtitleAnchorLine, b: &SubtitleAnchorLine) -> Option<f64> {
    let a_h = a.height;
    let b_h = b.height;
    if !a_h.is_finite() || !b_h.is_finite() || a_h <= 0.0 || b_h <= 0.0 {
        return None;
    }
    let max_h = a_h.max(b_h);
    let min_h = a_h.min(b_h);
    if min_h / max_h < 0.55 {
        return None;
    }
    let cy_dist = (a.cy - b.cy).abs();
    if !cy_dist.is_finite() || cy_dist > 0.45 * max_h {
        return None;
    }
    if let (Some(a_lang), Some(b_lang)) = (a.language.as_deref(), b.language.as_deref()) {
        let a_norm = normalize_language(a_lang);
        let b_norm = normalize_language(b_lang);
        if a_norm != NormalizedLanguage::Unknown
            && b_norm != NormalizedLanguage::Unknown
            && a_norm != b_norm
        {
            return None;
        }
    }
    Some(cy_dist)
}

fn anchor_line_has_known_language(line: &SubtitleAnchorLine) -> bool {
    matches!(
        line.language.as_deref().map(normalize_language),
        Some(lang) if lang != NormalizedLanguage::Unknown
    )
}

/// 将首轮锚点结果与高召回复扫结果按 `cy` 排序后做保序一对一最优匹配
/// （先最大化配对数，再最小化累计中心几何偏差），每对逐行择优保留
/// （更高帧支持度，其次更完整的已知语种）；未匹配上的首轮有效目标行与复扫
/// 新行全部保留，最后按 `cy` 排序并重编号 `1..=N`。
fn merge_anchor_line_results(
    baseline: &BuiltAnchorLines,
    fallback: &BuiltAnchorLines,
) -> BuiltAnchorLines {
    let mut baseline_order: Vec<usize> = (0..baseline.lines.len()).collect();
    baseline_order.sort_by(|&a, &b| {
        baseline.lines[a]
            .cy
            .total_cmp(&baseline.lines[b].cy)
            .then_with(|| a.cmp(&b))
    });
    let mut fallback_order: Vec<usize> = (0..fallback.lines.len()).collect();
    fallback_order.sort_by(|&a, &b| {
        fallback.lines[a]
            .cy
            .total_cmp(&fallback.lines[b].cy)
            .then_with(|| a.cmp(&b))
    });

    let rows = baseline_order.len();
    let cols = fallback_order.len();
    // 0 = 无操作，1 = 跳过首轮行，2 = 跳过复扫行，3 = 配对。
    let mut choices = vec![vec![0u8; cols + 1]; rows + 1];
    // (配对数, 累计几何偏差)；按配对数最大、偏差最小比较。
    let mut dp = vec![vec![(0usize, 0.0f64); cols + 1]; rows + 1];
    let better = |candidate: (usize, f64), current: (usize, f64)| -> bool {
        candidate.0 > current.0 || (candidate.0 == current.0 && candidate.1 < current.1)
    };
    for i in 1..=rows {
        dp[i][0] = dp[i - 1][0];
        choices[i][0] = 1;
    }
    for j in 1..=cols {
        dp[0][j] = dp[0][j - 1];
        choices[0][j] = 2;
    }
    for i in 1..=rows {
        for j in 1..=cols {
            let mut best = dp[i - 1][j];
            let mut choice = 1u8;
            let skip_fallback = dp[i][j - 1];
            if better(skip_fallback, best) {
                best = skip_fallback;
                choice = 2;
            }
            let baseline_line = &baseline.lines[baseline_order[i - 1]];
            let fallback_line = &fallback.lines[fallback_order[j - 1]];
            if let Some(dist) = anchor_lines_correspond(baseline_line, fallback_line) {
                let previous = dp[i - 1][j - 1];
                let candidate = (previous.0 + 1, previous.1 + dist);
                if better(candidate, best) {
                    best = candidate;
                    choice = 3;
                }
            }
            dp[i][j] = best;
            choices[i][j] = choice;
        }
    }

    let mut baseline_matched: Vec<Option<usize>> = vec![None; baseline.lines.len()];
    let mut fallback_used = vec![false; fallback.lines.len()];
    let mut i = rows;
    let mut j = cols;
    while i > 0 || j > 0 {
        match choices[i][j] {
            3 => {
                let baseline_index = baseline_order[i - 1];
                let fallback_index = fallback_order[j - 1];
                baseline_matched[baseline_index] = Some(fallback_index);
                fallback_used[fallback_index] = true;
                i -= 1;
                j -= 1;
            }
            1 => i -= 1,
            2 => j -= 1,
            _ => break,
        }
    }

    let mut chosen: Vec<(SubtitleAnchorLine, usize)> =
        Vec::with_capacity(baseline.lines.len() + fallback.lines.len());
    for (baseline_index, baseline_line) in baseline.lines.iter().enumerate() {
        let baseline_support = baseline
            .frame_supports
            .get(baseline_index)
            .copied()
            .unwrap_or(0);
        match baseline_matched[baseline_index] {
            Some(fallback_index) => {
                let fallback_line = &fallback.lines[fallback_index];
                let fallback_support = fallback
                    .frame_supports
                    .get(fallback_index)
                    .copied()
                    .unwrap_or(0);
                let prefer_fallback = fallback_support > baseline_support
                    || (fallback_support == baseline_support
                        && anchor_line_has_known_language(fallback_line)
                        && !anchor_line_has_known_language(baseline_line));
                if prefer_fallback {
                    chosen.push((fallback_line.clone(), fallback_support));
                } else {
                    chosen.push((baseline_line.clone(), baseline_support));
                }
            }
            None => chosen.push((baseline_line.clone(), baseline_support)),
        }
    }
    for (fallback_index, fallback_line) in fallback.lines.iter().enumerate() {
        if !fallback_used[fallback_index] {
            let fallback_support = fallback
                .frame_supports
                .get(fallback_index)
                .copied()
                .unwrap_or(0);
            chosen.push((fallback_line.clone(), fallback_support));
        }
    }

    chosen.sort_by(|a, b| {
        a.0.cy
            .total_cmp(&b.0.cy)
            .then_with(|| a.0.cx.total_cmp(&b.0.cx))
            .then_with(|| a.0.height.total_cmp(&b.0.height))
    });
    let frame_supports = chosen.iter().map(|(_, support)| *support).collect();
    let mut lines: Vec<SubtitleAnchorLine> = chosen.into_iter().map(|(line, _)| line).collect();
    for (index, line) in lines.iter_mut().enumerate() {
        line.id = index as u32 + 1;
    }
    let max_score = match (baseline.max_score, fallback.max_score) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    BuiltAnchorLines {
        lines,
        max_score,
        frame_supports,
    }
}

#[allow(clippy::too_many_arguments)]
fn analyze_subtitle_anchor_lines_with_extractor<
    D: TextDetector + ?Sized,
    C: TextLineClassifier + ?Sized,
    F,
>(
    meta: &VideoMeta,
    opts: &AutoRoiOptions,
    ocr_mode: OcrMode,
    speech_segments: Option<&[SpeechSegment]>,
    detector: &D,
    classifier: Option<&C>,
    mut extract_frame: F,
) -> Result<AnchorAnalysisResult>
where
    F: FnMut(u64) -> Result<AutoRoiFrame>,
{
    let initial_count = opts.initial_samples.max(1);
    let max_samples = opts.max_samples.max(initial_count).max(1);
    let cleaned_vad = clean_speech_segments(speech_segments, meta.duration_ms);
    let (initial_times, used_vad_guidance) =
        if vad_guidance_is_eligible(&cleaned_vad, meta.duration_ms) {
            (
                sample_timestamps_in_speech(
                    &cleaned_vad,
                    meta.duration_ms,
                    initial_count,
                    opts.trim_edge_ratio as f64,
                ),
                true,
            )
        } else {
            (
                plan_sample_timestamps(meta.duration_ms, initial_count, opts.trim_edge_ratio),
                false,
            )
        };

    let mut samples: Vec<FrameTextBoxes> = Vec::new();
    let mut frames: Vec<AutoRoiFrame> = Vec::new();
    for time in initial_times {
        if samples.iter().any(|(existing, _)| *existing == time) {
            continue;
        }
        let frame = extract_frame(time)?;
        let boxes = detector.detect(&frame.rgb, frame.width, frame.height)?;
        samples.push((time, boxes));
        frames.push(frame);
    }

    let initial_boxes: Vec<Vec<TextBox>> = samples.iter().map(|(_, boxes)| boxes.clone()).collect();
    let mut representative_samples: Vec<FrameTextBoxes> = samples.clone();
    let mut selected =
        build_anchor_lines_with_classifier::<C>(&initial_boxes, &frames, ocr_mode, classifier);
    let mut used_high_recall_fallback = false;
    let first_round_sample_count = samples.len();
    let mut sampled_frames = first_round_sample_count;

    if anchor_lines_low_confidence(&selected, ocr_mode) && !samples.is_empty() {
        used_high_recall_fallback = true;
        let existing: Vec<u64> = samples.iter().map(|(time, _)| *time).collect();
        let want = max_samples.saturating_sub(samples.len());
        let extra_times = if want > 0 {
            plan_refinement_timestamps(meta.duration_ms, &existing, want, opts.trim_edge_ratio)
        } else {
            Vec::new()
        };
        let fallback = (|| -> Result<AnchorLinesWithFrameBoxes> {
            let mut combined: Vec<((u64, Vec<TextBox>), AutoRoiFrame)> =
                Vec::with_capacity(max_samples);
            for ((time, boxes), frame) in samples.drain(..).zip(frames.drain(..)) {
                let high = detector.detect_high_res(&frame.rgb, frame.width, frame.height)?;
                let merged = merge_anchor_detection_boxes(&boxes, &high);
                combined.push(((time, merged), frame));
            }
            for time in extra_times {
                if combined.len() >= max_samples {
                    break;
                }
                if combined.iter().any(|((existing, _), _)| *existing == time) {
                    continue;
                }
                let frame = extract_frame(time)?;
                let boxes = detector.detect_high_res(&frame.rgb, frame.width, frame.height)?;
                combined.push(((time, boxes), frame));
            }
            combined.sort_by_key(|((time, _), _)| *time);
            let total = combined.len();
            let fallback_representative_samples: Vec<FrameTextBoxes> = combined
                .iter()
                .map(|((time, boxes), _)| (*time, boxes.clone()))
                .collect();
            let fallback_boxes: Vec<Vec<TextBox>> = combined
                .iter()
                .map(|((_, boxes), _)| boxes.clone())
                .collect();
            let fallback_frames: Vec<AutoRoiFrame> =
                combined.into_iter().map(|(_, frame)| frame).collect();
            let built = build_anchor_lines_with_classifier::<C>(
                &fallback_boxes,
                &fallback_frames,
                ocr_mode,
                classifier,
            );
            Ok((built, total, fallback_representative_samples))
        })();
        match fallback {
            Ok((fallback, total, fallback_representative_samples)) => {
                selected = merge_anchor_line_results(&selected, &fallback);
                sampled_frames = total;
                representative_samples = fallback_representative_samples;
            }
            Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "高召回复扫失败，降级保留首轮锚点结果"
                );
            }
        }
    }

    let low_confidence = anchor_lines_low_confidence(&selected, ocr_mode);
    let representative_time_ms =
        select_representative_anchor_time_ms(&selected.lines, &representative_samples);
    Ok(AnchorAnalysisResult {
        lines: selected.lines,
        sampled_frames,
        used_vad_guidance,
        used_high_recall_fallback,
        low_confidence,
        representative_time_ms,
    })
}

#[allow(clippy::too_many_arguments)]
fn analyze_subtitle_anchor_lines_impl<D: TextDetector + ?Sized, C: TextLineClassifier + ?Sized>(
    tools: &FfmpegTools,
    video_path: &Path,
    meta: &VideoMeta,
    opts: &AutoRoiOptions,
    ocr_mode: OcrMode,
    speech_segments: Option<&[SpeechSegment]>,
    detector: &D,
    classifier: Option<&C>,
) -> Result<AnchorAnalysisResult> {
    analyze_subtitle_anchor_lines_with_extractor::<D, C, _>(
        meta,
        opts,
        ocr_mode,
        speech_segments,
        detector,
        classifier,
        |time| {
            let rgb =
                ffmpeg::extract_frame_rgb24(tools, video_path, time, meta.width, meta.height)?;
            Ok(AutoRoiFrame {
                time_ms: time,
                rgb,
                width: meta.width,
                height: meta.height,
            })
        },
    )
}

/// 视频级一键分析：仅当片长非零、清洗后人声段非空且覆盖率达标时调用
/// `sample_timestamps_in_speech` 并标记 `used_vad_guidance = true`；否则（含 `None`、
/// `Some(&[])`、清洗后全空或覆盖不足）统一走 `plan_sample_timestamps` 且标记为 `false`。
///
/// 任一保留目标行有效帧不足 4（或 `Bilingual` 下不足 2 行 / 无目标行）时自动走
/// `detect_high_res` 复扫并在全片最大间隙补抽，按帧合并去重首轮与高召回结果后
/// 按行位置/尺度/已知语种逐行择优，保留所有未匹配上的首轮有效目标行并重编号；
/// 若高召回调用返回非取消错误，则记录告警并降级返回已有首轮锚点结果，
/// 标记 `used_high_recall_fallback`。
#[allow(clippy::too_many_arguments)]
pub fn analyze_subtitle_anchor_lines_with_detector<
    D: TextDetector + ?Sized,
    C: TextLineClassifier + ?Sized,
>(
    tools: &FfmpegTools,
    video_path: &Path,
    meta: &VideoMeta,
    opts: &AutoRoiOptions,
    ocr_mode: OcrMode,
    speech_segments: Option<&[SpeechSegment]>,
    detector: &D,
    classifier: Option<&C>,
) -> Result<AnchorAnalysisResult> {
    analyze_subtitle_anchor_lines_impl::<D, C>(
        tools,
        video_path,
        meta,
        opts,
        ocr_mode,
        speech_segments,
        detector,
        classifier,
    )
}

/// 便捷封装：使用进程级全局语种分类器，检测器由调用方注入。
#[allow(clippy::too_many_arguments)]
pub fn analyze_subtitle_anchor_lines<D: TextDetector + ?Sized>(
    tools: &FfmpegTools,
    video_path: &Path,
    meta: &VideoMeta,
    opts: &AutoRoiOptions,
    ocr_mode: OcrMode,
    speech_segments: Option<&[SpeechSegment]>,
    detector: &D,
) -> Result<AnchorAnalysisResult> {
    match TractLineClassifier::global() {
        Ok(classifier) => analyze_subtitle_anchor_lines_with_detector(
            tools,
            video_path,
            meta,
            opts,
            ocr_mode,
            speech_segments,
            detector,
            Some(classifier),
        ),
        Err(_) => analyze_subtitle_anchor_lines_with_detector::<D, TractLineClassifier>(
            tools,
            video_path,
            meta,
            opts,
            ocr_mode,
            speech_segments,
            detector,
            None,
        ),
    }
}

/// 便捷封装：使用全局 `TractTextDetector` 与全局语种分类器。
pub fn analyze_subtitle_anchor_lines_with_global_detector(
    tools: &FfmpegTools,
    video_path: &Path,
    meta: &VideoMeta,
    opts: &AutoRoiOptions,
    ocr_mode: OcrMode,
    speech_segments: Option<&[SpeechSegment]>,
) -> Result<AnchorAnalysisResult> {
    let detector = crate::text_detector::TractTextDetector::global();
    analyze_subtitle_anchor_lines(
        tools,
        video_path,
        meta,
        opts,
        ocr_mode,
        speech_segments,
        detector,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApiConfig, RunConfig};
    use crate::dedup::GrayFrame;
    use crate::store::TaskStore;
    use crate::types::{
        DedupMode, FrameEntry, Manifest, OcrMode, SubtitleRegionConfig, SubtitleWrap, VideoMeta,
    };
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    // -----------------------------------------------------------------------
    // Mock 检测器
    // -----------------------------------------------------------------------

    struct MockDetector {
        boxes: Box<dyn Fn(u64) -> Vec<TextBox> + Send + Sync>,
        calls: Arc<Mutex<Vec<u64>>>,
    }

    impl MockDetector {
        fn new(boxes: impl Fn(u64) -> Vec<TextBox> + Send + Sync + 'static) -> Self {
            Self {
                boxes: Box::new(boxes),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl TextDetector for MockDetector {
        fn name(&self) -> &'static str {
            "mock"
        }

        fn detect(&self, _rgb: &[u8], _width: u32, _height: u32) -> Result<Vec<TextBox>> {
            let time = self
                .calls
                .lock()
                .unwrap()
                .last()
                .copied()
                .unwrap_or_default();
            Ok((self.boxes)(time))
        }
    }

    fn dummy_frame(time_ms: u64) -> AutoRoiFrame {
        AutoRoiFrame {
            time_ms,
            rgb: vec![128; 16 * 8 * 3],
            width: 16,
            height: 8,
        }
    }

    // -----------------------------------------------------------------------
    // DBNet 后处理
    // -----------------------------------------------------------------------

    #[test]
    fn dbnet_connected_component_and_unclip_expand() {
        let mut map = vec![0.0f32; 10 * 10];
        for y in 3..6 {
            for x in 2..5 {
                map[y * 10 + x] = 0.9;
            }
        }
        let exact = DbPostProcessParams {
            unclip_ratio: 0.0,
            min_area: 1.0,
            min_side: 1.0,
            ..Default::default()
        };
        let boxes = dbnet_postprocess(&map, 10, 10, 10, 10, 1000, 1000, &exact);
        assert_eq!(boxes.len(), 1);
        let b = boxes[0];
        assert!((b.x - 0.2).abs() < 1e-5, "{b:?}");
        assert!((b.y - 0.3).abs() < 1e-5, "{b:?}");
        assert!((b.w - 0.3).abs() < 1e-5, "{b:?}");
        assert!((b.h - 0.3).abs() < 1e-5, "{b:?}");

        let expanded = dbnet_postprocess(
            &map,
            10,
            10,
            10,
            10,
            1000,
            1000,
            &DbPostProcessParams {
                unclip_ratio: 1.0,
                min_area: 1.0,
                min_side: 1.0,
                ..Default::default()
            },
        );
        assert_eq!(expanded.len(), 1);
        assert!(expanded[0].w > b.w && expanded[0].h > b.h);
        assert!(expanded[0].x < b.x && expanded[0].y < b.y);
    }

    #[test]
    fn dbnet_filters_low_probability_and_letterbox_normalizes_by_valid_area() {
        // 平均概率 0.4 < box_thresh 0.55：整块被过滤。
        let mut weak = vec![0.0f32; 10 * 10];
        for y in 2..5 {
            for x in 2..5 {
                weak[y * 10 + x] = 0.4;
            }
        }
        assert!(dbnet_postprocess(&weak, 10, 10, 10, 10, 640, 360, &Default::default()).is_empty());

        // 概率图 20×20，仅左上 10×10 为有效内容（letterbox）；归一化按 valid 区域。
        let mut letterbox = vec![0.0f32; 20 * 20];
        for y in 1..3 {
            for x in 2..4 {
                letterbox[y * 20 + x] = 0.9;
            }
        }
        let boxes = dbnet_postprocess(
            &letterbox,
            20,
            20,
            10,
            10,
            640,
            360,
            &DbPostProcessParams {
                unclip_ratio: 0.0,
                min_area: 1.0,
                min_side: 1.0,
                ..Default::default()
            },
        );
        assert_eq!(boxes.len(), 1);
        assert!((boxes[0].x - 0.2).abs() < 1e-5);
        assert!((boxes[0].y - 0.1).abs() < 1e-5);
        assert!((boxes[0].w - 0.2).abs() < 1e-5);
        assert!((boxes[0].h - 0.2).abs() < 1e-5);
    }

    fn fill_rotated_rect(
        map: &mut [f32],
        size: usize,
        angle_deg: f64,
        half_len: f64,
        half_thick: f64,
    ) {
        let cx = size as f64 * 0.5;
        let cy = size as f64 * 0.5;
        let angle = angle_deg.to_radians();
        let (sin, cos) = angle.sin_cos();
        for y in 0..size {
            for x in 0..size {
                let dx = x as f64 - cx;
                let dy = y as f64 - cy;
                let u = dx * cos + dy * sin;
                let v = -dx * sin + dy * cos;
                if u.abs() <= half_len && v.abs() <= half_thick {
                    map[y * size + x] = 0.9;
                }
            }
        }
    }

    #[test]
    fn dbnet_pca_rejects_tilted_text_and_keeps_horizontal_and_near_square() {
        let params = DbPostProcessParams {
            unclip_ratio: 0.0,
            ..Default::default()
        };

        // 22° 倾斜的长条文字连通域：因 PCA 倾角 > 11° 被剔除。
        let mut tilted = vec![0.0f32; 64 * 64];
        fill_rotated_rect(&mut tilted, 64, 22.0, 18.0, 4.0);
        let tilted_boxes = dbnet_postprocess(&tilted, 64, 64, 64, 64, 640, 640, &params);
        assert!(
            tilted_boxes.is_empty(),
            "倾斜 22° 文字应被丢弃：{tilted_boxes:?}"
        );

        // 0° 水平字幕完整保留。
        let mut horizontal = vec![0.0f32; 64 * 64];
        fill_rotated_rect(&mut horizontal, 64, 0.0, 18.0, 4.0);
        let horizontal_boxes = dbnet_postprocess(&horizontal, 64, 64, 64, 64, 640, 640, &params);
        assert_eq!(
            horizontal_boxes.len(),
            1,
            "水平字幕应保留：{horizontal_boxes:?}"
        );

        // 近方形单字（如「嗯」）不满足拉长条件，绝不误杀。
        let mut glyph = vec![0.0f32; 32 * 32];
        for y in 12..20 {
            for x in 12..20 {
                glyph[y * 32 + x] = 0.9;
            }
        }
        let glyph_boxes = dbnet_postprocess(&glyph, 32, 32, 32, 32, 320, 320, &params);
        assert_eq!(glyph_boxes.len(), 1, "近方形单字应保留：{glyph_boxes:?}");
    }

    #[test]
    fn dbnet_rejects_sparse_large_box() {
        // 20×20 近方形空心大外框：填充率约 19% < 22%，但形状不拉长，专测填充率过滤。
        let mut map = vec![0.0f32; 32 * 32];
        for y in 4..24 {
            for x in 4..24 {
                if x == 4 || x == 23 || y == 4 || y == 23 {
                    map[y * 32 + x] = 0.9;
                }
            }
        }
        let params = DbPostProcessParams {
            unclip_ratio: 0.0,
            min_area: 1.0,
            min_side: 1.0,
            ..Default::default()
        };
        let boxes = dbnet_postprocess(&map, 32, 32, 32, 32, 320, 320, &params);
        assert!(boxes.is_empty(), "极稀疏大空框应被丢弃：{boxes:?}");
    }

    // -----------------------------------------------------------------------
    // 时空聚类 / 多字幕带
    // -----------------------------------------------------------------------

    fn bottom_box() -> TextBox {
        TextBox::new(0.22, 0.82, 0.56, 0.08, 0.92)
    }

    fn top_box() -> TextBox {
        TextBox::new(0.30, 0.08, 0.40, 0.08, 0.90)
    }

    #[test]
    fn clustering_extracts_top_and_bottom_and_filters_low_frequency_and_corner_logo() {
        let mut samples = Vec::new();
        for frame in 0..10u64 {
            let mut boxes = Vec::new();
            // 底部主字幕：10 帧出现 8 帧。
            if (1..9).contains(&frame) {
                let dy = (frame as f32 - 5.0) * 0.002;
                boxes.push(TextBox::new(0.22, 0.82 + dy, 0.56, 0.08, 0.92));
            }
            // 顶部副字幕：出现 7 帧。
            if frame < 7 {
                boxes.push(top_box());
            }
            // 角标水印：每帧都在，但贴左上角且极窄小。
            boxes.push(TextBox::new(0.02, 0.02, 0.06, 0.05, 0.99));
            // 画面中部低频手写纸条：只出现 1 帧。
            if frame == 5 {
                boxes.push(TextBox::new(0.30, 0.45, 0.15, 0.03, 0.80));
            }
            samples.push((frame * 1000, boxes));
        }
        let opts = AutoRoiOptions {
            max_regions: 4,
            ..Default::default()
        };
        let (bands, out_samples) = cluster_text_boxes(&samples, &opts, 0.0);
        assert_eq!(bands.len(), 2, "应只剩顶部/底部两条字幕带：{bands:?}");
        // 底部主字幕优先。
        assert!(bands[0].roi.y > 0.60, "{:?}", bands[0]);
        assert_eq!(bands[0].alignment_hint, SubtitleAlignment::An2);
        assert!(bands[1].roi.y < 0.35, "{:?}", bands[1]);
        assert_eq!(bands[1].alignment_hint, SubtitleAlignment::An8);
        for band in &bands {
            assert!(
                (0.76..=0.90).contains(&band.roi.w),
                "水平居中包络应至少 0.76：{band:?}"
            );
            assert!(band.roi.x + band.roi.w <= 1.0 + f32::EPSILON);
        }
        assert_eq!(bands[0].sample_count, 8);
        assert_eq!(bands[1].sample_count, 7);

        let frame5 = &out_samples[5];
        // 低频手写纸条可保留在叠加层中（白色细框），但不属于任何字幕带。
        assert!(frame5
            .boxes
            .iter()
            .any(|b| { (b.y - 0.45).abs() < 1e-6 && b.band_index.is_none() }));
        assert!(frame5
            .boxes
            .iter()
            .any(|b| b.band_index == Some(0) && b.y > 0.8));
        assert!(frame5
            .boxes
            .iter()
            .any(|b| b.band_index == Some(1) && b.y < 0.2));
    }

    #[test]
    fn max_regions_caps_and_orders_bottom_first() {
        let mut samples = Vec::new();
        for frame in 0..10u64 {
            let mut boxes = Vec::new();
            for y in [0.08f32, 0.38, 0.66, 0.90] {
                boxes.push(TextBox::new(0.30, y, 0.40, 0.06, 0.90));
            }
            samples.push((frame * 500, boxes));
        }
        let opts = AutoRoiOptions {
            max_regions: 2,
            ..Default::default()
        };
        let (bands, _) = cluster_text_boxes(&samples, &opts, 0.0);
        assert_eq!(bands.len(), 2);
        assert!(
            bands[0].roi.y > bands[1].roi.y,
            "底部主字幕应排在最前：{bands:?}"
        );

        let opts = AutoRoiOptions {
            max_regions: 6,
            ..Default::default()
        };
        let (bands, _) = cluster_text_boxes(&samples, &opts, 0.0);
        assert_eq!(bands.len(), 4);
    }

    #[test]
    fn adjacent_bilingual_bottom_lines_merge_into_single_band() {
        let mut samples = Vec::new();
        for frame in 0..12u64 {
            // 底部紧邻中韩双语两行：应合并为 1 个干净整框。
            let boxes = vec![
                TextBox::new(0.22, 0.80, 0.56, 0.055, 0.95),
                TextBox::new(0.22, 0.86, 0.56, 0.055, 0.93),
            ];
            samples.push((frame * 1000, boxes));
        }
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(bands.len(), 1, "双语两行应合并为一条带：{bands:?}");
        let roi = bands[0].roi;
        assert!(roi.y <= 0.81 && roi.y + roi.h >= 0.90, "{roi:?}");
        assert!(roi.x >= 0.0 && roi.x + roi.w <= 1.0);
        assert_eq!(bands[0].sample_count, 12);
    }

    #[test]
    fn low_frequency_top_left_multiline_lyrics_kept_and_merged_tight_to_left() {
        let mut samples = Vec::new();
        for frame in 0..24u64 {
            let mut boxes = Vec::new();
            // 左上角低频 3 行注释/短信翻译：24 帧中只出现 3 帧（12.5%）。
            if frame % 8 == 0 {
                boxes.push(TextBox::new(0.01, 0.05, 0.44, 0.045, 0.90));
                boxes.push(TextBox::new(0.01, 0.10, 0.42, 0.045, 0.90));
                boxes.push(TextBox::new(0.01, 0.15, 0.45, 0.045, 0.90));
            }
            samples.push((frame * 1000, boxes));
        }
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(bands.len(), 1, "左上角低频多行应保留并合并：{bands:?}");
        let roi = bands[0].roi;
        assert_eq!(bands[0].sample_count, 3);
        assert!(roi.x <= 0.02, "应贴合左边界：{roi:?}");
        assert!(roi.w < 0.65, "不应强行铺满全宽：{roi:?}");
        assert!(roi.y <= 0.06 && roi.y + roi.h >= 0.19, "{roi:?}");

        // 单帧入口复用同一套过滤与合并规则。
        let single = detect_single_frame_bands(&[
            TextBox::new(0.01, 0.05, 0.44, 0.045, 0.90),
            TextBox::new(0.01, 0.10, 0.42, 0.045, 0.90),
            TextBox::new(0.01, 0.15, 0.45, 0.045, 0.90),
        ]);
        assert_eq!(single.len(), 1, "{single:?}");
        assert!(single[0].roi.w < 0.65, "{:?}", single[0].roi);
    }

    #[test]
    fn merge_adjacent_bands_handles_interleaved_left_right_left_boxes() {
        let make = |x: f32, y: f32, w: f32, h: f32, score: f32| DetectedBand {
            roi: Roi::new(x, y, w, h),
            score,
            alignment_hint: alignment_for_center(y + h * 0.5),
            detected_language: None,
            sample_count: 1,
        };
        // 左侧第 1 行 A、稍低的右侧文字 B、左侧第 2 行 C。
        let a = make(0.05, 0.60, 0.35, 0.05, 0.80);
        let b = make(0.55, 0.63, 0.35, 0.05, 0.70);
        let c = make(0.05, 0.66, 0.35, 0.05, 0.90);
        let merged = merge_adjacent_bands(vec![c, b, a]);
        assert_eq!(merged.len(), 2, "A 与 C 应合并、B 保持独立：{merged:?}");
        let left = merged
            .iter()
            .find(|band| band.roi.x < 0.5)
            .expect("左侧合并框应存在");
        assert!((left.roi.x - 0.05).abs() < 1e-6, "{left:?}");
        assert!((left.roi.y - 0.60).abs() < 1e-6, "{left:?}");
        assert!((left.roi.w - 0.35).abs() < 1e-6, "{left:?}");
        assert!((left.roi.h - 0.11).abs() < 1e-6, "{left:?}");
        assert_eq!(left.sample_count, 1);
        assert!((left.score - 0.90).abs() < 1e-6, "{left:?}");
        let right = merged
            .iter()
            .find(|band| band.roi.x > 0.5)
            .expect("右侧独立框应存在");
        assert!((right.roi.x - 0.55).abs() < 1e-6, "{right:?}");
        assert!((right.roi.y - 0.63).abs() < 1e-6, "{right:?}");
        assert!((right.roi.h - 0.05).abs() < 1e-6, "{right:?}");
    }

    #[test]
    fn bottom_right_small_watermark_is_filtered() {
        let watermark = TextBox::new(0.90, 0.94, 0.08, 0.04, 0.99);
        // 单帧入口同样过滤紧贴右下角的极小水印（w < 0.12 && h < 0.06）。
        let single = detect_single_frame_bands(&[watermark]);
        assert!(single.is_empty(), "单帧右下角小水印应被过滤：{single:?}");

        let mut samples = Vec::new();
        for frame in 0..10u64 {
            samples.push((frame * 1000, vec![bottom_box(), watermark]));
        }
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(bands.len(), 1, "只应保留主字幕带：{bands:?}");
        assert!(bands[0].roi.y > 0.60, "{:?}", bands[0].roi);
    }

    #[test]
    fn single_frame_bottom_main_subtitle_is_ordered_first() {
        // 中部道具字置信度更高、顶部也有字幕，但底部主字幕必须排 bands[0]。
        let boxes = vec![
            TextBox::new(0.30, 0.42, 0.40, 0.07, 0.99),
            TextBox::new(0.58, 0.60, 0.25, 0.06, 0.98),
            TextBox::new(0.30, 0.08, 0.40, 0.07, 0.85),
            TextBox::new(0.22, 0.84, 0.56, 0.08, 0.90),
        ];
        let bands = detect_single_frame_bands(&boxes);
        assert_eq!(bands.len(), 4, "{bands:?}");
        let first_cy = bands[0].roi.y + bands[0].roi.h * 0.5;
        assert!(first_cy >= 0.72, "底部主字幕应排在 bands[0]：{bands:?}");
        // 顶部字幕优先于中部其他框。
        let top_cy = bands[1].roi.y + bands[1].roi.h * 0.5;
        assert!(top_cy <= 0.25, "顶部字幕应排第二：{bands:?}");
        // 其余按置信度降序（0.99 的框排在 0.98 的框前）。
        assert!(bands[2].score >= bands[3].score, "{bands:?}");

        // 单帧过高大块（h > 0.16）直接丢弃。
        let giant = TextBox::new(0.20, 0.20, 0.60, 0.20, 0.95);
        assert!(
            detect_single_frame_bands(&[giant]).is_empty(),
            "单帧过高巨框应被丢弃"
        );
    }

    #[test]
    fn bottom_long_subtitle_split_fragments_merge_and_expand_to_full_width() {
        let mut samples = Vec::new();
        for frame in 0..10u64 {
            let boxes = vec![
                TextBox::new(0.08, 0.82, 0.30, 0.08, 0.92),
                TextBox::new(0.55, 0.82, 0.30, 0.08, 0.90),
            ];
            samples.push((frame * 1000, boxes));
        }
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(bands.len(), 1, "{bands:?}");
        let roi = bands[0].roi;
        assert!(roi.w >= 0.76, "长字幕应完整包住而非退化到单碎片：{roi:?}");
        assert!(
            roi.x <= 0.08 && roi.x + roi.w >= 0.85,
            "应包住左右碎片：{roi:?}"
        );
    }

    #[test]
    fn middle_low_frequency_noise_rejected() {
        let mut samples = Vec::new();
        for frame in 0..24u64 {
            let mut boxes = vec![bottom_box()];
            if frame == 5 || frame == 17 {
                boxes.push(TextBox::new(0.35, 0.57, 0.20, 0.04, 0.85));
            }
            samples.push((frame * 1000, boxes));
        }
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(bands.len(), 1, "画面中央偶发杂框应被剔除：{bands:?}");
        let roi = bands[0].roi;
        assert!(roi.y >= 0.70, "只应保留底部主字幕带：{roi:?}");
    }

    #[test]
    fn top_left_split_lyrics_keep_left_edge_and_merge_fragments() {
        let mut samples = Vec::new();
        for frame in 0..24u64 {
            let mut boxes = Vec::new();
            if frame % 8 == 0 {
                boxes.push(TextBox::new(0.01, 0.05, 0.18, 0.045, 0.90));
                boxes.push(TextBox::new(0.25, 0.05, 0.22, 0.045, 0.90));
            }
            samples.push((frame * 1000, boxes));
        }
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(bands.len(), 1, "左上角低频歌词行应保留：{bands:?}");
        let roi = bands[0].roi;
        assert!(roi.x <= 0.02, "左边界不应右漂：{roi:?}");
        assert!(roi.x + roi.w >= 0.47, "应完整包住右侧碎片：{roi:?}");
        assert!(roi.w < 0.65, "不应强行铺满全宽：{roi:?}");

        let single = detect_single_frame_bands(&[
            TextBox::new(0.01, 0.05, 0.18, 0.045, 0.90),
            TextBox::new(0.25, 0.05, 0.22, 0.045, 0.90),
        ]);
        assert_eq!(single.len(), 1, "{single:?}");
        let single_roi = single[0].roi;
        assert!(single_roi.x <= 0.02, "单帧左边界不应右漂：{single_roi:?}");
        assert!(
            single_roi.x + single_roi.w >= 0.47,
            "单帧应包住右侧碎片：{single_roi:?}"
        );
    }

    #[test]
    fn top_left_lyrics_and_top_right_badge_split_clusters_and_keep_left_edge() {
        let mut samples = Vec::new();
        for frame in 0..12u64 {
            // 同一顶部高度：左上角歌词（0.01..0.40）与右上角标（0.84..0.98）。
            let boxes = vec![
                TextBox::new(0.01, 0.06, 0.39, 0.04, 0.92),
                TextBox::new(0.84, 0.06, 0.14, 0.04, 0.90),
            ];
            samples.push((frame * 1000, boxes));
        }
        let opts = AutoRoiOptions {
            max_regions: 4,
            ..Default::default()
        };
        let (bands, _) = cluster_text_boxes(&samples, &opts, 0.0);
        assert_eq!(bands.len(), 2, "左上角歌词与右上角标应独立分簇：{bands:?}");
        let left = bands
            .iter()
            .find(|band| band.roi.x < 0.5)
            .expect("左上角歌词框应存在");
        assert!(left.roi.x <= 0.02, "歌词框左边缘被右移截断：{left:?}");
        assert!(left.roi.w <= 0.48, "歌词框不应被居中拉宽：{left:?}");
        assert!(
            left.roi.x + left.roi.w >= 0.40,
            "歌词框应包住观测右端：{left:?}"
        );
        let right = bands
            .iter()
            .find(|band| band.roi.x > 0.65)
            .expect("右上角标框应存在");
        assert!(
            right.roi.x + right.roi.w >= 0.98,
            "角标框应包住观测右端：{right:?}"
        );
    }

    // -----------------------------------------------------------------------
    // 静止水印 MAD 过滤
    // -----------------------------------------------------------------------

    #[test]
    fn static_watermark_is_demoted_and_dropped_while_moving_subtitle_is_kept() {
        let (width, height) = (100u32, 100u32);
        let mut frames = Vec::new();
        for i in 0..6u8 {
            let mut data = vec![40u8; (width * height) as usize];
            // 顶部静止台标：完全不变。
            for y in 0..20 {
                for x in 10..90 {
                    data[(y * width + x) as usize] = 220;
                }
            }
            // 底部字幕：每帧变化。
            for y in 70..90 {
                for x in 20..80 {
                    data[(y * width + x) as usize] = i.wrapping_mul(30).max(10);
                }
            }
            frames.push(GrayFrame::new(width, height, data));
        }
        let mut bands = vec![
            DetectedBand {
                roi: Roi::new(0.10, 0.0, 0.80, 0.20),
                score: 0.8,
                alignment_hint: SubtitleAlignment::An8,
                detected_language: None,
                sample_count: 6,
            },
            DetectedBand {
                roi: Roi::new(0.20, 0.70, 0.60, 0.20),
                score: 0.8,
                alignment_hint: SubtitleAlignment::An2,
                detected_language: None,
                sample_count: 6,
            },
        ];
        filter_static_watermarks(&mut bands, &frames);
        assert_eq!(bands.len(), 1, "静止台标应被剔除：{bands:?}");
        assert!(bands[0].roi.y > 0.5, "应保留底部动态字幕：{bands:?}");
    }

    // -----------------------------------------------------------------------
    // 两阶段抽样
    // -----------------------------------------------------------------------

    #[test]
    fn two_stage_sampling_refines_when_initial_hits_are_insufficient() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_detect = calls.clone();
        struct TestDetector {
            calls: Arc<AtomicUsize>,
        }
        impl TextDetector for TestDetector {
            fn name(&self) -> &'static str {
                "test"
            }
            fn detect(&self, _rgb: &[u8], _w: u32, _h: u32) -> Result<Vec<TextBox>> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Ok(vec![TextBox::new(0.2, 0.82, 0.6, 0.08, 0.9)])
            }
        }
        let detector = TestDetector {
            calls: calls_detect,
        };
        let opts = AutoRoiOptions {
            initial_samples: 4,
            max_samples: 10,
            ..Default::default()
        };
        let result = run_auto_roi_with_detector(
            100_000,
            &opts,
            &detector,
            |time| {
                let mut frame = dummy_frame(time);
                // 让画面随时间变化，避免被静止水印过滤器误伤。
                frame.rgb.fill((time % 251) as u8);
                Ok(frame)
            },
            |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(
            calls.load(Ordering::Relaxed) > 4,
            "有效命中不足时应进入第二阶段补抽"
        );
        assert!(calls.load(Ordering::Relaxed) <= 10);
        assert!(!result.bands.is_empty());
        assert_eq!(result.backend, "test");
    }

    #[test]
    fn cancellation_returns_cancelled_error() {
        let detector = MockDetector::new(|_| vec![bottom_box()]);
        let cancel = AtomicBool::new(true);
        let err = run_auto_roi_with_detector(
            10_000,
            &AutoRoiOptions::default(),
            &detector,
            |time| Ok(dummy_frame(time)),
            |_, _| {},
            &cancel,
        )
        .unwrap_err();
        assert!(matches!(err, OcrError::Cancelled));
    }

    // -----------------------------------------------------------------------
    // 多框兼容性
    // -----------------------------------------------------------------------

    #[test]
    fn effective_regions_keeps_legacy_single_and_dual_behavior() {
        let primary = Roi::new(0.08, 0.84, 0.84, 0.10);
        let secondary = Roi::new(0.08, 0.04, 0.84, 0.10);
        let cfg = RunConfig {
            roi: Some(primary),
            primary_alignment: SubtitleAlignment::An1,
            primary_wrap: SubtitleWrap::new("(", ")"),
            secondary_roi: Some(secondary),
            secondary_alignment: SubtitleAlignment::An9,
            secondary_wrap: SubtitleWrap::new("【", "】"),
            mode: OcrMode::Zh,
            ..Default::default()
        };
        let regions = cfg.effective_regions();
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].roi, primary);
        assert_eq!(regions[0].alignment, SubtitleAlignment::An1);
        assert_eq!(regions[0].wrap, SubtitleWrap::new("(", ")"));
        assert_eq!(regions[0].mode, Some(OcrMode::Zh));
        assert_eq!(regions[1].roi, secondary);
        assert_eq!(regions[1].alignment, SubtitleAlignment::An9);
        assert_eq!(regions[1].wrap, SubtitleWrap::new("【", "】"));

        let manifest = Manifest::new(
            VideoMeta {
                path: "a.mp4".into(),
                width: 1920,
                height: 1080,
                duration_ms: 1000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            primary,
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            12,
            Vec::new(),
        )
        .with_dual_roi(
            SubtitleAlignment::An1,
            Some(secondary),
            SubtitleAlignment::An9,
        );
        assert_eq!(manifest.effective_regions().len(), 2);
        let single = Manifest::new(
            VideoMeta {
                path: "a.mp4".into(),
                width: 1920,
                height: 1080,
                duration_ms: 1000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            primary,
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            12,
            Vec::new(),
        );
        assert_eq!(single.effective_regions().len(), 1);

        // 显式 regions 优先，且硬上限 6。
        let mut many = cfg.clone();
        many.regions = (1..=7)
            .map(|slot| SubtitleRegionConfig {
                slot,
                roi: Roi::new(0.1, 0.1 * slot as f32, 0.8, 0.05),
                mode: None,
                alignment: SubtitleAlignment::An2,
                wrap: SubtitleWrap::default(),
                anchor: None,
                style_rule: None,
                role: Default::default(),
                name: None,
            })
            .collect();
        assert_eq!(many.effective_regions().len(), 6);
        assert_eq!(many.effective_regions()[0].slot, 1);
    }

    // -----------------------------------------------------------------------
    // 3 框合并导出（真实流水线 + Mock OpenAI 服务）
    // -----------------------------------------------------------------------

    fn write_region_manifest(
        dir: &Path,
        start_ms: u64,
        roi: Roi,
        regions: Vec<SubtitleRegionConfig>,
    ) {
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        let image = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        image.save(dir.join("frames/000001.jpg")).unwrap();
        let store = TaskStore::open(dir).unwrap();
        let mut manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 10_000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            roi,
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            vec![FrameEntry {
                id: 1,
                start_ms,
                end_ms: start_ms + 500,
                image: "frames/000001.jpg".into(),
                source: None,
            }],
        );
        manifest.regions = regions;
        store.save_manifest(&manifest).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn three_regions_merge_into_single_srt() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let root =
            std::env::temp_dir().join(format!("ocr-auto-roi-3-regions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let primary_dir = root.clone();
        let secondary_dir = root.join("secondary");
        let third_dir = root.join("region_3");
        let regions = vec![
            SubtitleRegionConfig {
                slot: 1,
                roi: Roi::new(0.08, 0.84, 0.84, 0.10),
                mode: Some(OcrMode::Bilingual),
                alignment: SubtitleAlignment::An2,
                wrap: SubtitleWrap::default(),
                anchor: None,
                style_rule: None,
                role: Default::default(),
                name: None,
            },
            SubtitleRegionConfig {
                slot: 2,
                roi: Roi::new(0.08, 0.04, 0.84, 0.10),
                mode: Some(OcrMode::Bilingual),
                alignment: SubtitleAlignment::An8,
                wrap: SubtitleWrap::new("(", ")"),
                anchor: None,
                style_rule: None,
                role: Default::default(),
                name: None,
            },
            SubtitleRegionConfig {
                slot: 3,
                roi: Roi::new(0.10, 0.44, 0.80, 0.10),
                mode: Some(OcrMode::Bilingual),
                alignment: SubtitleAlignment::An5,
                wrap: SubtitleWrap::default(),
                anchor: None,
                style_rule: None,
                role: Default::default(),
                name: None,
            },
        ];
        write_region_manifest(&primary_dir, 1000, regions[0].roi, regions.clone());
        write_region_manifest(&secondary_dir, 2000, regions[1].roi, Vec::new());
        write_region_manifest(&third_dir, 3000, regions[2].roi, Vec::new());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let headers_end = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..headers_end]).to_string();
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    while buf.len() < headers_end + len {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let content = serde_json::json!({
                        "items": [{ "id": 1, "zh": "识别", "en": "line" }]
                    })
                    .to_string();
                    let payload = serde_json::json!({
                        "choices": [{ "message": { "role": "assistant", "content": content } }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        let cfg = RunConfig {
            regions,
            resume_dir: Some(root.clone()),
            output: Some(root.join("out.srt")),
            api: ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 2,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let report = crate::pipeline::run(&cfg).await.expect("三框流水线应成功");
        server.abort();
        assert_eq!(report.batches_total, 3);
        assert_eq!(report.batches_run, 3);
        assert_eq!(report.segments_exported, 3);

        let srt = std::fs::read_to_string(root.join("out.srt")).unwrap();
        assert_eq!(srt.matches(" --> ").count(), 3, "{srt}");
        assert!(srt.contains("{\\an8}(识别)"), "副框包装与对齐应保留：{srt}");
        assert!(srt.contains("{\\an5}识别"), "第三框对齐应保留：{srt}");
        assert!(
            srt.find("00:00:03,000").unwrap() > srt.find("00:00:02,000").unwrap(),
            "三框条目应按时间轴排序：{srt}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // -----------------------------------------------------------------------
    // 语种分类过滤（全片 + 单帧 Mock + 真实剧集帧）
    // -----------------------------------------------------------------------

    type MockClassifierFn = Box<dyn Fn(&TextBox) -> Result<LineScript> + Send + Sync>;

    struct MockLineClassifier {
        handler: MockClassifierFn,
        calls: Arc<AtomicUsize>,
    }

    impl MockLineClassifier {
        fn new(handler: impl Fn(&TextBox) -> Result<LineScript> + Send + Sync + 'static) -> Self {
            Self {
                handler: Box::new(handler),
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl TextLineClassifier for MockLineClassifier {
        fn classify_line(
            &self,
            _rgb: &[u8],
            _width: u32,
            _height: u32,
            box_norm: &TextBox,
        ) -> Result<crate::lang_classifier::LineScriptResult> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let script = (self.handler)(box_norm)?;
            Ok(crate::lang_classifier::LineScriptResult {
                script,
                confidence: 0.94,
                decoded_text: String::new(),
                zh_count: usize::from(script == LineScript::Zh) * 4,
                zh_mean_conf: if script == LineScript::Zh { 0.94 } else { 0.0 },
                en_count: usize::from(script == LineScript::En) * 4,
                en_mean_conf: if script == LineScript::En { 0.94 } else { 0.0 },
                digit_punct_count: 0,
            })
        }
    }

    fn bilingual_layout_boxes() -> Vec<TextBox> {
        vec![
            // 顶部韩文标题
            TextBox::new(0.28, 0.06, 0.44, 0.05, 0.91),
            // 底部中韩双语：上行中文 y=0.85..0.90，下行韩文 y=0.91..0.95
            TextBox::new(0.22, 0.85, 0.56, 0.05, 0.95),
            TextBox::new(0.24, 0.91, 0.52, 0.04, 0.93),
        ]
    }

    fn classify_bilingual_layout(b: &TextBox) -> Result<LineScript> {
        let cy = b.y + b.h * 0.5;
        if cy < 0.20 {
            Ok(LineScript::Foreign)
        } else if cy < 0.905 {
            Ok(LineScript::Zh)
        } else {
            Ok(LineScript::Foreign)
        }
    }

    #[test]
    fn merge_detected_language_keeps_same_takes_some_clears_mixed() {
        let make = |y: f32, lang: Option<&str>| DetectedBand {
            roi: Roi::new(0.20, y, 0.60, 0.05),
            score: 0.90,
            alignment_hint: SubtitleAlignment::An2,
            detected_language: lang.map(str::to_string),
            sample_count: 4,
        };

        let same = merge_adjacent_bands(vec![make(0.84, Some("zh")), make(0.90, Some("zh"))]);
        assert_eq!(same.len(), 1);
        assert_eq!(same[0].detected_language.as_deref(), Some("zh"));

        let one_none = merge_adjacent_bands(vec![make(0.84, None), make(0.90, Some("foreign"))]);
        assert_eq!(one_none.len(), 1);
        assert_eq!(one_none[0].detected_language.as_deref(), Some("foreign"));

        let mixed = merge_adjacent_bands(vec![make(0.84, Some("zh")), make(0.90, Some("foreign"))]);
        assert_eq!(mixed.len(), 1);
        assert_eq!(mixed[0].detected_language, None);
    }

    #[test]
    fn full_video_mode_filters_single_line_bands_before_merge() {
        let detector = MockDetector::new(|_| bilingual_layout_boxes());
        let classifier = MockLineClassifier::new(classify_bilingual_layout);
        let cancel = AtomicBool::new(false);

        let run_for_mode = |mode: OcrMode| {
            let opts = AutoRoiOptions {
                initial_samples: 10,
                max_samples: 10,
                mode,
                ..Default::default()
            };
            run_auto_roi_with_detector_and_classifier(
                20_000,
                &opts,
                &detector,
                Some(&classifier),
                |time| {
                    let mut frame = dummy_frame(time);
                    frame.rgb.fill(((time / 100) % 251) as u8);
                    Ok(frame)
                },
                |_, _| {},
                &cancel,
            )
            .unwrap()
        };

        // Auto & Bilingual：顶部韩文标题 + 底部双语合并整框（混合语种置 None）
        for mode in [OcrMode::Auto, OcrMode::Bilingual] {
            let res = run_for_mode(mode);
            assert_eq!(
                res.bands.len(),
                2,
                "{mode:?} 应保留顶+底两带：{:?}",
                res.bands
            );
            let bottom = &res.bands[0];
            assert!(
                bottom.roi.y <= 0.85 && bottom.roi.y + bottom.roi.h >= 0.94,
                "{mode:?} 底部双语应合并为完整框：{bottom:?}"
            );
            assert_eq!(
                bottom.detected_language, None,
                "{mode:?} 中+外混合合并框 detected_language 应为 None"
            );
            assert_eq!(
                res.bands[1].detected_language.as_deref(),
                Some("foreign"),
                "{mode:?} 顶部韩文应标注 foreign"
            );
        }

        // Zh：仅保留底部中文行（下沿不覆盖韩文 y=0.91..0.95），顶部韩文被过滤
        let zh_res = run_for_mode(OcrMode::Zh);
        assert_eq!(zh_res.bands.len(), 1, "Zh 仅保留中文带：{:?}", zh_res.bands);
        let zh_band = &zh_res.bands[0];
        assert_eq!(zh_band.detected_language.as_deref(), Some("zh"));
        assert!(
            zh_band.roi.y + zh_band.roi.h < 0.925,
            "Zh 模式框底不应延伸覆盖韩文行：{:?}",
            zh_band.roi
        );
        for sample in &zh_res.samples {
            for b in &sample.boxes {
                if let Some(idx) = b.band_index {
                    assert!(idx < zh_res.bands.len());
                }
            }
        }

        // En：仅保留顶部韩文 + 底部韩文，中文行被过滤
        let en_res = run_for_mode(OcrMode::En);
        assert_eq!(
            en_res.bands.len(),
            2,
            "En 应保留顶+底两条韩文带：{:?}",
            en_res.bands
        );
        assert!(
            en_res.bands[0].roi.y > 0.89,
            "底部应仅剩韩文行：{:?}",
            en_res.bands[0]
        );
        assert!(
            en_res.bands[1].roi.y < 0.20,
            "顶部应为韩文行：{:?}",
            en_res.bands[1]
        );
        assert!(en_res
            .bands
            .iter()
            .all(|b| b.detected_language.as_deref() == Some("foreign")));
    }

    #[test]
    fn full_video_classifier_caps_k_and_falls_back_on_crop_errors() {
        // 12 帧仅 1 条中文带：每带至多抽 K=5 帧（不同帧优先），且部分/全部报错不崩不误杀。
        let samples: Vec<(u64, Vec<TextBox>)> = (0..12u64)
            .map(|i| (i * 1000, vec![TextBox::new(0.20, 0.85, 0.60, 0.05, 0.92)]))
            .collect();
        let frames: Vec<AutoRoiFrame> = (0..12u64).map(|i| dummy_frame(i * 1000)).collect();
        let opts = AutoRoiOptions {
            mode: OcrMode::Zh,
            ..Default::default()
        };

        let partial_fail_calls = Arc::new(AtomicUsize::new(0));
        let partial_counter = partial_fail_calls.clone();
        let partial_clf = MockLineClassifier::new(move |_| {
            let n = partial_counter.fetch_add(1, Ordering::Relaxed);
            if n == 0 {
                Err(OcrError::Parse("mock crop fail".into()))
            } else {
                Ok(LineScript::Zh)
            }
        });
        let (bands, _) = cluster_text_boxes_with_classifier(
            &samples,
            Some(&frames),
            &opts,
            0.0,
            Some(&partial_clf),
        );
        assert_eq!(partial_fail_calls.load(Ordering::Relaxed), 5);
        assert_eq!(bands.len(), 1);
        assert_eq!(bands[0].detected_language.as_deref(), Some("zh"));

        let all_fail_clf = MockLineClassifier::new(|_| Err(OcrError::Parse("all fail".into())));
        let (fallback_bands, _) = cluster_text_boxes_with_classifier(
            &samples,
            Some(&frames),
            &opts,
            0.0,
            Some(&all_fail_clf),
        );
        assert_eq!(fallback_bands.len(), 1, "全部 crop 分类失败应保守保留");
        assert_eq!(fallback_bands[0].detected_language, None);
    }

    #[test]
    fn single_frame_mode_filters_before_merge_with_mock_classifier() {
        let boxes = bilingual_layout_boxes();
        let rgb = vec![0u8; 64 * 36 * 3];
        let clf = MockLineClassifier::new(classify_bilingual_layout);

        for mode in [OcrMode::Auto, OcrMode::Bilingual] {
            let bands = detect_single_frame_bands_with_mode(&boxes, &rgb, 64, 36, mode, &clf);
            assert_eq!(bands.len(), 2, "{mode:?} 应合并为底双语+顶标题：{bands:?}");
            assert!(
                bands[0].roi.y <= 0.85 && bands[0].roi.y + bands[0].roi.h >= 0.94,
                "{mode:?} 底部应合并两行：{:?}",
                bands[0].roi
            );
            assert_eq!(bands[0].detected_language, None);
            assert_eq!(bands[1].detected_language.as_deref(), Some("foreign"));
        }

        let zh_bands = detect_single_frame_bands_with_mode(&boxes, &rgb, 64, 36, OcrMode::Zh, &clf);
        assert_eq!(zh_bands.len(), 1, "Zh 仅保留中文行：{zh_bands:?}");
        assert_eq!(zh_bands[0].detected_language.as_deref(), Some("zh"));
        assert!(
            zh_bands[0].roi.y + zh_bands[0].roi.h <= 0.915,
            "Zh 框底不应覆盖韩文行：{:?}",
            zh_bands[0].roi
        );

        let en_bands = detect_single_frame_bands_with_mode(&boxes, &rgb, 64, 36, OcrMode::En, &clf);
        assert_eq!(en_bands.len(), 2, "En 仅保留韩文两行：{en_bands:?}");
        assert!(
            en_bands[0].roi.y > 0.89,
            "底部应为韩文行：{:?}",
            en_bands[0]
        );
        assert!(
            en_bands[1].roi.y < 0.20,
            "顶部应为韩文行：{:?}",
            en_bands[1]
        );
        assert!(en_bands
            .iter()
            .all(|b| b.detected_language.as_deref() == Some("foreign")));
    }

    #[test]
    fn real_samples_single_frame_mode_filtering() {
        let samples_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/spikes/2026-12-14-auto-roi-spike0/samples");
        if !samples_dir.exists() {
            eprintln!("跳过真实样本单帧测试：目录不存在 {}", samples_dir.display());
            return;
        }

        let detector = crate::text_detector::TractTextDetector::global();
        let classifier = TractLineClassifier::global().expect("语种分类器应成功加载");

        // 1. video3_ko2.png
        let v3_img = image::open(samples_dir.join("video3_ko2.png"))
            .expect("video3_ko2.png 解码")
            .to_rgb8();
        let (v3_w, v3_h) = (v3_img.width(), v3_img.height());
        let v3_boxes = detector
            .detect_high_res(v3_img.as_raw(), v3_w, v3_h)
            .expect("video3_ko2 检测");

        let v3_zh = detect_single_frame_bands_with_mode(
            &v3_boxes,
            v3_img.as_raw(),
            v3_w,
            v3_h,
            OcrMode::Zh,
            classifier,
        );
        eprintln!("=== video3_ko2 Zh bands={} ===", v3_zh.len());
        for (i, b) in v3_zh.iter().enumerate() {
            eprintln!(
                "  [{i}] roi=({:.4},{:.4},{:.4},{:.4}) bottom={:.4} lang={:?}",
                b.roi.x,
                b.roi.y,
                b.roi.w,
                b.roi.h,
                b.roi.y + b.roi.h,
                b.detected_language
            );
        }
        assert_eq!(
            v3_zh.len(),
            2,
            "video3_ko2 Zh 应仅剩顶部与底部中文：{v3_zh:?}"
        );
        assert!(v3_zh
            .iter()
            .all(|b| b.detected_language.as_deref() == Some("zh")));
        let v3_zh_bot = &v3_zh[0];
        let v3_zh_top = &v3_zh[1];
        assert!(v3_zh_bot.roi.y > 0.80, "底部中文框位置异常：{v3_zh_bot:?}");
        assert!(
            v3_zh_bot.roi.y + v3_zh_bot.roi.h < 0.96,
            "底部中文框下沿不应包入韩文行：{v3_zh_bot:?}"
        );
        assert!(v3_zh_top.roi.y < 0.10, "顶部中文框位置异常：{v3_zh_top:?}");

        let v3_en = detect_single_frame_bands_with_mode(
            &v3_boxes,
            v3_img.as_raw(),
            v3_w,
            v3_h,
            OcrMode::En,
            classifier,
        );
        eprintln!("=== video3_ko2 En bands={} ===", v3_en.len());
        for (i, b) in v3_en.iter().enumerate() {
            eprintln!(
                "  [{i}] roi=({:.4},{:.4},{:.4},{:.4}) bottom={:.4} lang={:?}",
                b.roi.x,
                b.roi.y,
                b.roi.w,
                b.roi.h,
                b.roi.y + b.roi.h,
                b.detected_language
            );
        }
        assert!(!v3_en.is_empty(), "video3_ko2 En 应保留韩文区域");
        assert!(
            v3_en
                .iter()
                .all(|b| b.detected_language.as_deref() == Some("foreign")),
            "video3_ko2 En 应全为韩文/外文：{v3_en:?}"
        );
        assert!(
            v3_en.iter().all(|b| b.roi.y > 0.15),
            "video3_ko2 En 应过滤顶部中文：{v3_en:?}"
        );
        assert!(
            v3_en.iter().any(|b| b.roi.y > 0.90),
            "video3_ko2 En 应保留底部韩文：{v3_en:?}"
        );

        // 2. video2_ko.png
        let v2_img = image::open(samples_dir.join("video2_ko.png"))
            .expect("video2_ko.png 解码")
            .to_rgb8();
        let (v2_w, v2_h) = (v2_img.width(), v2_img.height());
        let v2_boxes = detector
            .detect_high_res(v2_img.as_raw(), v2_w, v2_h)
            .expect("video2_ko 检测");

        let v2_zh = detect_single_frame_bands_with_mode(
            &v2_boxes,
            v2_img.as_raw(),
            v2_w,
            v2_h,
            OcrMode::Zh,
            classifier,
        );
        eprintln!("=== video2_ko Zh bands={} ===", v2_zh.len());
        for (i, b) in v2_zh.iter().enumerate() {
            eprintln!(
                "  [{i}] roi=({:.4},{:.4},{:.4},{:.4}) bottom={:.4} lang={:?}",
                b.roi.x,
                b.roi.y,
                b.roi.w,
                b.roi.h,
                b.roi.y + b.roi.h,
                b.detected_language
            );
        }
        assert!(!v2_zh.is_empty(), "video2_ko Zh 应保留中文主字幕");
        assert!(
            v2_zh
                .iter()
                .all(|b| b.detected_language.as_deref() == Some("zh")),
            "video2_ko Zh 应全为中文：{v2_zh:?}"
        );
        let v2_zh_bot = &v2_zh[0];
        assert!(v2_zh_bot.roi.y > 0.82, "底部应为中文主字幕：{v2_zh_bot:?}");
        assert!(
            v2_zh_bot.roi.y + v2_zh_bot.roi.h < 0.96,
            "底部中文框下沿不应包入韩文副字幕：{v2_zh_bot:?}"
        );
        assert!(
            v2_zh
                .iter()
                .all(|b| !(b.roi.x > 0.80 && b.roi.y > 0.70 && b.roi.y < 0.85)),
            "英文书脊 PHILOSOPHY 应被过滤：{v2_zh:?}"
        );
    }

    // -----------------------------------------------------------------------
    // 工字锚点行探测 / 双语独立分层 / 手动框收紧 / VAD 引导分析
    // -----------------------------------------------------------------------

    #[test]
    fn probe_anchor_line_box_chains_word_gap_and_blocks_far_watermark() {
        let anchor = SubtitleAnchorLine {
            cx: 0.5,
            cy: 0.90,
            height: 0.06,
            ..Default::default()
        };
        let left = TextBox::new(0.25, 0.87, 0.20, 0.06, 0.95);
        let right = TextBox::new(0.498, 0.87, 0.20, 0.06, 0.93);
        let watermark = TextBox::new(0.88, 0.87, 0.08, 0.06, 0.99);

        let res = probe_anchor_line_box(&anchor, &[left, right, watermark])
            .expect("应探测到字幕行并合并词间空格两侧");
        assert_eq!(
            res.matched_boxes.len(),
            2,
            "远处角标不应并入：{:?}",
            res.matched_boxes
        );
        assert!(res.matched_boxes.iter().all(|b| b.x < 0.80));
        assert!(res.dedup_roi.x <= 0.25 && res.dedup_roi.x + res.dedup_roi.w >= 0.698);
        assert!(res.ocr_roi.x < 0.25 && res.ocr_roi.x + res.ocr_roi.w > 0.698);
        res.dedup_roi.validate().unwrap();
        res.ocr_roi.validate().unwrap();
    }

    #[test]
    fn probe_anchor_line_box_symmetric_fill_for_centered_line() {
        let anchor = SubtitleAnchorLine {
            cx: 0.5,
            cy: 0.90,
            height: 0.08,
            vlm_safe_roi: None,
            ..Default::default()
        };
        // 仅左半句被检出（[0.22, 0.50]），右侧 2 字漏检。
        let left = TextBox::new(0.22, 0.86, 0.28, 0.08, 0.92);
        let res = probe_anchor_line_box(&anchor, &[left]).expect("应探测到居中行");

        // half_w = 0.28 → 对称到 [0.22, 0.78]，再向两侧扩 1.5h = 0.12 → [0.10, 0.90]。
        assert!(res.ocr_roi.x <= 0.10 + 1e-4, "{:?}", res.ocr_roi);
        assert!(
            res.ocr_roi.x + res.ocr_roi.w >= 0.90 - 1e-4,
            "{:?}",
            res.ocr_roi
        );
        let missing_right = TextBox::new(0.56, 0.86, 0.16, 0.08, 0.90);
        assert!(
            res.ocr_roi.x <= missing_right.x,
            "应覆盖漏检右侧首字：{:?}",
            res.ocr_roi
        );
        assert!(
            res.ocr_roi.x + res.ocr_roi.w >= missing_right.x + missing_right.w - 1e-6,
            "应覆盖漏检右侧末字：{:?}",
            res.ocr_roi
        );
        assert!(res.dedup_roi.w < res.ocr_roi.w);
        res.ocr_roi.validate().unwrap();
    }

    #[test]
    fn probe_anchor_line_box_respects_vlm_safe_band_when_configured() {
        let safe = Roi::new(0.05, 0.80, 0.90, 0.12);
        let anchor = SubtitleAnchorLine {
            cx: 0.5,
            cy: 0.90,
            height: 0.06,
            vlm_safe_roi: Some(safe),
            ..Default::default()
        };
        let short = TextBox::new(0.40, 0.87, 0.20, 0.06, 0.95);
        let res = probe_anchor_line_box(&anchor, &[short]).expect("应探测到短句");
        assert!(
            res.dedup_roi.x > 0.30 && res.dedup_roi.x + res.dedup_roi.w < 0.70,
            "去重紧贴框应保持短句宽度：{:?}",
            res.dedup_roi
        );
        assert!(res.ocr_roi.x <= safe.x + 1e-6, "{:?}", res.ocr_roi);
        assert!(
            res.ocr_roi.x + res.ocr_roi.w >= safe.x + safe.w - 1e-6,
            "送模框不得窄于全片安全宽带：{:?}",
            res.ocr_roi
        );
        assert!(res.ocr_roi.y <= safe.y + 1e-6);
        assert!(res.ocr_roi.y + res.ocr_roi.h >= safe.y + safe.h - 1e-6);
        assert!(res.ocr_roi.w >= safe.w - 1e-6);
        res.ocr_roi.validate().unwrap();
    }

    #[test]
    fn probe_anchor_line_box_rejects_only_far_corner_watermark() {
        let anchor = SubtitleAnchorLine {
            cx: 0.5,
            cy: 0.90,
            height: 0.06,
            ..Default::default()
        };
        let far_watermark = TextBox::new(0.92, 0.87, 0.06, 0.06, 0.99);
        assert!(
            probe_anchor_line_box(&anchor, &[far_watermark]).is_none(),
            "仅远处角落水印时不应误选为字幕种子"
        );
    }

    #[test]
    fn probe_anchor_line_box_keeps_nested_overlapping_boxes_via_components() {
        let anchor = SubtitleAnchorLine {
            cx: 0.55,
            cy: 0.90,
            height: 0.06,
            ..Default::default()
        };
        let wide = TextBox::new(0.20, 0.87, 0.38, 0.06, 0.95);
        let nested = TextBox::new(0.30, 0.87, 0.02, 0.06, 0.90);
        let right = TextBox::new(0.50, 0.87, 0.10, 0.06, 0.93);
        // 乱序输入；旧单向扫描会停在窄框处漏掉最左侧宽框。
        let res = probe_anchor_line_box(&anchor, &[right, nested, wide])
            .expect("应保留同一连通分量内的全部重叠/嵌套框");
        assert_eq!(res.matched_boxes.len(), 3, "{:?}", res.matched_boxes);
        assert!(
            res.matched_boxes
                .iter()
                .any(|b| (b.x - 0.20).abs() < 1e-6 && (b.w - 0.38).abs() < 1e-6),
            "不得漏掉 [0.20, 0.58] 宽框：{:?}",
            res.matched_boxes
        );
        assert!(res.dedup_roi.x <= 0.20 + 1e-6, "{:?}", res.dedup_roi);
        assert!(
            f64::from(res.dedup_roi.x) + f64::from(res.dedup_roi.w) >= 0.60,
            "{:?}",
            res.dedup_roi
        );
        res.dedup_roi.validate().unwrap();
    }

    #[test]
    fn probe_anchor_line_box_union_covering_never_narrows_vlm_safe_roi() {
        let safe = Roi::new(0.25, 0.80, 0.5 + (2.0_f32).powi(-24), 0.12);
        safe.validate().unwrap();
        let anchor = SubtitleAnchorLine {
            cx: 0.5,
            cy: 0.90,
            height: 0.06,
            vlm_safe_roi: Some(safe),
            ..Default::default()
        };
        // 紧贴框左缘 = 0.125 + 2^-25，右缘 0.625 + 2^-25 落在安全带内。
        let tight = TextBox::new(0.125 + (2.0_f32).powi(-25), 0.87, 0.5, 0.06, 0.95);
        let res = probe_anchor_line_box(&anchor, &[tight]).expect("应探测到短句");

        let safe_right = 0.75 + (2.0_f64).powi(-24);
        let merged_right = f64::from(res.ocr_roi.x) + f64::from(res.ocr_roi.w);
        assert!(
            f64::from(res.ocr_roi.x) <= f64::from(safe.x),
            "合并后左缘不得窄于安全带：{:?}",
            res.ocr_roi
        );
        assert!(
            merged_right >= safe_right,
            "合并后右缘 {} 必须覆盖安全带右缘 {}：{:?}",
            merged_right,
            safe_right,
            res.ocr_roi
        );
        assert!(merged_right <= 1.0, "{:?}", res.ocr_roi);
        res.ocr_roi.validate().unwrap();
    }

    #[test]
    fn probe_anchor_line_box_clamps_safe_band_endpoints_to_valid_frame() {
        // safe.w = 0.25 的下一个 f32：f64 端点 x+w = 1.0 + 2^-25 越出 [0, 1]。
        let safe = Roi::new(0.75, 0.84, f32::from_bits(0.25_f32.to_bits() + 1), 0.12);
        safe.validate().unwrap();
        let anchor = SubtitleAnchorLine {
            cx: 0.80,
            cy: 0.90,
            height: 0.06,
            vlm_safe_roi: Some(safe),
            ..Default::default()
        };
        let tight = TextBox::new(0.79, 0.87, 0.02, 0.06, 0.95);
        let res = probe_anchor_line_box(&anchor, &[tight]).expect("应探测到短句");
        res.ocr_roi.validate().unwrap();
        let left = f64::from(res.ocr_roi.x);
        let right = left + f64::from(res.ocr_roi.w);
        assert!(left <= 0.75, "应覆盖有效安全带左缘 0.75：{:?}", res.ocr_roi);
        assert!(
            right == 1.0,
            "应完整覆盖 [0.75, 1.0] 且不越界，实际 right={right}：{:?}",
            res.ocr_roi
        );
    }

    #[test]
    fn probe_anchor_lines_in_frame_assigns_bilingual_rows_without_cross_talk() {
        let top_anchor = SubtitleAnchorLine {
            id: 1,
            cx: 0.5,
            cy: 0.90,
            height: 0.06,
            ..Default::default()
        };
        let bottom_anchor = SubtitleAnchorLine {
            id: 2,
            cx: 0.5,
            cy: 0.94,
            height: 0.06,
            ..Default::default()
        };
        let top_box = TextBox::new(0.25, 0.87, 0.50, 0.06, 0.95);
        let bottom_box = TextBox::new(0.20, 0.91, 0.60, 0.06, 0.94);

        let results =
            probe_anchor_lines_in_frame(&[top_anchor, bottom_anchor], &[bottom_box, top_box]);
        assert_eq!(results.len(), 2);
        let top = results[0].as_ref().expect("上行应命中");
        let bottom = results[1].as_ref().expect("下行应命中");
        assert_eq!(top.matched_boxes, vec![top_box], "{:?}", top.matched_boxes);
        assert_eq!(
            bottom.matched_boxes,
            vec![bottom_box],
            "{:?}",
            bottom.matched_boxes
        );
        assert!(top.dedup_roi.y <= 0.87 + 1e-6, "{:?}", top.dedup_roi);
        assert!(
            f64::from(top.dedup_roi.y) + f64::from(top.dedup_roi.h) <= 0.93 + 1e-5,
            "上行去重框不应串入下行：{:?}",
            top.dedup_roi
        );
        assert!(
            bottom.dedup_roi.y >= 0.91 - 1e-6,
            "下行去重框不应串入上行：{:?}",
            bottom.dedup_roi
        );
        top.dedup_roi.validate().unwrap();
        bottom.dedup_roi.validate().unwrap();
    }

    #[test]
    fn probe_anchor_lines_in_frame_assigns_overlapping_same_height_boxes_before_merge() {
        let top_anchor = SubtitleAnchorLine {
            id: 1,
            cx: 0.5,
            cy: 0.90,
            height: 0.06,
            ..Default::default()
        };
        let bottom_anchor = SubtitleAnchorLine {
            id: 2,
            cx: 0.5,
            cy: 0.93,
            height: 0.06,
            ..Default::default()
        };
        // 两框横向重叠、高度均为 0.06，中心分别位于 0.90 / 0.93：
        // 旧预合并逻辑会先把它们并成 1 个框，导致其中一个锚点丢失归属。
        let top_box = TextBox::new(0.20, 0.87, 0.50, 0.06, 0.95);
        let bottom_box = TextBox::new(0.24, 0.90, 0.50, 0.06, 0.94);

        let results =
            probe_anchor_lines_in_frame(&[top_anchor, bottom_anchor], &[bottom_box, top_box]);
        assert_eq!(results.len(), 2);
        let top = results[0]
            .as_ref()
            .expect("上行锚点应独占命中 cy=0.90 的框");
        let bottom = results[1]
            .as_ref()
            .expect("下行锚点应独占命中 cy=0.93 的框");
        assert_eq!(top.matched_boxes, vec![top_box], "{:?}", top.matched_boxes);
        assert_eq!(
            bottom.matched_boxes,
            vec![bottom_box],
            "{:?}",
            bottom.matched_boxes
        );
        top.dedup_roi.validate().unwrap();
        bottom.dedup_roi.validate().unwrap();
    }

    fn bilingual_anchor_samples() -> Vec<Vec<TextBox>> {
        (0..12)
            .map(|_| {
                vec![
                    // 上行中文行：cy=0.903, h=0.063
                    TextBox::new(0.20, 0.8715, 0.60, 0.063, 0.95),
                    // 下行韩文行：cy=0.956, h=0.052
                    TextBox::new(0.24, 0.930, 0.52, 0.052, 0.93),
                ]
            })
            .collect()
    }

    #[test]
    fn build_anchor_lines_from_samples_keeps_bilingual_lines_independent() {
        let samples = bilingual_anchor_samples();
        let lines = build_anchor_lines_from_samples(
            &samples,
            OcrMode::Bilingual,
            AnchorLanguageHints::None,
        );
        assert_eq!(lines.len(), 2, "底部双语两行应独立成 2 条锚点：{lines:?}");
        assert_eq!(lines.iter().map(|l| l.id).collect::<Vec<_>>(), vec![1, 2]);
        assert!((lines[0].cy - 0.903).abs() < 1e-4, "{:?}", lines[0]);
        assert!((lines[0].height - 0.063).abs() < 1e-4, "{:?}", lines[0]);
        assert!((lines[1].cy - 0.956).abs() < 1e-4, "{:?}", lines[1]);
        assert!((lines[1].height - 0.052).abs() < 1e-4, "{:?}", lines[1]);
        assert!(lines[0].cy < lines[1].cy, "应按 Y 从上到下编号");
        for line in &lines {
            let safe = line.vlm_safe_roi.expect("每行应附带 vlm_safe_roi");
            safe.validate().unwrap();
            assert!(safe.x >= 0.0 && safe.x + safe.w <= 1.0, "{safe:?}");
            assert!(safe.y >= 0.0 && safe.y + safe.h <= 1.0, "{safe:?}");
            assert!(safe.w > 0.60, "安全框应含左右 1.0*height 留白：{safe:?}");
        }

        // 提供逐行语种提示时按模式过滤并重新连续编号。
        let languages = vec![Some("zh".to_string()), Some("foreign".to_string())];
        let zh_lines = build_anchor_lines_from_samples(
            &samples,
            OcrMode::Zh,
            AnchorLanguageHints::PerLine(&languages),
        );
        assert_eq!(zh_lines.len(), 1, "{zh_lines:?}");
        assert_eq!(zh_lines[0].id, 1);
        assert_eq!(zh_lines[0].language.as_deref(), Some("zh"));
        let en_lines = build_anchor_lines_from_samples(
            &samples,
            OcrMode::En,
            AnchorLanguageHints::PerLine(&languages),
        );
        assert_eq!(en_lines.len(), 1, "{en_lines:?}");
        assert_eq!(en_lines[0].language.as_deref(), Some("foreign"));
        assert!((en_lines[0].cy - 0.956).abs() < 1e-4);
    }

    #[test]
    fn tighten_roi_to_anchor_lines_splits_bilingual_and_drops_outside_noise() {
        let samples: Vec<Vec<TextBox>> = (0..10)
            .map(|_| {
                vec![
                    TextBox::new(0.20, 0.8715, 0.60, 0.063, 0.95),
                    TextBox::new(0.24, 0.930, 0.52, 0.052, 0.93),
                    // 手动粗框外的顶部标题/角标干扰。
                    TextBox::new(0.30, 0.06, 0.40, 0.05, 0.99),
                ]
            })
            .collect();
        let manual = Roi::new(0.10, 0.84, 0.80, 0.16);
        let lines = tighten_roi_to_anchor_lines(&manual, &samples).unwrap();
        assert_eq!(lines.len(), 2, "双语两行应拆成 2 条独立锚点：{lines:?}");
        assert_eq!(lines.iter().map(|l| l.id).collect::<Vec<_>>(), vec![1, 2]);
        assert!(
            lines.iter().all(|l| l.cy >= 0.84),
            "粗框外标题应被丢弃：{lines:?}"
        );
        assert!(lines.iter().all(|l| l.vlm_safe_roi.is_some()));
        for line in &lines {
            line.validate().unwrap();
        }

        let invalid = Roi::new(0.50, 0.50, 0.60, 0.20);
        assert!(tighten_roi_to_anchor_lines(&invalid, &samples).is_err());
    }

    struct VadColorProbeDetector {
        seen: Arc<Mutex<Vec<(u8, u8, u8)>>>,
    }

    impl TextDetector for VadColorProbeDetector {
        fn name(&self) -> &'static str {
            "vad-color-probe"
        }

        fn detect(&self, rgb: &[u8], width: u32, height: u32) -> Result<Vec<TextBox>> {
            let (w, h) = (width as usize, height as usize);
            let idx = ((h / 2) * w + (w / 2)) * 3;
            let px = (rgb[idx], rgb[idx + 1], rgb[idx + 2]);
            self.seen.lock().unwrap().push(px);
            let is_red = px.0 >= 180 && px.1 <= 80 && px.2 <= 80;
            let is_blue = px.2 >= 180 && px.0 <= 80 && px.1 <= 80;
            if is_red || is_blue {
                Ok(vec![TextBox::new(0.25, 0.86, 0.50, 0.07, 0.95)])
            } else {
                Ok(Vec::new())
            }
        }
    }

    #[test]
    fn analyze_subtitle_anchor_lines_with_vad_guidance_samples_speech_segments() {
        let Ok(tools) = FfmpegTools::detect() else {
            eprintln!("跳过 VAD 引导锚点分析测试：本机未安装 ffmpeg");
            return;
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root =
            std::env::temp_dir().join(format!("ocr-vad-anchor-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let video = root.join("vad_anchor.mp4");
        // 4 秒视频：0-1s 黑、1-2s 红、2-3s 蓝、3-4s 黑；人声段只取红/蓝内部。
        let output = tools
            .command(&tools.ffmpeg)
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x36:r=10:d=1",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x36:r=10:d=1",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x36:r=10:d=1",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x36:r=10:d=1",
                "-filter_complex",
                "[0:v][1:v][2:v][3:v]concat=n=4:v=1:a=0,format=yuv420p[v]",
                "-map",
                "[v]",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                "16",
            ])
            .arg(&video)
            .output()
            .expect("启动 ffmpeg 生成 VAD 测试视频");
        if !output.status.success() {
            let _ = std::fs::remove_dir_all(&root);
            panic!(
                "ffmpeg 生成 VAD 测试视频失败：{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let meta = ffmpeg::probe_video(&tools, &video).expect("探测测试视频元数据");
        let segments = vec![
            SpeechSegment {
                start_ms: 1_200,
                end_ms: 1_700,
            },
            SpeechSegment {
                start_ms: 2_300,
                end_ms: 2_700,
            },
        ];
        let seen = Arc::new(Mutex::new(Vec::new()));
        let detector = VadColorProbeDetector {
            seen: Arc::clone(&seen),
        };
        let opts = AutoRoiOptions {
            initial_samples: 6,
            max_samples: 6,
            trim_edge_ratio: 0.0,
            ..Default::default()
        };
        let result = analyze_subtitle_anchor_lines_with_detector::<
            VadColorProbeDetector,
            TractLineClassifier,
        >(
            &tools,
            &video,
            &meta,
            &opts,
            OcrMode::Auto,
            Some(&segments),
            &detector,
            None,
        )
        .expect("VAD 引导锚点分析应成功");
        let _ = std::fs::remove_dir_all(&root);

        assert!(result.used_vad_guidance, "传入人声段时应标记 VAD 引导抽样");
        assert_eq!(result.sampled_frames, 6);
        assert!(!result.lines.is_empty(), "{result:?}");
        assert!(
            !result.used_high_recall_fallback,
            "全部帧命中时不应触发高召回回退"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 6, "所有样本点都应来自预期人声段附近");
        assert!(
            seen.iter().all(|&(r, g, b)| {
                let red = r >= 180 && g <= 80 && b <= 80;
                let blue = b >= 180 && r <= 80 && g <= 80;
                red || blue
            }),
            "抽样帧应落在人声段对应的红/蓝画面：{seen:?}"
        );
        assert!(seen.iter().any(|&(r, _g, b)| r >= 180 && b <= 80));
        assert!(seen.iter().any(|&(r, _g, b)| b >= 180 && r <= 80));
    }

    // -----------------------------------------------------------------------
    // Phase 2-B 审查收口回归
    // -----------------------------------------------------------------------

    fn time_encoded_frame(time_ms: u64) -> AutoRoiFrame {
        let mut rgb = vec![0u8; 16 * 8 * 3];
        rgb[..8].copy_from_slice(&time_ms.to_le_bytes());
        AutoRoiFrame {
            time_ms,
            rgb,
            width: 16,
            height: 8,
        }
    }

    fn frame_time_from_rgb(rgb: &[u8]) -> u64 {
        let mut buf = [0u8; 8];
        if rgb.len() < 8 {
            return 0;
        }
        buf.copy_from_slice(&rgb[..8]);
        u64::from_le_bytes(buf)
    }

    struct HighRecallMockDetector {
        primary: Box<dyn Fn(u64) -> Vec<TextBox> + Send + Sync>,
        high: Box<dyn Fn(u64) -> Vec<TextBox> + Send + Sync>,
        high_calls: Arc<AtomicUsize>,
    }

    impl HighRecallMockDetector {
        fn new(
            primary: impl Fn(u64) -> Vec<TextBox> + Send + Sync + 'static,
            high: impl Fn(u64) -> Vec<TextBox> + Send + Sync + 'static,
        ) -> Self {
            Self {
                primary: Box::new(primary),
                high: Box::new(high),
                high_calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn high_calls(&self) -> usize {
            self.high_calls.load(Ordering::Relaxed)
        }
    }

    impl TextDetector for HighRecallMockDetector {
        fn name(&self) -> &'static str {
            "high-recall-mock"
        }

        fn detect(&self, rgb: &[u8], _width: u32, _height: u32) -> Result<Vec<TextBox>> {
            Ok((self.primary)(frame_time_from_rgb(rgb)))
        }

        fn detect_high_res(&self, rgb: &[u8], _width: u32, _height: u32) -> Result<Vec<TextBox>> {
            self.high_calls.fetch_add(1, Ordering::Relaxed);
            Ok((self.high)(frame_time_from_rgb(rgb)))
        }
    }

    struct HighRecallErrorMockDetector {
        primary: Box<dyn Fn(u64) -> Vec<TextBox> + Send + Sync>,
        high_calls: Arc<AtomicUsize>,
    }

    impl HighRecallErrorMockDetector {
        fn new(primary: impl Fn(u64) -> Vec<TextBox> + Send + Sync + 'static) -> Self {
            Self {
                primary: Box::new(primary),
                high_calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn high_calls(&self) -> usize {
            self.high_calls.load(Ordering::Relaxed)
        }
    }

    impl TextDetector for HighRecallErrorMockDetector {
        fn name(&self) -> &'static str {
            "high-recall-error-mock"
        }

        fn detect(&self, rgb: &[u8], _width: u32, _height: u32) -> Result<Vec<TextBox>> {
            Ok((self.primary)(frame_time_from_rgb(rgb)))
        }

        fn detect_high_res(&self, rgb: &[u8], _width: u32, _height: u32) -> Result<Vec<TextBox>> {
            self.high_calls.fetch_add(1, Ordering::Relaxed);
            Err(OcrError::Parse(format!(
                "注入式高召回失败 time={}",
                frame_time_from_rgb(rgb)
            )))
        }
    }

    fn anchor_test_meta(duration_ms: u64) -> VideoMeta {
        VideoMeta {
            path: "mock.mp4".into(),
            width: 64,
            height: 36,
            duration_ms,
            fps: 24.0,
            bit_depth: None,
            codec: None,
            pix_fmt: None,
            subtitle_streams: Vec::new(),
            container: None,
            audio_codec: None,
        }
    }

    fn run_mock_anchor_analysis(
        detector: &dyn TextDetector,
        opts: &AutoRoiOptions,
        duration_ms: u64,
        ocr_mode: OcrMode,
        speech_segments: Option<&[SpeechSegment]>,
    ) -> (AnchorAnalysisResult, Vec<u64>) {
        let meta = anchor_test_meta(duration_ms);
        let extract_calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&extract_calls);
        let result = analyze_subtitle_anchor_lines_with_extractor::<
            dyn TextDetector,
            TractLineClassifier,
            _,
        >(
            &meta,
            opts,
            ocr_mode,
            speech_segments,
            detector,
            None::<&TractLineClassifier>,
            |time| {
                recorder.lock().unwrap().push(time);
                Ok(time_encoded_frame(time))
            },
        )
        .expect("mock 锚点分析应成功");
        let times = extract_calls.lock().unwrap().clone();
        (result, times)
    }

    #[test]
    fn anchor_clustering_uses_local_height_and_keeps_thin_rows_independent() {
        let mut samples = Vec::new();
        for frame in 0..10u64 {
            let mut boxes = vec![
                // 20 个 h=0.06 背景行把全局中位高抬到 0.06。
                TextBox::new(0.30, 0.04, 0.40, 0.06, 0.90),
                TextBox::new(0.30, 0.86, 0.40, 0.06, 0.90),
            ];
            // 两条 h=0.012、中心差 0.014 的细行交替出现，旧全局中位容差 0.03 会并轨。
            if frame % 2 == 0 {
                boxes.push(TextBox::new(0.30, 0.494, 0.40, 0.012, 0.92));
            } else {
                boxes.push(TextBox::new(0.30, 0.508, 0.40, 0.012, 0.92));
            }
            samples.push(boxes);
        }
        let lines =
            build_anchor_lines_from_samples(&samples, OcrMode::Auto, AnchorLanguageHints::None);
        let mut thin: Vec<_> = lines
            .iter()
            .filter(|line| (line.height - 0.012).abs() < 1e-4)
            .map(|line| line.cy)
            .collect();
        thin.sort_by(f64::total_cmp);
        assert_eq!(thin.len(), 2, "两条细行应保持独立不并轨：{lines:?}");
        assert!((thin[0] - 0.5).abs() < 1e-4, "{thin:?}");
        assert!((thin[1] - 0.514).abs() < 1e-4, "{thin:?}");
    }

    #[test]
    fn anchor_clustering_rejects_same_frame_different_rows_in_one_cluster() {
        let mut samples = Vec::new();
        for _ in 0..6 {
            samples.push(vec![
                // 中心差 0.024：未触发同行合并（>0.35*0.06），但 <=0.45*0.06 会触发旧簇匹配。
                TextBox::new(0.30, 0.820, 0.40, 0.060, 0.90),
                TextBox::new(0.30, 0.844, 0.40, 0.060, 0.90),
            ]);
        }
        let lines =
            build_anchor_lines_from_samples(&samples, OcrMode::Auto, AnchorLanguageHints::None);
        assert_eq!(lines.len(), 2, "同帧两个不同纵行框严禁归入同簇：{lines:?}");
        assert!(lines[0].cy < lines[1].cy);
    }

    #[test]
    fn anchor_clustering_keeps_adjacent_bilingual_rows_independent_at_global_median_height() {
        let mut samples = Vec::new();
        for _ in 0..10 {
            samples.push(vec![
                // 3 条 h=0.06 背景行把全局中位高抬到 0.06。
                TextBox::new(0.30, 0.04, 0.40, 0.06, 0.90),
                TextBox::new(0.30, 0.30, 0.40, 0.06, 0.90),
                TextBox::new(0.30, 0.92, 0.40, 0.06, 0.90),
                // 紧邻双语两行：中心差 0.025 < 旧全局容差 0.5*0.06=0.03，
                // 但 > 建锚专用容差 0.35*min_h；同帧严禁并入同簇。
                TextBox::new(0.25, 0.820, 0.50, 0.050, 0.93),
                TextBox::new(0.25, 0.844, 0.50, 0.052, 0.93),
            ]);
        }
        let lines =
            build_anchor_lines_from_samples(&samples, OcrMode::Auto, AnchorLanguageHints::None);
        let mut bilingual: Vec<(f64, f64)> = lines
            .iter()
            .filter(|line| line.height <= 0.055)
            .map(|line| (line.cy, line.height))
            .collect();
        bilingual.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert_eq!(bilingual.len(), 2, "紧邻双语两行应保持独立：{lines:?}");
        assert!((bilingual[0].0 - 0.845).abs() < 1e-3, "{bilingual:?}");
        assert!((bilingual[1].0 - 0.870).abs() < 1e-3, "{bilingual:?}");
    }

    #[test]
    fn anchor_safe_roi_keeps_low_frequency_long_line_and_filters_outliers() {
        let mut samples = Vec::new();
        for frame in 0..10u64 {
            let boxes = if frame == 1 {
                // 低频长句：P10/P90 会裁掉该右端，全包络必须保留。
                vec![TextBox::new(0.10, 0.86, 0.70, 0.06, 0.95)]
            } else if frame == 8 {
                // 中心极度偏离主簇但宽度正常的离群框。
                vec![TextBox::new(0.70, 0.86, 0.30, 0.06, 0.99)]
            } else if frame == 9 {
                // 中心接近主簇但宽度极度异常的超宽离群框。
                vec![TextBox::new(0.00, 0.86, 0.99, 0.06, 0.99)]
            } else {
                vec![TextBox::new(0.30, 0.86, 0.30, 0.06, 0.95)]
            };
            samples.push(boxes);
        }
        let lines =
            build_anchor_lines_from_samples(&samples, OcrMode::Auto, AnchorLanguageHints::None);
        assert_eq!(lines.len(), 1, "{lines:?}");
        let safe = lines[0].vlm_safe_roi.expect("应附带 vlm_safe_roi");
        safe.validate().unwrap();
        let right = f64::from(safe.x) + f64::from(safe.w);
        assert!(
            f64::from(safe.x) <= 0.10 - 0.06 + 1e-4,
            "横向安全带应包住长句左缘并留 1.0*h 空白：{safe:?}"
        );
        assert!(
            right >= 0.10 + 0.70 + 0.06 - 1e-4,
            "低频长句右端不得被 P10/P90 裁断：{safe:?}"
        );
        assert!(right < 0.90, "中心/宽度离群框不应把安全带拉宽：{safe:?}");
        assert!(
            f64::from(safe.y) <= 0.86 - 0.06 * 0.15 + 1e-4,
            "纵向安全带应留 0.15*h 空白：{safe:?}"
        );
    }

    #[test]
    fn anchor_safe_roi_rejects_pure_corner_logo_cluster() {
        let samples: Vec<Vec<TextBox>> = (0..6)
            .map(|_| vec![TextBox::new(0.02, 0.02, 0.13, 0.04, 0.99)])
            .collect();
        let lines =
            build_anchor_lines_from_samples(&samples, OcrMode::Auto, AnchorLanguageHints::None);
        assert!(
            lines.is_empty(),
            "四角台标硬排除后剩余为空时必须放弃纯角标簇，不得回退产出锚点：{lines:?}"
        );
    }

    #[test]
    fn anchor_safe_roi_directly_rejects_pure_corner_logo_cluster() {
        let cluster = Cluster {
            refs: (0..6)
                .map(|frame| BoxRef {
                    frame,
                    b: TextBox::new(0.02, 0.02, 0.13, 0.04, 0.99),
                })
                .collect(),
        };
        assert!(
            is_corner_logo_rect(0.02, 0.02, 0.13, 0.04),
            "样本应命中四角台标硬排除几何条件"
        );
        assert_eq!(
            anchor_safe_roi(&cluster, 0.06),
            None,
            "硬排除后剩余样本为空时 anchor_safe_roi 必须直接返回 None，不得回退放回原角标簇"
        );
    }

    #[test]
    fn anchor_language_hints_normalize_foreign_labels_and_filter_neutral() {
        let samples: Vec<Vec<TextBox>> = (0..4)
            .map(|_| vec![TextBox::new(0.25, 0.86, 0.50, 0.06, 0.92)])
            .collect();
        for label in ["en", "ko", "ja", "foreign"] {
            let labels = vec![Some(label.to_string())];
            let en = build_anchor_lines_from_samples(
                &samples,
                OcrMode::En,
                AnchorLanguageHints::PerLine(&labels),
            );
            assert_eq!(en.len(), 1, "En 应保留 {label}: {en:?}");
            assert_eq!(en[0].language.as_deref(), Some(label));
            let zh = build_anchor_lines_from_samples(
                &samples,
                OcrMode::Zh,
                AnchorLanguageHints::PerLine(&labels),
            );
            assert!(zh.is_empty(), "Zh 应过滤外语标签 {label}: {zh:?}");
        }
        for locale in ["ko-KR", "ja_JP", "en-US", " ZH-cn "] {
            let labels = vec![Some(locale.to_string())];
            let zh = build_anchor_lines_from_samples(
                &samples,
                OcrMode::Zh,
                AnchorLanguageHints::PerLine(&labels),
            );
            if locale.trim().to_ascii_lowercase().starts_with("zh") {
                assert_eq!(zh.len(), 1, "Zh 应保留中文区域标签 {locale}: {zh:?}");
            } else {
                assert!(zh.is_empty(), "Zh 应过滤外语区域标签 {locale}: {zh:?}");
            }
            let en = build_anchor_lines_from_samples(
                &samples,
                OcrMode::En,
                AnchorLanguageHints::PerLine(&labels),
            );
            if locale.trim().to_ascii_lowercase().starts_with("zh") {
                assert!(en.is_empty(), "En 应过滤中文区域标签 {locale}: {en:?}");
            } else {
                assert_eq!(en.len(), 1, "En 应保留外语区域标签 {locale}: {en:?}");
            }
        }

        let neutral = vec![Some("neutral".to_string())];
        assert!(build_anchor_lines_from_samples(
            &samples,
            OcrMode::Zh,
            AnchorLanguageHints::PerLine(&neutral),
        )
        .is_empty());
        assert!(build_anchor_lines_from_samples(
            &samples,
            OcrMode::En,
            AnchorLanguageHints::PerLine(&neutral),
        )
        .is_empty());
        assert_eq!(
            build_anchor_lines_from_samples(
                &samples,
                OcrMode::Auto,
                AnchorLanguageHints::PerLine(&neutral),
            )
            .len(),
            1
        );
        assert_eq!(
            build_anchor_lines_from_samples(
                &samples,
                OcrMode::Bilingual,
                AnchorLanguageHints::PerLine(&neutral),
            )
            .len(),
            1
        );

        let none_labels: Vec<Option<String>> = vec![None];
        let unknown_labels = vec![Some("unknown-lang".to_string())];
        for mode in [OcrMode::Zh, OcrMode::En] {
            assert_eq!(
                build_anchor_lines_from_samples(
                    &samples,
                    mode,
                    AnchorLanguageHints::PerLine(&none_labels),
                )
                .len(),
                1
            );
            assert_eq!(
                build_anchor_lines_from_samples(
                    &samples,
                    mode,
                    AnchorLanguageHints::PerLine(&unknown_labels),
                )
                .len(),
                1
            );
            assert_eq!(
                build_anchor_lines_from_samples(&samples, mode, AnchorLanguageHints::None).len(),
                1
            );
        }
    }

    #[test]
    fn anchor_language_hints_explicit_per_line_and_per_frame_have_no_length_ambiguity() {
        // 2 帧 × 2 行：drafts.len() == samples.len() == 2，旧实现会按长度误判为逐行。
        let samples: Vec<Vec<TextBox>> = (0..2)
            .map(|_| {
                vec![
                    TextBox::new(0.25, 0.80, 0.50, 0.05, 0.93),
                    TextBox::new(0.25, 0.86, 0.50, 0.05, 0.93),
                ]
            })
            .collect();
        let per_line = vec![Some("zh".to_string()), Some("ko".to_string())];
        let zh_lines = build_anchor_lines_from_samples(
            &samples,
            OcrMode::Zh,
            AnchorLanguageHints::PerLine(&per_line),
        );
        assert_eq!(zh_lines.len(), 1, "{zh_lines:?}");
        assert_eq!(zh_lines[0].language.as_deref(), Some("zh"));
        assert!((zh_lines[0].cy - 0.825).abs() < 1e-4);

        let per_frame = vec![
            vec![Some("zh".to_string()), Some("ko".to_string())],
            vec![Some("zh".to_string()), Some("ko".to_string())],
        ];
        let en_lines = build_anchor_lines_from_samples(
            &samples,
            OcrMode::En,
            AnchorLanguageHints::PerFrame(&per_frame),
        );
        assert_eq!(en_lines.len(), 1, "{en_lines:?}");
        assert_eq!(en_lines[0].language.as_deref(), Some("ko"));
        assert!((en_lines[0].cy - 0.885).abs() < 1e-4);
    }

    #[test]
    fn anchor_per_frame_language_votes_normalize_before_majority() {
        let samples: Vec<Vec<TextBox>> = (0..5)
            .map(|_| vec![TextBox::new(0.25, 0.86, 0.50, 0.06, 0.92)])
            .collect();
        let frame_languages = vec![
            vec![Some("en".to_string())],
            vec![Some("en_US".to_string())],
            vec![Some("EN-GB".to_string())],
            vec![Some("zh".to_string())],
            vec![Some("zh".to_string())],
        ];
        let lines = build_anchor_lines_from_samples(
            &samples,
            OcrMode::En,
            AnchorLanguageHints::PerFrame(&frame_languages),
        );
        assert_eq!(
            lines.len(),
            1,
            "归一化后 en 3 票应胜出并在 En 下保留：{lines:?}"
        );
        assert_eq!(lines[0].language.as_deref(), Some("en"));
    }

    #[test]
    fn analyze_anchor_background_hit_frames_do_not_mask_low_support_target() {
        let background = TextBox::new(0.30, 0.42, 0.35, 0.05, 0.90);
        let target = TextBox::new(0.22, 0.84, 0.55, 0.06, 0.92);
        let detector = HighRecallMockDetector::new(
            move |time| {
                let mut boxes = vec![background];
                if time < 2000 {
                    boxes.push(target);
                }
                boxes
            },
            move |_time| vec![background, target],
        );
        let opts = AutoRoiOptions {
            initial_samples: 4,
            max_samples: 4,
            trim_edge_ratio: 0.0,
            ..Default::default()
        };
        let (result, times) = run_mock_anchor_analysis(&detector, &opts, 4000, OcrMode::Auto, None);
        assert_eq!(times.len(), 4);
        assert_eq!(
            detector.high_calls(),
            4,
            "4 帧背景字不应掩盖低支持目标行，应触发已有 4 帧高召回复扫"
        );
        assert!(result.used_high_recall_fallback, "{result:?}");
        assert!(
            !result.low_confidence,
            "复扫补足支持度后应脱离低置信：{result:?}"
        );
        assert!(
            result
                .lines
                .iter()
                .any(|line| (line.cy - 0.87).abs() < 0.02),
            "目标锚点行应保留：{result:?}"
        );
    }

    #[test]
    fn analyze_anchor_bilingual_single_line_triggers_high_recall_for_second_line() {
        let upper = TextBox::new(0.22, 0.82, 0.55, 0.05, 0.93);
        let lower = TextBox::new(0.22, 0.89, 0.55, 0.05, 0.93);
        let detector =
            HighRecallMockDetector::new(move |_time| vec![upper], move |_time| vec![upper, lower]);
        let opts = AutoRoiOptions {
            initial_samples: 4,
            max_samples: 4,
            trim_edge_ratio: 0.0,
            ..Default::default()
        };
        let (result, _times) =
            run_mock_anchor_analysis(&detector, &opts, 4000, OcrMode::Bilingual, None);
        assert!(result.used_high_recall_fallback, "{result:?}");
        assert!(detector.high_calls() >= 4);
        assert_eq!(
            result.lines.len(),
            2,
            "Bilingual 仅 1 行应触发复扫补出第 2 行：{result:?}"
        );
        assert!(!result.low_confidence, "{result:?}");
    }

    #[test]
    fn analyze_anchor_high_recall_empty_never_drops_first_pass_anchors() {
        let line = TextBox::new(0.22, 0.84, 0.55, 0.06, 0.92);
        let detector =
            HighRecallMockDetector::new(move |_time| vec![line], move |_time| Vec::new());
        let opts = AutoRoiOptions {
            initial_samples: 4,
            max_samples: 6,
            trim_edge_ratio: 0.0,
            ..Default::default()
        };
        let (result, _times) =
            run_mock_anchor_analysis(&detector, &opts, 6000, OcrMode::Bilingual, None);
        assert!(result.used_high_recall_fallback, "{result:?}");
        assert_eq!(result.sampled_frames, 6);
        assert_eq!(
            result.lines.len(),
            1,
            "高召回退化为空不得丢首轮锚点：{result:?}"
        );
        assert!((result.lines[0].cy - 0.87).abs() < 1e-4, "{result:?}");
        assert!(result.low_confidence, "Bilingual 仍仅 1 行应保持低置信");
    }

    #[test]
    fn analyze_anchor_high_recall_new_line_never_drops_first_pass_row() {
        let a = TextBox::new(0.22, 0.86, 0.55, 0.06, 0.92);
        let b = TextBox::new(0.25, 0.60, 0.50, 0.06, 0.90);
        let c = TextBox::new(0.25, 0.30, 0.50, 0.06, 0.88);
        let detector = HighRecallMockDetector::new(
            move |time| {
                let mut boxes = vec![a];
                if time < 2000 {
                    boxes.push(b);
                }
                boxes
            },
            move |_time| vec![a, c],
        );
        let opts = AutoRoiOptions {
            initial_samples: 4,
            max_samples: 4,
            trim_edge_ratio: 0.0,
            ..Default::default()
        };
        let (result, _times) =
            run_mock_anchor_analysis(&detector, &opts, 4000, OcrMode::Auto, None);
        assert!(result.used_high_recall_fallback, "{result:?}");
        assert_eq!(
            result.lines.len(),
            3,
            "应同时保留首轮 B 与复扫新行 C：{result:?}"
        );
        let cys: Vec<f64> = result.lines.iter().map(|line| line.cy).collect();
        assert!((cys[0] - 0.33).abs() < 1e-4, "{cys:?}");
        assert!(
            (cys[1] - 0.63).abs() < 1e-4,
            "首轮有效行 B 不得丢失：{cys:?}"
        );
        assert!((cys[2] - 0.89).abs() < 1e-4, "{cys:?}");
        assert_eq!(
            result.lines.iter().map(|line| line.id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn merge_anchor_line_results_keeps_unmatched_baseline_row_with_higher_support_fallback() {
        let baseline = BuiltAnchorLines {
            lines: vec![
                SubtitleAnchorLine {
                    id: 1,
                    cx: 0.5,
                    cy: 0.50,
                    height: 0.06,
                    ..Default::default()
                },
                SubtitleAnchorLine {
                    id: 2,
                    cx: 0.5,
                    cy: 0.90,
                    height: 0.06,
                    ..Default::default()
                },
            ],
            max_score: Some(0.70),
            frame_supports: vec![4, 4],
        };
        let fallback = BuiltAnchorLines {
            lines: vec![
                SubtitleAnchorLine {
                    id: 1,
                    cx: 0.5,
                    cy: 0.70,
                    height: 0.06,
                    ..Default::default()
                },
                SubtitleAnchorLine {
                    id: 2,
                    cx: 0.5,
                    cy: 0.901,
                    height: 0.06,
                    language: Some("en".into()),
                    ..Default::default()
                },
            ],
            max_score: Some(0.95),
            frame_supports: vec![6, 8],
        };
        let merged = merge_anchor_line_results(&baseline, &fallback);
        let rows: Vec<(u32, f64, Option<&str>, usize)> = merged
            .lines
            .iter()
            .enumerate()
            .map(|(index, line)| {
                (
                    line.id,
                    line.cy,
                    line.language.as_deref(),
                    merged.frame_supports[index],
                )
            })
            .collect();
        assert_eq!(rows.len(), 3, "不得因复扫新行 C 丢掉首轮有效行 B：{rows:?}");
        assert_eq!(rows[0].0, 1);
        assert!((rows[0].1 - 0.50).abs() < 1e-6, "{rows:?}");
        assert_eq!(rows[0].3, 4);
        assert_eq!(rows[1].0, 2);
        assert!((rows[1].1 - 0.70).abs() < 1e-6, "{rows:?}");
        assert_eq!(rows[1].3, 6);
        assert_eq!(rows[2].0, 3);
        assert!((rows[2].1 - 0.901).abs() < 1e-6, "{rows:?}");
        assert_eq!(rows[2].2, Some("en"));
        assert_eq!(rows[2].3, 8);
    }

    #[test]
    fn merge_anchor_line_results_uses_order_preserving_optimal_matching() {
        let baseline = BuiltAnchorLines {
            lines: vec![
                SubtitleAnchorLine {
                    id: 1,
                    cx: 0.5,
                    cy: 0.800,
                    height: 0.06,
                    ..Default::default()
                },
                SubtitleAnchorLine {
                    id: 2,
                    cx: 0.5,
                    cy: 0.830,
                    height: 0.06,
                    ..Default::default()
                },
            ],
            max_score: Some(0.70),
            frame_supports: vec![4, 4],
        };
        let fallback = BuiltAnchorLines {
            lines: vec![
                SubtitleAnchorLine {
                    id: 1,
                    cx: 0.5,
                    cy: 0.780,
                    height: 0.06,
                    ..Default::default()
                },
                SubtitleAnchorLine {
                    id: 2,
                    cx: 0.5,
                    cy: 0.811,
                    height: 0.06,
                    ..Default::default()
                },
            ],
            max_score: Some(0.95),
            frame_supports: vec![6, 8],
        };
        let merged = merge_anchor_line_results(&baseline, &fallback);
        assert_eq!(
            merged.lines.len(),
            2,
            "保序一对一最优匹配应配成 2 对，不得误配 0.800↔0.811 导致输出 3 行：{:?}",
            merged.lines
        );
        let rows: Vec<(f64, usize)> = merged
            .lines
            .iter()
            .zip(merged.frame_supports.iter())
            .map(|(line, &support)| (line.cy, support))
            .collect();
        assert!((rows[0].0 - 0.780).abs() < 1e-6, "{rows:?}");
        assert_eq!(rows[0].1, 6);
        assert!((rows[1].0 - 0.811).abs() < 1e-6, "{rows:?}");
        assert_eq!(rows[1].1, 8);
        assert_eq!(
            merged.lines.iter().map(|line| line.id).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn analyze_anchor_high_recall_error_falls_back_to_first_pass_result() {
        let line = TextBox::new(0.22, 0.84, 0.55, 0.06, 0.92);
        let detector =
            HighRecallErrorMockDetector::new(
                move |time| {
                    if time < 2000 {
                        vec![line]
                    } else {
                        Vec::new()
                    }
                },
            );
        let opts = AutoRoiOptions {
            initial_samples: 4,
            max_samples: 6,
            trim_edge_ratio: 0.0,
            ..Default::default()
        };
        let (result, times) = run_mock_anchor_analysis(&detector, &opts, 4000, OcrMode::Auto, None);
        assert!(detector.high_calls() > 0, "低支持度应触发高召回尝试");
        assert_eq!(times.len(), 4, "复扫失败不得继续补抽帧");
        assert_eq!(result.sampled_frames, 4);
        assert!(result.used_high_recall_fallback, "{result:?}");
        assert_eq!(
            result.lines.len(),
            1,
            "复扫 Err 必须保留首轮锚点：{result:?}"
        );
        assert!((result.lines[0].cy - 0.87).abs() < 1e-4, "{result:?}");
    }

    #[test]
    fn analyze_anchor_zero_duration_is_empty_and_never_marks_vad_guidance() {
        let detector =
            HighRecallMockDetector::new(|_time| vec![bottom_box()], |_time| vec![bottom_box()]);
        let opts = AutoRoiOptions {
            initial_samples: 4,
            max_samples: 4,
            ..Default::default()
        };
        let meta = anchor_test_meta(0);
        let segments = vec![SpeechSegment {
            start_ms: 0,
            end_ms: 1000,
        }];
        let result = analyze_subtitle_anchor_lines_with_extractor::<
            dyn TextDetector,
            TractLineClassifier,
            _,
        >(
            &meta,
            &opts,
            OcrMode::Auto,
            Some(&segments),
            &detector,
            None::<&TractLineClassifier>,
            |_time| -> Result<AutoRoiFrame> { panic!("零时长不应抽帧") },
        )
        .unwrap();
        assert!(result.lines.is_empty(), "{result:?}");
        assert_eq!(result.sampled_frames, 0);
        assert!(!result.used_vad_guidance);
        assert!(result.low_confidence);
        assert!(!result.used_high_recall_fallback);
        assert_eq!(detector.high_calls(), 0);
    }

    #[test]
    fn analyze_anchor_all_empty_detection_stays_low_confidence_after_fallback() {
        let detector = HighRecallMockDetector::new(|_time| Vec::new(), |_time| Vec::new());
        let opts = AutoRoiOptions {
            initial_samples: 4,
            max_samples: 6,
            trim_edge_ratio: 0.0,
            ..Default::default()
        };
        let (result, _times) =
            run_mock_anchor_analysis(&detector, &opts, 6000, OcrMode::Auto, None);
        assert!(result.used_high_recall_fallback, "{result:?}");
        assert!(result.lines.is_empty());
        assert_eq!(result.sampled_frames, 6);
        assert!(
            result.low_confidence,
            "全空检测复扫后仍应低置信：{result:?}"
        );
        assert_eq!(detector.high_calls(), 6);
    }

    #[test]
    fn analyze_anchor_vad_falls_back_to_uniform_without_guidance_flag() {
        let detector = HighRecallMockDetector::new(|_time| Vec::new(), |_time| Vec::new());
        let opts = AutoRoiOptions {
            initial_samples: 4,
            max_samples: 4,
            trim_edge_ratio: 0.0,
            ..Default::default()
        };
        let tiny = vec![SpeechSegment {
            start_ms: 4000,
            end_ms: 4100,
        }];
        let (tiny_result, _times) =
            run_mock_anchor_analysis(&detector, &opts, 10_000, OcrMode::Auto, Some(&tiny));
        assert!(
            !tiny_result.used_vad_guidance,
            "人声覆盖不足回退均匀抽样时不得标记 VAD 引导：{tiny_result:?}"
        );

        let empty: &[SpeechSegment] = &[];
        let (empty_result, _times) =
            run_mock_anchor_analysis(&detector, &opts, 10_000, OcrMode::Auto, Some(empty));
        assert!(
            !empty_result.used_vad_guidance,
            "清洗后空人声段不得标记 VAD 引导：{empty_result:?}"
        );
    }

    #[test]
    fn analyze_anchor_invalid_vad_unifies_to_trimmed_plan_sample_timestamps() {
        let line = TextBox::new(0.22, 0.84, 0.55, 0.06, 0.92);
        let detector = HighRecallMockDetector::new(move |_| vec![line], move |_| vec![line]);
        let opts = AutoRoiOptions {
            initial_samples: 4,
            max_samples: 4,
            trim_edge_ratio: 0.10,
            ..Default::default()
        };
        let (none_result, none_times) =
            run_mock_anchor_analysis(&detector, &opts, 10_000, OcrMode::Auto, None);
        let empty: &[SpeechSegment] = &[];
        let (empty_result, empty_times) =
            run_mock_anchor_analysis(&detector, &opts, 10_000, OcrMode::Auto, Some(empty));
        let expected = plan_sample_timestamps(10_000, 4, 0.10);
        assert_eq!(
            none_times, expected,
            "None 应按 trim_edge_ratio 走统一均匀规划"
        );
        assert_eq!(
            empty_times, expected,
            "Some(&[]) 应与 None 完全一致地走 plan_sample_timestamps"
        );
        assert!(!none_result.used_vad_guidance, "{none_result:?}");
        assert!(!empty_result.used_vad_guidance, "{empty_result:?}");
    }

    #[test]
    fn analyze_anchor_refinement_fills_largest_gap_midpoint_across_full_duration() {
        let detector = HighRecallMockDetector::new(|_time| Vec::new(), |_time| Vec::new());
        let opts = AutoRoiOptions {
            initial_samples: 4,
            max_samples: 6,
            trim_edge_ratio: 0.0,
            ..Default::default()
        };
        let segments = vec![
            SpeechSegment {
                start_ms: 1000,
                end_ms: 2000,
            },
            SpeechSegment {
                start_ms: 9000,
                end_ms: 9500,
            },
        ];
        let (result, times) =
            run_mock_anchor_analysis(&detector, &opts, 10_000, OcrMode::Auto, Some(&segments));
        assert!(
            result.used_vad_guidance,
            "人声覆盖充分时应标记 VAD 引导：{result:?}"
        );
        assert!(result.used_high_recall_fallback);
        assert!(result.low_confidence);
        assert_eq!(result.sampled_frames, 6);
        assert_eq!(times.len(), 6);
        let initial = &times[..4];
        let expected_extra = plan_refinement_timestamps(10_000, initial, 2, 0.0);
        assert_eq!(
            &times[4..],
            expected_extra.as_slice(),
            "补抽应按全片最大时间间隙中点规划，不得偏向 VAD 前缀"
        );
        assert!(
            times[4..].iter().any(|&time| (3000..8000).contains(&time)),
            "补抽点应落入两段人声之间的全片最大间隙：{times:?}"
        );
    }

    #[test]
    fn tighten_roi_anchor_selection_uses_center_in_closed_f64_bounds() {
        // 1. 贴边：手动框右上贴到 1.0 应被接受；中心恰在闭区间左边界也保留。
        let boundary_samples: Vec<Vec<TextBox>> = (0..4)
            .map(|_| vec![TextBox::new(0.10, 0.85, 0.20, 0.06, 0.92)])
            .collect();
        let manual = Roi::new(0.20, 0.80, 0.80, 0.20);
        let lines = tighten_roi_to_anchor_lines(&manual, &boundary_samples).unwrap();
        assert_eq!(lines.len(), 1, "中心恰在闭区间边界应保留：{lines:?}");
        let full_frame = Roi::new(0.0, 0.0, 1.0, 1.0);
        assert!(tighten_roi_to_anchor_lines(&full_frame, &boundary_samples).is_ok());

        // 2. 中心在框外但框体重叠：排除。
        let overlap_samples: Vec<Vec<TextBox>> = (0..4)
            .map(|_| vec![TextBox::new(0.30, 0.74, 0.40, 0.10, 0.92)])
            .collect();
        let overlap_lines = tighten_roi_to_anchor_lines(&manual, &overlap_samples).unwrap();
        assert!(
            overlap_lines.is_empty(),
            "框体与手动框重叠但中心在框外应排除：{overlap_lines:?}"
        );

        // 3. 中心在框内但框体跨界：保留。
        let crossing_samples: Vec<Vec<TextBox>> = (0..4)
            .map(|_| vec![TextBox::new(0.10, 0.78, 0.80, 0.15, 0.92)])
            .collect();
        let crossing_lines = tighten_roi_to_anchor_lines(&manual, &crossing_samples).unwrap();
        assert_eq!(
            crossing_lines.len(),
            1,
            "中心在框内但框体跨界应保留：{crossing_lines:?}"
        );

        // 4. 严格越界校验：超过 [0.0, 1.0] 的手动框拒绝。
        let invalid = Roi::new(0.20, 0.80, 0.80001, 0.20);
        assert!(tighten_roi_to_anchor_lines(&invalid, &boundary_samples).is_err());
    }

    #[test]
    fn full_auto_roi_centered_bilingual_band_excludes_bottom_right_watermark_and_stays_symmetric() {
        // 1920×1080 场景：底部居中中韩双语硬字幕 + 右下角半透明固定水印「小玩剧」。
        let (frame_w, frame_h) = (1920.0f32, 1080.0f32);
        let zh = TextBox::new(
            380.0 / frame_w,
            864.0 / frame_h,
            1160.0 / frame_w,
            64.0 / frame_h,
            0.95,
        );
        let ko = TextBox::new(
            420.0 / frame_w,
            940.0 / frame_h,
            1080.0 / frame_w,
            60.0 / frame_h,
            0.93,
        );
        let watermark = TextBox::new(0.92, 0.93, 0.07, 0.06, 0.99);
        let mut samples = Vec::new();
        for frame in 0..24u64 {
            samples.push((frame * 400, vec![zh, ko, watermark]));
        }
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(bands.len(), 1, "水印不应单独成带：{bands:?}");
        let roi = bands[0].roi;
        let right = roi.x + roi.w;
        assert!(right < 0.92, "主字幕框不得被右下角水印拉向右边界：{roi:?}");
        assert!(roi.y > 0.70, "应保留底部主字幕带：{roi:?}");
        assert!(
            (roi.x - (1.0 - right)).abs() <= 0.02,
            "居中主字幕框应左右对称，实际 {roi:?}"
        );
        roi.validate().unwrap();
    }

    #[test]
    fn top_left_edge_slim_logo_filtered_in_full_auto_roi_while_centered_top_kept() {
        let logo = TextBox::new(0.01, 0.03, 0.22, 0.03, 0.95);
        let top_centered = TextBox::new(0.30, 0.05, 0.40, 0.05, 0.90);
        let bottom = TextBox::new(0.22, 0.82, 0.56, 0.08, 0.92);
        assert!(
            is_small_corner_watermark(&logo),
            "顶部左上角贴边细长台标应命中水印/台标识别"
        );
        assert!(
            is_corner_logo_rect(logo.x, logo.y, logo.w, logo.h),
            "顶部贴边细长台标应命中几何过滤"
        );
        assert!(
            !is_small_corner_watermark(&top_centered),
            "居中顶部字幕不得被误杀"
        );

        let mut samples = Vec::new();
        for frame in 0..24u64 {
            let mut boxes = vec![bottom];
            // 细长台标仅 2 帧（旧逻辑 2/24 即可成带），应被前置过滤。
            if frame < 2 {
                boxes.push(logo);
            }
            // 正常顶部居中字幕/注释出现 12 帧，应稳定保留。
            if frame < 12 {
                boxes.push(top_centered);
            }
            samples.push((frame * 500, boxes));
        }
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(
            bands.len(),
            2,
            "只应保留底部主字幕与顶部居中副字幕：{bands:?}"
        );
        let top = bands
            .iter()
            .find(|band| band.roi.y < 0.22)
            .expect("正常顶部居中字幕应保留");
        assert!(
            top.roi.x >= 0.08 && top.roi.x + top.roi.w <= 0.92,
            "顶部居中带不应被角落台标拉偏：{:?}",
            top.roi
        );
        assert!(
            !bands
                .iter()
                .any(|band| band.roi.y < 0.22 && band.roi.x < 0.08),
            "顶部细长台标不应生成独立边缘带：{bands:?}"
        );
    }

    #[test]
    fn auto_roi_result_representative_time_ms_skips_empty_frames_and_picks_main_band() {
        let times = plan_sample_timestamps(10_000, 10, 0.0);
        let low_conf_time = times[2];
        let high_conf_time = times[7];
        assert_ne!(low_conf_time, high_conf_time);
        let detector = HighRecallMockDetector::new(
            move |time| {
                if time == low_conf_time {
                    vec![TextBox::new(0.22, 0.82, 0.56, 0.08, 0.80)]
                } else if time == high_conf_time {
                    vec![TextBox::new(0.22, 0.82, 0.56, 0.08, 0.99)]
                } else {
                    Vec::new()
                }
            },
            |_| Vec::new(),
        );
        let opts = AutoRoiOptions {
            initial_samples: 10,
            max_samples: 10,
            trim_edge_ratio: 0.0,
            ..Default::default()
        };
        let result = run_auto_roi_with_detector(
            10_000,
            &opts,
            &detector,
            |time| {
                let mut frame = time_encoded_frame(time);
                frame.rgb[8..].fill((time % 251) as u8);
                Ok(frame)
            },
            |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(!result.bands.is_empty(), "应产出主字幕带：{result:?}");
        assert!(
            result.samples.iter().any(|sample| sample.boxes.is_empty()),
            "样本中应包含无字幕空帧"
        );
        assert_eq!(
            result.representative_time_ms,
            Some(high_conf_time),
            "代表帧应跳过无字幕帧并选中主字幕带置信度最高的命中帧"
        );
    }

    #[test]
    fn probe_anchor_lines_in_frame_filters_bottom_right_watermark() {
        let anchor = SubtitleAnchorLine {
            id: 1,
            cx: 0.955,
            cy: 0.96,
            height: 0.06,
            ..Default::default()
        };
        let watermark = TextBox::new(0.92, 0.93, 0.07, 0.06, 0.99);
        assert!(
            is_small_corner_watermark(&watermark),
            "右下角水印应命中水印识别"
        );
        let results = probe_anchor_lines_in_frame(&[anchor], &[watermark]);
        assert_eq!(results.len(), 1);
        assert!(
            results[0].is_none(),
            "锚点单帧探测应前置过滤右下角水印，不得把水印当作命中框：{results:?}"
        );

        let small_anchor = SubtitleAnchorLine {
            id: 1,
            cx: 0.95,
            cy: 0.95,
            height: 0.04,
            ..Default::default()
        };
        let corner_watermarks = [
            TextBox::new(0.92, 0.93, 0.025, 0.04, 0.99),
            TextBox::new(0.95, 0.93, 0.03, 0.04, 0.99),
        ];
        let results = probe_anchor_lines_in_frame(&[small_anchor], &corner_watermarks);
        assert_eq!(results.len(), 1);
        assert!(
            results[0].is_none(),
            "锚点分量完全由常规角落水印组成时必须拒绝命中：{results:?}"
        );
    }

    #[test]
    fn detect_single_frame_line_boxes_merges_fragments_tightly_and_filters_watermark() {
        let fragments = vec![
            TextBox::new(0.10, 0.80, 0.14, 0.06, 0.90),
            TextBox::new(0.28, 0.80, 0.14, 0.06, 0.92),
            TextBox::new(0.46, 0.80, 0.14, 0.06, 0.88),
        ];
        let long = detect_single_frame_line_boxes(&fragments);
        assert_eq!(long.len(), 1, "同一行多个文字碎片应合并为单行框：{long:?}");
        let long_roi = long[0];
        long_roi.validate().unwrap();
        assert!((long_roi.x - 0.10).abs() < 1e-4, "{long_roi:?}");
        assert!(
            (long_roi.x + long_roi.w - 0.60).abs() < 1e-4,
            "{long_roi:?}"
        );
        assert!((long_roi.y - 0.80).abs() < 1e-4, "{long_roi:?}");
        assert!(long_roi.w < 0.70, "紧贴行框不得横向扩成全宽：{long_roi:?}");

        let short = detect_single_frame_line_boxes(&[TextBox::new(0.44, 0.85, 0.12, 0.05, 0.90)]);
        assert_eq!(short.len(), 1, "{short:?}");
        assert!(
            short[0].w < long_roi.w,
            "短句应保持窄框，长句应更宽：short={short:?}, long={long_roi:?}"
        );

        let empty = detect_single_frame_line_boxes(&[]);
        assert!(empty.is_empty(), "空帧应返回空列表：{empty:?}");

        let watermark = TextBox::new(0.92, 0.93, 0.07, 0.06, 0.99);
        let mut with_watermark = fragments;
        with_watermark.push(watermark);
        let filtered = detect_single_frame_line_boxes(&with_watermark);
        assert_eq!(
            filtered.len(),
            1,
            "右下角水印应被过滤且同一行仍只输出一个紧贴框：{filtered:?}"
        );
        assert!(
            filtered[0].x + filtered[0].w < 0.90,
            "水印不得把行框拉向右边界：{filtered:?}"
        );
    }

    #[test]
    fn anchor_analysis_result_representative_time_ms_prefers_most_lines_then_confidence() {
        let times = plan_sample_timestamps(6_000, 6, 0.0);
        let target_time = times[2];
        let second_line_last_time = times[3];
        let detector = HighRecallMockDetector::new(
            move |time| {
                let first_conf = if time == target_time {
                    0.95
                } else if time == times[0] {
                    0.70
                } else if time == times[1] {
                    0.80
                } else if time == times[3] {
                    0.75
                } else {
                    0.99
                };
                let second_conf = if time == target_time {
                    0.95
                } else if time == times[0] {
                    0.70
                } else if time == times[1] {
                    0.80
                } else {
                    0.75
                };
                // 第一行 cy=0.83，第二行 cy=0.90：相邻双语行独立成两条锚点。
                let mut boxes = vec![TextBox::new(0.22, 0.80, 0.56, 0.06, first_conf)];
                if time <= second_line_last_time {
                    boxes.push(TextBox::new(0.24, 0.87, 0.52, 0.06, second_conf));
                }
                boxes
            },
            |_| Vec::new(),
        );
        let opts = AutoRoiOptions {
            initial_samples: 6,
            max_samples: 6,
            trim_edge_ratio: 0.0,
            ..Default::default()
        };
        let (result, _times) =
            run_mock_anchor_analysis(&detector, &opts, 6_000, OcrMode::Auto, None);
        assert_eq!(result.lines.len(), 2, "应保留两条独立锚点行：{result:?}");
        assert_eq!(
            result.representative_time_ms,
            Some(target_time),
            "代表帧应优先命中锚点行数最多、其次综合置信度最高的帧：{result:?}"
        );
    }

    #[test]
    fn top_edge_split_subtitle_fragments_preserved_in_full_and_anchor_paths() {
        let left = TextBox::new(0.01, 0.05, 0.18, 0.045, 0.90);
        let right = TextBox::new(0.25, 0.05, 0.22, 0.045, 0.90);

        // 全片路径：低频顶部字幕由左右两碎片组成，必须保留完整行 0.01..0.47。
        let mut samples = Vec::new();
        for frame in 0..24u64 {
            let mut boxes = Vec::new();
            if frame % 8 == 0 {
                boxes.push(left);
                boxes.push(right);
            }
            samples.push((frame * 1000, boxes));
        }
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(bands.len(), 1, "顶部两碎片组成的字幕行应保留：{bands:?}");
        let roi = bands[0].roi;
        assert!(roi.x <= 0.01 + 1e-4, "左边界应覆盖左碎片：{roi:?}");
        assert!(roi.x + roi.w >= 0.47 - 1e-4, "右边界应覆盖右碎片：{roi:?}");

        // 更窄的顶部贴边长行同样不得被整行误杀。
        let mut narrow_samples = Vec::new();
        for frame in 0..24u64 {
            let mut boxes = Vec::new();
            if frame % 8 == 0 {
                boxes.push(TextBox::new(0.01, 0.05, 0.14, 0.045, 0.90));
                boxes.push(TextBox::new(0.17, 0.05, 0.14, 0.045, 0.90));
            }
            narrow_samples.push((frame * 1000, boxes));
        }
        let (narrow_bands, _) =
            cluster_text_boxes(&narrow_samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(
            narrow_bands.len(),
            1,
            "顶部贴边真实字幕行不应被当成孤立细长台标删除：{narrow_bands:?}"
        );
        let narrow_roi = narrow_bands[0].roi;
        assert!(narrow_roi.x <= 0.01 + 1e-4, "{narrow_roi:?}");
        assert!(
            narrow_roi.x + narrow_roi.w >= 0.31 - 1e-4,
            "应完整覆盖合并后的顶部字幕行：{narrow_roi:?}"
        );

        // 锚点路径：不得逐碎片删除左半句，匹配框须覆盖 0.01..0.47。
        let anchor = SubtitleAnchorLine {
            id: 1,
            cx: 0.24,
            cy: 0.0725,
            height: 0.045,
            ..Default::default()
        };
        let results = probe_anchor_lines_in_frame(&[anchor], &[left, right]);
        assert_eq!(results.len(), 1);
        let probe = results[0]
            .as_ref()
            .expect("锚点单帧探测应命中顶部完整字幕行");
        assert_eq!(
            probe.matched_boxes.len(),
            2,
            "左右两碎片都应归属同一锚点行：{:?}",
            probe.matched_boxes
        );
        assert!(
            probe.dedup_roi.x <= 0.01 + 1e-4,
            "锚点去重框左界应覆盖左碎片：{:?}",
            probe.dedup_roi
        );
        assert!(
            probe.dedup_roi.x + probe.dedup_roi.w >= 0.47 - 1e-4,
            "锚点去重框右界应覆盖右碎片：{:?}",
            probe.dedup_roi
        );
    }

    #[test]
    fn isolated_top_edge_slim_logo_still_filtered_as_suspected_logo() {
        let logo = TextBox::new(0.01, 0.03, 0.22, 0.03, 0.95);
        assert!(
            is_small_corner_watermark(&logo),
            "孤立顶部贴边细长台标应命中疑似台标识别"
        );
        assert!(
            is_corner_logo_rect(logo.x, logo.y, logo.w, logo.h),
            "孤立顶部贴边细长台标应命中几何过滤"
        );
        assert!(
            detect_single_frame_line_boxes(&[logo]).is_empty(),
            "单帧入口应过滤孤立顶部贴边细长台标"
        );
        let samples: Vec<(u64, Vec<TextBox>)> =
            (0..24u64).map(|frame| (frame * 1000, vec![logo])).collect();
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert!(
            bands.is_empty(),
            "全片路径应过滤孤立顶部贴边细长台标：{bands:?}"
        );
    }

    #[test]
    fn centered_band_envelope_keeps_long_line_edge_samples() {
        let mut samples = Vec::new();
        for frame in 0..10u64 {
            let b = if frame < 5 {
                TextBox::new(0.01, 0.82, 0.57, 0.06, 0.90)
            } else {
                TextBox::new(0.20, 0.82, 0.60, 0.06, 0.90)
            };
            samples.push((frame * 1000, vec![b]));
        }
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(bands.len(), 1, "长句与较短句应聚类为同一字幕带：{bands:?}");
        let roi = bands[0].roi;
        assert!(
            roi.x <= 0.01 + 1e-4,
            "居中包络不得裁掉长句有效左端点：{roi:?}"
        );
        assert!(
            roi.x + roi.w >= 0.80 - 1e-4,
            "居中包络不得裁掉长句有效右端点：{roi:?}"
        );
    }

    #[test]
    fn centered_band_envelope_ignores_single_frame_corner_outlier() {
        let mut samples = Vec::new();
        for frame in 0..4u64 {
            let b = if frame == 2 {
                TextBox::new(0.01, 0.82, 0.30, 0.06, 0.99)
            } else {
                TextBox::new(0.30, 0.82, 0.40, 0.06, 0.90)
            };
            samples.push((frame * 1000, vec![b]));
        }
        let (bands, _) = cluster_text_boxes(&samples, &AutoRoiOptions::default(), 0.0);
        assert_eq!(bands.len(), 1, "持续居中短句与单帧异常框应同簇：{bands:?}");
        let roi = bands[0].roi;
        assert!(
            roi.x >= 0.11,
            "单帧偏角异常框不得把居中主字幕 ROI 拉到贴边：{roi:?}"
        );
        assert!(
            roi.x + roi.w <= 0.89,
            "单帧偏角异常框不得拉宽居中主字幕 ROI：{roi:?}"
        );
    }

    #[test]
    fn detect_single_frame_line_boxes_keeps_overlapping_bilingual_rows_separate() {
        let top = TextBox::new(0.25, 0.820, 0.50, 0.050, 0.93);
        let bottom = TextBox::new(0.25, 0.844, 0.50, 0.052, 0.93);
        let lines = detect_single_frame_line_boxes(&[bottom, top]);
        assert_eq!(
            lines.len(),
            2,
            "显著水平重叠且纵向错位的上下双语行不得合并：{lines:?}"
        );
        assert!(lines[0].y <= lines[1].y, "行框应按 y 排序：{lines:?}");
        assert!(lines[0].y <= top.y + 1e-4, "{lines:?}");
        assert!(lines[1].y >= bottom.y - 1e-4, "{lines:?}");

        let tight_top = TextBox::new(0.25, 0.820, 0.50, 0.05, 0.93);
        let tight_bottom = TextBox::new(0.25, 0.839, 0.50, 0.05, 0.93);
        let noise = TextBox::new(0.17, 0.8295, 0.003, 0.05, 0.93);
        let clean_lines = detect_single_frame_line_boxes(&[tight_top, tight_bottom]);
        assert_eq!(
            clean_lines.len(),
            2,
            "未加噪点时应保留 2 条独立双语行：{clean_lines:?}"
        );
        let noisy_lines = detect_single_frame_line_boxes(&[tight_top, tight_bottom, noise]);
        assert_eq!(
            noisy_lines.len(),
            2,
            "极窄噪声不得桥接或拉扯原本分开的双语行：{noisy_lines:?}"
        );

        // 同一行韩文词间空格碎片仍应合并为一个紧贴行框。
        let korean = [
            TextBox::new(0.20, 0.82, 0.12, 0.052, 0.93),
            TextBox::new(0.35, 0.821, 0.15, 0.052, 0.93),
        ];
        let korean_lines = detect_single_frame_line_boxes(&korean);
        assert_eq!(
            korean_lines.len(),
            1,
            "同一行左右碎片仍应合并为单行框：{korean_lines:?}"
        );
        assert!(korean_lines[0].x <= 0.20 + 1e-4, "{korean_lines:?}");
        assert!(
            korean_lines[0].x + korean_lines[0].w >= 0.50 - 1e-4,
            "{korean_lines:?}"
        );
    }

    #[test]
    fn detect_single_frame_bands_and_lines_keeps_two_tight_lines_for_merged_bilingual_band() {
        let zh_row = TextBox::new(0.22, 0.85, 0.56, 0.05, 0.95);
        let foreign_row = TextBox::new(0.26, 0.91, 0.48, 0.04, 0.93);
        let watermark = TextBox::new(0.92, 0.93, 0.07, 0.05, 0.99);
        let top_logo = TextBox::new(0.01, 0.03, 0.22, 0.03, 0.95);
        // 故意倒序传入，验证输出 line_boxes 仍按 y 排序且剔除水印与顶部台标。
        let boxes = vec![watermark, foreign_row, zh_row, top_logo];
        let rgb = vec![0u8; 64 * 36 * 3];
        let clf = MockLineClassifier::new(|b| {
            if b.y < 0.89 {
                Ok(LineScript::Zh)
            } else {
                Ok(LineScript::Foreign)
            }
        });

        for mode in [OcrMode::Auto, OcrMode::Bilingual] {
            let res =
                detect_single_frame_bands_and_lines_with_mode(&boxes, &rgb, 64, 36, mode, &clf);
            assert_eq!(
                res.bands.len(),
                1,
                "{mode:?} 双语相邻两行应合并为 1 个 band：{:?}",
                res.bands
            );
            assert_eq!(
                res.line_boxes.len(),
                2,
                "{mode:?} 合并为 1 个 band 后仍须保留 2 个独立紧贴行框：{:?}",
                res.line_boxes
            );
            assert!(
                res.line_boxes[0].y < res.line_boxes[1].y,
                "line_boxes 应按 y 排序：{:?}",
                res.line_boxes
            );
            assert!((res.line_boxes[0].y - zh_row.y).abs() < 1e-4);
            assert!((res.line_boxes[0].h - zh_row.h).abs() < 1e-4);
            assert!((res.line_boxes[1].y - foreign_row.y).abs() < 1e-4);
            assert!((res.line_boxes[1].h - foreign_row.h).abs() < 1e-4);
        }
    }

    #[test]
    fn detect_single_frame_bands_and_lines_excludes_adjacent_filtered_row() {
        // zh_row 外扩后下沿为 0.85 + 0.05 + 0.01 = 0.91，相邻 foreign_row 中心 cy=0.925
        // 原本会被旧几何反推（±0.02 -> 0.93）误捞回；统一过滤后必须严格排除。
        let zh_row = TextBox::new(0.20, 0.85, 0.60, 0.05, 0.95);
        let adjacent_foreign = TextBox::new(0.24, 0.905, 0.52, 0.04, 0.94);
        let boxes = vec![zh_row, adjacent_foreign];
        let rgb = vec![0u8; 64 * 36 * 3];
        let clf = MockLineClassifier::new(|b| {
            if b.y < 0.89 {
                Ok(LineScript::Zh)
            } else {
                Ok(LineScript::Foreign)
            }
        });

        let res =
            detect_single_frame_bands_and_lines_with_mode(&boxes, &rgb, 64, 36, OcrMode::Zh, &clf);
        assert_eq!(res.bands.len(), 1, "{:?}", res.bands);
        assert_eq!(
            res.line_boxes.len(),
            1,
            "紧邻被排除行绝不能进入 line_boxes：{:?}",
            res.line_boxes
        );
        assert!((res.line_boxes[0].y - zh_row.y).abs() < 1e-4);
        assert!((res.line_boxes[0].h - zh_row.h).abs() < 1e-4);
    }

    #[test]
    fn detect_single_frame_bands_and_lines_empty_when_all_rows_filtered() {
        let boxes = vec![
            TextBox::new(0.22, 0.84, 0.56, 0.05, 0.95),
            TextBox::new(0.24, 0.90, 0.52, 0.04, 0.93),
        ];
        let rgb = vec![0u8; 64 * 36 * 3];
        let clf = MockLineClassifier::new(|_| Ok(LineScript::Foreign));

        let res =
            detect_single_frame_bands_and_lines_with_mode(&boxes, &rgb, 64, 36, OcrMode::Zh, &clf);
        assert!(res.bands.is_empty(), "{:?}", res.bands);
        assert!(res.line_boxes.is_empty(), "{:?}", res.line_boxes);
    }

    #[test]
    fn single_frame_top_left_isolated_char_merges_with_same_line_sentence_while_watermarks_stay_filtered(
    ) {
        // 1920×1080 左上角三行小字第 3 行：行首「哈」与长句间隔 1 个空格，
        // DBNet 将「哈」切为独立小框；该框同时踩中角落水印区与旧 w < 0.015 边界。
        let leading_char = TextBox::new(0.02, 0.125, 0.014, 0.028, 0.93);
        let sentence = TextBox::new(0.042, 0.125, 0.18, 0.028, 0.95);
        let res = detect_single_frame_bands_and_lines(&[sentence, leading_char]);
        assert_eq!(
            res.line_boxes.len(),
            1,
            "行首孤立单字应与同行右侧长句合并为完整 1 行：{:?}",
            res.line_boxes
        );
        assert_eq!(res.bands.len(), 1, "{:?}", res.bands);
        let line = res.line_boxes[0];
        assert!(
            line.x <= 0.02 + 1e-4,
            "合并后行框左边界须覆盖行首单字「哈」：{line:?}"
        );
        assert!(
            line.x + line.w >= 0.042 + 0.18 - 1e-4,
            "合并后行框右边界须覆盖整句：{line:?}"
        );

        // 右下角孤立「小玩剧」水印与左上角孤立无邻框水印仍须被过滤，不能回归。
        let bottom_right_watermark = TextBox::new(0.92, 0.93, 0.07, 0.05, 0.99);
        let watermark_res = detect_single_frame_bands_and_lines(&[bottom_right_watermark]);
        assert!(
            watermark_res.line_boxes.is_empty() && watermark_res.bands.is_empty(),
            "右下角孤立水印仍须过滤：{watermark_res:?}"
        );
        let top_left_isolated = detect_single_frame_bands_and_lines(&[leading_char]);
        assert!(
            top_left_isolated.line_boxes.is_empty() && top_left_isolated.bands.is_empty(),
            "左上角孤立无同行近邻的水印块仍须过滤：{top_left_isolated:?}"
        );

        // 多块角落水印互为同行近邻时不得互相豁免，合并后也不能借整行几何逃逸。
        for watermarks in [
            vec![
                TextBox::new(0.84, 0.93, 0.055, 0.04, 0.95),
                TextBox::new(0.905, 0.93, 0.065, 0.04, 0.95),
            ],
            vec![
                TextBox::new(0.90, 0.90, 0.03, 0.05, 0.95),
                TextBox::new(0.94, 0.918, 0.03, 0.05, 0.95),
            ],
        ] {
            let res = detect_single_frame_bands_and_lines(&watermarks);
            assert!(
                res.line_boxes.is_empty() && res.bands.is_empty(),
                "多块角落水印不得互相豁免并输出为字幕行：{watermarks:?} => {res:?}"
            );
        }
    }

    #[test]
    fn single_frame_narrow_box_cannot_use_rejected_neighbor() {
        let boxes = [
            TextBox::new(0.50, 0.40, 0.003, 0.012, 0.93),
            TextBox::new(0.505, 0.401, 0.003, 0.009, 0.93),
        ];
        let res = detect_single_frame_bands_and_lines(&boxes);
        assert!(
            res.line_boxes.is_empty(),
            "被硬高度过滤的框不得替极窄框提供近邻豁免：{:?}",
            res.line_boxes
        );
        assert!(res.bands.is_empty(), "{:?}", res.bands);
    }
}
