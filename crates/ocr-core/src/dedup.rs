use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::auto_roi::TextBox;
use crate::config::EndTimeMode;
use crate::error::{OcrError, Result};
use crate::types::{DedupAction, DedupDecision, DedupMode, FrameEntry, Roi};

/// 去重内部相似度计算的降采样目标高度上限（仅用于比较，落盘仍用原分辨率）。
///
/// 字幕多为 2~4 个汉字，高度压得过低会把细笔画抹平成一片模糊；因此降采样
/// 只把高度收敛到 64~96px，宽度随高度等比缩放（极端宽帧再做额外横向压缩）。
pub const SIMILARITY_TARGET_HEIGHT: u32 = 96;
/// 相似度计算时的高度硬下限：低于该高度不再继续纵向缩放。
pub const SIMILARITY_MIN_HEIGHT: u32 = 64;
/// 仅当原图高度超过该值时才启用降采样；较矮的 ROI 保持原样。
pub const SIMILARITY_DOWNSCALE_MAX_HEIGHT: u32 = 128;
/// 极端宽帧的横向硬上限：只做额外横向压缩，绝不牺牲纵向保底高度。
pub const SIMILARITY_MAX_WIDTH: u32 = 1280;
/// Otsu 阈值滑窗保留的有效样本数（≤5 帧的中位数）。
pub const OTSU_WINDOW: usize = 5;
/// 相似度分布分桶边界。
pub const SIM_BUCKET_LOW: f32 = 0.6;
pub const SIM_BUCKET_HIGH: f32 = 0.8;
/// Otsu 前景占比的可信上限：超过即视为「背景被整体吞成前景」（明亮背景）。
pub const OTSU_MAX_FG_RATIO: f32 = 0.5;

/// 生产环境安全上限：关键帧超过 3000 张强制落盘（文档 §3 阶段二 4）。
pub const DEFAULT_MAX_IN_MEMORY_FRAMES: usize = 3000;
/// 空白帧判定的前景像素占比下限（宁松勿严）。
pub const DEFAULT_MIN_FG_RATIO: f32 = 0.0005;
/// 默认连续空白帧数：2 fps 下 1 帧即 0.5s，足够区分前后两句短字幕。
pub const DEFAULT_BLANK_HOLD: u32 = 1;
/// 边缘/梯度文本笔画掩码的梯度下限。
///
/// 在 3×3 盒式平滑之后，明亮背景上的 ±10 独立随机噪点梯度通常 < 8；取 16
/// 可确保平滑背景噪点不会大量越过阈值，同时远低于字幕笔画的强梯度。
pub const EDGE_MIN_GRADIENT: u16 = 16;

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
        assert_eq!(data.len(), (width as usize) * (height as usize));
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
    /// 时间轴后处理：最短字幕时长（毫秒）。
    pub min_duration_ms: u64,
    /// 时间轴后处理：关键帧结束时间判定模式。
    pub end_time_mode: EndTimeMode,
}

impl Default for DedupConfig {
    fn default() -> Self {
        Self {
            mode: DedupMode::Iou,
            iou_threshold: 0.80,
            mad_threshold: 0.02,
            min_fg_ratio: DEFAULT_MIN_FG_RATIO,
            blank_hold: DEFAULT_BLANK_HOLD,
            min_duration_ms: 100,
            end_time_mode: EndTimeMode::NextFrame,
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

    /// 历史双锚点中「与上一帧足够相似」的阈值。
    ///
    /// 流式去重已改为单锚点（低于 `similarity_threshold` 必切段），该接口
    /// 仅保留以兼容既有公共 API 与外部诊断脚本，不再参与去重决策。
    pub fn prev_similarity_threshold(&self) -> f32 {
        match self.mode {
            DedupMode::Iou => (self.iou_threshold + 0.08).min(0.95),
            DedupMode::Mad => 1.0 - (self.mad_threshold * 0.6),
        }
    }

    /// 历史双锚点中「与段首仍属于同一字幕」的下限阈值。
    ///
    /// 与 [`Self::prev_similarity_threshold`] 一样仅作兼容保留，不再参与
    /// 去重决策，避免低分帧被链式规则静默丢弃。
    pub fn floor_similarity_threshold(&self) -> f32 {
        match self.mode {
            DedupMode::Iou => (self.iou_threshold - 0.15).max(0.50),
            DedupMode::Mad => 1.0 - (self.mad_threshold * 2.0),
        }
    }
}

/// 一次流式去重的完整统计，供日志与报告消费。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// 检测器判空（`boxes.is_empty()`）而被空白状态机处理的帧数。
    #[serde(default)]
    pub det_blank_filtered: usize,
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

/// 一级轻量像素差预筛：计算两帧灰度图（需同尺寸）的局部最大显著像素差（0..=255）。
///
/// 采用 2D 字符级重叠滑窗：基础格 32px，窗口 64×64、步长 32px（窗口覆盖最多
/// 2×2 个基础格；某维 `<= 64px` 时直接覆盖整条范围），统计域与 ROI 总尺寸解耦，
/// 且重叠窗口避免旧版非重叠块接缝把单个汉字笔画劈半。先预计算每个基础格的最大
/// 像素差，滑窗覆盖格最大值不超过当前 `max_local` 时直接剪枝跳过直方图扫描。
/// 每个窗口取顺序统计量（第 k 大绝对像素差），`k` 在小样本时退化为 1、其余按
/// 10% 分位并锁定在 `[2, 32]`：既能挡住同窗少量坏点与均匀压缩噪点、避免窄 ROI
/// 单点被均值放大，又能让任意大 ROI 中的稀疏单字笔画稳过阈值。
/// 尺寸不一致、空帧或数据长度非法时返回 `u8::MAX`。
pub fn frame_local_pixel_diff(prev: &GrayFrame, cur: &GrayFrame) -> u8 {
    const CELL: usize = 32;
    const WIN: usize = 64;
    const MAX_RANK: u32 = 32;

    let (width, height) = (prev.width as usize, prev.height as usize);
    if width == 0 || height == 0 || prev.width != cur.width || prev.height != cur.height {
        return u8::MAX;
    }
    let Some(total) = width.checked_mul(height) else {
        return u8::MAX;
    };
    if prev.data.len() != total || cur.data.len() != total {
        return u8::MAX;
    }

    let cells_x = width.div_ceil(CELL);
    let cells_y = height.div_ceil(CELL);
    let mut cell_max = vec![0u8; cells_x * cells_y];
    for cy in 0..cells_y {
        let y0 = cy * CELL;
        let y1 = (y0 + CELL).min(height);
        for cx in 0..cells_x {
            let x0 = cx * CELL;
            let x1 = (x0 + CELL).min(width);
            let mut m = 0u8;
            for y in y0..y1 {
                let row = y * width;
                for x in x0..x1 {
                    let idx = row + x;
                    m = m.max(prev.data[idx].abs_diff(cur.data[idx]));
                }
            }
            cell_max[cy * cells_x + cx] = m;
        }
    }

    let mut max_local: u8 = 0;
    let mut wy0 = 0usize;
    loop {
        let wy1 = (wy0 + WIN).min(height);
        let cy0 = wy0 / CELL;
        let cy1 = wy1.div_ceil(CELL).min(cells_y);
        let mut wx0 = 0usize;
        loop {
            let wx1 = (wx0 + WIN).min(width);
            let cx0 = wx0 / CELL;
            let cx1 = wx1.div_ceil(CELL).min(cells_x);

            let mut window_max: u8 = 0;
            for cy in cy0..cy1 {
                for cx in cx0..cx1 {
                    window_max = window_max.max(cell_max[cy * cells_x + cx]);
                }
            }

            if window_max > max_local {
                let mut hist = [0u32; 256];
                let mut samples: u32 = 0;
                for y in wy0..wy1 {
                    let row = y * width;
                    for x in wx0..wx1 {
                        let idx = row + x;
                        let d = prev.data[idx].abs_diff(cur.data[idx]);
                        hist[d as usize] += 1;
                        samples += 1;
                    }
                }
                if samples > 0 {
                    let k = if samples <= 4 {
                        1
                    } else {
                        samples.div_ceil(10).clamp(2, MAX_RANK)
                    };
                    let mut seen: u32 = 0;
                    let mut score: u8 = 0;
                    for value in (0..256u16).rev() {
                        seen += hist[value as usize];
                        if seen >= k {
                            score = value as u8;
                            break;
                        }
                    }
                    max_local = max_local.max(score);
                }
            }

            if wx1 >= width {
                break;
            }
            wx0 += CELL;
        }
        if wy1 >= height {
            break;
        }
        wy0 += CELL;
    }

    max_local
}

/// 将单个 ROI 裁到图像 `[0, 1]` 内；非法、无正面积或完全不可见时返回 `None`。
fn visible_roi_rect(roi: Roi) -> Option<(f64, f64, f64, f64)> {
    let vals = [roi.x, roi.y, roi.w, roi.h];
    if !vals.iter().all(|v| v.is_finite()) || roi.w <= 0.0 || roi.h <= 0.0 {
        return None;
    }
    let x = f64::from(roi.x);
    let y = f64::from(roi.y);
    let x0 = x.clamp(0.0, 1.0);
    let y0 = y.clamp(0.0, 1.0);
    let x1 = (x + f64::from(roi.w)).clamp(0.0, 1.0);
    let y1 = (y + f64::from(roi.h)).clamp(0.0, 1.0);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0, y0, x1, y1))
}

fn roi_from_rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Roi {
    let x = x0.clamp(0.0, 1.0) as f32;
    let y = y0.clamp(0.0, 1.0) as f32;
    let w = ((x1 - x0) as f32).min(1.0 - x).max(0.0);
    let h = ((y1 - y0) as f32).min(1.0 - y).max(0.0);
    Roi::new(x, y, w, h)
}

/// 计算两个归一化 ROI 的最小包围并集，并 clamp 到 `[0, 1]`。
///
/// 先独立剔除非法（非有限 / 宽高非正）及裁边后无面积的输入，只对剩余可见矩形求并；
/// 仅一项有效时返回该可见矩形；两项均无效时返回 `None`。
pub fn union_roi(a: Roi, b: Roi) -> Option<Roi> {
    match (visible_roi_rect(a), visible_roi_rect(b)) {
        (None, None) => None,
        (Some(rect), None) | (None, Some(rect)) => {
            let (x0, y0, x1, y1) = rect;
            Some(roi_from_rect(x0, y0, x1, y1))
        }
        (Some(ra), Some(rb)) => {
            let x0 = ra.0.min(rb.0);
            let y0 = ra.1.min(rb.1);
            let x1 = ra.2.max(rb.2);
            let y1 = ra.3.max(rb.3);
            Some(roi_from_rect(x0, y0, x1, y1))
        }
    }
}

