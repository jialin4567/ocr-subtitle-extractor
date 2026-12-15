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

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::dedup::GrayFrame;
use crate::error::{OcrError, Result};
use crate::ffmpeg::{self, FfmpegTools};
use crate::types::{Roi, SubtitleAlignment, MAX_SUBTITLE_REGIONS};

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

/// 低频字幕带的最小出现帧占比。
pub const MIN_BAND_OCCURRENCE_RATIO: f32 = 0.20;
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
#[derive(Debug, Clone, Copy, PartialEq)]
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
    /// 第一阶段抽样帧数，默认 16。
    pub initial_samples: usize,
    /// 两阶段抽样总上限，默认 36。
    pub max_samples: usize,
    /// 避开片头片尾的比例，默认 0.08。
    pub trim_edge_ratio: f32,
}

impl Default for AutoRoiOptions {
    fn default() -> Self {
        Self {
            max_regions: 4,
            initial_samples: 16,
            max_samples: 36,
            trim_edge_ratio: 0.08,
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

/// DBNet 概率图后处理：4 邻域连通域 → 平均概率过滤 → Vatti 近似外扩 → 归一化。
///
/// - `prob_map`：`map_w * map_h` 的概率图（行优先）；
/// - `valid_w` / `valid_h`：letterbox 左上对齐后的有效区域尺寸；
/// - `orig_w` / `orig_h`：原视频帧尺寸，仅用于把外扩距离换算回原图比例。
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
    if map_w == 0 || map_h == 0 || orig_w == 0 || orig_h == 0 {
        return Vec::new();
    }
    if prob_map.len() < map_w * map_h {
        return Vec::new();
    }
    let valid_w = valid_w.min(map_w);
    let valid_h = valid_h.min(map_h);
    if valid_w == 0 || valid_h == 0 {
        return Vec::new();
    }

    let thresh = params.thresh.clamp(0.0, 1.0);
    let mut visited = vec![false; map_w * map_h];
    let mut boxes = Vec::new();
    let scale_x = orig_w as f32 / valid_w as f32;
    let scale_y = orig_h as f32 / valid_h as f32;

    for start_y in 0..valid_h {
        for start_x in 0..valid_w {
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

            while let Some((x, y)) = queue.pop_front() {
                count += 1;
                prob_sum += prob_map[y * map_w + x];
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
                    if nx >= valid_w || ny >= valid_h {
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

            // Vatti 近似：d = area * unclip_ratio / perimeter。
            let perimeter = (2.0 * (bw + bh)).max(1.0);
            let d_map = area * params.unclip_ratio.max(0.0) / perimeter;
            let d_x = d_map * scale_x;
            let d_y = d_map * scale_y;
            let x0 = (min_x as f32 * scale_x - d_x).max(0.0);
            let y0 = (min_y as f32 * scale_y - d_y).max(0.0);
            let x1 = ((max_x + 1) as f32 * scale_x + d_x).min(orig_w as f32);
            let y1 = ((max_y + 1) as f32 * scale_y + d_y).min(orig_h as f32);

            let nx = (x0 / orig_w as f32).clamp(0.0, 1.0);
            let ny = (y0 / orig_h as f32).clamp(0.0, 1.0);
            let nw = ((x1 - x0) / orig_w as f32).clamp(0.0, 1.0 - nx);
            let nh = ((y1 - y0) / orig_h as f32).clamp(0.0, 1.0 - ny);
            if nw <= 0.0 || nh <= 0.0 {
                continue;
            }
            boxes.push(TextBox {
                x: nx,
                y: ny,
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

/// 过滤贴边窄小噪点（时间码、角标碎片、画面边缘半截字）。
fn is_edge_noise(b: &TextBox) -> bool {
    let tiny = b.h < 0.012 || b.w < 0.020;
    let touches_edge = b.x <= 0.012 || b.y <= 0.010 || b.right() >= 0.988 || b.bottom() >= 0.990;
    let narrow = b.w < 0.10 || b.h < 0.035;
    tiny || (touches_edge && narrow)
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
    let median_left = median_f32(&mut lefts);
    let median_right = median_f32(&mut rights);
    let median_conf = median_f32(&mut confidences);

    let unique_frames: HashSet<usize> = cluster.refs.iter().map(|r| r.frame).collect();
    let sample_count = unique_frames.len();
    let ratio = sample_count as f32 / total_frames.max(1) as f32;

    // 低频偶现文字：手写纸条、画面路牌、换台瞬间的杂字。
    if ratio < MIN_BAND_OCCURRENCE_RATIO {
        return None;
    }
    if sample_count < 2 && total_frames > 3 {
        return None;
    }

    // 几何过滤靠边角水印：横向明显偏离中心且宽度极窄。
    let corner_watermark = (median_cx < 0.22 || median_cx > 0.78) && median_w < 0.32;
    let top_logo = median_cy < 0.16 && median_w < 0.40 && (median_cx < 0.30 || median_cx > 0.70);
    if corner_watermark || top_logo {
        return None;
    }

    let bias = padding_bias.clamp(-0.05, 0.20);
    let vertical_pad = median_h * (0.25 + bias.max(0.0));
    let top = (median_top - vertical_pad).max(0.0);
    let bottom = (median_bottom + vertical_pad).min(1.0);
    let band_h = (bottom - top).max(median_h * 1.15).min(1.0);
    let band_y = top.min(1.0 - band_h);

    // 水平方向给足居中安全宽容度：至少 0.76，最多 0.90 宽。
    let content_half = ((median_right - median_left) * 0.5).max(median_w * 0.5);
    let half_w = (content_half + 0.03 + bias.max(0.0) * 0.5).clamp(0.38, 0.45);
    let band_x = (0.5 - half_w).max(0.0);
    let band_w = (half_w * 2.0).min(1.0 - band_x);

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

/// 望言同款时空聚类：多帧文本框 → 稳定字幕带 + 可直接叠加展示的样本框。
pub fn cluster_text_boxes(
    samples: &[(u64, Vec<TextBox>)],
    opts: &AutoRoiOptions,
    padding_bias: f32,
) -> (Vec<DetectedBand>, Vec<AutoRoiSample>) {
    let total_frames = samples.len();
    if total_frames == 0 {
        return (Vec::new(), Vec::new());
    }

    let mut nodes: Vec<BoxRef> = Vec::new();
    for (frame, (_, boxes)) in samples.iter().enumerate() {
        for raw in boxes {
            if let Some(b) = sanitize_box(raw) {
                if is_edge_noise(&b) {
                    continue;
                }
                nodes.push(BoxRef { frame, b });
            }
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
    let candidates: Vec<DetectedBand> = clusters
        .iter()
        .filter_map(|c| cluster_to_band(c, total_frames, padding_bias))
        .collect();
    let bands = select_bands(candidates, opts.region_limit());

    let auto_samples = samples
        .iter()
        .map(|(time_ms, boxes)| {
            let mut frame_boxes = Vec::new();
            for raw in boxes {
                let Some(b) = sanitize_box(raw) else {
                    continue;
                };
                if is_edge_noise(&b) {
                    continue;
                }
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
    frame: AutoRoiFrame,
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
    let mut gray_frames: Vec<GrayFrame> = Vec::new();
    let mut valid_frames = 0usize;

    for time in initial {
        if is_cancelled(cancel) {
            return Err(OcrError::Cancelled);
        }
        let frame = extract_frame(time)?;
        let (boxes, gray) = detect_one(detector, frame)?;
        if frame_has_text(&boxes) {
            valid_frames += 1;
        }
        gray_frames.push(gray);
        samples.push((time, boxes));
        progress(samples.len() as u32, max_samples as u32);
    }

    let padding = detector.padding_bias();
    let (mut bands, _) = cluster_text_boxes(&samples, opts, padding);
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
            let (boxes, gray) = detect_one(detector, frame)?;
            if frame_has_text(&boxes) {
                valid_frames += 1;
            }
            gray_frames.push(gray);
            samples.push((time, boxes));
            progress(samples.len() as u32, max_samples as u32);
            if valid_frames >= EARLY_STOP_VALID_FRAMES {
                break;
            }
        }
        samples.sort_by_key(|(time, _)| *time);
        let (refined, _) = cluster_text_boxes(&samples, opts, padding);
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
            for raw in boxes {
                let Some(b) = sanitize_box(raw) else {
                    continue;
                };
                if is_edge_noise(&b) {
                    continue;
                }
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

    Ok(AutoRoiResult {
        bands,
        samples,
        backend: detector.name().to_string(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// 视频级高层入口：探测视频元数据，按 [`run_auto_roi_with_detector`] 的两阶段
/// 时间点逐帧抽取整帧 `rgb24` 并送入检测器，完成聚类与静态水印过滤。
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
    run_auto_roi_with_detector(
        meta.duration_ms,
        opts,
        detector,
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
            // 角标水印：每帧都在，但贴左上角且极窄。
            boxes.push(TextBox::new(0.02, 0.02, 0.06, 0.06, 0.99));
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
            })
            .collect();
        assert_eq!(many.effective_regions().len(), 6);
        assert_eq!(many.effective_regions()[0].slot, 1);
    }

    // -----------------------------------------------------------------------
    // 3 框合并导出（真实流水线 + Mock OpenAI 服务）
    // -----------------------------------------------------------------------

    fn write_region_manifest(dir: &Path, start_ms: u64) {
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        let image = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        image.save(dir.join("frames/000001.jpg")).unwrap();
        let store = TaskStore::open(dir).unwrap();
        let manifest = Manifest::new(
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
            },
            Roi::new(0.08, 0.84, 0.84, 0.10),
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
            }],
        );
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
        write_region_manifest(&primary_dir, 1000);
        write_region_manifest(&secondary_dir, 2000);
        write_region_manifest(&third_dir, 3000);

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

        let regions = vec![
            SubtitleRegionConfig {
                slot: 1,
                roi: Roi::new(0.08, 0.84, 0.84, 0.10),
                mode: Some(OcrMode::Bilingual),
                alignment: SubtitleAlignment::An2,
                wrap: SubtitleWrap::default(),
            },
            SubtitleRegionConfig {
                slot: 2,
                roi: Roi::new(0.08, 0.04, 0.84, 0.10),
                mode: Some(OcrMode::Bilingual),
                alignment: SubtitleAlignment::An8,
                wrap: SubtitleWrap::new("(", ")"),
            },
            SubtitleRegionConfig {
                slot: 3,
                roi: Roi::new(0.10, 0.44, 0.80, 0.10),
                mode: Some(OcrMode::Bilingual),
                alignment: SubtitleAlignment::An5,
                wrap: SubtitleWrap::default(),
            },
        ];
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
}