/// 将全图归一化 ROI 映射为水平窄行带 `band` 内部的归一化坐标 `[0, 1]`。
///
/// 映射前先将 `target` 与 `band` 求交；端点加法、求交与归一化均以 `f64` 中间值
/// 计算，避免正跨度被提前舍入成零。无交集或行带非法时返回 `None`。
pub fn relative_roi_in_band(target: Roi, band: Roi) -> Option<Roi> {
    let band_vals = [band.x, band.y, band.w, band.h];
    if !band_vals.iter().all(|v| v.is_finite()) || band.w <= 0.0 || band.h <= 0.0 {
        return None;
    }
    let bx = f64::from(band.x);
    let by = f64::from(band.y);
    let band_x0 = bx.clamp(0.0, 1.0);
    let band_y0 = by.clamp(0.0, 1.0);
    let band_x1 = (bx + f64::from(band.w)).clamp(0.0, 1.0);
    let band_y1 = (by + f64::from(band.h)).clamp(0.0, 1.0);
    let band_w = band_x1 - band_x0;
    let band_h = band_y1 - band_y0;
    if band_w <= 0.0 || band_h <= 0.0 {
        return None;
    }

    let t_vals = [target.x, target.y, target.w, target.h];
    if !t_vals.iter().all(|v| v.is_finite()) || target.w <= 0.0 || target.h <= 0.0 {
        return None;
    }
    let tx = f64::from(target.x);
    let ty = f64::from(target.y);
    let tx0 = tx.clamp(0.0, 1.0);
    let ty0 = ty.clamp(0.0, 1.0);
    let tx1 = (tx + f64::from(target.w)).clamp(0.0, 1.0);
    let ty1 = (ty + f64::from(target.h)).clamp(0.0, 1.0);

    let ix0 = tx0.max(band_x0);
    let iy0 = ty0.max(band_y0);
    let ix1 = tx1.min(band_x1);
    let iy1 = ty1.min(band_y1);
    if ix1 <= ix0 || iy1 <= iy0 {
        return None;
    }

    let x = ((ix0 - band_x0) / band_w).clamp(0.0, 1.0);
    let y = ((iy0 - band_y0) / band_h).clamp(0.0, 1.0);
    let w = ((ix1 - ix0) / band_w).clamp(0.0, 1.0 - x);
    let h = ((iy1 - iy0) / band_h).clamp(0.0, 1.0 - y);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let xf = x as f32;
    let yf = y as f32;
    let wf = (w as f32).min(1.0 - xf).max(0.0);
    let hf = (h as f32).min(1.0 - yf).max(0.0);
    if wf <= 0.0 || hf <= 0.0 {
        return None;
    }
    Some(Roi::new(xf, yf, wf, hf))
}

/// 从带内 RGB24 缓冲区按相对 ROI 精确裁出子矩形。
///
/// 返回 `(rgb, width, height)`；端点加法与像素缩放使用 `f64` 中间值并以向外取整
/// 约束到整数图像边界，保证输出宽高均 ≥ 2 且不丢失已覆盖像素；输入缓冲区长度
/// 不符、ROI 非法或原图任一边小于 2 时返回 `None`。
pub fn crop_rgb24_subrect(
    rgb: &[u8],
    img_w: u32,
    img_h: u32,
    rel_roi: Roi,
) -> Option<(Vec<u8>, u32, u32)> {
    let expected = (img_w as usize)
        .checked_mul(img_h as usize)?
        .checked_mul(3)?;
    if rgb.len() != expected || img_w < 2 || img_h < 2 {
        return None;
    }
    let vals = [rel_roi.x, rel_roi.y, rel_roi.w, rel_roi.h];
    if !vals.iter().all(|v| v.is_finite()) || rel_roi.w <= 0.0 || rel_roi.h <= 0.0 {
        return None;
    }
    let rx = f64::from(rel_roi.x);
    let ry = f64::from(rel_roi.y);
    let rx0 = rx.clamp(0.0, 1.0);
    let ry0 = ry.clamp(0.0, 1.0);
    let rx1 = (rx + f64::from(rel_roi.w)).clamp(0.0, 1.0);
    let ry1 = (ry + f64::from(rel_roi.h)).clamp(0.0, 1.0);
    if rx1 <= rx0 || ry1 <= ry0 {
        return None;
    }

    let clamp_axis = |start_f: f64, end_f: f64, len: u32| -> Option<(u32, u32)> {
        let scale = f64::from(len);
        let mut start = (start_f * scale).floor().clamp(0.0, scale) as u32;
        let mut end = (end_f * scale).ceil().clamp(0.0, scale) as u32;
        if end < start {
            std::mem::swap(&mut start, &mut end);
        }
        if end - start < 2 {
            if start + 2 <= len {
                end = start + 2;
            } else if len >= 2 {
                start = len - 2;
                end = len;
            } else {
                return None;
            }
        }
        if start >= end || end > len {
            return None;
        }
        Some((start, end))
    };

    let (x0, x1) = clamp_axis(rx0, rx1, img_w)?;
    let (y0, y1) = clamp_axis(ry0, ry1, img_h)?;
    let crop_w = x1 - x0;
    let crop_h = y1 - y0;
    let row_bytes = crop_w as usize * 3;
    let mut out = Vec::with_capacity(row_bytes * crop_h as usize);
    for y in y0..y1 {
        let row_start = (y as usize * img_w as usize + x0 as usize) * 3;
        let row_end = row_start + row_bytes;
        out.extend_from_slice(&rgb[row_start..row_end]);
    }
    Some((out, crop_w, crop_h))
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
///
/// 两个掩码都为空（`union == 0`）时返回 `0.0`，绝不返回 `1.0`：空掩码
/// 本身不携带任何「相似」证据，误判重复会静默丢帧。需要更保守时由
/// [`similarity`] 及流式相似度计算回退到 MAD 相似度。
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
        0.0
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

/// 去重内部盒式降采样：只做「保笔画」的温和缩放。
///
/// - 原图高度 `<= 128` 时不缩放，保留原始分辨率（短 ROI 不会被压成一条线）；
/// - 高度 `> 128` 时按整数倍缩到 `64~96px`，宽度随高度等比缩放；
/// - 仅当等比缩放后宽度仍 `> SIMILARITY_MAX_WIDTH` 时追加横向压缩，
///   纵向高度保持不变。
///
/// 只用于相似度计算；原分辨率 RGB 帧保持不变用于落盘。
pub fn downsample_for_similarity(gray: GrayFrame) -> GrayFrame {
    let GrayFrame {
        width,
        height,
        data,
    } = gray;
    if width == 0 || height == 0 {
        return GrayFrame::new(width, height, data);
    }

    // 纵向缩放因子：优先保证输出高度落在 [SIMILARITY_MIN_HEIGHT, TARGET]。
    let target_fy = if height > SIMILARITY_DOWNSCALE_MAX_HEIGHT {
        height.div_ceil(SIMILARITY_TARGET_HEIGHT).max(1)
    } else {
        1
    };
    let min_fy = (height / SIMILARITY_MIN_HEIGHT).max(1);
    let fy = target_fy.min(min_fy);

    // 横向先与纵向等比；极端宽帧再单独追加横向因子，绝不降低高度。
    let mut fx = fy;
    // 用 div_ceil 判断，避免 2561 这类宽度在 fx=2 时得到 1281 而漏掉一次压缩。
    while fx < width && width.div_ceil(fx) > SIMILARITY_MAX_WIDTH {
        fx += 1;
    }

    if fx <= 1 && fy <= 1 {
        return GrayFrame::new(width, height, data);
    }

    let (width_us, height_us) = (width as usize, height as usize);
    let next_w = width.div_ceil(fx);
    let next_h = height.div_ceil(fy);
    let (fx_us, fy_us) = (fx as usize, fy as usize);
    let mut next = Vec::with_capacity((next_w as usize) * (next_h as usize));
    for y in 0..next_h as usize {
        let sy0 = (y * fy_us).min(height_us - 1);
        let sy1 = ((y + 1) * fy_us).min(height_us);
        for x in 0..next_w as usize {
            let sx0 = (x * fx_us).min(width_us - 1);
            let sx1 = ((x + 1) * fx_us).min(width_us);
            let mut sum = 0u64;
            let mut count = 0u64;
            for sy in sy0..sy1 {
                let row = sy * width_us;
                for sx in sx0..sx1 {
                    sum += data[row + sx] as u64;
                    count += 1;
                }
            }
            next.push((sum / count.max(1)) as u8);
        }
    }
    GrayFrame::new(next_w, next_h, next)
}

/// 3×3 盒式均值平滑（边界像素取可用邻居）。
///
/// 作用：抹掉 ±10 量级的逐像素随机噪点，同时对字幕笔画的强边缘几乎无损，
/// 让后续边缘掩码只在真实笔画处触发，避免明亮背景噪点导致过分割。
fn box_blur3x3(gray: &GrayFrame) -> Vec<u8> {
    let (w, h) = (gray.width as usize, gray.height as usize);
    if w == 0 || h == 0 || gray.data.len() != w * h {
        return gray.data.clone();
    }
    let data = &gray.data;
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        let y0 = y.saturating_sub(1);
        let y1 = (y + 1).min(h - 1);
        for x in 0..w {
            let x0 = x.saturating_sub(1);
            let x1 = (x + 1).min(w - 1);
            let mut sum = 0u32;
            let mut count = 0u32;
            for yy in y0..=y1 {
                let row = yy * w;
                for xx in x0..=x1 {
                    sum += data[row + xx] as u32;
                    count += 1;
                }
            }
            out[y * w + x] = (sum / count.max(1)) as u8;
        }
    }
    out
}

/// 同一尺度灰度图上的局部梯度强度（中央差分 `|dx| + |dy|`，截断到 255）。
///
/// 字幕笔画（白字黑边 / 黄字 / 灰字）在平滑背景上具有显著局部梯度，
/// 而大面积明亮背景（亮墙 / 天空 / 渐变）梯度接近 0，因此该掩码不会被
/// 「背景占 99% 前景」的全局 Otsu 结果带偏。
fn gradient_magnitude(data: &[u8], width: u32, height: u32) -> Vec<u16> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || data.len() != w * h {
        return Vec::new();
    }
    let mut grad = vec![0u16; w * h];
    for y in 0..h {
        let ym = y.saturating_sub(1);
        let yp = (y + 1).min(h - 1);
        for x in 0..w {
            let xm = x.saturating_sub(1);
            let xp = (x + 1).min(w - 1);
            let dx = data[y * w + xp].abs_diff(data[y * w + xm]) as u16;
            let dy = data[yp * w + x].abs_diff(data[ym * w + x]) as u16;
            grad[y * w + x] = (dx + dy).min(255);
        }
    }
    grad
}

/// 基于梯度分布（均值 + 1.5 倍标准差）与硬下限的自适应阈值。
///
/// 稀疏文字的大量 0 梯度不会把阈值拉得过低；1.5σ 提高对成片随机噪点的
/// 容忍度，`EDGE_MIN_GRADIENT` 再挡住平滑渐变，避免纯背景被当成笔画。
fn edge_threshold(grad: &[u16]) -> u16 {
    if grad.is_empty() {
        return 255;
    }
    let n = grad.len() as f64;
    let sum: f64 = grad.iter().map(|&v| v as f64).sum();
    let mean = sum / n;
    let variance = grad
        .iter()
        .map(|&v| {
            let d = v as f64 - mean;
            d * d
        })
        .sum::<f64>()
        / n;
    let std = variance.max(0.0).sqrt();
    (mean + 1.5 * std)
        .ceil()
        .max(EDGE_MIN_GRADIENT as f64)
        .min(255.0) as u16
}

/// 3x3 膨胀：把细笔画边缘连成更稳定的文本块，降低亚像素抖动对 IoU 的影响。
fn dilate3x3(mask: &[bool], width: u32, height: u32) -> Vec<bool> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || mask.len() != w * h {
        return Vec::new();
    }
    let mut out = vec![false; w * h];
    for y in 0..h {
        let y0 = y.saturating_sub(1);
        let y1 = (y + 1).min(h - 1);
        for x in 0..w {
            if !mask[y * w + x] {
                continue;
            }
            let x0 = x.saturating_sub(1);
            let x1 = (x + 1).min(w - 1);
            for yy in y0..=y1 {
                let row = yy * w;
                for xx in x0..=x1 {
                    out[row + xx] = true;
                }
            }
        }
    }
    out
}

/// 边缘/梯度文本笔画掩码，阈值与掩码均在同一尺度灰度图上计算。
///
/// 先做一次 3×3 盒式平滑，再计算梯度：独立随机噪点被显著削弱，字幕笔画
/// 的强边缘基本保留，从而避免明亮背景 ±10 噪声被当作笔画导致过分割。
fn edge_stroke_mask(gray: &GrayFrame) -> Vec<bool> {
    let smoothed = box_blur3x3(gray);
    let grad = gradient_magnitude(&smoothed, gray.width, gray.height);
    if grad.is_empty() {
        return Vec::new();
    }
    let threshold = edge_threshold(&grad);
    let mask: Vec<bool> = grad.iter().map(|&v| v > threshold).collect();
    dilate3x3(&mask, gray.width, gray.height)
}

/// 两个掩码的 IoU；两边都为空时返回 `None`（没有可比证据，交由 MAD 回退）。
fn mask_iou(a: &[bool], b: &[bool]) -> Option<f32> {
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let has_a = a.iter().any(|&bit| bit);
    let has_b = b.iter().any(|&bit| bit);
    if !has_a && !has_b {
        return None;
    }
    Some(foreground_iou(a, b))
}

fn mask_fg_ratio(mask: &[bool]) -> f32 {
    if mask.is_empty() {
        return 0.0;
    }
    mask.iter().filter(|&&bit| bit).count() as f32 / mask.len() as f32
}

/// 全图 Otsu 是否可信：前景占比合理（不是空掩码，也没有把静态背景整体吞掉）。
///
/// 明亮背景（亮墙 / 天空 / 渐变）下 Otsu 常把 90%+ 的背景划成前景，
/// 两句完全不同的短字幕仍会得到 ~0.98 的虚高 IoU，此类掩码必须让位给
/// 边缘笔画掩码。
fn otsu_masks_reliable(a: &[bool], b: &[bool]) -> bool {
    let ra = mask_fg_ratio(a);
    let rb = mask_fg_ratio(b);
    ra > 0.0 && rb > 0.0 && ra <= OTSU_MAX_FG_RATIO && rb <= OTSU_MAX_FG_RATIO
}

/// IoU 模式核心：可信 Otsu 优先，背景主导时改用边缘/梯度笔画掩码。
///
/// - 暗背景 / 正常对比度：Otsu 前景占比小且稳定，直接用它，避免边缘
///   轮廓对轻微位移过于敏感；此时**惰性跳过**边缘计算，每帧省两次
///   梯度 + 膨胀；
/// - 明亮背景：Otsu 前景占比异常高，改用边缘掩码，使不同短字幕的笔画
///   差异真正拉低分数；
/// - Otsu 双空：需要边缘掩码补齐证据；
/// - 单边为空 / 前景占比正常：直接采用 Otsu 差异，不额外计算边缘；
/// - 两类掩码都为空时回退 MAD，绝不返回 1.0 静默判重。
fn iou_similarity(prev: &GrayFrame, cur: &GrayFrame, otsu: Option<u8>) -> f32 {
    let (otsu_a, otsu_b) = match otsu {
        Some(t) => (binarize_with(prev, t), binarize_with(cur, t)),
        None => (binarize(prev), binarize(cur)),
    };
    let otsu_iou = mask_iou(&otsu_a, &otsu_b);
    if otsu_masks_reliable(&otsu_a, &otsu_b) {
        return otsu_iou.unwrap_or(0.0);
    }

    let fg_a = mask_fg_ratio(&otsu_a);
    let fg_b = mask_fg_ratio(&otsu_b);
    // 惰性边缘计算：仅当 Otsu 前景占比过高（明亮背景）或双空时才算梯度。
    let needs_edge =
        fg_a > OTSU_MAX_FG_RATIO || fg_b > OTSU_MAX_FG_RATIO || (fg_a == 0.0 && fg_b == 0.0);
    if !needs_edge {
        return otsu_iou.unwrap_or(0.0);
    }

    let edge = mask_iou(&edge_stroke_mask(prev), &edge_stroke_mask(cur));
    match (edge, otsu_iou) {
        (Some(edge), _) => edge,
        (None, Some(otsu)) => otsu,
        (None, None) => (1.0 - mad(&prev.data, &cur.data)).clamp(0.0, 1.0),
    }
}

/// 相似度分数（0~1，越大越相似），供决策与日志。
pub fn similarity(prev: &GrayFrame, cur: &GrayFrame, cfg: &DedupConfig) -> f32 {
    match cfg.mode {
        DedupMode::Iou => iou_similarity(prev, cur, None),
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
        DedupMode::Iou => iou_similarity(prev, cur, otsu),
        DedupMode::Mad => 1.0 - mad(&prev.data, &cur.data),
    }
}

/// 0.1ms 级局部网格静止快筛：逐条带比较步长 2 采样的平均绝对灰度差。
///
/// 仅当所有条带（横向最多 12 个）归一化 MAD 都 `< 0.004` 时返回 `true`，
/// 任何局部小字变化都会让对应条带的 MAD 明显超标，因此不会漏检。
pub fn frames_locally_static(prev: &GrayFrame, cur: &GrayFrame) -> bool {
    const STRIPS: usize = 12;
    const MAX_STRIP_MAD: f32 = 0.004;

    if prev.width != cur.width || prev.height != cur.height {
        return false;
    }
    let w = prev.width as usize;
    let h = prev.height as usize;
    if w == 0 || h == 0 {
        return prev.data.len() == cur.data.len();
    }
    if prev.data.len() != w * h || cur.data.len() != w * h {
        return false;
    }

    let strips = w.min(STRIPS);
    for s in 0..strips {
        let x0 = s * w / strips;
        let x1 = (s + 1) * w / strips;
        let mut sum = 0u64;
        let mut count = 0u64;
        let mut y = 0usize;
        while y < h {
            let row = y * w;
            let mut x = x0;
            while x < x1 {
                sum += prev.data[row + x].abs_diff(cur.data[row + x]) as u64;
                count += 1;
                x += 2;
            }
            y += 2;
        }
        if count > 0 {
            let strip_mad = sum as f32 / (count as f32 * 255.0);
            if strip_mad >= MAX_STRIP_MAD {
                return false;
            }
        }
    }
    true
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

/// 兼容别名：流式去重判定结果（含 verdict / score / timestamp）。
pub type DedupVerdict = ScoredVerdict;

/// 归一化文字区域外接框（坐标范围 `[0.0, 1.0]`）。
#[derive(Debug, Clone, Copy)]
struct NormalizedRect {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl NormalizedRect {
    fn full() -> Self {
        Self {
            x0: 0.0,
            y0: 0.0,
            x1: 1.0,
            y1: 1.0,
        }
    }

    fn width(self) -> f32 {
        (self.x1 - self.x0).max(0.0)
    }

    fn height(self) -> f32 {
        (self.y1 - self.y0).max(0.0)
    }

    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    fn bbox_iou(self, other: Self) -> f32 {
        let ix0 = self.x0.max(other.x0);
        let iy0 = self.y0.max(other.y0);
        let ix1 = self.x1.min(other.x1);
        let iy1 = self.y1.min(other.y1);
        let inter = (ix1 - ix0).max(0.0) * (iy1 - iy0).max(0.0);
        let union = self.width() * self.height() + other.width() * other.height() - inter;
        if union <= f32::EPSILON {
            0.0
        } else {
            inter / union
        }
    }

    fn width_ratio(self, other: Self) -> f32 {
        let a = self.width();
        let b = other.width();
        let max_w = a.max(b);
        if max_w <= f32::EPSILON {
            1.0
        } else {
            a.min(b) / max_w
        }
    }

    fn expand_clamped(self, pad_x: f32, pad_y: f32) -> Self {
        Self {
            x0: (self.x0 - pad_x).clamp(0.0, 1.0),
            y0: (self.y0 - pad_y).clamp(0.0, 1.0),
            x1: (self.x1 + pad_x).clamp(0.0, 1.0),
            y1: (self.y1 + pad_y).clamp(0.0, 1.0),
        }
    }

    fn pixel_bounds(self, width: u32, height: u32) -> (usize, usize, usize, usize) {
        let w = width as f32;
        let h = height as f32;
        let x0 = (self.x0 * w).floor().clamp(0.0, w) as usize;
        let y0 = (self.y0 * h).floor().clamp(0.0, h) as usize;
        let x1 = (self.x1 * w).ceil().clamp(0.0, w) as usize;
        let y1 = (self.y1 * h).ceil().clamp(0.0, h) as usize;
        (x0, y0, x1, y1)
    }
}

fn union_boxes_rect(boxes: &[TextBox]) -> NormalizedRect {
    if boxes.is_empty() {
        return NormalizedRect::full();
    }
    let mut x0 = 1.0f32;
    let mut y0 = 1.0f32;
    let mut x1 = 0.0f32;
    let mut y1 = 0.0f32;
    for b in boxes {
        let bx0 = b.x.min(b.x + b.w).clamp(0.0, 1.0);
        let by0 = b.y.min(b.y + b.h).clamp(0.0, 1.0);
        let bx1 = b.x.max(b.x + b.w).clamp(0.0, 1.0);
        let by1 = b.y.max(b.y + b.h).clamp(0.0, 1.0);
        x0 = x0.min(bx0);
        y0 = y0.min(by0);
        x1 = x1.max(bx1);
        y1 = y1.max(by1);
    }
    NormalizedRect { x0, y0, x1, y1 }
}

fn crop_gray(gray: &GrayFrame, rect: NormalizedRect) -> GrayFrame {
    let w = gray.width as usize;
    let h = gray.height as usize;
    if w == 0 || h == 0 || gray.data.len() != w * h {
        return gray.clone();
    }
    let (x0, y0, x1, y1) = rect.pixel_bounds(gray.width, gray.height);
    let cw = x1.saturating_sub(x0);
    let ch = y1.saturating_sub(y0);
    if cw < 4 || ch < 4 {
        return gray.clone();
    }
    let mut data = Vec::with_capacity(cw * ch);
    for y in y0..y1 {
        let row = y * w;
        data.extend_from_slice(&gray.data[row + x0..row + x1]);
    }
    GrayFrame::new(cw as u32, ch as u32, data)
}

/// 水平切分灰度帧的 `[x0, x1)` 子区域，用于局部文字框内的分格相似度比较。
fn slice_horizontal(gray: &GrayFrame, x0: usize, x1: usize) -> GrayFrame {
    let w = gray.width as usize;
    let h = gray.height as usize;
    if w == 0 || h == 0 || gray.data.len() != w * h {
        return gray.clone();
    }
    let x0 = x0.min(w);
    let x1 = x1.min(w).max(x0);
    let cw = x1.saturating_sub(x0);
    if cw == 0 {
        return GrayFrame::new(0, 0, Vec::new());
    }
    let mut data = Vec::with_capacity(cw * h);
    for y in 0..h {
        let row = y * w;
        data.extend_from_slice(&gray.data[row + x0..row + x1]);
    }
    GrayFrame::new(cw as u32, h as u32, data)
}

/// 有状态去重器：只维护「段首锚点」。
///
/// - 与段首 `sim_anchor >= threshold` 判重；
/// - `sim_anchor < threshold` 一律切新段并重置 `anchor = cur`，绝不因
///   「与上一帧相似」在低分时强制丢弃（那会把不同短字幕串成一句）。
pub struct DedupStream {
    cfg: DedupConfig,
    anchor: Option<GrayFrame>,
    /// 当前锚点帧对应的检测文字框（归一化坐标）。
    anchor_boxes: Vec<TextBox>,
    /// 显式区分锚点来源：`true` 为文本锚点（`anchor_boxes` 有效），
    /// `false` 为像素路径建立的锚点（不能按紧贴文本框几何与整带比较）。
    anchor_has_text: bool,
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
            anchor_boxes: Vec::new(),
            anchor_has_text: false,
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
            return self.handle_blank_frame(timestamp_ms);
        }

        self.blank_run = 0;
        // 只在去重内部降采样：原分辨率帧仍由 pipeline 用于落盘。
        let cur = downsample_for_similarity(frame);
        // Otsu 阈值必须与掩码生成在同一尺度的降采样图上计算，消除尺度失配。
        self.update_otsu(&cur.data);

        if self.closed || self.anchor.is_none() {
            self.anchor = Some(cur);
            self.anchor_boxes.clear();
            self.anchor_has_text = false;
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
        // 单锚点：低于阈值必定切段，绝不在低分时用「与上一帧相似」强行丢弃。
        if sim_anchor >= threshold {
            self.current_segment_len += 1;
            ScoredVerdict {
                verdict: FrameVerdict::Duplicate,
                score: sim_anchor,
                timestamp_ms,
            }
        } else {
            self.settle_segment();
            self.anchor = Some(cur);
            self.anchor_boxes.clear();
            self.anchor_has_text = false;
            self.current_segment_len = 1;
            self.stats.kept_frames += 1;
            ScoredVerdict {
                verdict: FrameVerdict::NewSegment,
                score: sim_anchor,
                timestamp_ms,
            }
        }
    }

    /// 带检测文字框的流式推入：以检测器判空作为真空白，并按文字框几何与局部
    /// 区域做去重，避免静止高纹理背景把短/长字幕切换或字形变化吞掉。
    pub fn push_with_text_boxes(
        &mut self,
        frame: GrayFrame,
        timestamp_ms: u64,
        boxes: &[TextBox],
    ) -> ScoredVerdict {
        self.stats.total_frames += 1;

        if boxes.is_empty() {
            self.stats.det_blank_filtered += 1;
            return self.handle_blank_frame(timestamp_ms);
        }

        self.blank_run = 0;
        let cur = downsample_for_similarity(frame);
        self.update_otsu(&cur.data);

        if self.closed || self.anchor.is_none() {
            self.reset_anchor(cur, boxes);
            return ScoredVerdict {
                verdict: FrameVerdict::NewSegment,
                score: 1.0,
                timestamp_ms,
            };
        }

        // 像素路径建立的锚点没有文本框，恢复时先按整帧像素相似度判断是否同段；
        // 属于原段则仅补建文本锚点，不重切段、不丢失段起点与段内累计。
        if !self.anchor_has_text {
            let threshold = self.cfg.similarity_threshold();
            let otsu = self.median_otsu();
            let sim = {
                let anchor = self.anchor.as_ref().expect("anchor 已确认存在");
                similarity_with_otsu(anchor, &cur, &self.cfg, otsu)
            };
            self.record_similarity(sim);
            if sim >= threshold {
                self.current_segment_len += 1;
                self.anchor_boxes = boxes.to_vec();
                self.anchor_has_text = true;
                return ScoredVerdict {
                    verdict: FrameVerdict::Duplicate,
                    score: sim,
                    timestamp_ms,
                };
            }
            self.settle_segment();
            self.reset_anchor(cur, boxes);
            return ScoredVerdict {
                verdict: FrameVerdict::NewSegment,
                score: sim,
                timestamp_ms,
            };
        }

        let anchor_rect = union_boxes_rect(&self.anchor_boxes);
        let cur_rect = union_boxes_rect(boxes);
        let geom_iou = anchor_rect.bbox_iou(cur_rect);
        let width_ratio = anchor_rect.width_ratio(cur_rect);
        let width_delta = (anchor_rect.width() - cur_rect.width()).abs();
        let center_dx =
            (((anchor_rect.x0 + anchor_rect.x1) - (cur_rect.x0 + cur_rect.x1)) * 0.5).abs();
        if (width_delta > 0.06 && width_ratio < 0.78)
            || (geom_iou < 0.70 && (width_delta > 0.06 || center_dx > 0.05))
        {
            let score = geom_iou.min(width_ratio);
            self.settle_segment();
            self.reset_anchor(cur, boxes);
            return ScoredVerdict {
                verdict: FrameVerdict::NewSegment,
                score,
                timestamp_ms,
            };
        }

        let threshold = self.cfg.similarity_threshold();
        let otsu = self.median_otsu();
        let local_rect = anchor_rect.union(cur_rect).expand_clamped(0.03, 0.08);
        let (sim, forced_split) = {
            let anchor = self.anchor.as_ref().expect("anchor 已确认存在");
            if anchor.width == cur.width && anchor.height == cur.height {
                let anchor_crop = crop_gray(anchor, local_rect);
                let cur_crop = crop_gray(&cur, local_rect);
                let sim_local = similarity_with_otsu(&anchor_crop, &cur_crop, &self.cfg, otsu);
                let crop_w = anchor_crop.width.min(cur_crop.width);
                let crop_h = anchor_crop.height.min(cur_crop.height);
                let num_cells =
                    ((crop_w as f32 / (crop_h.max(1) as f32 * 1.4)).round() as usize).clamp(1, 8);
                let mut min_cell_sim: Option<f32> = None;
                if num_cells >= 2
                    && crop_w as usize / num_cells >= 8
                    && anchor_crop.width == cur_crop.width
                    && anchor_crop.height == cur_crop.height
                {
                    let width_us = anchor_crop.width as usize;
                    let local_w = local_rect.width();
                    for cell in 0..num_cells {
                        let x0 = cell * width_us / num_cells;
                        let x1 = (cell + 1) * width_us / num_cells;
                        // 换算回整帧 ROI 归一化 x 区间，仅覆盖文本框的有效格才投票。
                        let cell_x1 = local_rect.x0 + (x0 as f32 / width_us as f32) * local_w;
                        let cell_x2 = local_rect.x0 + (x1 as f32 / width_us as f32) * local_w;
                        let cell_w = cell_x2 - cell_x1;
                        if cell_w <= f32::EPSILON {
                            continue;
                        }
                        let covered = self.anchor_boxes.iter().chain(boxes.iter()).any(|b| {
                            let bx0 = b.x.min(b.x + b.w).clamp(0.0, 1.0);
                            let bx1 = b.x.max(b.x + b.w).clamp(0.0, 1.0);
                            let inter = (cell_x2.min(bx1) - cell_x1.max(bx0)).max(0.0);
                            inter / cell_w >= 0.40
                        });
                        if !covered {
                            continue;
                        }
                        let anchor_cell = slice_horizontal(&anchor_crop, x0, x1);
                        let cur_cell = slice_horizontal(&cur_crop, x0, x1);
                        let cell_sim =
                            similarity_with_otsu(&anchor_cell, &cur_cell, &self.cfg, otsu);
                        min_cell_sim = Some(match min_cell_sim {
                            Some(prev) => prev.min(cell_sim),
                            None => cell_sim,
                        });
                    }
                }
                if let Some(min_sim) = min_cell_sim {
                    let cell_threshold = match self.cfg.mode {
                        DedupMode::Iou => 0.72_f64.min(threshold as f64) as f32,
                        DedupMode::Mad => 0.96_f64.min(threshold as f64) as f32,
                    };
                    if min_sim < cell_threshold {
                        (sim_local.min(min_sim), true)
                    } else {
                        (sim_local, false)
                    }
                } else {
                    (sim_local, false)
                }
            } else {
                (similarity_with_otsu(anchor, &cur, &self.cfg, otsu), false)
            }
        };
        self.record_similarity(sim);

        if !forced_split && sim >= threshold {
            self.current_segment_len += 1;
            ScoredVerdict {
                verdict: FrameVerdict::Duplicate,
                score: sim,
                timestamp_ms,
            }
        } else {
            self.settle_segment();
            self.reset_anchor(cur, boxes);
            ScoredVerdict {
                verdict: FrameVerdict::NewSegment,
                score: sim,
                timestamp_ms,
            }
        }
    }

    fn handle_blank_frame(&mut self, timestamp_ms: u64) -> ScoredVerdict {
        if self.blank_run == 0 {
            self.first_blank_ms = timestamp_ms;
        }
        self.blank_run += 1;
        // 空白帧不更新锚点/上一帧：防止字幕淡入淡出把同一句拆成多段。
        let verdict = if !self.closed && self.blank_run >= self.cfg.blank_hold.max(1) {
            self.closed = true;
            self.anchor = None;
            self.anchor_boxes.clear();
            self.anchor_has_text = false;
            self.settle_segment();
            FrameVerdict::SegmentEnd
        } else {
            FrameVerdict::Blank
        };
        ScoredVerdict {
            verdict,
            score: 0.0,
            timestamp_ms: self.first_blank_ms,
        }
    }

    fn reset_anchor(&mut self, frame: GrayFrame, boxes: &[TextBox]) {
        self.anchor = Some(frame);
        self.anchor_boxes = boxes.to_vec();
        self.anchor_has_text = true;
        self.closed = false;
        self.current_segment_len = 1;
        self.stats.kept_frames += 1;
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
                source: None,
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

    // ------------------------------------------------------------------
    // 回归夹具：1728x161 明亮背景 + 2~4 个「伪汉字」笔画。
    // ------------------------------------------------------------------

    const BRIGHT_W: u32 = 1728;
    const BRIGHT_H: u32 = 161;
    const BRIGHT_BG: u8 = 205;
    const BRIGHT_INK: u8 = 24;

    fn fill_rect(
        data: &mut [u8],
        dims: (u32, u32),
        x: u32,
        y: u32,
        rect_w: u32,
        rect_h: u32,
        value: u8,
    ) {
        let (width, height) = dims;
        let x1 = (x + rect_w).min(width);
        let y1 = (y + rect_h).min(height);
        for yy in y..y1 {
            let row = (yy * width) as usize;
            for xx in x..x1 {
                data[row + xx as usize] = value;
            }
        }
    }

    fn glyph_hash(mut value: u32) -> u32 {
        value ^= value >> 16;
        value = value.wrapping_mul(0x7feb_352d);
        value ^= value >> 15;
        value = value.wrapping_mul(0x846c_a68b);
        value ^= value >> 16;
        value
    }

    /// 在 44x52 的字符格内画几条横/竖笔画，模拟汉字的高局部梯度。
    fn draw_fake_glyph(data: &mut [u8], width: u32, height: u32, x0: u32, y0: u32, seed: u32) {
        for k in 0..6u32 {
            let v = glyph_hash(seed.wrapping_add(k.wrapping_mul(0x9e37_79b9)));
            let sx = x0 + v % 34;
            let sy = y0 + (v >> 8) % 42;
            let len = 12 + (v >> 16) % 20;
            if v & 1 == 0 {
                fill_rect(data, (width, height), sx, sy, len, 4, BRIGHT_INK);
            } else {
                fill_rect(data, (width, height), sx, sy, 4, len, BRIGHT_INK);
            }
        }
    }

    /// 明亮近纯色背景（轻微横向亮度渐变）+ 指定数量的伪汉字。
    fn bright_sentence_frame(glyphs: u32, seed: u32) -> GrayFrame {
        let (width, height) = (BRIGHT_W, BRIGHT_H);
        let mut data = Vec::with_capacity((width * height) as usize);
        for _y in 0..height {
            for x in 0..width {
                let lift = (x * 4 / width) as u8;
                data.push(BRIGHT_BG - 2 + lift);
            }
        }
        let cell_w = 52u32;
        let start_x = width.saturating_sub(glyphs * cell_w) / 2;
        let y0 = height.saturating_sub(56) / 2 + 2;
        for i in 0..glyphs {
            draw_fake_glyph(
                &mut data,
                width,
                height,
                start_x + i * cell_w + 4,
                y0,
                seed.wrapping_add(i.wrapping_mul(0x85eb_ca6b)),
            );
        }
        GrayFrame::new(width, height, data)
    }

    /// 同一句字幕 + 背景 ±2 压缩噪点（文字保持不动）。
    fn bright_sentence_frame_noisy(glyphs: u32, seed: u32, noise_seed: u32) -> GrayFrame {
        let mut frame = bright_sentence_frame(glyphs, seed);
        let (width, height) = (frame.width, frame.height);
        for y in 0..height {
            for x in 0..width {
                let index = (y * width + x) as usize;
                if frame.data[index] >= BRIGHT_BG - 8 {
                    let noise = glyph_hash(
                        noise_seed ^ x.wrapping_mul(73_856_093) ^ y.wrapping_mul(19_349_663),
                    ) % 5;
                    frame.data[index] =
                        (frame.data[index] as i16 + noise as i16 - 2).clamp(0, 255) as u8;
                }
            }
        }
        frame
    }

    // ------------------------------------------------------------------
    // 320x96 明亮背景 + 固定笔画 + 逐帧独立 ±10 均匀噪声夹具。
    // ------------------------------------------------------------------

    const SMALL_W: u32 = 320;
    const SMALL_H: u32 = 96;

    /// 确定性均匀噪声，范围 `[-amp, amp]`。
    fn uniform_noise(seed: u32, index: usize) -> i16 {
        let v = glyph_hash(seed ^ (index as u32).wrapping_mul(2_654_435_761));
        (v % 21) as i16 - 10
    }

    /// 320x96 明亮背景 + 指定数量固定笔画；`noise` 为 `Some(seed)` 时叠加
    /// 每个像素独立 ±10 均匀噪声（两帧用不同 seed 即逐帧独立噪声）。
    fn small_bright_frame(glyphs: u32, seed: u32, noise: Option<u32>) -> GrayFrame {
        let (width, height) = (SMALL_W, SMALL_H);
        let mut data = vec![BRIGHT_BG; (width * height) as usize];
        let cell_w = 56u32;
        let start_x = width.saturating_sub(glyphs * cell_w) / 2;
        for i in 0..glyphs {
            draw_fake_glyph(
                &mut data,
                width,
                height,
                start_x + i * cell_w + 6,
                20,
                seed.wrapping_add(i.wrapping_mul(0x85eb_ca6b)),
            );
        }
        if let Some(noise_seed) = noise {
            for (index, value) in data.iter_mut().enumerate() {
                *value = (*value as i16 + uniform_noise(noise_seed, index)).clamp(0, 255) as u8;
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
    fn stream_closes_segment_on_single_blank() {
        let mut stream = DedupStream::new(DedupConfig::default());
        let a = bar_frame(40, 10, 4, 6);
        let blank = bar_frame(40, 10, 0, 0);

        assert_eq!(stream.push(a.clone(), 0).verdict, FrameVerdict::NewSegment);
        assert_eq!(stream.push(a.clone(), 500).verdict, FrameVerdict::Duplicate);
        // 默认 blank_hold = 1：2 fps 下 1 帧空白（0.5s）即确认字幕结束。
        let v1 = stream.push(blank.clone(), 1000);
        assert_eq!(v1.verdict, FrameVerdict::SegmentEnd);
        assert_eq!(v1.timestamp_ms, 1000, "end 应回填为首个空白帧时间");
        // 字幕段已关闭，后续空白不再重复发 SegmentEnd。
        assert_eq!(
            stream.push(blank.clone(), 1500).verdict,
            FrameVerdict::Blank
        );
        // 空白后同句重新出现 → 新段（不并入旧段）
        assert_eq!(stream.push(a, 2000).verdict, FrameVerdict::NewSegment);
    }

    #[test]
    fn single_blank_resets_anchor_and_keeps_next_subtitle() {
        let mut stream = DedupStream::new(DedupConfig::default());
        assert_eq!(DedupConfig::default().blank_hold, 1);
        let a = bar_frame(40, 10, 4, 6);
        let blank = bar_frame(40, 10, 0, 0);
        assert_eq!(stream.push(a.clone(), 0).verdict, FrameVerdict::NewSegment);
        // 0.5s 空白立即重置锚点，避免前后两句短字幕被串到同一段。
        assert_eq!(stream.push(blank, 500).verdict, FrameVerdict::SegmentEnd);
        assert_eq!(stream.push(a, 1000).verdict, FrameVerdict::NewSegment);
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
    fn single_anchor_splits_when_anchor_drifts_below_threshold() {
        let mut stream = DedupStream::new(DedupConfig::default());
        // k=0 起段；k=1..=11 与段首仍 >= 0.8，继续判重。
        for k in 0..=11 {
            let verdict = stream.push(drift_frame(k), k as u64 * 500);
            if k == 0 {
                assert_eq!(verdict.verdict, FrameVerdict::NewSegment);
            } else {
                assert_eq!(
                    verdict.verdict,
                    FrameVerdict::Duplicate,
                    "k={k} 与段首仍应判重，score={}",
                    verdict.score
                );
            }
        }
        // k=12：与段首 IoU 已跌破 0.8。即使与上一帧（k=11）高度相似，
        // 单锚点规则也必须切段，绝不在低分时链式吞帧。
        let verdict = stream.push(drift_frame(12), 12 * 500);
        assert_eq!(verdict.verdict, FrameVerdict::NewSegment);
        assert!(verdict.score < 0.80, "score={}", verdict.score);
        // k=13 相对新锚点（k=12）恢复判重。
        let verdict = stream.push(drift_frame(13), 13 * 500);
        assert_eq!(verdict.verdict, FrameVerdict::Duplicate);
        assert!(verdict.score >= 0.80, "score={}", verdict.score);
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
                0.0
            } else {
                inter as f32 / union as f32
            }
        }

        assert_eq!(foreground_iou(&[], &[]), 0.0);
        // 两边都为空时绝不返回 1.0（空掩码不构成「相似」证据）。
        assert_eq!(foreground_iou(&[false; 7], &[false; 7]), 0.0);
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
            det_blank_filtered: 0,
        };
        assert_eq!(
            stats.summary(),
            "dedup 统计：总帧 100，保留 80（80.0%），单帧段 10（12.5%），相似度分布 [<0.6: 3 | 0.6-0.8: 5 | >=0.8: 7]，耗时 250 ms"
        );
    }

    #[test]
    fn similarity_downsample_preserves_stroke_height() {
        // 典型字幕 ROI 1728x161：只缩 2x 到 864x81（高度 64~96），
        // 不再像旧实现那样压成 216x20 把 2~4 个汉字抹平。
        let typical = GrayFrame::new(1728, 161, vec![200; 1728 * 161]);
        let reduced = downsample_for_similarity(typical);
        assert_eq!(reduced.width, 864);
        assert!(
            (SIMILARITY_MIN_HEIGHT..=SIMILARITY_TARGET_HEIGHT).contains(&reduced.height),
            "height={}",
            reduced.height
        );
        assert_eq!(
            reduced.data.len(),
            (reduced.width * reduced.height) as usize
        );
        assert!(reduced.data.iter().all(|&v| v == 200));

        // 高度 <= 128 的 ROI 保持原分辨率（不触发纵向缩放）。
        let shallow = GrayFrame::new(1280, 100, vec![200; 1280 * 100]);
        assert_eq!(downsample_for_similarity(shallow.clone()), shallow);
        let at_limit = GrayFrame::new(1280, 128, vec![10; 1280 * 128]);
        assert_eq!(downsample_for_similarity(at_limit.clone()), at_limit);

        // 高度刚超过 128：缩到 64~96，宽度等比。
        let just_over = GrayFrame::new(1280, 129, vec![50; 1280 * 129]);
        let reduced = downsample_for_similarity(just_over);
        assert_eq!(reduced.width, 640);
        assert!(
            (SIMILARITY_MIN_HEIGHT..=SIMILARITY_TARGET_HEIGHT).contains(&reduced.height),
            "height={}",
            reduced.height
        );

        // 极端宽帧只追加横向压缩，纵向高度仍保底。
        let ultra_wide = GrayFrame::new(3840, 161, vec![80; 3840 * 161]);
        let reduced = downsample_for_similarity(ultra_wide);
        assert!(reduced.width <= SIMILARITY_MAX_WIDTH, "{}", reduced.width);
        assert!(
            (SIMILARITY_MIN_HEIGHT..=SIMILARITY_TARGET_HEIGHT).contains(&reduced.height),
            "height={}",
            reduced.height
        );

        // 窄帧/矮帧保持原样。
        let small = GrayFrame::new(100, 20, vec![10; 2000]);
        assert_eq!(downsample_for_similarity(small.clone()), small);
        let short = GrayFrame::new(1280, 16, vec![10; 1280 * 16]);
        assert_eq!(downsample_for_similarity(short.clone()), short);
    }

    #[test]
    fn bright_background_short_subtitles_switch_creates_new_segments() {
        let cfg = DedupConfig::default();
        let mut stream = DedupStream::new(cfg);
        // 不同短句（2/2/3/4 字），每句持续 2 帧（2 fps 下约 1.0s）。
        let sentences = [(2u32, 0x11u32), (2, 0x77), (3, 0x22), (4, 0x33)];
        let mut timestamp = 0u64;
        for (glyphs, seed) in sentences {
            let frame = bright_sentence_frame(glyphs, seed);
            let first = stream.push(frame.clone(), timestamp);
            assert_eq!(
                first.verdict,
                FrameVerdict::NewSegment,
                "{glyphs} 字短句切换被误判为 Duplicate，score={}",
                first.score
            );
            timestamp += 500;
            let second = stream.push(frame, timestamp);
            assert_eq!(
                second.verdict,
                FrameVerdict::Duplicate,
                "{glyphs} 字同一句第二帧应判重，score={}",
                second.score
            );
            timestamp += 500;
        }
        assert_eq!(stream.finish().kept_frames, sentences.len() as u64);

        // 明亮背景下 2 字 vs 4 字必须明显低于 0.6。
        let two = downsample_for_similarity(bright_sentence_frame(2, 0x11));
        let four = downsample_for_similarity(bright_sentence_frame(4, 0x33));
        let score = similarity(&two, &four, &cfg);
        assert!(score < 0.6, "明亮背景 2 字 vs 4 字 IoU 仍偏高：{score}");

        // 同一句字幕在背景噪点下仍应保持 >= 0.85，避免反向误切。
        let clean = downsample_for_similarity(bright_sentence_frame(2, 0x11));
        let noisy = downsample_for_similarity(bright_sentence_frame_noisy(2, 0x11, 0x99));
        let stable = similarity(&clean, &noisy, &cfg);
        assert!(stable >= 0.85, "同一句在噪点下相似度骤降：{stable}");
    }

    #[test]
    fn one_blank_frame_between_short_subtitles_resets_anchor() {
        let mut stream = DedupStream::new(DedupConfig::default());
        let blank = GrayFrame::new(
            BRIGHT_W,
            BRIGHT_H,
            vec![BRIGHT_BG; (BRIGHT_W * BRIGHT_H) as usize],
        );
        let a = bright_sentence_frame(2, 0x11);
        let b = bright_sentence_frame(3, 0x22);
        let c = bright_sentence_frame(4, 0x33);

        assert_eq!(stream.push(a, 0).verdict, FrameVerdict::NewSegment);
        // 0.5s 空白（2 fps 下的 1 帧）立即关闭上一段并重置锚点。
        assert_eq!(
            stream.push(blank.clone(), 500).verdict,
            FrameVerdict::SegmentEnd
        );
        assert_eq!(stream.push(b, 1000).verdict, FrameVerdict::NewSegment);
        assert_eq!(stream.push(blank, 1500).verdict, FrameVerdict::SegmentEnd);
        assert_eq!(stream.push(c, 2000).verdict, FrameVerdict::NewSegment);
        assert_eq!(stream.finish().kept_frames, 3);
    }

    #[test]
    fn last_three_seconds_two_short_subtitles_are_kept() {
        let mut stream = DedupStream::new(DedupConfig::default());
        let first = bright_sentence_frame(2, 0x51);
        let second = bright_sentence_frame(4, 0x62);
        let start_ms = 110_000u64;

        // 113s 视频末尾 3 秒、2 fps：前 3 帧一句，后 3 帧另一句，中间无空白。
        for k in 0..3u64 {
            let expected = if k == 0 {
                FrameVerdict::NewSegment
            } else {
                FrameVerdict::Duplicate
            };
            let verdict = stream.push(first.clone(), start_ms + k * 500);
            assert_eq!(verdict.verdict, expected, "首句 k={k}");
        }
        for k in 0..3u64 {
            let expected = if k == 0 {
                FrameVerdict::NewSegment
            } else {
                FrameVerdict::Duplicate
            };
            let verdict = stream.push(second.clone(), start_ms + (3 + k) * 500);
            assert_eq!(
                verdict.verdict, expected,
                "末句 k={k}，score={}",
                verdict.score
            );
        }

        let stats = stream.finish();
        assert_eq!(stats.kept_frames, 2, "末尾两句短字幕都必须保留");
        assert_eq!(stats.single_frame_segments, 0);
    }

    #[test]
    fn empty_masks_on_non_blank_frames_fall_back_to_mad() {
        // 平滑纵向渐变：范围足够大（非空白），但梯度只有 2，低于笔画下限。
        let build = |ascending: bool| {
            let (width, height) = (8u32, 16u32);
            let mut data = Vec::with_capacity((width * height) as usize);
            for y in 0..height {
                let value = if ascending {
                    100 + y as u8
                } else {
                    115 - y as u8
                };
                data.extend(std::iter::repeat(value).take(width as usize));
            }
            GrayFrame::new(width, height, data)
        };
        let a = build(true);
        let b = build(false);
        assert!(!is_blank(&a, DEFAULT_MIN_FG_RATIO));
        assert!(!is_blank(&b, DEFAULT_MIN_FG_RATIO));
        assert!(edge_stroke_mask(&a).iter().all(|&bit| !bit));
        assert!(edge_stroke_mask(&b).iter().all(|&bit| !bit));

        // otsu = 255 让 Otsu 掩码也全空；union == 0 时不得返回 1.0。
        let cfg = DedupConfig::default();
        let score = similarity_with_otsu(&a, &b, &cfg, Some(255));
        assert!(score < 0.999, "空掩码不得返回 1.0：{score}");
        let expected = 1.0 - mad(&a.data, &b.data);
        assert!(
            (score - expected).abs() < 1e-6,
            "应回退 MAD：score={score} expected={expected}"
        );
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

    #[test]
    fn bright_pm10_independent_noise_keeps_same_subtitle_similar() {
        let cfg = DedupConfig::default();
        // 320x96 明亮背景（灰度 205）+ 固定暗色笔画；两帧各自独立的 ±10 均匀噪声。
        let a = small_bright_frame(3, 0xA1, Some(0x1234_5678));
        let b = small_bright_frame(3, 0xA1, Some(0x8765_4321));
        let score = similarity(&a, &b, &cfg);
        assert!(score >= 0.85, "同一句在 ±10 独立噪声下不应误切：{score}");
    }

    #[test]
    fn bright_pm10_noise_still_splits_different_short_sentences() {
        let cfg = DedupConfig::default();
        let two = small_bright_frame(2, 0x11, Some(0xAAAA_0001));
        let four = small_bright_frame(4, 0x33, Some(0xAAAA_0002));
        let score = similarity(&two, &four, &cfg);
        assert!(score < 0.6, "明亮背景 2 字 vs 4 字仍应切段：{score}");
    }

    #[test]
    fn downsample_handles_extreme_dimensions_without_panic() {
        for (width, height) in [(1u32, 1u32), (1, 129), (2561, 80)] {
            let frame = GrayFrame::new(width, height, vec![17u8; (width * height) as usize]);
            let reduced = downsample_for_similarity(frame);
            assert!(
                reduced.width <= SIMILARITY_MAX_WIDTH,
                "{width}x{height} 降采样输出宽度越界：{}",
                reduced.width
            );
            assert_eq!(
                reduced.data.len(),
                (reduced.width * reduced.height) as usize,
                "{width}x{height} 输出数据长度不匹配"
            );
        }
    }

    #[test]
    fn explicit_blank_hold_two_tolerates_single_blank_flicker() {
        let cfg = DedupConfig {
            blank_hold: 2,
            ..Default::default()
        };
        let mut stream = DedupStream::new(cfg);
        let text = bright_sentence_frame(2, 0x11);
        let blank = GrayFrame::new(
            BRIGHT_W,
            BRIGHT_H,
            vec![BRIGHT_BG; (BRIGHT_W * BRIGHT_H) as usize],
        );

        assert_eq!(
            stream.push(text.clone(), 0).verdict,
            FrameVerdict::NewSegment
        );
        // 单帧空白闪烁：未达 blank_hold=2，只记 Blank，字幕段不关闭。
        assert_eq!(stream.push(blank.clone(), 500).verdict, FrameVerdict::Blank);
        assert_eq!(
            stream.push(text.clone(), 1000).verdict,
            FrameVerdict::Duplicate,
            "单帧闪烁后同句不应被切成新段"
        );
        // 连续两帧空白才确认结束。
        assert_eq!(
            stream.push(blank.clone(), 1500).verdict,
            FrameVerdict::Blank
        );
        assert_eq!(stream.push(blank, 2000).verdict, FrameVerdict::SegmentEnd);
        assert_eq!(stream.finish().kept_frames, 1);
    }

    #[test]
    fn det_empty_boxes_on_textured_background_is_blank_then_short_subtitle_starts_segment() {
        let mut stream = DedupStream::new(DedupConfig::default());
        let mut bg = Vec::with_capacity((BRIGHT_W * BRIGHT_H) as usize);
        for y in 0..BRIGHT_H {
            for x in 0..BRIGHT_W {
                let base =
                    80 + ((x / 7 + y / 5) % 3) as u8 * 40 + ((x / 11 + y / 3) % 2) as u8 * 20;
                bg.push(base);
            }
        }
        let bg_frame = GrayFrame::new(BRIGHT_W, BRIGHT_H, bg.clone());
        let blank = stream.push_with_text_boxes(bg_frame, 30_000, &[]);
        assert_eq!(blank.verdict, FrameVerdict::Blank);

        let mut with_text = bg;
        draw_fake_glyph(&mut with_text, BRIGHT_W, BRIGHT_H, 800, 50, 0x1234);
        draw_fake_glyph(&mut with_text, BRIGHT_W, BRIGHT_H, 850, 50, 0x5678);
        let frame = GrayFrame::new(BRIGHT_W, BRIGHT_H, with_text);
        let boxes = [TextBox::new(
            790.0 / BRIGHT_W as f32,
            40.0 / BRIGHT_H as f32,
            120.0 / BRIGHT_W as f32,
            80.0 / BRIGHT_H as f32,
            0.9,
        )];
        let first = stream.push_with_text_boxes(frame, 31_000, &boxes);
        assert_eq!(first.verdict, FrameVerdict::NewSegment);
        assert_eq!(stream.stats().det_blank_filtered, 1);
    }

    #[test]
    fn short_to_long_text_box_cuts_new_segment_on_static_background() {
        let mut stream = DedupStream::new(DedupConfig::default());
        let short_frame = bright_sentence_frame(2, 0x11);
        let long_frame = bright_sentence_frame(9, 0x22);
        let short_box = [TextBox::new(0.43, 0.25, 0.07, 0.50, 0.9)];
        let long_box = [TextBox::new(0.36, 0.25, 0.28, 0.50, 0.9)];

        assert_eq!(
            stream
                .push_with_text_boxes(short_frame, 0, &short_box)
                .verdict,
            FrameVerdict::NewSegment
        );
        let second = stream.push_with_text_boxes(long_frame, 500, &long_box);
        assert_eq!(second.verdict, FrameVerdict::NewSegment);
        assert_eq!(stream.finish().kept_frames, 2);
    }

    #[test]
    fn unchanged_glyphs_with_changing_outside_background_are_duplicate() {
        let (width, height) = (640u32, 128u32);
        let mut a_data = vec![120u8; (width * height) as usize];
        draw_fake_glyph(&mut a_data, width, height, 240, 38, 0x1111);
        draw_fake_glyph(&mut a_data, width, height, 310, 38, 0x2222);
        let a = GrayFrame::new(width, height, a_data.clone());

        // 只有文字框并集外扩区域（x≈204..436, y≈21..107）之外发生剧烈背景变化。
        let mut b_data = a_data;
        for y in 0..height {
            for x in 0..width {
                let in_local = (204..=436).contains(&x) && (21..=107).contains(&y);
                if !in_local {
                    b_data[(y * width + x) as usize] =
                        if (x / 8 + y / 8) % 2 == 0 { 10 } else { 250 };
                }
            }
        }
        let b = GrayFrame::new(width, height, b_data);
        let boxes = [TextBox::new(0.35, 0.25, 0.30, 0.50, 0.9)];

        let mut stream = DedupStream::new(DedupConfig::default());
        assert_eq!(
            stream.push_with_text_boxes(a, 0, &boxes).verdict,
            FrameVerdict::NewSegment
        );
        let verdict = stream.push_with_text_boxes(b, 500, &boxes);
        assert_eq!(
            verdict.verdict,
            FrameVerdict::Duplicate,
            "框内字形未变时不应因框外背景变化拆段，score={}",
            verdict.score
        );
    }

    #[test]
    fn text_boxes_ignores_moving_background_in_gap_between_two_boxes() {
        let (width, height) = (640u32, 128u32);
        let mut a_data = vec![BRIGHT_BG; (width * height) as usize];
        // 两段分立的相同字幕框：x=128..256 与 x=384..512，y=32..96。
        for x0 in [145u32, 401u32] {
            fill_rect(&mut a_data, (width, height), x0, 45, 50, 6, BRIGHT_INK);
            fill_rect(&mut a_data, (width, height), x0, 58, 6, 30, BRIGHT_INK);
            fill_rect(&mut a_data, (width, height), x0 + 24, 58, 30, 6, BRIGHT_INK);
            fill_rect(&mut a_data, (width, height), x0 + 44, 58, 6, 30, BRIGHT_INK);
        }
        let a = GrayFrame::new(width, height, a_data.clone());

        // 两个文本框间隙（x=256..384）与外扩边距（x=108..128、512..532）
        // 发生剧烈背景亮度变化（平滑过渡，避免边界伪梯度），字形保持完全一致。
        let mut b_data = a_data;
        for y in 0..height {
            for x in 0..width {
                let value = if (256..384).contains(&x) {
                    // 间隙内由 205 平滑降到 20 再回升，平均亮度差约 90。
                    let dist = (x as i32 - 320).abs();
                    (20 + dist * 185 / 64).min(205) as u8
                } else if (108..128).contains(&x) {
                    (80 + (x as i32 - 108) * 125 / 20) as u8
                } else if (512..532).contains(&x) {
                    (205 - (x as i32 - 512) * 125 / 20) as u8
                } else {
                    continue;
                };
                b_data[(y * width + x) as usize] = value;
            }
        }
        let b = GrayFrame::new(width, height, b_data);
        let boxes = [
            TextBox::new(0.20, 0.25, 0.20, 0.50, 0.9),
            TextBox::new(0.60, 0.25, 0.20, 0.50, 0.9),
        ];

        let mut stream = DedupStream::new(DedupConfig::default());
        assert_eq!(
            stream.push_with_text_boxes(a, 0, &boxes).verdict,
            FrameVerdict::NewSegment
        );
        let verdict = stream.push_with_text_boxes(b, 500, &boxes);
        assert_eq!(
            verdict.verdict,
            FrameVerdict::Duplicate,
            "纯背景间隙/边距变化不应触发强制切段，score={}",
            verdict.score
        );
        assert_eq!(stream.finish().kept_frames, 1);
    }

    #[test]
    fn equal_width_box_glyph_change_cuts_new_segment() {
        let (width, height) = (640u32, 128u32);
        let make = |seed: u32| {
            let mut data = vec![BRIGHT_BG; (width * height) as usize];
            draw_fake_glyph(&mut data, width, height, 200, 34, seed);
            draw_fake_glyph(&mut data, width, height, 270, 34, seed.wrapping_add(0x99));
            draw_fake_glyph(&mut data, width, height, 340, 34, seed.wrapping_add(0x123));
            GrayFrame::new(width, height, data)
        };
        let a = make(0xAAAA);
        let b = make(0xBBBB);
        let boxes = [TextBox::new(0.25, 0.20, 0.50, 0.60, 0.9)];

        let mut stream = DedupStream::new(DedupConfig::default());
        assert_eq!(
            stream.push_with_text_boxes(a.clone(), 0, &boxes).verdict,
            FrameVerdict::NewSegment
        );
        assert_eq!(
            stream.push_with_text_boxes(a, 500, &boxes).verdict,
            FrameVerdict::Duplicate
        );
        let changed = stream.push_with_text_boxes(b, 1000, &boxes);
        assert_eq!(
            changed.verdict,
            FrameVerdict::NewSegment,
            "等宽框内字形变化应切新段，score={}",
            changed.score
        );
    }

    #[test]
    fn text_boxes_absorbs_small_db_box_jitter_without_splitting() {
        let frame = bright_sentence_frame(2, 0x33);
        // 同字幕 2 字窄框：帧 2 框宽从 0.10 微抖到 0.13（|Δw|=0.03 < 0.06，
        // 但 width_ratio≈0.77 < 0.78），应被绝对死区吸收而不拆段。
        let narrow_box = [TextBox::new(0.45, 0.25, 0.10, 0.50, 0.9)];
        let jittered_box = [TextBox::new(0.435, 0.25, 0.13, 0.50, 0.9)];

        let mut stream = DedupStream::new(DedupConfig::default());
        assert_eq!(
            stream
                .push_with_text_boxes(frame.clone(), 0, &narrow_box)
                .verdict,
            FrameVerdict::NewSegment
        );
        let second = stream.push_with_text_boxes(frame, 500, &jittered_box);
        assert_eq!(
            second.verdict,
            FrameVerdict::Duplicate,
            "短字幕检测框轻微抖动不应拆段，score={}",
            second.score
        );
        assert_eq!(stream.finish().kept_frames, 1);
    }

    #[test]
    fn text_boxes_splits_single_char_difference_like_shifu() {
        let (width, height) = (640u32, 128u32);
        let make = |left_seed: u32, right_seed: u32| {
            let mut data = vec![BRIGHT_BG; (width * height) as usize];
            draw_fake_glyph(&mut data, width, height, 230, 34, left_seed);
            draw_fake_glyph(&mut data, width, height, 345, 34, right_seed);
            GrayFrame::new(width, height, data)
        };
        // 左字完全一致，仅右字局部笔画改变（模拟「师父 → 师傅」）。
        let before = make(0x1111, 0x2222);
        let after = make(0x1111, 0x3333);
        let boxes = [TextBox::new(0.35, 0.25, 0.30, 0.50, 0.9)];

        let mut stream = DedupStream::new(DedupConfig::default());
        assert_eq!(
            stream.push_with_text_boxes(before, 0, &boxes).verdict,
            FrameVerdict::NewSegment
        );
        let changed = stream.push_with_text_boxes(after, 500, &boxes);
        assert_eq!(
            changed.verdict,
            FrameVerdict::NewSegment,
            "框内单侧单字变化应被水平分格检出并拆段，score={}",
            changed.score
        );
        assert_eq!(stream.finish().kept_frames, 2);
    }

    #[test]
    fn frames_locally_static_detects_small_single_glyph_change() {
        let (width, height) = (320u32, 96u32);
        let base = GrayFrame::new(width, height, vec![100u8; (width * height) as usize]);
        assert!(frames_locally_static(&base, &base.clone()));

        let mut changed = base.data.clone();
        for y in 40..48 {
            for x in 100..108 {
                changed[(y * width + x) as usize] = 255;
            }
        }
        let changed = GrayFrame::new(width, height, changed);
        assert!(
            !frames_locally_static(&base, &changed),
            "单个局部小字块变化不得被判为静止"
        );
    }

    #[test]
    fn push_with_text_boxes_respects_thresholds_below_previous_clamps() {
        // 1) Iou 模式下配置 iou_threshold = 0.65（< 0.85）：当两帧局部相似度落在 [0.65, 0.85) 时，
        //    移除 .max(0.85) 后应判重（Duplicate），而阈值 0.85 时会切新段。
        let (width, height) = (320u32, 64u32);
        let mut a_data = vec![20u8; (width * height) as usize];
        // 绘制一个窄白条 x=[100, 140), y=[20, 44)（40x24 = 960 像素）
        fill_rect(&mut a_data, (width, height), 100, 20, 40, 24, 240);
        let mut b_data = vec![20u8; (width * height) as usize];
        // 向右微移 6px：x=[106, 146), y=[20, 44)，IoU = 34 / 46 ≈ 0.739（介于 0.65 与 0.85 之间）
        fill_rect(&mut b_data, (width, height), 106, 20, 40, 24, 240);

        let a = GrayFrame::new(width, height, a_data);
        let b = GrayFrame::new(width, height, b_data);
        // 用单宽大框保证不会触发几何切段，也不会因水平分格 cell_threshold 触发强制切段。
        let boxes = [TextBox::new(0.28, 0.25, 0.22, 0.50, 0.9)];

        let loose_iou = DedupConfig {
            mode: DedupMode::Iou,
            iou_threshold: 0.65,
            ..Default::default()
        };
        let mut stream_loose = DedupStream::new(loose_iou);
        assert_eq!(
            stream_loose
                .push_with_text_boxes(a.clone(), 0, &boxes)
                .verdict,
            FrameVerdict::NewSegment
        );
        let verdict = stream_loose.push_with_text_boxes(b.clone(), 500, &boxes);
        assert!(
            (0.65..0.85).contains(&verdict.score),
            "测试帧相似度应落在 [0.65, 0.85)，实际 {}",
            verdict.score
        );
        assert_eq!(
            verdict.verdict,
            FrameVerdict::Duplicate,
            "iou_threshold=0.65 不应被 0.85 静默覆盖"
        );

        let strict_iou = DedupConfig {
            mode: DedupMode::Iou,
            iou_threshold: 0.85,
            ..Default::default()
        };
        let mut stream_strict = DedupStream::new(strict_iou);
        assert_eq!(
            stream_strict.push_with_text_boxes(a, 0, &boxes).verdict,
            FrameVerdict::NewSegment
        );
        assert_eq!(
            stream_strict.push_with_text_boxes(b, 500, &boxes).verdict,
            FrameVerdict::NewSegment
        );

        // 2) Mad 模式下配置 mad_threshold = 0.05（similarity_threshold = 0.95 < 0.985）：
        //    局部全像素偏移 +8 亮度（MAD = 8/255 ≈ 0.0314，相似度 ≈ 0.9686）应判 Duplicate。
        let mut m1 = vec![40u8; (width * height) as usize];
        fill_rect(&mut m1, (width, height), 100, 20, 40, 24, 200);
        let mut m2 = vec![48u8; (width * height) as usize];
        fill_rect(&mut m2, (width, height), 100, 20, 40, 24, 208);
        let mf1 = GrayFrame::new(width, height, m1);
        let mf2 = GrayFrame::new(width, height, m2);

        let loose_mad = DedupConfig {
            mode: DedupMode::Mad,
            mad_threshold: 0.05,
            ..Default::default()
        };
        let mut stream_mad = DedupStream::new(loose_mad);
        assert_eq!(
            stream_mad.push_with_text_boxes(mf1, 0, &boxes).verdict,
            FrameVerdict::NewSegment
        );
        let mad_verdict = stream_mad.push_with_text_boxes(mf2, 500, &boxes);
        assert!(
            (0.95..0.985).contains(&mad_verdict.score),
            "MAD 相似度应落在 [0.95, 0.985)，实际 {}",
            mad_verdict.score
        );
        assert_eq!(
            mad_verdict.verdict,
            FrameVerdict::Duplicate,
            "mad_threshold=0.05 不应被 0.985 静默覆盖"
        );
    }

    #[test]
    #[should_panic]
    fn gray_frame_new_panics_on_length_mismatch() {
        let _ = GrayFrame::new(4, 4, vec![0u8; 15]);
    }

    #[test]
    fn dedup_config_phase3_defaults_are_backward_compatible() {
        let cfg = DedupConfig::default();
        assert_eq!(cfg.min_duration_ms, 100);
        assert_eq!(cfg.end_time_mode, EndTimeMode::NextFrame);
        let custom = DedupConfig {
            min_duration_ms: 250,
            end_time_mode: EndTimeMode::LastFrame,
            ..Default::default()
        };
        assert_eq!(custom.min_duration_ms, 250);
        assert_eq!(custom.end_time_mode, EndTimeMode::LastFrame);
    }

    #[test]
    fn local_pixel_diff_identical_is_zero_and_bad_inputs_are_max() {
        let frame = GrayFrame::new(640, 48, vec![120; 640 * 48]);
        assert_eq!(frame_local_pixel_diff(&frame, &frame), 0);

        let mismatched = GrayFrame::new(320, 48, vec![120; 320 * 48]);
        assert_eq!(frame_local_pixel_diff(&frame, &mismatched), u8::MAX);
        let empty = GrayFrame::new(0, 0, Vec::new());
        assert_eq!(frame_local_pixel_diff(&empty, &empty), u8::MAX);
        let empty_w = GrayFrame::new(0, 4, Vec::new());
        assert_eq!(frame_local_pixel_diff(&empty_w, &empty_w), u8::MAX);
    }

    #[test]
    fn local_pixel_diff_uniform_compression_noise_below_default_threshold() {
        let (w, h) = (640u32, 48u32);
        let n = (w * h) as usize;
        let mut prev = vec![128u8; n];
        let mut cur = vec![128u8; n];
        for (index, (p, c)) in prev.iter_mut().zip(cur.iter_mut()).enumerate() {
            let n1 = (glyph_hash(0x1111 ^ index as u32) % 9) as i16 - 4;
            let n2 = (glyph_hash(0x2222 ^ index as u32) % 9) as i16 - 4;
            *p = (128 + n1).clamp(0, 255) as u8;
            *c = (128 + n2).clamp(0, 255) as u8;
        }
        let prev = GrayFrame::new(w, h, prev);
        let cur = GrayFrame::new(w, h, cur);
        assert!(
            frame_local_pixel_diff(&prev, &cur) < 25,
            "±4 均匀压缩噪点不应触发默认阈值 25"
        );
    }

    #[test]
    fn local_pixel_diff_single_hot_pixel_below_default_threshold() {
        let (w, h) = (640u32, 48u32);
        let base = vec![128u8; (w * h) as usize];
        let mut cur = base.clone();
        cur[(24 * w + 320) as usize] = 255;
        let prev = GrayFrame::new(w, h, base);
        let cur = GrayFrame::new(w, h, cur);
        assert!(
            frame_local_pixel_diff(&prev, &cur) < 25,
            "单个坏点不应触发默认阈值 25"
        );
    }

    #[test]
    fn local_pixel_diff_detects_small_text_block_in_wide_band() {
        let (w, h) = (640u32, 48u32);
        let base = vec![20u8; (w * h) as usize];
        let mut cur = base.clone();
        fill_rect(&mut cur, (w, h), 300, 12, 24, 24, 220);
        let area_ratio = (24.0 * 24.0) / (640.0 * 48.0);
        assert!(area_ratio < 0.02);
        let prev = GrayFrame::new(w, h, base);
        let cur = GrayFrame::new(w, h, cur);
        assert!(
            frame_local_pixel_diff(&prev, &cur) >= 25,
            "宽行带内 24x24 短字块绝不能漏检"
        );
    }

    #[test]
    fn local_pixel_diff_ungridded_strokes_are_detected() {
        let (w, h) = (33u32, 17u32);
        let prev_data = vec![20u8; (w * h) as usize];
        let mut cur_data = prev_data.clone();
        for y in (1..h).step_by(2) {
            for x in 4..11 {
                cur_data[(y * w + x) as usize] = 220;
            }
        }
        let prev = GrayFrame::new(w, h, prev_data);
        let cur = GrayFrame::new(w, h, cur_data);
        assert!(
            frame_local_pixel_diff(&prev, &cur) >= 25,
            "未落在旧采样网格上的笔画必须被检测"
        );

        let prev = GrayFrame::new(2, 2, vec![0; 4]);
        let cur = GrayFrame::new(2, 2, vec![0, 0, 255, 255]);
        assert!(
            frame_local_pixel_diff(&prev, &cur) >= 25,
            "2x2 仅底行变化必须被检测"
        );
    }

    #[test]
    fn local_pixel_diff_narrow_tail_single_pixel_is_ignored() {
        let (w, h) = (625u32, 48u32);
        let prev_data = vec![128u8; (w * h) as usize];
        let mut cur_data = prev_data.clone();
        cur_data[(24 * w + 624) as usize] = 255;
        let prev = GrayFrame::new(w, h, prev_data);
        let cur = GrayFrame::new(w, h, cur_data);
        assert!(
            frame_local_pixel_diff(&prev, &cur) < 25,
            "窄尾块单点坏点不得因分母骤减而过线"
        );
    }

    #[test]
    fn local_pixel_diff_wide_roi_sparse_single_glyph_crossing_seam() {
        let (w, h) = (1920u32, 160u32);
        let base = vec![20u8; (w * h) as usize];
        let mut cur = base.clone();
        // 48×48 外框 (x=152..200, y=56..104)，故意跨越旧块接缝 x=160；
        // 双横 + 双竖笔画共 188 px，低对比灰差 150。
        let mut stroke_pixels = 0usize;
        for x in 152u32..200 {
            for y in [60u32, 61] {
                let idx = (y * w + x) as usize;
                if cur[idx] == 20 {
                    cur[idx] = 170;
                    stroke_pixels += 1;
                }
            }
        }
        for y in 56u32..104 {
            for x in [172u32, 173] {
                let idx = (y * w + x) as usize;
                if cur[idx] == 20 {
                    cur[idx] = 170;
                    stroke_pixels += 1;
                }
            }
        }
        assert!(
            (180..=220).contains(&stroke_pixels),
            "模拟稀疏笔画像素数应落在 180~220，实际 {stroke_pixels}"
        );
        let prev = GrayFrame::new(w, h, base);
        let cur = GrayFrame::new(w, h, cur);
        let diff = frame_local_pixel_diff(&prev, &cur);
        assert!(
            diff >= 25,
            "1920×160 大 ROI 中跨接缝稀疏单字不得被稀释漏检，实际局部差 {diff}"
        );
    }

    #[test]
    fn local_pixel_diff_wide_roi_rejects_hot_pixels_and_uniform_noise() {
        let (w, h) = (1920u32, 160u32);
        let n = (w * h) as usize;
        let base = vec![0u8; n];
        let mut spikes = base.clone();
        for (x, y) in [(100u32, 40u32), (500, 80), (1234, 120), (1800, 150)] {
            spikes[(y * w + x) as usize] = 255;
        }
        let prev = GrayFrame::new(w, h, base);
        let spikes = GrayFrame::new(w, h, spikes);
        let diff = frame_local_pixel_diff(&prev, &spikes);
        assert!(
            diff < 25,
            "1920×160 ROI 中 4 个差值 255 的孤立坏点不应触发阈值 25，实际 {diff}"
        );

        let uniform_a = GrayFrame::new(w, h, vec![100u8; n]);
        let uniform_b = GrayFrame::new(w, h, vec![112u8; n]);
        let diff = frame_local_pixel_diff(&uniform_a, &uniform_b);
        assert!(diff < 25, "全 ROI 均匀差值 12 不应触发阈值 25，实际 {diff}");
    }

    #[test]
    fn local_pixel_diff_hot_pixels_plus_uniform_noise_below_threshold() {
        let (w, h) = (1921u32, 161u32);
        let prev = GrayFrame::new(w, h, vec![0u8; (w * h) as usize]);
        let mut cur = vec![12u8; (w * h) as usize];
        for (x, y) in [(1918u32, 158u32), (1920, 158), (1918, 160), (1920, 160)] {
            cur[(y * w + x) as usize] = 255;
        }
        let cur = GrayFrame::new(w, h, cur);
        let diff = frame_local_pixel_diff(&prev, &cur);
        assert!(
            diff < 25,
            "1921×161 同窗 4 个差值 255 坏点叠加均匀差 12 不应触发阈值 25，实际 {diff}"
        );
    }

    #[test]
    fn local_pixel_diff_narrow_roi_single_hot_pixel_not_amplified() {
        let (w, h) = (65u32, 3u32);
        let prev = GrayFrame::new(w, h, vec![0u8; (w * h) as usize]);
        let mut cur = vec![0u8; (w * h) as usize];
        cur[(2 * w + 64) as usize] = 255;
        let cur = GrayFrame::new(w, h, cur);
        let diff = frame_local_pixel_diff(&prev, &cur);
        assert!(
            diff < 25,
            "65×3 窄 ROI 末窗单点坏点不得被放大过阈值 25，实际 {diff}"
        );
    }

    #[test]
    fn union_roi_ignores_invalid_and_invisible_inputs() {
        let b = Roi::new(0.25, 0.25, 0.25, 0.25);
        let nan = union_roi(Roi::new(f32::NAN, 0.25, 0.25, 0.25), b).unwrap();
        assert!((nan.x - b.x).abs() < 1e-6, "{nan:?}");
        assert!((nan.x + nan.w - (b.x + b.w)).abs() < 1e-6, "{nan:?}");
        let out = union_roi(Roi::new(1.25, 0.25, 0.25, 0.25), b).unwrap();
        assert!((out.x - b.x).abs() < 1e-6, "{out:?}");
        assert!((out.x + out.w - (b.x + b.w)).abs() < 1e-6, "{out:?}");

        assert!(union_roi(Roi::new(f32::NAN, 0.25, 0.25, 0.25), b).is_some());
        assert!(union_roi(Roi::new(0.25, 0.25, 0.0, 0.25), b).is_some());
        assert!(union_roi(
            Roi::new(f32::NAN, 0.25, 0.25, 0.25),
            Roi::new(1.25, 0.25, 0.25, 0.25)
        )
        .is_none());
        assert!(union_roi(
            Roi::new(0.25, 0.25, -0.1, 0.25),
            Roi::new(-1.0, 0.25, 0.25, 0.25)
        )
        .is_none());
    }

    #[test]
    fn relative_roi_in_band_preserves_tiny_span() {
        let band = Roi::new(0.0, 0.0, 1.0, 1.0);
        let target = Roi::new(0.5, 0.25, 1.0 / 67_108_864.0, 0.5);
        let rel = relative_roi_in_band(target, band).expect("极小正跨度不应被舍入成零");
        assert_eq!(rel, target);
    }

    #[test]
    fn crop_rgb24_subrect_outward_rounding_includes_right_edge() {
        let (w, h) = (10u32, 2u32);
        let mut rgb = Vec::new();
        for _y in 0..h {
            for x in 0..w {
                rgb.extend_from_slice(&[x as u8, 0, 0]);
            }
        }
        let (out, cw, ch) =
            crop_rgb24_subrect(&rgb, w, h, Roi::new(0.5, 0.0, 0.2, 1.0)).expect("裁剪应成功");
        assert_eq!((cw, ch), (3, 2));
        assert_eq!(out.len(), 18);
        assert_eq!(&out[0..3], &[5, 0, 0]);
        assert_eq!(&out[3..6], &[6, 0, 0]);
        assert_eq!(&out[6..9], &[7, 0, 0]);
    }

    #[test]
    fn union_roi_merges_and_clamps() {
        let a = Roi::new(0.1, 0.2, 0.2, 0.1);
        let b = Roi::new(0.5, 0.6, 0.2, 0.2);
        let merged = union_roi(a, b).unwrap();
        assert!((merged.x - 0.1).abs() < 1e-6);
        assert!((merged.y - 0.2).abs() < 1e-6);
        assert!((merged.x + merged.w - 0.7).abs() < 1e-6);
        assert!((merged.y + merged.h - 0.8).abs() < 1e-6);
        merged.validate().unwrap();

        let clamped =
            union_roi(Roi::new(-0.2, -0.1, 0.4, 0.3), Roi::new(0.8, 0.9, 0.5, 0.5)).unwrap();
        clamped.validate().unwrap();
        assert_eq!(clamped.x, 0.0);
        assert_eq!(clamped.y, 0.0);
        assert!((clamped.x + clamped.w - 1.0).abs() < 1e-6);
        assert!((clamped.y + clamped.h - 1.0).abs() < 1e-6);

        let same = union_roi(a, a).unwrap();
        assert!((same.x - a.x).abs() < 1e-6);
        assert!((same.w - a.w).abs() < 1e-6);
    }

    #[test]
    fn relative_roi_in_band_maps_intersects_and_rejects_no_overlap() {
        let band = Roi::new(0.0, 0.80, 1.0, 0.10);
        let target = Roi::new(0.2, 0.85, 0.5, 0.05);
        let rel = relative_roi_in_band(target, band).unwrap();
        assert!((rel.x - 0.2).abs() < 1e-6, "{rel:?}");
        assert!((rel.y - 0.5).abs() < 1e-6, "{rel:?}");
        assert!((rel.w - 0.5).abs() < 1e-6, "{rel:?}");
        assert!((rel.h - 0.5).abs() < 1e-6, "{rel:?}");

        let clipped = relative_roi_in_band(Roi::new(0.1, 0.75, 0.8, 0.2), band).unwrap();
        assert!((clipped.y - 0.0).abs() < 1e-6, "{clipped:?}");
        assert!((clipped.h - 1.0).abs() < 1e-6, "{clipped:?}");
        assert!((clipped.x - 0.1).abs() < 1e-6, "{clipped:?}");
        assert!((clipped.w - 0.8).abs() < 1e-6, "{clipped:?}");

        let full = relative_roi_in_band(band, band).unwrap();
        assert!((full.x).abs() < 1e-6 && (full.y).abs() < 1e-6);
        assert!((full.w - 1.0).abs() < 1e-6 && (full.h - 1.0).abs() < 1e-6);

        assert!(relative_roi_in_band(Roi::new(0.1, 0.5, 0.8, 0.1), band).is_none());
        assert!(relative_roi_in_band(Roi::new(0.1, 0.7, 0.8, 0.1), band).is_none());
        assert!(relative_roi_in_band(target, Roi::new(0.0, 0.8, 0.0, 0.1)).is_none());
        assert!(relative_roi_in_band(target, Roi::new(f32::NAN, 0.8, 1.0, 0.1)).is_none());
        assert!(relative_roi_in_band(Roi::new(0.0, 0.8, 0.0, 0.1), band).is_none());
    }

    #[test]
    fn crop_rgb24_subrect_crops_exactly_and_guards_bounds() {
        let (w, h) = (4u32, 4u32);
        let mut rgb = Vec::new();
        for y in 0..h {
            for x in 0..w {
                rgb.extend_from_slice(&[(x * 10) as u8, (y * 10) as u8, (x + y) as u8]);
            }
        }
        let (out, cw, ch) = crop_rgb24_subrect(&rgb, w, h, Roi::new(0.25, 0.25, 0.5, 0.5))
            .expect("2x2 中心裁剪应成功");
        assert_eq!((cw, ch), (2, 2));
        assert_eq!(out.len(), 2 * 2 * 3);
        assert_eq!(&out[0..3], &[10, 10, 2]);
        assert_eq!(&out[3..6], &[20, 10, 3]);

        let (full, fw, fh) =
            crop_rgb24_subrect(&rgb, w, h, Roi::new(0.0, 0.0, 1.0, 1.0)).expect("全幅裁剪应成功");
        assert_eq!((fw, fh), (w, h));
        assert_eq!(full, rgb);

        // 极小 ROI 与越界 ROI 均保证至少 2px 且不越界。
        let (_, tw, th) = crop_rgb24_subrect(&rgb, w, h, Roi::new(0.49, 0.49, 0.02, 0.02))
            .expect("极小 ROI 应扩展至 2x2");
        assert!(tw >= 2 && th >= 2);
        let (_, cw2, ch2) = crop_rgb24_subrect(&rgb, w, h, Roi::new(0.9, 0.9, 0.5, 0.5))
            .expect("越界 ROI 应 clamp 到边界内");
        assert!(cw2 >= 2 && ch2 >= 2 && cw2 <= w && ch2 <= h);

        assert!(crop_rgb24_subrect(&rgb, w, h, Roi::new(0.0, 0.0, 0.0, 0.5)).is_none());
        assert!(crop_rgb24_subrect(&rgb, w, h, Roi::new(f32::NAN, 0.0, 0.5, 0.5)).is_none());
        assert!(
            crop_rgb24_subrect(&rgb[..rgb.len() - 1], w, h, Roi::new(0.0, 0.0, 1.0, 1.0)).is_none()
        );
        assert!(crop_rgb24_subrect(&[0u8; 12], 1, 4, Roi::new(0.0, 0.0, 1.0, 1.0)).is_none());
    }
}
