use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::auto_roi::{probe_anchor_line_box, TextBox};
use crate::config::{BoxVisualGateProfile, EndTimeMode, PreOcrFilterMode, RunConfig};
use crate::dedup::{
    crop_rgb24_subrect, encode_rgb_jpeg, frame_local_pixel_diff, relative_roi_in_band, union_roi,
    DedupConfig, DedupStats, DedupStream, FrameVerdict, GrayFrame, KeyframeCollector,
    ScoredVerdict,
};
use crate::error::{OcrError, Result};
use crate::ffmpeg::{self, FfmpegTools, FramePipeSpec, FrameReader};
use crate::frame_features::{
    compute_frame_features_fingerprint, load_cached_frame_features, save_cached_frame_features,
    FrameFeaturesCache, FrameVisualAccumulator, FrameVisualFeatures, FRAME_FEATURES_CACHE_FILE,
};
use crate::lang_classifier::{
    is_mismatched_isolated_scene_text, is_ocr_failed_marker, normalize_bound_language,
    BoundLanguage,
};
use crate::pre_ocr_filter::{
    evaluate_frame, PreOcrAudioObservation, PreOcrDecisionRecord, PreOcrFilterSummary,
    PreOcrFrameInput, PreOcrRegionScope, PreOcrVerdict,
};
use crate::srt;
use crate::srt::AlignedSegment;
use crate::stitch::{SpriteRow, StitchConfig};
use crate::store::TaskStore;
use crate::types::{
    aspect_deviation_percent, normalize_region_name, BatchRecord, DedupAction, DedupDecision,
    FrameEntry, Manifest, RegionRole, Roi, Segment, SubtitleAlignment, SubtitleAnchorLine,
    SubtitleItem, VideoMeta, ASPECT_WARN_PERCENT, OCR_FAILED_MARKER,
};
use crate::vad::{SpeechSegment, VadAnalysis, VadConfig, VadTimeline};
use crate::vad_gap_rescue;
use crate::vlm::{FailedRow, RecognizedSegment, RetryConfig, Usage, VlmClient};

/// 工字锚点窄水平行带的纵向扩展比例（相对行高）。
pub const ANCHOR_BAND_VERTICAL_PADDING: f64 = 0.65;

/// OCR 前过滤逐帧诊断记录文件固定名（区域目录，每次运行覆写）。
pub const PRE_OCR_DECISIONS_FILE: &str = "pre_ocr_decisions.jsonl";

// ---------------------------------------------------------------------------
// 防线 3：绑定语种孤立自然场景文字误识拦截
// ---------------------------------------------------------------------------

/// 解析当前轨道实际绑定的语种。
///
/// 显式锚点三态：
/// - 可识别的显式绑定直接使用；
/// - 非空、非 `auto` 但不支持的显式绑定返回 `None` 并关闭过滤，绝不按模式回退误删；
/// - 缺失、空白或 `auto` 才按模式回退：`zh` 模式 > `en` 模式的可归一化
///   `target_language`；`auto` / `bilingual` 无有效锚点时返回 `None`，不误杀双语字幕。
///
/// `en` 且未指定目标语言时不强行绑定 `En`（`en` 兼任通用外语槽位，兼容韩/日等单语外语提取）。
pub fn effective_bound_language(
    anchor_lang: Option<&str>,
    mode: crate::types::OcrMode,
    target_language: Option<&str>,
) -> Option<BoundLanguage> {
    if let Some(raw_anchor) = anchor_lang {
        let trimmed = raw_anchor.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
            return normalize_bound_language(trimmed);
        }
    }
    match mode {
        crate::types::OcrMode::Zh => Some(BoundLanguage::Zh),
        crate::types::OcrMode::En => target_language.and_then(normalize_bound_language),
        crate::types::OcrMode::Auto | crate::types::OcrMode::Bilingual => None,
    }
}

fn is_standalone_failure_segment(segment: &Segment) -> bool {
    let zh_fail = is_ocr_failed_marker(&segment.zh);
    let en_fail = is_ocr_failed_marker(&segment.en);
    let zh_empty = segment.zh.trim().is_empty();
    let en_empty = segment.en.trim().is_empty();
    (zh_fail && (en_empty || en_fail)) || (en_fail && zh_empty)
}

/// 对单条字幕执行语种误识过滤，返回 `(是否保留, 是否清空过槽位)`。
fn filter_mismatched_segment_in_place(
    segment: &mut Segment,
    bound_lang: BoundLanguage,
) -> (bool, bool) {
    if is_standalone_failure_segment(segment) {
        return (true, false);
    }
    let mut cleared_this_segment = false;
    if is_mismatched_isolated_scene_text(&segment.zh, bound_lang) {
        segment.zh.clear();
        cleared_this_segment = true;
    }
    if is_mismatched_isolated_scene_text(&segment.en, bound_lang) {
        segment.en.clear();
        cleared_this_segment = true;
    }
    let keep = !segment.is_empty();
    (keep, cleared_this_segment)
}

/// 过滤与绑定语种不一致的孤立自然场景文字段，并返回实际发生清空的段数。
///
/// - 独立 `[OCR_FAILED]` 失败占位段（一槽恰为失败标记且另一槽为空白，或两槽均为失败标记）
///   原样保留，永不清空/丢弃；
/// - 普通段仅豁免含完整失败标记的槽位，另一槽位仍独立判断；
/// - `zh` 与 `en` 槽位分别判定，命中则仅清空该槽位；
/// - 两槽位均为空白时丢弃整段；计数按至少清空一个槽位的段统计。
pub fn filter_mismatched_scene_segments_with_count(
    segments: Vec<Segment>,
    bound_lang: BoundLanguage,
) -> (Vec<Segment>, usize) {
    let mut filtered = Vec::with_capacity(segments.len());
    let mut cleared_count = 0usize;
    for mut segment in segments {
        let (keep, cleared_this_segment) =
            filter_mismatched_segment_in_place(&mut segment, bound_lang);
        if cleared_this_segment {
            cleared_count += 1;
        }
        if keep {
            filtered.push(segment);
        }
    }
    (filtered, cleared_count)
}

/// 与 [`filter_mismatched_scene_segments_with_count`] 相同，但保留每条字幕的来源检测元数据。
fn filter_mismatched_scene_segments_with_meta_with_count(
    segments: Vec<SegmentWithMeta>,
    bound_lang: BoundLanguage,
) -> (Vec<SegmentWithMeta>, usize) {
    let mut filtered = Vec::with_capacity(segments.len());
    let mut cleared_count = 0usize;
    for mut item in segments {
        let (keep, cleared_this_segment) =
            filter_mismatched_segment_in_place(&mut item.segment, bound_lang);
        if cleared_this_segment {
            cleared_count += 1;
        }
        if keep {
            filtered.push(item);
        }
    }
    (filtered, cleared_count)
}

/// 过滤与绑定语种不一致的孤立自然场景文字段。
pub fn filter_mismatched_scene_segments(
    segments: Vec<Segment>,
    bound_lang: BoundLanguage,
) -> Vec<Segment> {
    filter_mismatched_scene_segments_with_count(segments, bound_lang).0
}

// ---------------------------------------------------------------------------
// Phase 3-A2：锚点双轨状态机 / 关键帧时间轴收口
// ---------------------------------------------------------------------------

/// 未确认有字状态下，像素预筛允许连续跳过而未触发阶段二检测的最大帧数；
/// 超过后即使像素差低于阈值也强制复检一次，避免慢渐入被永久锁死。
/// 收紧为 1：空白态最多跳过 1 帧，第 2 帧必强制复检，确保 2fps 下仅占 2 帧的
/// 极暗/低对比孤立单字至少命中 1 帧检测；已有 `pending` 的时长句快速路径不受影响。
const PREFILTER_UNCONFIRMED_RECHECK_FRAMES: u32 = 1;

/// 阶段一轻量像素差预筛：是否需要进入阶段二检测。
fn pixel_diff_triggers_stage2(prev: Option<&GrayFrame>, cur: &GrayFrame, thresh: u8) -> bool {
    if thresh == 0 {
        return true;
    }
    match prev {
        None => true,
        Some(prev) => frame_local_pixel_diff(prev, cur) >= thresh,
    }
}

/// 判断当前活跃字幕框区域是否相对上一检测帧发生了有效变化。
///
/// 主预筛使用局部顺序统计量，当变化点不足 `k` 时，即使笔画本身变化明显或
/// 低幅淡字消失，也可能返回低于阈值的分数。本函数在 `pending` 的有效框内
/// 结合背景中位数底噪与 4-邻域支撑统计，识别「画面已变但主预筛未过线」的帧，
/// 让它们进入阶段二检测；同时保持真正静止、全框均匀漂移与孤立坏点的快速跳过。
///
/// `prev` / `cur` 与 `boxes` 必须处于同一坐标系（自由模式为整帧，锚点模式为
/// 行带比较图）。阈值 0、无有效框或尺寸/长度非法时返回 `true` 以安全进入检测。
fn pending_boxes_have_change(
    prev: &GrayFrame,
    cur: &GrayFrame,
    boxes: &[TextBox],
    thresh: u8,
) -> bool {
    if thresh == 0 || boxes.is_empty() {
        return true;
    }
    let (w, h) = (prev.width as usize, prev.height as usize);
    if w == 0 || h == 0 || prev.width != cur.width || prev.height != cur.height {
        return true;
    }
    let Some(frame_area) = w.checked_mul(h) else {
        return true;
    };
    if prev.data.len() != frame_area || cur.data.len() != frame_area {
        return true;
    }
    let low_delta = thresh.clamp(1, 4);
    let mut inspected_valid_box = false;
    for b in boxes {
        if ![b.x, b.y, b.w, b.h].iter().all(|v| v.is_finite()) {
            continue;
        }
        let (bx, by, bw_norm, bh_norm) = (
            f64::from(b.x),
            f64::from(b.y),
            f64::from(b.w),
            f64::from(b.h),
        );
        let x_lo = bx.min(bx + bw_norm).clamp(0.0, 1.0);
        let x_hi = bx.max(bx + bw_norm).clamp(0.0, 1.0);
        let y_lo = by.min(by + bh_norm).clamp(0.0, 1.0);
        let y_hi = by.max(by + bh_norm).clamp(0.0, 1.0);
        if !(x_hi > x_lo && y_hi > y_lo) {
            continue;
        }
        let x0 = (x_lo * w as f64).floor() as usize;
        let x1 = (x_hi * w as f64).ceil() as usize;
        let y0 = (y_lo * h as f64).floor() as usize;
        let y1 = (y_hi * h as f64).ceil() as usize;
        let (x0, x1) = (x0.min(w), x1.min(w));
        let (y0, y1) = (y0.min(h), y1.min(h));
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        inspected_valid_box = true;
        let bw = x1 - x0;
        let bh = y1 - y0;
        let area = bw * bh;

        let mut diffs = vec![0u8; area];
        let mut hist = [0usize; 256];
        for y in y0..y1 {
            let row = y * w;
            let local_row = (y - y0) * bw;
            for x in x0..x1 {
                let d = prev.data[row + x].abs_diff(cur.data[row + x]);
                diffs[local_row + (x - x0)] = d;
                hist[d as usize] += 1;
            }
        }
        let median_rank = area / 2 + 1;
        let mut cumulative = 0usize;
        let mut baseline = 0u8;
        for (value, &count) in hist.iter().enumerate() {
            cumulative += count;
            if cumulative >= median_rank {
                baseline = value as u8;
                break;
            }
        }

        let high_required = if area < 4 { 1 } else { 4 };
        let min_low_support = area.div_ceil(20).clamp(4, 32).min(area);
        let mut high_supported = 0usize;
        let mut low_supported = 0usize;
        for ly in 0..bh {
            for lx in 0..bw {
                let idx = ly * bw + lx;
                let d = diffs[idx];
                let high_active = d >= thresh;
                let low_active = d.saturating_sub(baseline) >= low_delta;
                if !high_active && !low_active {
                    continue;
                }
                let mut high_neighbor = false;
                let mut low_neighbor = false;
                {
                    let mut inspect = |nx: usize, ny: usize| {
                        let nd = diffs[ny * bw + nx];
                        if nd >= thresh {
                            high_neighbor = true;
                        }
                        if nd.saturating_sub(baseline) >= low_delta {
                            low_neighbor = true;
                        }
                    };
                    if lx > 0 {
                        inspect(lx - 1, ly);
                    }
                    if lx + 1 < bw {
                        inspect(lx + 1, ly);
                    }
                    if ly > 0 {
                        inspect(lx, ly - 1);
                    }
                    if ly + 1 < bh {
                        inspect(lx, ly + 1);
                    }
                }
                if high_active && high_neighbor {
                    high_supported += 1;
                }
                if low_active && low_neighbor {
                    low_supported += 1;
                }
                if high_supported >= high_required || low_supported >= min_low_support {
                    return true;
                }
            }
        }
    }
    !inspected_valid_box
}

/// 以 f64 端点向外舍入构造合法 ROI：保证覆盖 `[x0, x1] × [y0, y1]`。
fn roi_covering_bounds(x0: f64, y0: f64, x1: f64, y1: f64) -> Option<Roi> {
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

/// 锚点模式实际抽帧源裁剪范围：窄行带 ∪ 可选 VLM 安全带 ∪ 候选框垂直 OCR 安全包络。
///
/// 候选框垂直包络由 `candidate_box_matches_anchor_row` 的几何约束推导：
/// 框中心最大偏移 `0.75h`、框高最大 `2.4h`（半高 `1.2h`），再加 OCR 纵向扩展
/// `max(0.15, dedup_expand_y)h`，即 `cy ± (1.95 + max(0.15, dedup_expand_y))h`。
fn anchor_source_roi(anchor: &SubtitleAnchorLine, band_roi: Roi) -> Result<Roi> {
    let band_vals = [band_roi.x, band_roi.y, band_roi.w, band_roi.h];
    if !band_vals.iter().all(|v| v.is_finite()) || band_roi.w <= 0.0 || band_roi.h <= 0.0 {
        return Err(OcrError::Config("锚点行带 ROI 非法".into()));
    }
    if !anchor.height.is_finite() || anchor.height <= 0.0 {
        return Err(OcrError::Config("锚点行高非法".into()));
    }
    let bx0 = f64::from(band_roi.x).clamp(0.0, 1.0);
    let by0 = f64::from(band_roi.y).clamp(0.0, 1.0);
    let bx1 = (f64::from(band_roi.x) + f64::from(band_roi.w)).clamp(0.0, 1.0);
    let by1 = (f64::from(band_roi.y) + f64::from(band_roi.h)).clamp(0.0, 1.0);
    let mut x0 = bx0;
    let mut y0 = by0;
    let mut x1 = bx1;
    let mut y1 = by1;

    if let Some(safe) = anchor.vlm_safe_roi {
        let sx0 = f64::from(safe.x).clamp(0.0, 1.0);
        let sy0 = f64::from(safe.y).clamp(0.0, 1.0);
        let sx1 = (f64::from(safe.x) + f64::from(safe.w)).clamp(0.0, 1.0);
        let sy1 = (f64::from(safe.y) + f64::from(safe.h)).clamp(0.0, 1.0);
        x0 = x0.min(sx0);
        y0 = y0.min(sy0);
        x1 = x1.max(sx1);
        y1 = y1.max(sy1);
    }

    let vertical_half = anchor.height * (1.95 + anchor.dedup_expand_y.max(0.15));
    y0 = y0.min(anchor.cy - vertical_half);
    y1 = y1.max(anchor.cy + vertical_half);

    roi_covering_bounds(x0, y0, x1, y1)
        .ok_or_else(|| OcrError::Config("锚点源裁剪范围计算结果非法".into()))
}

/// 将 `FramePipeSpec::crop` 的偶数对齐像素裁剪换算回整帧归一化坐标。
fn source_roi_from_crop(crop: (u32, u32, u32, u32), frame_w: u32, frame_h: u32) -> Roi {
    let fw = frame_w.max(1) as f32;
    let fh = frame_h.max(1) as f32;
    Roi::new(
        crop.0 as f32 / fw,
        crop.1 as f32 / fh,
        crop.2 as f32 / fw,
        crop.3 as f32 / fh,
    )
}

/// 将源裁剪帧内归一化文本框映射回整帧归一化坐标（必须使用实际 `source_roi`）。
fn map_band_boxes_to_full_frame(boxes: &[TextBox], source_roi: Roi) -> Vec<TextBox> {
    boxes
        .iter()
        .map(|b| {
            TextBox::new(
                source_roi.x + b.x * source_roi.w,
                source_roi.y + b.y * source_roi.h,
                b.w * source_roi.w,
                b.h * source_roi.h,
                b.confidence,
            )
        })
        .collect()
}

/// 将整帧归一化文本框转换回实际源裁剪帧内归一化坐标（`source_roi` 为分母）。
fn map_full_frame_boxes_to_source_roi(boxes: &[TextBox], source_roi: Roi) -> Vec<TextBox> {
    let vals = [source_roi.x, source_roi.y, source_roi.w, source_roi.h];
    if !vals.iter().all(|v| v.is_finite()) || source_roi.w <= 0.0 || source_roi.h <= 0.0 {
        return Vec::new();
    }
    boxes
        .iter()
        .map(|b| {
            TextBox::new(
                (b.x - source_roi.x) / source_roi.w,
                (b.y - source_roi.y) / source_roi.h,
                b.w / source_roi.w,
                b.h / source_roi.h,
                b.confidence,
            )
        })
        .collect()
}

/// 从源裁剪帧 RGB 中裁出窄行带并转灰度，供去重比较使用。
fn band_gray_from_source(
    rgb: &[u8],
    width: u32,
    height: u32,
    band_roi: Roi,
    source_roi: Roi,
) -> Result<GrayFrame> {
    let rel = relative_roi_in_band(band_roi, source_roi)
        .ok_or_else(|| OcrError::Config("锚点行带与源裁剪帧无交集".into()))?;
    let (band_rgb, band_w, band_h) = crop_rgb24_subrect(rgb, width, height, rel)
        .ok_or_else(|| OcrError::Config("锚点行带裁剪失败".into()))?;
    GrayFrame::from_rgb24(&band_rgb, band_w, band_h)
}

/// 将锚点探测的紧贴去重框映射回实际比较图（窄行带）内坐标。
///
/// 二级去重比较范围必须采用 `dedup_roi`（已包含 `dedup_expand_x/y` 扩展），
/// 不能退回未扩展的原始匹配框；端点求交与归一化由 [`relative_roi_in_band`] 完成。
/// 仅当 `dedup_roi` 无法映射时才回退到原始匹配框。
fn map_probe_boxes_to_band(matched: &[TextBox], dedup_roi: Roi, band: Roi) -> Vec<TextBox> {
    let vals = [band.x, band.y, band.w, band.h];
    if !vals.iter().all(|v| v.is_finite()) || band.w <= 0.0 || band.h <= 0.0 {
        return Vec::new();
    }
    if let Some(r) = relative_roi_in_band(dedup_roi, band) {
        if r.w > 0.0 && r.h > 0.0 {
            return vec![TextBox::new(r.x, r.y, r.w, r.h, 1.0)];
        }
    }
    matched
        .iter()
        .filter_map(|b| {
            let x = ((b.x - band.x) / band.w).clamp(0.0, 1.0);
            let y = ((b.y - band.y) / band.h).clamp(0.0, 1.0);
            let w = (b.w / band.w).clamp(0.0, 1.0 - x);
            let h = (b.h / band.h).clamp(0.0, 1.0 - y);
            if w <= 0.0 || h <= 0.0 {
                return None;
            }
            Some(TextBox::new(x, y, w, h, b.confidence))
        })
        .collect()
}

/// 一个完成收口、可写入关键帧收集器的字幕段（锚点模式已按并集裁剪）。
#[derive(Debug, Clone)]
struct TimelineSegment {
    start_ms: u64,
    end_ms: u64,
    rgb: Vec<u8>,
    width: u32,
    height: u32,
    max_det_confidence: f32,
    frame_count: u32,
    visual: FrameVisualAccumulator,
}

#[derive(Debug, Clone)]
enum ExtractMode {
    Free,
    Anchor {
        anchor: SubtitleAnchorLine,
        /// 去重比较与窄带几何使用的锚点行带（整帧归一化坐标）。
        band_roi: Roi,
        /// 实际抽帧检测帧对应的源裁剪范围（整帧归一化坐标）。
        source_roi: Roi,
    },
}

#[derive(Debug, Clone)]
struct ExtractEngineParams {
    mode: ExtractMode,
    pixel_diff_thresh: u8,
    min_duration_ms: u64,
    end_time_mode: EndTimeMode,
    video_duration_ms: u64,
    tail_ms: u64,
    text_det_dedup: bool,
}

/// 单次真实文本检测的完整结果：文本框与概率图峰值。
#[derive(Debug, Clone, Default)]
struct DetectedTextBoxes {
    boxes: Vec<TextBox>,
    max_prob: f32,
}

#[derive(Debug, Clone)]
struct PendingSegment {
    start_ms: u64,
    last_member_ts: u64,
    rep_rgb: Vec<u8>,
    img_w: u32,
    img_h: u32,
    /// 整帧归一化并集 OCR 框（锚点模式）；自由框模式为 `None`。
    union_ocr_roi: Option<Roi>,
    max_det_confidence: f32,
    frame_count: u32,
    visual: FrameVisualAccumulator,
}

#[derive(Debug)]
struct FrameOutcome {
    closed: Vec<TimelineSegment>,
    verdict: FrameVerdict,
    score: f32,
}

/// 抽帧去重纯状态机：帧输入 + 文本检测闭包 → 收口关键帧段。
///
/// 不依赖 ffmpeg / 真实模型，便于用合成帧单测锚点双轨、像素预筛与收口规则。
struct ExtractEngine {
    stream: DedupStream,
    params: ExtractEngineParams,
    pending: Option<PendingSegment>,
    /// 当前活跃 `pending` 对应的有效文本框，坐标与 `last_checked_gray` 严格一致
    /// （自由模式为整帧框，锚点模式为映射后的行带框），用于框内变化复核。
    pending_boxes: Vec<TextBox>,
    last_checked_gray: Option<GrayFrame>,
    /// 无活跃/未确认字幕段时，连续被像素预筛跳过且未进入阶段二的帧数。
    prefilter_skipped_unconfirmed: u32,
    /// Stage 1 像素预筛实际跳过的采样帧数（含已确认段的快速跳过与未确认跳帧）。
    stage1_prefilter_skipped: u64,
    last_ts: u64,
    det_active: bool,
    det_warned: bool,
    det_consecutive_failures: usize,
}

impl ExtractEngine {
    fn new(params: ExtractEngineParams, dedup_cfg: DedupConfig) -> Self {
        let det_active = match params.mode {
            ExtractMode::Anchor { .. } => true,
            ExtractMode::Free => params.text_det_dedup,
        };
        Self {
            stream: DedupStream::new(dedup_cfg),
            params,
            pending: None,
            pending_boxes: Vec::new(),
            last_checked_gray: None,
            prefilter_skipped_unconfirmed: 0,
            stage1_prefilter_skipped: 0,
            last_ts: 0,
            det_active,
            det_warned: false,
            det_consecutive_failures: 0,
        }
    }

    fn stage1_prefilter_skipped(&self) -> u64 {
        self.stage1_prefilter_skipped
    }

    #[allow(dead_code)]
    fn process_frame<F>(
        &mut self,
        timestamp_ms: u64,
        rgb: &[u8],
        width: u32,
        height: u32,
        mut detect: F,
    ) -> Result<FrameOutcome>
    where
        F: FnMut(&[u8], u32, u32) -> Result<Vec<TextBox>>,
    {
        self.process_frame_with_details(timestamp_ms, rgb, width, height, |rgb, w, h| {
            Ok(DetectedTextBoxes {
                boxes: detect(rgb, w, h)?,
                max_prob: 0.0,
            })
        })
    }

    fn process_frame_with_details<F>(
        &mut self,
        timestamp_ms: u64,
        rgb: &[u8],
        width: u32,
        height: u32,
        mut detect: F,
    ) -> Result<FrameOutcome>
    where
        F: FnMut(&[u8], u32, u32) -> Result<DetectedTextBoxes>,
    {
        self.last_ts = timestamp_ms;
        match self.params.mode.clone() {
            ExtractMode::Free => {
                let gray = GrayFrame::from_rgb24(rgb, width, height)?;
                self.process_free(timestamp_ms, rgb, width, height, gray, &mut detect)
            }
            ExtractMode::Anchor {
                anchor,
                band_roi,
                source_roi,
            } => {
                let band_gray = band_gray_from_source(rgb, width, height, band_roi, source_roi)?;
                self.process_anchor(
                    timestamp_ms,
                    rgb,
                    width,
                    height,
                    band_gray,
                    &anchor,
                    band_roi,
                    source_roi,
                    &mut detect,
                )
            }
        }
    }

    fn process_free<F>(
        &mut self,
        timestamp_ms: u64,
        rgb: &[u8],
        width: u32,
        height: u32,
        gray: GrayFrame,
        detect: &mut F,
    ) -> Result<FrameOutcome>
    where
        F: FnMut(&[u8], u32, u32) -> Result<DetectedTextBoxes>,
    {
        let prefilter_below = self.det_active
            && !pixel_diff_triggers_stage2(
                self.last_checked_gray.as_ref(),
                &gray,
                self.params.pixel_diff_thresh,
            );
        if prefilter_below {
            if self.pending.is_some()
                && self.last_checked_gray.as_ref().is_some_and(|prev| {
                    !pending_boxes_have_change(
                        prev,
                        &gray,
                        &self.pending_boxes,
                        self.params.pixel_diff_thresh,
                    )
                })
            {
                if let Some(pending) = &mut self.pending {
                    pending.last_member_ts = timestamp_ms;
                    pending.frame_count = pending.frame_count.saturating_add(1);
                }
                self.stage1_prefilter_skipped += 1;
                return Ok(FrameOutcome {
                    closed: Vec::new(),
                    verdict: FrameVerdict::Duplicate,
                    score: 1.0,
                });
            }
            // 无活跃字幕段：未确认有字时避免把每次未命中的检测帧当成永久静态基准，
            // 有界复检强制阶段二重新观察（已确认高对比字幕段仍走上方快速路径）。
            if self.pending.is_none()
                && self.prefilter_skipped_unconfirmed < PREFILTER_UNCONFIRMED_RECHECK_FRAMES
            {
                self.prefilter_skipped_unconfirmed += 1;
                self.stage1_prefilter_skipped += 1;
                let verdict = self.stream.push_with_text_boxes(gray, timestamp_ms, &[]);
                let closed = self.apply_verdict(verdict, rgb, width, height, None, &[], 0.0);
                return Ok(FrameOutcome {
                    closed,
                    verdict: verdict.verdict,
                    score: verdict.score,
                });
            }
        }

        let (verdict, detected) = if self.det_active {
            match detect(rgb, width, height) {
                Ok(detail) => {
                    self.det_consecutive_failures = 0;
                    self.prefilter_skipped_unconfirmed = 0;
                    self.last_checked_gray = Some(gray.clone());
                    let verdict =
                        self.stream
                            .push_with_text_boxes(gray, timestamp_ms, &detail.boxes);
                    (verdict, Some(detail))
                }
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Err(err) => {
                    self.record_detection_failure(&err);
                    (self.stream.push(gray, timestamp_ms), None)
                }
            }
        } else {
            (self.stream.push(gray, timestamp_ms), None)
        };
        let detected_boxes_ref = detected
            .as_ref()
            .map(|detail| detail.boxes.as_slice())
            .unwrap_or(&[]);
        let det_confidence = max_box_confidence(detected_boxes_ref);
        let closed = self.apply_verdict(
            verdict,
            rgb,
            width,
            height,
            None,
            detected_boxes_ref,
            det_confidence,
        );
        if self.params.text_det_dedup
            && matches!(
                verdict.verdict,
                FrameVerdict::NewSegment | FrameVerdict::Duplicate
            )
        {
            if let (Some(detail), Some(pending)) = (detected.as_ref(), self.pending.as_mut()) {
                pending
                    .visual
                    .observe_detection(&detail.boxes, detail.max_prob);
            }
        }
        Ok(FrameOutcome {
            closed,
            verdict: verdict.verdict,
            score: verdict.score,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn process_anchor<F>(
        &mut self,
        timestamp_ms: u64,
        rgb: &[u8],
        width: u32,
        height: u32,
        gray: GrayFrame,
        anchor: &SubtitleAnchorLine,
        band_roi: Roi,
        source_roi: Roi,
        detect: &mut F,
    ) -> Result<FrameOutcome>
    where
        F: FnMut(&[u8], u32, u32) -> Result<DetectedTextBoxes>,
    {
        let prefilter_below = self.det_active
            && !pixel_diff_triggers_stage2(
                self.last_checked_gray.as_ref(),
                &gray,
                self.params.pixel_diff_thresh,
            );
        if prefilter_below {
            if self.pending.is_some()
                && self.last_checked_gray.as_ref().is_some_and(|prev| {
                    !pending_boxes_have_change(
                        prev,
                        &gray,
                        &self.pending_boxes,
                        self.params.pixel_diff_thresh,
                    )
                })
            {
                if let Some(pending) = &mut self.pending {
                    pending.last_member_ts = timestamp_ms;
                    pending.frame_count = pending.frame_count.saturating_add(1);
                }
                self.stage1_prefilter_skipped += 1;
                return Ok(FrameOutcome {
                    closed: Vec::new(),
                    verdict: FrameVerdict::Duplicate,
                    score: 1.0,
                });
            }
            // 无活跃字幕段：未确认有字时避免把每次未命中的检测帧当成永久静态基准，
            // 有界复检强制阶段二重新观察（已确认高对比字幕段仍走上方快速路径）。
            if self.pending.is_none()
                && self.prefilter_skipped_unconfirmed < PREFILTER_UNCONFIRMED_RECHECK_FRAMES
            {
                self.prefilter_skipped_unconfirmed += 1;
                self.stage1_prefilter_skipped += 1;
                let verdict = self.stream.push_with_text_boxes(gray, timestamp_ms, &[]);
                let closed = self.apply_verdict(verdict, rgb, width, height, None, &[], 0.0);
                return Ok(FrameOutcome {
                    closed,
                    verdict: verdict.verdict,
                    score: verdict.score,
                });
            }
        }

        if !self.det_active {
            let verdict = self.stream.push(gray, timestamp_ms);
            let closed = self.apply_verdict(verdict, rgb, width, height, Some(band_roi), &[], 0.0);
            return Ok(FrameOutcome {
                closed,
                verdict: verdict.verdict,
                score: verdict.score,
            });
        }

        match detect(rgb, width, height) {
            Ok(detail) => {
                self.det_consecutive_failures = 0;
                self.prefilter_skipped_unconfirmed = 0;
                let full_boxes = map_band_boxes_to_full_frame(&detail.boxes, source_roi);
                let probe = probe_anchor_line_box(anchor, &full_boxes);
                self.last_checked_gray = Some(gray.clone());
                match probe {
                    Some(probe) => {
                        let stream_boxes = map_probe_boxes_to_band(
                            &probe.matched_boxes,
                            probe.dedup_roi,
                            band_roi,
                        );
                        let det_confidence = max_box_confidence(&probe.matched_boxes);
                        let verdict =
                            self.stream
                                .push_with_text_boxes(gray, timestamp_ms, &stream_boxes);
                        let closed = self.apply_verdict(
                            verdict,
                            rgb,
                            width,
                            height,
                            Some(probe.ocr_roi),
                            &stream_boxes,
                            det_confidence,
                        );
                        if self.params.text_det_dedup
                            && matches!(
                                verdict.verdict,
                                FrameVerdict::NewSegment | FrameVerdict::Duplicate
                            )
                        {
                            let visual_boxes = map_full_frame_boxes_to_source_roi(
                                &probe.matched_boxes,
                                source_roi,
                            );
                            if let Some(pending) = self.pending.as_mut() {
                                pending
                                    .visual
                                    .observe_detection(&visual_boxes, detail.max_prob);
                            }
                        }
                        Ok(FrameOutcome {
                            closed,
                            verdict: verdict.verdict,
                            score: verdict.score,
                        })
                    }
                    None => {
                        let verdict = self.stream.push_with_text_boxes(gray, timestamp_ms, &[]);
                        let closed =
                            self.apply_verdict(verdict, rgb, width, height, None, &[], 0.0);
                        Ok(FrameOutcome {
                            closed,
                            verdict: verdict.verdict,
                            score: verdict.score,
                        })
                    }
                }
            }
            Err(OcrError::Cancelled) => Err(OcrError::Cancelled),
            Err(err) => {
                self.record_detection_failure(&err);
                self.prefilter_skipped_unconfirmed = 0;
                let verdict = self.stream.push(gray, timestamp_ms);
                let closed =
                    self.apply_verdict(verdict, rgb, width, height, Some(band_roi), &[], 0.0);
                Ok(FrameOutcome {
                    closed,
                    verdict: verdict.verdict,
                    score: verdict.score,
                })
            }
        }
    }

    fn record_detection_failure(&mut self, err: &OcrError) {
        self.det_consecutive_failures += 1;
        let tripped = self.det_consecutive_failures >= 3;
        if !self.det_warned || tripped {
            if tripped {
                self.det_active = false;
                tracing::warn!(
                    error = %err,
                    consecutive_failures = self.det_consecutive_failures,
                    "文本检测器连续推理失败，本轮彻底降级回像素去重"
                );
            } else {
                tracing::warn!(
                    error = %err,
                    consecutive_failures = self.det_consecutive_failures,
                    "文本检测器推理失败，暂回退到像素去重（后续同类错误不再重复告警）"
                );
            }
            self.det_warned = true;
        }
        self.last_checked_gray = None;
        self.prefilter_skipped_unconfirmed = 0;
        self.pending_boxes.clear();
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_verdict(
        &mut self,
        verdict: ScoredVerdict,
        rgb: &[u8],
        width: u32,
        height: u32,
        ocr_roi: Option<Roi>,
        detected_boxes: &[TextBox],
        det_confidence: f32,
    ) -> Vec<TimelineSegment> {
        let mut closed = Vec::new();
        match verdict.verdict {
            FrameVerdict::NewSegment => {
                if let Some(seg) = self.take_pending_closed(verdict.timestamp_ms) {
                    closed.push(seg);
                }
                self.pending = Some(PendingSegment {
                    start_ms: verdict.timestamp_ms,
                    last_member_ts: verdict.timestamp_ms,
                    rep_rgb: rgb.to_vec(),
                    img_w: width,
                    img_h: height,
                    union_ocr_roi: ocr_roi,
                    max_det_confidence: det_confidence,
                    frame_count: 1,
                    visual: FrameVisualAccumulator::default(),
                });
            }
            FrameVerdict::Duplicate => {
                if let Some(pending) = &mut self.pending {
                    pending.last_member_ts = verdict.timestamp_ms;
                    pending.frame_count = pending.frame_count.saturating_add(1);
                    pending.max_det_confidence = pending.max_det_confidence.max(det_confidence);
                    if let Some(roi) = ocr_roi {
                        pending.union_ocr_roi = Some(match pending.union_ocr_roi {
                            Some(old) => union_roi(old, roi).unwrap_or(old),
                            None => roi,
                        });
                    }
                }
            }
            FrameVerdict::SegmentEnd => {
                if let Some(seg) = self.take_pending_closed(verdict.timestamp_ms) {
                    closed.push(seg);
                }
            }
            FrameVerdict::Blank => {}
        }
        if self.pending.is_some() && !detected_boxes.is_empty() {
            self.pending_boxes.clear();
            self.pending_boxes.extend_from_slice(detected_boxes);
        } else {
            self.pending_boxes.clear();
        }
        closed
    }

    fn take_pending_closed(&mut self, next_frame_end: u64) -> Option<TimelineSegment> {
        self.pending_boxes.clear();
        let pending = self.pending.take()?;
        let raw_end = match self.params.end_time_mode {
            EndTimeMode::NextFrame => next_frame_end,
            EndTimeMode::LastFrame => pending.last_member_ts,
        };
        self.finalize_pending(pending, raw_end)
    }

    fn finalize_pending(&self, pending: PendingSegment, raw_end: u64) -> Option<TimelineSegment> {
        let mut end_ms = raw_end;
        if self.params.video_duration_ms > 0 {
            if pending.start_ms >= self.params.video_duration_ms {
                return None;
            }
            end_ms = end_ms.min(self.params.video_duration_ms);
        }
        end_ms = end_ms.max(pending.start_ms);
        if end_ms.saturating_sub(pending.start_ms) < self.params.min_duration_ms {
            return None;
        }
        match &self.params.mode {
            ExtractMode::Free => Some(TimelineSegment {
                start_ms: pending.start_ms,
                end_ms,
                rgb: pending.rep_rgb,
                width: pending.img_w,
                height: pending.img_h,
                max_det_confidence: pending.max_det_confidence,
                frame_count: pending.frame_count,
                visual: pending.visual,
            }),
            ExtractMode::Anchor { source_roi, .. } => {
                let cropped = pending
                    .union_ocr_roi
                    .and_then(|roi| relative_roi_in_band(roi, *source_roi))
                    .and_then(|rel| {
                        crop_rgb24_subrect(&pending.rep_rgb, pending.img_w, pending.img_h, rel)
                    });
                let (rgb, width, height) =
                    cropped.unwrap_or((pending.rep_rgb, pending.img_w, pending.img_h));
                Some(TimelineSegment {
                    start_ms: pending.start_ms,
                    end_ms,
                    rgb,
                    width,
                    height,
                    max_det_confidence: pending.max_det_confidence,
                    frame_count: pending.frame_count,
                    visual: pending.visual,
                })
            }
        }
    }

    fn finish(&mut self) -> (Vec<TimelineSegment>, DedupStats) {
        let mut closed = Vec::new();
        if self.pending.is_some() {
            let next_end = self.last_ts.saturating_add(self.params.tail_ms);
            if let Some(seg) = self.take_pending_closed(next_end) {
                closed.push(seg);
            }
        }
        self.pending_boxes.clear();
        let stats = self.stream.finish();
        (closed, stats)
    }
}

fn max_box_confidence(boxes: &[TextBox]) -> f32 {
    boxes
        .iter()
        .filter(|b| b.confidence.is_finite())
        .map(|b| b.confidence)
        .fold(0.0f32, f32::max)
}

/// 单个产出关键帧对应的本地检测 sidecar 元数据（不写入 Manifest/FrameEntry）。
#[derive(Debug, Clone, Default)]
struct FrameDetectionMeta {
    start_ms: u64,
    end_ms: u64,
    max_det_confidence: f32,
    frame_count: u32,
}

/// 导出阶段携带来源检测元数据的字幕段，确保过滤/投影/合并后仍能准确归因。
#[derive(Debug, Clone)]
struct SegmentWithMeta {
    segment: Segment,
    meta: Option<FrameDetectionMeta>,
    /// 该段是否来自 `vad_gap_rescue` 补抽帧（时间轴为按 VAD 空窗切出的合成区间）。
    is_vad_gap_rescue: bool,
}

impl FrameDetectionMeta {
    /// 合并来自多条来源字幕段的检测元数据：取最大置信度并累加帧数。
    fn merge_from(&mut self, other: &FrameDetectionMeta) {
        self.start_ms = self.start_ms.min(other.start_ms);
        self.end_ms = self.end_ms.max(other.end_ms);
        self.max_det_confidence = self.max_det_confidence.max(other.max_det_confidence);
        self.frame_count = self.frame_count.saturating_add(other.frame_count);
    }
}

fn merge_optional_frame_detection_meta(
    target: &mut Option<FrameDetectionMeta>,
    incoming: Option<FrameDetectionMeta>,
) {
    match (target.as_mut(), incoming) {
        (Some(existing), Some(other)) => existing.merge_from(&other),
        (None, Some(other)) => *target = Some(other),
        _ => {}
    }
}

/// 空 sidecar / 无来源元数据时安全返回 `(0.0, 0)`。
fn frame_detection_meta_summary(meta: Option<&FrameDetectionMeta>) -> (f32, u32) {
    meta.map_or((0.0, 0), |meta| (meta.max_det_confidence, meta.frame_count))
}

/// 按导出模式投影并保留来源检测元数据。
fn project_segments_for_export_with_meta(
    items: Vec<SegmentWithMeta>,
    mode: crate::types::ExportMode,
) -> Vec<SegmentWithMeta> {
    items
        .into_iter()
        .filter_map(|mut item| {
            let projected = srt::project_for_export(std::slice::from_ref(&item.segment), mode);
            item.segment = projected.into_iter().next()?;
            Some(item)
        })
        .collect()
}

/// 合并相邻同文本且间隔 < 300ms 的字幕，并只聚合真实参与合并的来源元数据。
/// `blocked[i]` 为 `true` 时禁止跨越原始第 `i` 与 `i + 1` 条之间的边界合并。
fn merge_adjacent_with_meta(items: &mut Vec<SegmentWithMeta>, blocked: &[bool]) {
    if items.len() < 2 {
        return;
    }
    let mut merged: Vec<SegmentWithMeta> = Vec::with_capacity(items.len());
    for (idx, item) in items.drain(..).enumerate() {
        let boundary_blocked = idx > 0 && blocked.get(idx - 1).copied().unwrap_or(false);
        if let Some(last) = merged.last_mut() {
            if !boundary_blocked && srt::can_merge_adjacent(&last.segment, &item.segment) {
                last.segment.end_ms = last.segment.end_ms.max(item.segment.end_ms);
                merge_optional_frame_detection_meta(&mut last.meta, item.meta);
                last.is_vad_gap_rescue |= item.is_vad_gap_rescue;
                continue;
            }
        }
        merged.push(item);
    }
    *items = merged;
}

/// 抽帧阶段采集的诊断统计，透传至阶段四日志。
#[derive(Debug, Clone, Copy, Default)]
struct ExtractionDiagnostics {
    total_frames: u64,
    stage1_prefilter_skipped: u64,
    det_calls: u64,
    det_elapsed_ms: u64,
    det_blank_filtered: usize,
}

fn push_timeline_segment(
    collector: &mut KeyframeCollector,
    segment: &TimelineSegment,
) -> Result<u32> {
    let frame_id = collector.start_segment_rgb(
        segment.start_ms,
        &segment.rgb,
        segment.width,
        segment.height,
    )?;
    collector.close_segment(segment.end_ms);
    Ok(frame_id)
}

fn end_time_mode_manifest_str(mode: EndTimeMode) -> &'static str {
    match mode {
        EndTimeMode::NextFrame => "next_frame",
        EndTimeMode::LastFrame => "last_frame",
    }
}

fn end_time_mode_from_manifest_str(value: &str) -> Option<EndTimeMode> {
    match value {
        "next_frame" => Some(EndTimeMode::NextFrame),
        "last_frame" => Some(EndTimeMode::LastFrame),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 进度 / 取消 / 报告
// ---------------------------------------------------------------------------

/// 四段式流水线中的阶段（进度回调使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineStage {
    #[default]
    Probe,
    Extract,
    Recognize,
    Export,
    Done,
}

impl PipelineStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            PipelineStage::Probe => "probe",
            PipelineStage::Extract => "extract",
            PipelineStage::Recognize => "recognize",
            PipelineStage::Export => "export",
            PipelineStage::Done => "done",
        }
    }
}

/// 结构化进度事件：阶段 2 的进度条/日志可直接消费。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub stage: PipelineStage,
    pub frames_extracted: u64,
    pub frames_kept: usize,
    pub batches_done: usize,
    pub batches_total: usize,
    /// 本次运行累计 token（续跑跳过的批次不计入）。
    pub tokens: u64,
    /// 本次运行累计输入 token，供上层按输入/输出分离单价精确计费。
    #[serde(default)]
    pub prompt_tokens: u64,
    /// 本次运行累计输出 token。
    #[serde(default)]
    pub completion_tokens: u64,
    pub message: Option<String>,
    /// 单批事件：批号（0-based）与耗时/token/请求数，供实时日志使用。
    pub batch_index: Option<u32>,
    pub batch_requests: Option<u32>,
    /// 单批事件：因解析 / ID 集合等结构性错误触发的二分拆批次数。
    #[serde(default)]
    pub batch_splits: Option<u32>,
    /// 单批事件：网络错误 / 429 / 5xx 重试次数。
    #[serde(default)]
    pub batch_retries: Option<u32>,
    pub batch_tokens: Option<u64>,
    pub batch_elapsed_ms: Option<u64>,
    pub batch_failed: bool,
    /// 累计整批失败数与失败批次索引。
    pub failed_batches: usize,
    pub failed_batch_indices: Vec<usize>,
    /// 实际生效的解码器（`cuda` / `d3d11va` / `qsv` / `cpu` 等）。
    pub decoder: Option<String>,
}

/// 进度回调；内部使用 `Arc`，可跨线程/clone 传给阶段 2。
pub type ProgressCallback = Arc<dyn Fn(&ProgressEvent) + Send + Sync>;

/// 阶段 1 向阶段 2 预留的钩子：进度回调 + 协作式取消。
#[derive(Clone, Default)]
pub struct PipelineHooks {
    pub progress: Option<ProgressCallback>,
    pub cancel: Option<Arc<AtomicBool>>,
}

impl PipelineHooks {
    pub fn with_progress<F>(mut self, f: F) -> Self
    where
        F: Fn(&ProgressEvent) + Send + Sync + 'static,
    {
        self.progress = Some(Arc::new(f));
        self
    }

    pub fn with_cancel(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancel = Some(flag);
        self
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .map(|f| f.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    fn cancelled(&self) -> bool {
        self.is_cancelled()
    }

    fn emit(&self, event: ProgressEvent) {
        if let Some(cb) = &self.progress {
            cb(&event);
        }
    }
}

/// 各阶段耗时。
#[derive(Debug, Clone, Copy, Default)]
pub struct StageTimings {
    pub probe: Duration,
    pub extract: Duration,
    pub recognize: Duration,
    pub export: Duration,
}

/// 字幕区域类型：普通区域框或工字锚点行。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionKind {
    #[default]
    Box,
    Anchor,
}

impl RegionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            RegionKind::Box => "box",
            RegionKind::Anchor => "anchor",
        }
    }
}

/// 单个区域的导出期诊断统计。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RegionPipelineReport {
    pub slot: u8,
    pub kind: RegionKind,
    /// 本地检测执行帧数 = `ExtractionDiagnostics.det_calls`。
    pub det_frames: u64,
    /// 空框拦截数 = `ExtractionDiagnostics.det_blank_filtered`。
    pub blank_frames_filtered: u64,
    /// 送云端关键帧数 = `frames_kept - pre_ocr_filtered`（即已完成帧 + 待跑帧）。
    pub cloud_keyframes: usize,
    /// 送云端批次数 = `region_report.batches_total`。
    pub cloud_batches: usize,
    /// 最终进入导出的字幕条数。
    pub segments_exported: usize,
    /// OCR 前过滤模式：`off` / `observe` / `enforce`。
    #[serde(default)]
    pub pre_ocr_mode: String,
    /// `Enforce` 下实际跳过 VLM OCR 的帧数。
    #[serde(default)]
    pub pre_ocr_filtered: usize,
    /// `Observe` 模拟可拦截帧数；`Enforce` 下等于 `pre_ocr_filtered`。
    #[serde(default)]
    pub pre_ocr_would_filter: usize,
    /// 音频静音但被视觉正证据/不确定态豁免放行的帧数。
    #[serde(default)]
    pub pre_ocr_visual_rescued: usize,
    /// 常规 VAD 未命中但被弱人声豁免放行的帧数。
    #[serde(default)]
    pub pre_ocr_weak_speech_rescued: usize,
    /// `Box` 纯视觉门控通过帧数。
    #[serde(default)]
    pub pre_ocr_box_visual_passed: usize,
    /// `Box` 纯视觉特征不可信 Fail-Open 放行帧数。
    #[serde(default)]
    pub pre_ocr_box_visual_unknown: usize,
    /// 本次新跑通过 VAD 人声空窗补抽并并入关键帧列表的帧数。
    #[serde(default)]
    pub vad_gap_rescued_frames: usize,
    /// 区域语义角色；旧报告缺省为 `General`。
    #[serde(default, skip_serializing_if = "RegionRole::is_general")]
    pub role: RegionRole,
    /// 区域自定义显示名称；旧报告缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

type RegionRunMeta = (
    u8,
    RegionKind,
    ExtractionDiagnostics,
    u64,
    usize,
    PreOcrFilterSummary,
    usize,
    RegionRole,
    Option<String>,
);

/// 将各区域统计统一构造成按 `slot` 升序的诊断行。
/// `exported_by_slot` 为 `None`（取消/未导出）时所有行导出条数均为 0。
fn build_region_pipeline_reports(
    region_run_meta: Vec<RegionRunMeta>,
    exported_by_slot: Option<&BTreeMap<u8, usize>>,
) -> Vec<RegionPipelineReport> {
    let mut rows: Vec<RegionPipelineReport> = region_run_meta
        .into_iter()
        .map(
            |(
                slot,
                kind,
                diagnostics,
                frames_kept,
                batches_total,
                pre_ocr,
                vad_gap_rescued_frames,
                role,
                name,
            )| RegionPipelineReport {
                slot,
                kind,
                det_frames: diagnostics.det_calls,
                blank_frames_filtered: diagnostics.det_blank_filtered as u64,
                cloud_keyframes: (frames_kept as usize).saturating_sub(pre_ocr.filtered),
                cloud_batches: batches_total,
                segments_exported: exported_by_slot
                    .and_then(|counts| counts.get(&slot).copied())
                    .unwrap_or(0),
                pre_ocr_mode: pre_ocr.mode.as_str().to_string(),
                pre_ocr_filtered: pre_ocr.filtered,
                pre_ocr_would_filter: pre_ocr.would_filter,
                pre_ocr_visual_rescued: pre_ocr.visual_rescued,
                pre_ocr_weak_speech_rescued: pre_ocr.weak_speech_rescued,
                pre_ocr_box_visual_passed: pre_ocr.box_visual_passed,
                pre_ocr_box_visual_unknown: pre_ocr.box_visual_unknown,
                vad_gap_rescued_frames,
                role,
                name,
            },
        )
        .collect();
    rows.sort_by_key(|row| row.slot);
    rows
}

/// 一次完整流水线的统计摘要。
#[derive(Debug, Clone, Default)]
pub struct PipelineReport {
    pub total: Duration,
    pub stages: StageTimings,
    pub frames_extracted: u64,
    pub frames_kept: u64,
    pub batches_total: usize,
    pub batches_skipped: usize,
    pub batches_run: usize,
    pub requests: u32,
    /// 全片累计二分拆批次数（解析 / ID 集合等结构性错误）。
    pub splits: u32,
    /// 全片累计网络错误 / 429 / 5xx 重试次数。
    pub retries: u32,
    pub usage: Usage,
    pub failed_rows: usize,
    /// 成功解析（非 `[OCR_FAILED]`）的字幕条数。
    pub items_parsed: usize,
    pub segments_exported: usize,
    /// 按区域拆分的导出期诊断统计（按 slot 升序）。
    pub regions: Vec<RegionPipelineReport>,
    pub output: Option<PathBuf>,
    pub task_dir: PathBuf,
    pub cancelled: bool,
    /// 整批失败（429/网络耗尽）的批次数；其对应条目不会导出。
    pub batch_errors: usize,
    /// 整批失败批次的 0-based 索引（供前端进度条标橙）。
    pub failed_batch_indices: Vec<usize>,
    /// 出现过模型返回格式错误（解析失败后拆图/标记失败）的批次数。
    pub parse_failed_batches: usize,
    /// 本次新跑通过 VAD 人声空窗补抽并并入关键帧列表的帧数。
    pub vad_gap_rescued_frames: usize,
    /// 本次抽帧去重统计（续跑或 PGS 直出时为 `None`）。
    pub dedup: Option<DedupStats>,
}

impl PipelineReport {
    /// 累计输入 token（等价 `self.usage.prompt_tokens`）。
    pub fn prompt_tokens(&self) -> u64 {
        self.usage.prompt_tokens
    }

    /// 累计输出 token（等价 `self.usage.completion_tokens`）。
    pub fn completion_tokens(&self) -> u64 {
        self.usage.completion_tokens
    }
}

/// 并发识别期间的共享统计。
#[derive(Debug, Default)]
struct RecognitionState {
    done: usize,
    usage: Usage,
    requests: u32,
    splits: u32,
    retries: u32,
    batch_errors: usize,
    failed_batch_indices: Vec<usize>,
    /// 本批次曾出现解析失败（拆图或单帧失败）的批次数。
    parse_failed_batches: usize,
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 无回调运行（CLI 默认）。
pub async fn run(cfg: &RunConfig) -> Result<PipelineReport> {
    run_with(cfg, PipelineHooks::default()).await
}

fn region_has_resumable_manifest(task_dir: &Path, index: usize, resuming: bool) -> bool {
    resuming
        && region_task_dir(task_dir, index)
            .join(crate::MANIFEST_FILE)
            .is_file()
}

/// 按区域调度规则解析需要抽帧区域的输入路径：
/// 主框区使用显式输入；续跑时缺失 manifest 的后续框区允许从主框 manifest 的
/// `video.path` 恢复输入，与区域抽帧保持完全一致。
fn resolve_region_extraction_input(
    cfg: &RunConfig,
    primary_manifest: Option<&Manifest>,
    index: usize,
    resuming: bool,
) -> Option<PathBuf> {
    if index > 0 && resuming {
        cfg.input
            .clone()
            .or_else(|| primary_manifest.map(|m| m.video.path.clone()))
    } else {
        cfg.input.clone()
    }
}

fn cancelled_run_report(task_dir: &Path, hooks: &PipelineHooks) -> PipelineReport {
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Recognize,
        message: Some("收到取消信号，已保留完成批次".into()),
        ..Default::default()
    });
    PipelineReport {
        task_dir: task_dir.to_path_buf(),
        cancelled: true,
        ..Default::default()
    }
}

/// VAD 人声段任务级缓存文件：保存配置指纹与原始人声段，供续跑/重导出免重检复用。
const VAD_SEGMENTS_CACHE_FILE: &str = "vad_segments.json";
/// VAD 逐块概率/RMS 时间线独立旁路缓存文件（方案版本化，缺失时可安全降级）。
const VAD_TIMELINE_CACHE_FILE: &str = "vad_timeline.json";
/// 当前 `vad_timeline.json` 缓存结构版本号。
const VAD_TIMELINE_SCHEMA_VERSION: u32 = 1;

/// 进程内单调递增序号，用于生成唯一的 VAD 缓存临时文件名。
static VAD_CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
/// 进程内单调递增序号，用于生成唯一的前置过滤诊断临时文件名。
static PRE_OCR_DECISIONS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Serialize, Deserialize)]
struct VadSegmentsCache {
    fingerprint: String,
    segments: Vec<SpeechSegment>,
}

#[derive(Debug, Serialize, Deserialize)]
struct VadTimelineCache {
    schema_version: u32,
    fingerprint: String,
    timeline: VadTimeline,
}

/// 同时绑定 VAD 配置与逻辑视频路径的缓存指纹，避免同任务目录跨视频串用缓存。
fn vad_cache_fingerprint(vad: &VadConfig, video_path: &Path) -> Option<String> {
    serde_json::to_string(&(vad, video_path.to_string_lossy())).ok()
}

/// 读取当前视频源身份元信息（文件大小 + 高精度 mtime 纳秒），无法读取时返回 `None`。
fn video_source_identity(video_path: &Path) -> Option<(u64, u64, u32)> {
    let metadata = std::fs::metadata(video_path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some((metadata.len(), modified.as_secs(), modified.subsec_nanos()))
}

/// 复用 [`vad_cache_fingerprint`] 并绑定当前视频源元信息（路径 + size + mtime 纳秒）
/// 与真实外部可信时长，作为 `vad_timeline.json` 的绑定指纹。
fn vad_timeline_cache_fingerprint(
    vad: &VadConfig,
    video_path: &Path,
    duration_ms: u64,
) -> Option<String> {
    let identity = video_source_identity(video_path)?;
    vad_timeline_cache_fingerprint_with_identity(vad, video_path, duration_ms, identity)
}

/// 使用已复核的源视频身份快照计算时间线缓存指纹，不再按路径重读文件元信息。
fn vad_timeline_cache_fingerprint_with_identity(
    vad: &VadConfig,
    video_path: &Path,
    duration_ms: u64,
    identity: (u64, u64, u32),
) -> Option<String> {
    let base = vad_cache_fingerprint(vad, video_path)?;
    let (size, mtime_secs, mtime_nanos) = identity;
    serde_json::to_string(&(base, size, mtime_secs, mtime_nanos, duration_ms)).ok()
}

/// 读取任务目录 VAD 缓存；缺失、损坏或配置指纹不匹配均返回 `None` 等待重新检测。
fn load_cached_vad_segments(task_dir: &Path, fingerprint: &str) -> Option<Vec<SpeechSegment>> {
    let path = task_dir.join(VAD_SEGMENTS_CACHE_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "读取 VAD 缓存失败，将重新检测"
            );
            return None;
        }
    };
    match serde_json::from_slice::<VadSegmentsCache>(&bytes) {
        Ok(cache) if cache.fingerprint == fingerprint => Some(cache.segments),
        Ok(_) => {
            tracing::info!("VAD 缓存配置指纹不匹配，将重新检测");
            None
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "VAD 缓存损坏，将重新检测"
            );
            None
        }
    }
}

/// 校验 `vad_timeline.json` 反序列化结果；版本/指纹/时长身份或结构完整性任一不符均安全降级。
fn validate_cached_vad_timeline(
    cache: VadTimelineCache,
    fingerprint: &str,
    expected_duration_ms: u64,
) -> Option<VadTimeline> {
    if cache.schema_version != VAD_TIMELINE_SCHEMA_VERSION {
        tracing::info!(
            schema_version = cache.schema_version,
            "VAD 时间线缓存版本不匹配，已忽略并降级"
        );
        return None;
    }
    if cache.fingerprint != fingerprint {
        tracing::info!("VAD 时间线缓存指纹不匹配，已忽略并降级");
        return None;
    }
    if cache.timeline.video_duration_ms != expected_duration_ms {
        tracing::warn!(
            cached_duration_ms = cache.timeline.video_duration_ms,
            expected_duration_ms,
            "VAD 时间线缓存正文时长与外部可信时长不一致，已忽略并降级"
        );
        return None;
    }
    if !cache.timeline.is_structurally_valid() {
        tracing::warn!(
            valid_samples = cache.timeline.valid_samples,
            audio_covered_end_ms = cache.timeline.audio_covered_end_ms,
            probs = cache.timeline.probs_u8.len(),
            rms = cache.timeline.rms_db_i8.len(),
            "VAD 时间线缓存结构校验未通过，已忽略并降级"
        );
        return None;
    }
    Some(cache.timeline)
}

/// 读取任务目录 VAD 时间线旁路缓存；缺失、损坏、版本不符、指纹不符、缺少外部可信时长
/// 或结构不完整时均安全返回 `Ok(None)`（等价于时间线不可用，由上层 fail-open）。
fn load_cached_vad_timeline(
    task_dir: &Path,
    vad: &VadConfig,
    video_path: &Path,
    expected_duration_ms: Option<u64>,
) -> Result<Option<VadTimeline>> {
    let Some(expected_duration_ms) = expected_duration_ms else {
        tracing::info!("缺少可信外部视频时长，VAD 时间线缓存将降级为无时间线");
        return Ok(None);
    };
    let Some(fingerprint) = vad_timeline_cache_fingerprint(vad, video_path, expected_duration_ms)
    else {
        tracing::info!(
            path = %video_path.display(),
            "无法读取当前视频源元信息，VAD 时间线缓存将降级为无时间线"
        );
        return Ok(None);
    };
    let path = task_dir.join(VAD_TIMELINE_CACHE_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "读取 VAD 时间线缓存失败，将降级为无时间线"
            );
            return Ok(None);
        }
    };
    let cache = match serde_json::from_slice::<VadTimelineCache>(&bytes) {
        Ok(cache) => cache,
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "VAD 时间线缓存损坏，将降级为无时间线"
            );
            return Ok(None);
        }
    };
    Ok(validate_cached_vad_timeline(
        cache,
        &fingerprint,
        expected_duration_ms,
    ))
}

/// 续跑命中 `vad_segments.json` 时同步尝试读取时间线缓存。
///
/// 仅使用独立取得的可信外部时长校验指纹与正文时长；无外部时长提示时安全降级为 `None`，
/// 绝不以缓存正文时长重建期望指纹。
fn load_cached_vad_timeline_with_duration_hint(
    task_dir: &Path,
    vad: &VadConfig,
    video_path: &Path,
    duration_ms: Option<u64>,
) -> Option<VadTimeline> {
    load_cached_vad_timeline(task_dir, vad, video_path, duration_ms)
        .ok()
        .flatten()
}

#[cfg(windows)]
pub(crate) fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(
            existing_file_name: *const u16,
            new_file_name: *const u16,
            flags: u32,
        ) -> i32;
    }

    fn to_wide_null(path: &Path) -> std::io::Result<Vec<u16>> {
        if path.as_os_str().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is empty",
            ));
        }
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path contains interior NUL",
            ));
        }
        wide.push(0);
        Ok(wide)
    }

    let src_wide = to_wide_null(src)?;
    let dst_wide = to_wide_null(dst)?;
    // SAFETY: `src_wide` 与 `dst_wide` 均为以 NUL 结尾且无内部 NUL 的 UTF-16 路径指针。
    let ok = unsafe {
        MoveFileExW(
            src_wide.as_ptr(),
            dst_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
pub(crate) fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::rename(src, dst)
}

/// 原子写入 VAD 缓存（唯一临时文件 + sync_all + 关闭句柄后跨平台原子替换）；写盘失败仅告警并清理临时文件。
fn save_cached_vad_segments(task_dir: &Path, fingerprint: &str, segments: &[SpeechSegment]) {
    use std::io::Write as _;

    let path = task_dir.join(VAD_SEGMENTS_CACHE_FILE);
    let seq = VAD_CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = task_dir.join(format!(
        "{VAD_SEGMENTS_CACHE_FILE}.tmp.{}.{seq}",
        std::process::id()
    ));
    let payload = VadSegmentsCache {
        fingerprint: fingerprint.to_string(),
        segments: segments.to_vec(),
    };
    let write_result = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            serde_json::to_writer(&mut file, &payload).map_err(std::io::Error::other)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        // 文件句柄已在上方作用域内关闭；Windows 使用 MOVEFILE_REPLACE_EXISTING 以支持覆盖已有缓存。
        replace_file(&tmp, &path)
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        tracing::warn!(
            error = %err,
            path = %path.display(),
            "写入 VAD 缓存失败，不影响本次任务"
        );
    }
}

/// 仅在解码前后源视频身份均成功读取且完全一致时，使用该已复核快照发布
/// `vad_timeline.json`；身份变化或任一次不可读时跳过并告警，避免旧时间线绑定新源。
fn save_cached_vad_timeline_if_identity_unchanged(
    task_dir: &Path,
    vad: &VadConfig,
    video_path: &Path,
    duration_ms: u64,
    identity_before: Option<(u64, u64, u32)>,
    identity_after: Option<(u64, u64, u32)>,
    timeline: &VadTimeline,
) {
    let identity = match (identity_before, identity_after) {
        (Some(before), Some(after)) if before == after => before,
        _ => {
            tracing::warn!(
                path = %video_path.display(),
                "VAD 解码前后源视频身份不可读或已变化，跳过发布 vad_timeline.json 旁路缓存"
            );
            return;
        }
    };
    let Some(fingerprint) =
        vad_timeline_cache_fingerprint_with_identity(vad, video_path, duration_ms, identity)
    else {
        tracing::warn!(
            path = %video_path.display(),
            "无法生成 VAD 时间线缓存指纹，跳过发布 vad_timeline.json 旁路缓存"
        );
        return;
    };
    save_cached_vad_timeline(task_dir, &fingerprint, timeline);
}

/// 原子写入独立的 `vad_timeline.json` 旁路缓存（临时文件 + sync_all + 跨平台原子替换）；
/// 写盘失败仅告警并清理临时文件，不阻断主流程。
fn save_cached_vad_timeline(task_dir: &Path, fingerprint: &str, timeline: &VadTimeline) {
    use std::io::Write as _;

    let path = task_dir.join(VAD_TIMELINE_CACHE_FILE);
    let seq = VAD_CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = task_dir.join(format!(
        "{VAD_TIMELINE_CACHE_FILE}.tmp.{}.{seq}",
        std::process::id()
    ));
    let payload = VadTimelineCache {
        schema_version: VAD_TIMELINE_SCHEMA_VERSION,
        fingerprint: fingerprint.to_string(),
        timeline: timeline.clone(),
    };
    let write_result = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            serde_json::to_writer(&mut file, &payload).map_err(std::io::Error::other)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        // 文件句柄已关闭；Windows 使用 MOVEFILE_REPLACE_EXISTING 以支持覆盖已有缓存。
        replace_file(&tmp, &path)
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        tracing::warn!(
            error = %err,
            path = %path.display(),
            "写入 VAD 时间线缓存失败，不影响本次任务"
        );
    }
}

/// 原子写入区域目录 `pre_ocr_decisions.jsonl`（JSONL 序列化 + 临时文件 + sync_all + 原子替换）；
/// 写盘失败仅告警并清理临时文件，不阻断主流程。
fn save_pre_ocr_decisions(region_dir: &Path, decisions: &[PreOcrDecisionRecord]) {
    use std::io::Write as _;

    let path = region_dir.join(PRE_OCR_DECISIONS_FILE);
    let seq = PRE_OCR_DECISIONS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = region_dir.join(format!(
        "{PRE_OCR_DECISIONS_FILE}.tmp.{}.{seq}",
        std::process::id()
    ));
    let write_result = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            for decision in decisions {
                serde_json::to_writer(&mut file, decision).map_err(std::io::Error::other)?;
                file.write_all(b"\n")?;
            }
            file.sync_all()?;
        }
        replace_file(&tmp, &path)
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        tracing::warn!(
            error = %err,
            path = %path.display(),
            "写入前置过滤决策日志失败，不影响本次任务"
        );
    }
}

/// 在进入框区循环前统一解析跨区域共享的原始人声段与逐块时间线。
///
/// 只要启用 VAD 且非 PGS 直出就执行（即使全部区域命中续跑 manifest，也用于
/// 导出阶段后置时间轴精修）：优先复用任务目录缓存（配置指纹匹配时免重复检测），
/// 并同步尝试读取独立旁路时间线缓存；旧缓存缺少 `vad_timeline.json` 时继续沿用
/// 原 `vad_segments.json`（`timeline = None`），不强迫重跑 VAD。
/// 缓存缺失/损坏/参数变更时仅从输入视频或主 manifest `video.path` 检测一次并写缓存。
/// 取消信号会中止并回收 VAD 工作线程与 FFmpeg 后向上返回 [`OcrError::Cancelled`]；
/// 无音轨、空结果或非致命错误则记录日志并降级为无 VAD 结果，绝不中断任务。
async fn resolve_run_vad_analysis(
    cfg: &RunConfig,
    task_dir: &Path,
    primary_manifest: Option<&Manifest>,
    regions: &[crate::types::SubtitleRegionConfig],
    resuming: bool,
    pgs_mode: bool,
    hooks: &PipelineHooks,
) -> Result<Option<VadAnalysis>> {
    if hooks.is_cancelled() {
        return Err(OcrError::Cancelled);
    }
    if pgs_mode || !cfg.vad.enabled {
        return Ok(None);
    }
    if !resuming {
        for cache_file in [VAD_SEGMENTS_CACHE_FILE, VAD_TIMELINE_CACHE_FILE] {
            let cache_path = task_dir.join(cache_file);
            match std::fs::remove_file(&cache_path) {
                Ok(()) => {
                    tracing::info!(path = %cache_path.display(), "新跑已清理残留 VAD 缓存");
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        path = %cache_path.display(),
                        "清理残留 VAD 缓存失败，将忽略"
                    );
                }
            }
        }
    }
    let input = if resuming {
        cfg.input
            .clone()
            .or_else(|| primary_manifest.map(|manifest| manifest.video.path.clone()))
    } else {
        cfg.input.clone()
    };
    let vad_fingerprint = input
        .as_deref()
        .and_then(|video_path| vad_cache_fingerprint(&cfg.vad, video_path));
    if resuming {
        if let Some(fingerprint) = vad_fingerprint.as_deref() {
            if let Some(cached) = load_cached_vad_segments(task_dir, fingerprint) {
                let timeline = input.as_deref().and_then(|video_path| {
                    let duration_hint = primary_manifest.map(|manifest| manifest.video.duration_ms);
                    load_cached_vad_timeline_with_duration_hint(
                        task_dir,
                        &cfg.vad,
                        video_path,
                        duration_hint,
                    )
                });
                if cached.is_empty() {
                    tracing::info!(
                        timeline_cached = timeline.is_some(),
                        "命中 VAD 缓存（空人声段），保留缓存并跳过后置时间轴精修"
                    );
                } else {
                    tracing::info!(
                        raw_segments = cached.len(),
                        timeline_cached = timeline.is_some(),
                        "命中 VAD 人声段缓存，免重复检测并用于后置时间轴精修"
                    );
                }
                return Ok(Some(VadAnalysis {
                    segments: cached,
                    timeline,
                }));
            }
        }
    }
    let region_count = regions.len().max(1);
    let extraction_needed =
        (0..region_count).any(|index| !region_has_resumable_manifest(task_dir, index, resuming));
    if !extraction_needed && resuming {
        tracing::info!("各框区均命中续跑 manifest，仍执行 VAD 以保障后置时间轴精修");
    }
    let Some(input) = input else {
        tracing::warn!("VAD 已启用但缺少输入视频路径，跳过后置时间轴精修");
        return Ok(None);
    };
    let timeline_video_path = input.clone();
    let identity_before = video_source_identity(&timeline_video_path);
    let ffmpeg_path = cfg.ffmpeg_path.clone();
    let ffprobe_path = cfg.ffprobe_path.clone();
    let vad_cfg = cfg.vad.clone();
    let cancel_flag = hooks.cancel.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(u64, VadAnalysis)> {
        let is_cancelled = || {
            cancel_flag
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
        };
        if is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        let tools = FfmpegTools::detect_with(ffmpeg_path, ffprobe_path)?;
        let meta = ffmpeg::probe_video(&tools, &input)?;
        if is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        let analysis = crate::vad::detect_speech_analysis_in_video_with_cancel(
            &tools,
            &input,
            meta.duration_ms,
            &vad_cfg,
            is_cancelled,
        )?;
        Ok((meta.duration_ms, analysis))
    })
    .await;
    let (duration_ms, analysis) = match result {
        Ok(Ok(value)) => value,
        Ok(Err(OcrError::Cancelled)) => return Err(OcrError::Cancelled),
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "VAD 人声检测失败，跳过后置时间轴精修");
            return Ok(None);
        }
        Err(err) => {
            if hooks.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            tracing::warn!(error = %err, "VAD 人声检测任务异常，跳过后置时间轴精修");
            return Ok(None);
        }
    };
    if hooks.is_cancelled() {
        return Err(OcrError::Cancelled);
    }
    let identity_after = video_source_identity(&timeline_video_path);
    if let Some(fingerprint) = vad_fingerprint.as_deref() {
        save_cached_vad_segments(task_dir, fingerprint, &analysis.segments);
        if let Some(timeline) = analysis.timeline.as_ref() {
            save_cached_vad_timeline_if_identity_unchanged(
                task_dir,
                &cfg.vad,
                &timeline_video_path,
                duration_ms,
                identity_before,
                identity_after,
                timeline,
            );
        }
    }
    if analysis.segments.is_empty() {
        tracing::info!(
            duration_ms,
            timeline_available = analysis.timeline.is_some(),
            "VAD 未检测到人声区间（可能无音轨或全静音），跳过后置时间轴精修"
        );
        return Ok(Some(analysis));
    }
    tracing::info!(
        duration_ms,
        raw_segments = analysis.segments.len(),
        timeline_available = analysis.timeline.is_some(),
        "VAD 人声段检测完成，将用于后置时间轴精修"
    );
    Ok(Some(analysis))
}

/// 兼容既有调用方的段级包装：保留“空人声段视为 `None`”的旧语义。
#[allow(dead_code)]
async fn resolve_run_vad_segments(
    cfg: &RunConfig,
    task_dir: &Path,
    primary_manifest: Option<&Manifest>,
    regions: &[crate::types::SubtitleRegionConfig],
    resuming: bool,
    pgs_mode: bool,
    hooks: &PipelineHooks,
) -> Result<Option<Vec<SpeechSegment>>> {
    Ok(resolve_run_vad_analysis(
        cfg,
        task_dir,
        primary_manifest,
        regions,
        resuming,
        pgs_mode,
        hooks,
    )
    .await?
    .and_then(|analysis| {
        if analysis.segments.is_empty() {
            None
        } else {
            Some(analysis.segments)
        }
    }))
}

/// 完整流水线：抽帧 → 去重 → 拼图 → 并发识别 → 断点续跑 → 后处理 → 导出。
///
/// 当配置了 `secondary_roi`（且非 PGS 模式）时，主/副框区分别在 `task_dir` 与
/// `task_dir/secondary` 各跑一套完整流程，最后按时间轴合并导出。
pub async fn run_with(cfg: &RunConfig, hooks: PipelineHooks) -> Result<PipelineReport> {
    cfg.validate()?;
    let task_dir = resolve_task_dir(cfg);
    if hooks.is_cancelled() {
        return Ok(cancelled_run_report(&task_dir, &hooks));
    }
    let resuming = cfg.resume_dir.is_some();
    let primary_manifest = if resuming {
        Some(load_resume_primary_manifest(&task_dir)?)
    } else {
        None
    };
    let pgs_mode = match primary_manifest.as_ref() {
        Some(manifest) if resuming => {
            validate_resume_frozen_mode(cfg, manifest)?;
            manifest.pgs_subtitle_index.is_some()
        }
        _ => cfg.pgs_subtitle_index.is_some(),
    };
    let regions = match (resuming, pgs_mode, primary_manifest.as_ref()) {
        (true, true, Some(manifest)) => resolve_resume_pgs_regions(manifest)?,
        (true, false, Some(manifest)) => validate_resume_frozen_regions(cfg, manifest, &task_dir)?,
        _ => resolve_effective_regions(cfg, primary_manifest.as_ref(), &task_dir, resuming)?,
    };
    let (vad_segments, vad_timeline) = match resolve_run_vad_analysis(
        cfg,
        &task_dir,
        primary_manifest.as_ref(),
        &regions,
        resuming,
        pgs_mode,
        &hooks,
    )
    .await
    {
        Ok(Some(VadAnalysis { segments, timeline })) => {
            let segments = if segments.is_empty() {
                None
            } else {
                Some(segments)
            };
            // 时间线随人声段一并透传到各框区的阶段三前置过滤评估。
            (segments, timeline)
        }
        Ok(None) => (None, None),
        Err(OcrError::Cancelled) => return Ok(cancelled_run_report(&task_dir, &hooks)),
        Err(err) => return Err(err),
    };

    // 单框区（含 PGS 直出）保持原有流程与导出行为完全不变。
    if pgs_mode || regions.len() <= 1 {
        let mut single_cfg = cfg.clone();
        let alignment = regions
            .first()
            .map(|r| r.alignment)
            .unwrap_or(cfg.primary_alignment);
        if let Some(region) = regions.first() {
            single_cfg.roi = Some(region.roi);
            single_cfg.primary_alignment = region.alignment;
            single_cfg.primary_wrap = region.wrap.clone();
            single_cfg.mode = region.effective_mode(cfg.mode);
            single_cfg.regions = if pgs_mode {
                Vec::new()
            } else {
                regions.clone()
            };
        }
        let anchor = regions.first().and_then(|r| r.anchor.clone());
        let style_rule = regions.first().and_then(|r| r.style_rule.clone());
        // PGS 直出与普通 ROI/区域语义无关：首跑与续跑统一按 General/None 报告。
        let (role, name) = if pgs_mode {
            (RegionRole::General, None)
        } else {
            (
                regions.first().map(|r| r.role).unwrap_or_default(),
                regions
                    .first()
                    .and_then(|r| normalize_region_name(r.name.as_deref())),
            )
        };
        let (mut report, _entries, _raw_segments, _confidences, diagnostics, pre_ocr_summary) =
            run_single(
                &single_cfg,
                hooks,
                alignment,
                true,
                0,
                style_rule,
                anchor,
                role,
                name.clone(),
                vad_segments,
                vad_timeline,
            )
            .await?;
        let (slot, kind) = match regions.first() {
            Some(region) => (
                region.slot,
                if region.anchor.is_some() {
                    RegionKind::Anchor
                } else {
                    RegionKind::Box
                },
            ),
            None => (1, RegionKind::Box),
        };
        report.regions = vec![RegionPipelineReport {
            slot,
            kind,
            det_frames: diagnostics.det_calls,
            blank_frames_filtered: diagnostics.det_blank_filtered as u64,
            cloud_keyframes: (report.frames_kept as usize).saturating_sub(pre_ocr_summary.filtered),
            cloud_batches: report.batches_total,
            segments_exported: report.segments_exported,
            pre_ocr_mode: pre_ocr_summary.mode.as_str().to_string(),
            pre_ocr_filtered: pre_ocr_summary.filtered,
            pre_ocr_would_filter: pre_ocr_summary.would_filter,
            pre_ocr_visual_rescued: pre_ocr_summary.visual_rescued,
            pre_ocr_weak_speech_rescued: pre_ocr_summary.weak_speech_rescued,
            pre_ocr_box_visual_passed: pre_ocr_summary.box_visual_passed,
            pre_ocr_box_visual_unknown: pre_ocr_summary.box_visual_unknown,
            vad_gap_rescued_frames: report.vad_gap_rescued_frames,
            role,
            name,
        }];
        return Ok(report);
    }

    // ---- 多框区（2~6 个）：逐区域独立识别，最后按时间轴合并导出同一份 SRT ----
    let started = Instant::now();
    let mut report: Option<PipelineReport> = None;
    let mut region_segment_entries: Vec<srt::RegionSegmentEntry> = Vec::new();
    let mut region_run_meta: Vec<RegionRunMeta> = Vec::new();
    let mut base = ProgressBase::default();

    for (index, region) in regions.iter().enumerate() {
        if hooks.is_cancelled() {
            break;
        }
        let region_dir = region_task_dir(&task_dir, index);
        let mut region_cfg = cfg.clone();
        region_cfg.roi = Some(region.roi);
        region_cfg.primary_alignment = region.alignment;
        region_cfg.secondary_roi = None;
        region_cfg.secondary_alignment = region.alignment;
        region_cfg.primary_wrap = region.wrap.clone();
        region_cfg.secondary_wrap = region.wrap.clone();
        region_cfg.mode = region.effective_mode(cfg.mode);
        region_cfg.output = None;
        region_cfg.regions = if index == 0 {
            regions.clone()
        } else {
            Vec::new()
        };

        if index == 0 {
            // 主框 manifest 继续持久化旧双框字段，保证旧版本/旧断点续跑可读。
            if let Some(second) = regions.get(1) {
                region_cfg.secondary_roi = Some(second.roi);
                region_cfg.secondary_alignment = second.alignment;
                region_cfg.secondary_wrap = second.wrap.clone();
            }
            region_cfg.task_dir = Some(task_dir.clone());
            region_cfg.resume_dir = cfg.resume_dir.clone();
        } else {
            let has_region_manifest = region_dir.join(crate::MANIFEST_FILE).is_file();
            if resuming && has_region_manifest {
                region_cfg.resume_dir = Some(region_dir.clone());
                region_cfg.task_dir = None;
            } else {
                region_cfg.resume_dir = None;
                region_cfg.task_dir = Some(region_dir.clone());
                region_cfg.input = resolve_region_extraction_input(
                    cfg,
                    primary_manifest.as_ref(),
                    index,
                    resuming,
                );
                if resuming {
                    if let Some(pm) = &primary_manifest {
                        region_cfg.target_language = pm.target_language.clone();
                        region_cfg.fps = pm.fps;
                        region_cfg.dedup_mode = pm.dedup_mode;
                        region_cfg.stitch_width = pm.stitch_width;
                        region_cfg.batch_size = pm.batch_size;
                    }
                }
            }
        }

        let region_hooks = offset_progress_hooks(&hooks, &base);
        let region_name = normalize_region_name(region.name.as_deref());
        let (
            mut region_report,
            region_entries,
            raw_region_segments,
            region_confidences,
            region_diagnostics,
            region_pre_ocr_summary,
        ) = run_single(
            &region_cfg,
            region_hooks,
            region.alignment,
            false,
            index,
            region.style_rule.clone(),
            region.anchor.clone(),
            region.role,
            region_name.clone(),
            vad_segments.clone(),
            vad_timeline.clone(),
        )
        .await?;
        let kind = if region.anchor.is_some() {
            RegionKind::Anchor
        } else {
            RegionKind::Box
        };
        let (center_x, center_y) = match &region.anchor {
            Some(anchor) => (anchor.cx as f32, anchor.cy as f32),
            None => (
                region.roi.x + region.roi.w / 2.0,
                region.roi.y + region.roi.h / 2.0,
            ),
        };
        for (order_index, aligned) in region_entries.into_iter().enumerate() {
            let confidence = region_confidences.get(order_index).copied().unwrap_or(0.0);
            let raw_segment = raw_region_segments
                .get(order_index)
                .cloned()
                .unwrap_or_else(|| aligned.segment.clone());
            region_segment_entries.push(srt::RegionSegmentEntry {
                aligned,
                raw_segment: Some(raw_segment),
                slot: region.slot,
                is_anchor: kind == RegionKind::Anchor,
                center_x,
                center_y,
                confidence,
                order_index,
            });
        }
        region_run_meta.push((
            region.slot,
            kind,
            region_diagnostics,
            region_report.frames_kept,
            region_report.batches_total,
            region_pre_ocr_summary,
            region_report.vad_gap_rescued_frames,
            region.role,
            region_name,
        ));

        let region_batches_done = region_report.batches_skipped + region_report.batches_run;
        let region_batches_total = region_report.batches_total;
        let region_frames_extracted = region_report.frames_extracted;
        let region_frames_kept = region_report.frames_kept;
        let region_usage = region_report.usage;
        let region_failed_batches = region_report.batch_errors;
        let region_failed_indices = region_report.failed_batch_indices.clone();
        let cancelled = region_report.cancelled;
        let offset_batches = base.batches_total;

        match &mut report {
            None => {
                region_report.task_dir = task_dir.clone();
                report = Some(region_report);
            }
            Some(total) => {
                let mut incoming = region_report;
                for index in &mut incoming.failed_batch_indices {
                    *index += offset_batches;
                }
                total.frames_extracted += incoming.frames_extracted;
                total.frames_kept += incoming.frames_kept;
                total.batches_total += incoming.batches_total;
                total.batches_skipped += incoming.batches_skipped;
                total.batches_run += incoming.batches_run;
                total.requests += incoming.requests;
                total.splits += incoming.splits;
                total.retries += incoming.retries;
                total.usage.prompt_tokens += incoming.usage.prompt_tokens;
                total.usage.completion_tokens += incoming.usage.completion_tokens;
                total.usage.total_tokens += incoming.usage.total_tokens;
                total.failed_rows += incoming.failed_rows;
                total.items_parsed += incoming.items_parsed;
                total.batch_errors += incoming.batch_errors;
                total.parse_failed_batches += incoming.parse_failed_batches;
                total.vad_gap_rescued_frames += incoming.vad_gap_rescued_frames;
                if total.dedup.is_none() {
                    total.dedup = incoming.dedup;
                }
                total
                    .failed_batch_indices
                    .extend(incoming.failed_batch_indices);
                total.failed_batch_indices.sort_unstable();
                total.stages.probe += incoming.stages.probe;
                total.stages.extract += incoming.stages.extract;
                total.stages.recognize += incoming.stages.recognize;
                total.stages.export += incoming.stages.export;
                total.cancelled = incoming.cancelled;
            }
        }

        base.frames_extracted += region_frames_extracted;
        base.frames_kept += region_frames_kept as usize;
        base.batches_done += region_batches_done;
        base.batches_total += region_batches_total;
        base.tokens += region_usage.total_tokens;
        base.prompt_tokens += region_usage.prompt_tokens;
        base.completion_tokens += region_usage.completion_tokens;
        base.failed_batches += region_failed_batches;
        base.failed_batch_indices.extend(
            region_failed_indices
                .iter()
                .map(|index| index + offset_batches),
        );
        base.failed_batch_indices.sort_unstable();
        if cancelled {
            break;
        }
    }

    let mut report = report.unwrap_or_default();
    report.task_dir = task_dir.clone();
    if report.cancelled || hooks.is_cancelled() {
        report.cancelled = true;
        report.regions = build_region_pipeline_reports(region_run_meta, None);
        report.segments_exported = 0;
        report.output = None;
        report.total = started.elapsed();
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Recognize,
            frames_extracted: report.frames_extracted,
            frames_kept: report.frames_kept as usize,
            batches_done: report.batches_skipped + report.batches_run,
            batches_total: report.batches_total,
            tokens: report.usage.total_tokens,
            prompt_tokens: report.usage.prompt_tokens,
            completion_tokens: report.usage.completion_tokens,
            message: Some("收到取消信号，已保留各框区完成批次".into()),
            failed_batches: report.batch_errors,
            failed_batch_indices: report.failed_batch_indices.clone(),
            ..Default::default()
        });
        return Ok(report);
    }

    // ---- 合并所有框区条目：跨区域去重仲裁后确定位置顺序并导出同一份 SRT ----
    let started_export = Instant::now();
    let (entries, exported_by_slot) =
        srt::dedup_and_sort_cross_region(region_segment_entries, cfg.export);
    let output = resolve_output_path(cfg, &task_dir);
    let exported_count: usize = exported_by_slot.values().sum();
    {
        let out = output.clone();
        let entries = entries.clone();
        let export = cfg.export;
        let encoding = cfg.encoding;
        tokio::task::spawn_blocking(move || {
            srt::write_srt_aligned(&out, &entries, export, encoding)
        })
        .await
        .map_err(|e| OcrError::Store(format!("导出任务异常：{e}")))??;
    }
    report.stages.export += started_export.elapsed();
    report.segments_exported = exported_count;
    report.regions = build_region_pipeline_reports(region_run_meta, Some(&exported_by_slot));
    report.output = Some(output.clone());
    report.task_dir = task_dir.clone();
    report.total = started.elapsed();
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Export,
        frames_extracted: report.frames_extracted,
        frames_kept: report.frames_kept as usize,
        batches_done: report.batches_skipped + report.batches_run,
        batches_total: report.batches_total,
        tokens: report.usage.total_tokens,
        prompt_tokens: report.usage.prompt_tokens,
        completion_tokens: report.usage.completion_tokens,
        failed_batches: report.batch_errors,
        failed_batch_indices: report.failed_batch_indices.clone(),
        message: Some(merge_summary_line(entries.len())),
        ..Default::default()
    });
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Done,
        frames_extracted: report.frames_extracted,
        frames_kept: report.frames_kept as usize,
        batches_done: report.batches_skipped + report.batches_run,
        batches_total: report.batches_total,
        tokens: report.usage.total_tokens,
        prompt_tokens: report.usage.prompt_tokens,
        completion_tokens: report.usage.completion_tokens,
        failed_batches: report.batch_errors,
        failed_batch_indices: report.failed_batch_indices.clone(),
        message: Some(format!("已导出（多框区）{}", output.display())),
        ..Default::default()
    });
    Ok(report)
}

/// 多框区进度累加基数（后一个框区在主框已完成基数上继续累加）。
#[derive(Debug, Clone, Default)]
struct ProgressBase {
    frames_extracted: u64,
    frames_kept: usize,
    batches_done: usize,
    batches_total: usize,
    tokens: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    failed_batches: usize,
    failed_batch_indices: Vec<usize>,
}

/// 把区域内部进度事件映射到全局累计进度，避免进度条与 Token 归零。
fn offset_progress_hooks(hooks: &PipelineHooks, base: &ProgressBase) -> PipelineHooks {
    let progress = hooks.progress.as_ref().map(|cb| {
        let cb = cb.clone();
        let base = base.clone();
        Arc::new(move |ev: &ProgressEvent| {
            let mut merged = ev.clone();
            merged.frames_extracted += base.frames_extracted;
            merged.frames_kept += base.frames_kept;
            merged.batches_done += base.batches_done;
            merged.batches_total += base.batches_total;
            merged.tokens += base.tokens;
            merged.prompt_tokens += base.prompt_tokens;
            merged.completion_tokens += base.completion_tokens;
            merged.failed_batches += base.failed_batches;
            if !base.failed_batch_indices.is_empty() || !ev.failed_batch_indices.is_empty() {
                let mut indices = base.failed_batch_indices.clone();
                indices.extend(
                    ev.failed_batch_indices
                        .iter()
                        .map(|i| i + base.batches_total),
                );
                indices.sort_unstable();
                merged.failed_batch_indices = indices;
            }
            if let Some(idx) = ev.batch_index {
                merged.batch_index = Some(idx + base.batches_total as u32);
            }
            cb(&merged);
        }) as ProgressCallback
    });
    PipelineHooks {
        cancel: hooks.cancel.clone(),
        progress,
    }
}

/// 区域子目录：第 1 个用主任务目录，第 2 个保持 `secondary/`，第 3~6 个用 `region_N/`。
fn region_task_dir(task_dir: &Path, index: usize) -> PathBuf {
    match index {
        0 => task_dir.to_path_buf(),
        1 => task_dir.join("secondary"),
        n => task_dir.join(format!("region_{}", n + 1)),
    }
}

fn normalize_region_style_rule(raw: Option<&str>) -> Result<Option<String>> {
    crate::types::normalize_style_rule(raw).map_err(OcrError::Config)
}

fn normalize_region_style_rules(regions: &mut [crate::types::SubtitleRegionConfig]) -> Result<()> {
    for region in regions {
        region.style_rule = normalize_region_style_rule(region.style_rule.as_deref())?;
        region.name = normalize_region_name(region.name.as_deref());
        if let Some(name) = region.name.as_deref() {
            let count = name.chars().count();
            if count > crate::types::MAX_REGION_NAME_CHARS {
                return Err(OcrError::Config(format!(
                    "区域名称过长：{count} 个 Unicode 字符，上限为 {}",
                    crate::types::MAX_REGION_NAME_CHARS
                )));
            }
        }
    }
    Ok(())
}

/// 只读加载区域目录清单：仅在路径确实不存在时返回 `Ok(None)`；
/// 目录/其他非普通文件类型、I/O 失败或解析失败都必须显式报错，且绝不创建目录。
fn load_optional_region_manifest(region_dir: &Path, label: &str) -> Result<Option<Manifest>> {
    let path = region_dir.join(crate::MANIFEST_FILE);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(OcrError::Config(format!(
                "读取{label}清单 {} 失败：{err}；请新建任务目录",
                path.display()
            )));
        }
    };
    if !meta.is_file() {
        return Err(OcrError::Config(format!(
            "{label}清单 {} 不是普通文件；请新建任务目录",
            path.display()
        )));
    }
    let bytes = std::fs::read(&path).map_err(|err| {
        OcrError::Config(format!(
            "读取{label}清单 {} 失败：{err}；请新建任务目录",
            path.display()
        ))
    })?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|err| {
        OcrError::Config(format!(
            "解析{label}清单 {} 失败：{err}；请新建任务目录",
            path.display()
        ))
    })?;
    Ok(Some(manifest))
}

/// 续跑最前置只读加载主清单：区分“确实不存在 / 非普通文件 / 读取失败 / 解析失败”，
/// 绝不创建任务目录或任何缓存文件。
fn load_resume_primary_manifest(task_dir: &Path) -> Result<Manifest> {
    let path = task_dir.join(crate::MANIFEST_FILE);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(OcrError::Store(format!(
                "续跑目录缺少 manifest.json（抽帧尚未完成）：{}",
                task_dir.display()
            )));
        }
        Err(err) => {
            return Err(OcrError::Store(format!(
                "读取主清单 {} 失败：{err}；请新建任务目录",
                path.display()
            )));
        }
    };
    if !meta.is_file() {
        return Err(OcrError::Store(format!(
            "主清单 {} 不是普通文件；请新建任务目录",
            path.display()
        )));
    }
    let bytes = std::fs::read(&path).map_err(|err| {
        OcrError::Store(format!(
            "读取主清单 {} 失败：{err}；请新建任务目录",
            path.display()
        ))
    })?;
    serde_json::from_slice(&bytes).map_err(|err| {
        OcrError::Store(format!(
            "解析主清单 {} 失败：{err}；请新建任务目录",
            path.display()
        ))
    })
}

/// 校验冻结区域列表的数量、ROI 合法性与 `slot` 范围/唯一性。
fn validate_frozen_region_list(
    regions: &[crate::types::SubtitleRegionConfig],
    label: &str,
) -> Result<()> {
    if regions.len() > crate::types::MAX_SUBTITLE_REGIONS {
        return Err(OcrError::Config(format!(
            "{label}区域数量 {} 超过上限 {}；请新建任务目录",
            regions.len(),
            crate::types::MAX_SUBTITLE_REGIONS
        )));
    }
    let mut seen_slots = std::collections::HashSet::with_capacity(regions.len());
    for (index, region) in regions.iter().enumerate() {
        region.roi.validate().map_err(|err| {
            OcrError::Config(format!(
                "{label}第 {} 个区域 ROI 非法（{err}）；请新建任务目录",
                index + 1
            ))
        })?;
        if !(1..=crate::types::MAX_SUBTITLE_REGIONS).contains(&(region.slot as usize)) {
            return Err(OcrError::Config(format!(
                "{label}第 {} 个区域 slot 应在 1~{}，实际 {}；请新建任务目录",
                index + 1,
                crate::types::MAX_SUBTITLE_REGIONS,
                region.slot
            )));
        }
        if !seen_slots.insert(region.slot) {
            return Err(OcrError::Config(format!(
                "{label}第 {} 个区域 slot={} 重复（每个区域 slot 必须唯一）；请新建任务目录",
                index + 1,
                region.slot
            )));
        }
    }
    Ok(())
}

/// 从主清单（必要时结合子区域清单）提取续跑冻结区域基线，统一归一化 `style_rule`。
///
/// `_explicit_regions` 仅为兼容既有调用签名保留：冻结基线只信任磁盘持久化内容，
/// 绝不使用本次请求补造区域数量、ROI 或规则。
fn frozen_regions_from_manifest(
    manifest: &Manifest,
    task_dir: &Path,
    _explicit_regions: &[crate::types::SubtitleRegionConfig],
) -> Result<Vec<crate::types::SubtitleRegionConfig>> {
    if !manifest.regions.is_empty() {
        if manifest.regions.len() > crate::types::MAX_SUBTITLE_REGIONS {
            return Err(OcrError::Config(format!(
                "续跑主清单区域数量 {} 超过上限 {}；请新建任务目录",
                manifest.regions.len(),
                crate::types::MAX_SUBTITLE_REGIONS
            )));
        }
        let mut regions = manifest.regions.clone();
        normalize_region_style_rules(&mut regions)?;
        validate_frozen_region_list(&regions, "续跑主清单")?;
        let primary_effective =
            normalize_region_style_rule(manifest.effective_style_rule.as_deref())?;
        if let Some(first) = regions.first() {
            if first.style_rule != primary_effective {
                return Err(OcrError::Config(
                    "续跑主清单第 1 个区域的 style_rule 与 effective_style_rule 不一致；请新建任务目录"
                        .into(),
                ));
            }
        }
        return Ok(regions);
    }

    let primary_style = normalize_region_style_rule(manifest.effective_style_rule.as_deref())?;
    let primary_region = crate::types::SubtitleRegionConfig {
        slot: 1,
        roi: manifest.roi,
        mode: Some(manifest.mode),
        alignment: manifest.primary_alignment,
        wrap: manifest.primary_wrap.clone(),
        anchor: None,
        style_rule: primary_style,
        role: RegionRole::General,
        name: None,
    };

    // 旧主清单（`regions = []`）严格只从磁盘恢复冻结基线：主区域来自顶层
    // `roi` / `effective_style_rule`，副区域来自 `secondary_roi` 或已存在的
    // `secondary/manifest.json`；不再自动探测 `region_3` 及以上目录，使未登记
    // 的后续区域目录交由前置未登记检查显式拒绝。
    let mut regions = vec![primary_region];
    let secondary_dir = task_dir.join("secondary");
    let secondary_manifest = load_optional_region_manifest(&secondary_dir, "副区域")?;
    if manifest.secondary_roi.is_some() || secondary_manifest.is_some() {
        let secondary_style = match &secondary_manifest {
            Some(secondary) => {
                normalize_region_style_rule(secondary.effective_style_rule.as_deref())?
            }
            None => None,
        };
        let roi = manifest
            .secondary_roi
            .or_else(|| secondary_manifest.as_ref().map(|m| m.roi))
            .unwrap_or(manifest.roi);
        regions.push(crate::types::SubtitleRegionConfig {
            slot: 2,
            roi,
            mode: Some(manifest.mode),
            alignment: manifest.secondary_alignment,
            wrap: manifest.secondary_wrap.clone(),
            anchor: None,
            style_rule: secondary_style,
            role: RegionRole::General,
            name: None,
        });
    }
    validate_frozen_region_list(&regions, "续跑主清单")?;
    Ok(regions)
}

/// 列出区域目录中已存在的旧产物；用于缺子清单续跑时拒绝盲目复用。
/// 目录不存在视为无旧产物；存在但路径类型异常或读取目录/子项失败必须显式报错，
/// 绝不把读取失败静默当作“无旧产物”。
fn region_legacy_artifacts(region_dir: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    match std::fs::symlink_metadata(region_dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(OcrError::Config(format!(
                    "续跑区域路径 {} 不是目录，无法安全复用；请新建任务目录",
                    region_dir.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(err) => {
            return Err(OcrError::Config(format!(
                "读取续跑区域目录 {} 失败：{err}；请新建任务目录",
                region_dir.display()
            )));
        }
    }
    for name in [
        crate::RESULTS_FILE,
        PRE_OCR_DECISIONS_FILE,
        FRAME_FEATURES_CACHE_FILE,
        crate::DECISIONS_FILE,
    ] {
        let path = region_dir.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.is_file() {
                    found.push(name.to_string());
                } else {
                    return Err(OcrError::Config(format!(
                        "续跑区域产物 {} 不是普通文件，无法安全复用；请新建任务目录",
                        path.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(OcrError::Config(format!(
                    "检查续跑区域产物 {} 失败：{err}；请新建任务目录",
                    path.display()
                )));
            }
        }
    }
    let frames_dir = region_dir.join("frames");
    match std::fs::symlink_metadata(&frames_dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(OcrError::Config(format!(
                    "续跑区域帧路径 {} 不是目录，无法安全复用；请新建任务目录",
                    frames_dir.display()
                )));
            }
            let mut entries = std::fs::read_dir(&frames_dir).map_err(|err| {
                OcrError::Config(format!(
                    "读取续跑区域帧目录 {} 失败：{err}；请新建任务目录",
                    frames_dir.display()
                ))
            })?;
            match entries.next() {
                Some(Ok(_)) => found.push("frames/".to_string()),
                Some(Err(err)) => {
                    return Err(OcrError::Config(format!(
                        "读取续跑区域帧目录 {} 子项失败：{err}；请新建任务目录",
                        frames_dir.display()
                    )));
                }
                None => {}
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(OcrError::Config(format!(
                "检查续跑区域帧目录 {} 失败：{err}；请新建任务目录",
                frames_dir.display()
            )));
        }
    }
    Ok(found)
}

/// 续跑模式冻结校验：任务模式必须由磁盘主清单决定，调用方不得用 PGS 标志或
/// 显式普通区域覆盖绕过/改变已冻结模式。
fn validate_resume_frozen_mode(cfg: &RunConfig, manifest: &Manifest) -> Result<()> {
    match manifest.pgs_subtitle_index {
        Some(frozen_index) => {
            if let Some(cfg_index) = cfg.pgs_subtitle_index {
                if cfg_index != frozen_index {
                    return Err(OcrError::Config(format!(
                        "续跑 PGS 字幕轨索引与冻结主清单不一致（清单 #{frozen_index}，本次提交 #{cfg_index}）；请新建任务目录"
                    )));
                }
            }
            if !cfg.regions.is_empty() || cfg.roi.is_some() || cfg.secondary_roi.is_some() {
                return Err(OcrError::Config(
                    "续跑 PGS 任务不允许显式普通字幕区域覆盖；请新建任务目录".into(),
                ));
            }
        }
        None => {
            if cfg.pgs_subtitle_index.is_some() {
                return Err(OcrError::Config(
                    "续跑普通 OCR 任务不允许启用 PGS 字幕轨直出；请新建任务目录".into(),
                ));
            }
        }
    }
    Ok(())
}

/// 真正的 PGS 续跑只从主清单恢复单区域配置，不探测无关的 secondary/region_N 子目录。
fn resolve_resume_pgs_regions(
    manifest: &Manifest,
) -> Result<Vec<crate::types::SubtitleRegionConfig>> {
    if let Some(first) = manifest.regions.first() {
        let mut region = first.clone();
        region.style_rule = normalize_region_style_rule(region.style_rule.as_deref())?;
        region.role = RegionRole::General;
        region.name = None;
        return Ok(vec![region]);
    }
    let style_rule = normalize_region_style_rule(manifest.effective_style_rule.as_deref())?;
    Ok(vec![crate::types::SubtitleRegionConfig {
        slot: 1,
        roi: manifest.roi,
        mode: Some(manifest.mode),
        alignment: manifest.primary_alignment,
        wrap: manifest.primary_wrap.clone(),
        anchor: None,
        style_rule,
        role: RegionRole::General,
        name: None,
    }])
}

/// 续跑前置全量冻结校验：任何区域启动/VAD 缓存写入前核对主/子清单与显式配置，
/// 并返回唯一一份通过校验的磁盘冻结区域列表供后续调度直接使用。
fn validate_resume_frozen_regions(
    cfg: &RunConfig,
    primary_manifest: &Manifest,
    task_dir: &Path,
) -> Result<Vec<crate::types::SubtitleRegionConfig>> {
    let mut explicit_regions = cfg.regions.clone();
    if explicit_regions.len() > crate::types::MAX_SUBTITLE_REGIONS {
        return Err(OcrError::Config(format!(
            "续跑区域数量 {} 超过上限 {}；请新建任务目录",
            explicit_regions.len(),
            crate::types::MAX_SUBTITLE_REGIONS
        )));
    }
    normalize_region_style_rules(&mut explicit_regions)?;
    validate_frozen_region_list(&explicit_regions, "本次提交")?;
    let frozen_regions =
        frozen_regions_from_manifest(primary_manifest, task_dir, &explicit_regions)?;

    if !explicit_regions.is_empty() {
        if explicit_regions.len() != frozen_regions.len() {
            return Err(OcrError::Config(format!(
                "续跑区域数量与冻结清单不一致（清单 {} 个，本次提交 {} 个）；请新建任务目录",
                frozen_regions.len(),
                explicit_regions.len()
            )));
        }
        for (index, (explicit, frozen)) in explicit_regions
            .iter()
            .zip(frozen_regions.iter())
            .enumerate()
        {
            if explicit.slot != frozen.slot
                || explicit.roi != frozen.roi
                || explicit.style_rule != frozen.style_rule
                || explicit.role != frozen.role
            {
                return Err(OcrError::Config(format!(
                    "续跑第 {} 个区域配置与冻结清单不一致（slot/roi/style_rule/role 必须保持不变）；请新建任务目录",
                    index + 1
                )));
            }
        }
    } else {
        // cfg.regions 为空时继承冻结规则，但明确传入的旧 roi / secondary_roi 仍必须
        // 与冻结 ROI 一致，避免绕过区域数量或边界校验。
        if let Some(roi) = cfg.roi {
            if frozen_regions.first().map(|region| region.roi) != Some(roi) {
                return Err(OcrError::Config(
                    "续跑显式 roi 与冻结主区域 ROI 不一致；请新建任务目录".into(),
                ));
            }
        }
        if let Some(roi) = cfg.secondary_roi {
            if frozen_regions.get(1).map(|region| region.roi) != Some(roi) {
                return Err(OcrError::Config(
                    "续跑显式 secondary_roi 与冻结副区域 ROI 不一致；请新建任务目录".into(),
                ));
            }
        }
    }

    for (index, frozen) in frozen_regions.iter().enumerate() {
        let region_dir = region_task_dir(task_dir, index);
        let manifest_path = region_dir.join(crate::MANIFEST_FILE);
        match load_optional_region_manifest(&region_dir, "区域")? {
            Some(child) => {
                if index > 0 && child.pgs_subtitle_index.is_some() {
                    return Err(OcrError::Config(format!(
                        "续跑普通 OCR 任务的区域目录 {} 清单标记了 PGS 字幕轨直出，模式冲突；请新建任务目录",
                        region_dir.display()
                    )));
                }
                validate_manifest_structure(&child, &region_dir).map_err(|err| {
                    OcrError::Config(format!(
                        "续跑区域目录 {} 的清单结构校验失败：{err}；请新建任务目录",
                        region_dir.display()
                    ))
                })?;
                if child.roi != frozen.roi {
                    return Err(OcrError::Config(format!(
                        "续跑区域目录 {} 的顶层 roi 与冻结清单不一致（清单 {}，冻结 {}）；请新建任务目录",
                        region_dir.display(),
                        child.roi,
                        frozen.roi
                    )));
                }
                let child_effective =
                    normalize_region_style_rule(child.effective_style_rule.as_deref())?;
                if child_effective != frozen.style_rule {
                    return Err(OcrError::Config(format!(
                        "续跑区域目录 {} 的 effective_style_rule 与冻结清单不一致；请新建任务目录",
                        region_dir.display()
                    )));
                }
            }
            None => {
                if index == 0 {
                    return Err(OcrError::Config(format!(
                        "读取区域清单 {} 失败；请新建任务目录",
                        manifest_path.display()
                    )));
                }
                let artifacts = region_legacy_artifacts(&region_dir)?;
                if !artifacts.is_empty() {
                    return Err(OcrError::Config(format!(
                        "续跑区域目录 {} 缺少 manifest.json 但存在旧产物（{}），无法安全复用；请新建任务目录",
                        region_dir.display(),
                        artifacts.join("、")
                    )));
                }
            }
        }
    }

    // 冻结列表之外的受支持物理子目录必须没有任何清单或旧产物，防止静默跳过
    // 超额区域目录（如主清单只有 2 个区域但磁盘存在损坏的 region_3/manifest.json）。
    for index in frozen_regions.len()..crate::types::MAX_SUBTITLE_REGIONS {
        let region_dir = region_task_dir(task_dir, index);
        let manifest_path = region_dir.join(crate::MANIFEST_FILE);
        let manifest_exists = match std::fs::symlink_metadata(&manifest_path) {
            Ok(_) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => {
                return Err(OcrError::Config(format!(
                    "检查未登记区域清单 {} 失败：{err}；请新建任务目录",
                    manifest_path.display()
                )));
            }
        };
        if manifest_exists {
            return Err(OcrError::Config(format!(
                "未登记区域目录 {} 存在 manifest.json，但冻结区域列表仅包含 {} 个区域；请新建任务目录",
                region_dir.display(),
                frozen_regions.len()
            )));
        }
        let artifacts = region_legacy_artifacts(&region_dir)?;
        if !artifacts.is_empty() {
            return Err(OcrError::Config(format!(
                "未登记区域目录 {} 存在旧产物（{}），但冻结区域列表仅包含 {} 个区域；请新建任务目录",
                region_dir.display(),
                artifacts.join("、"),
                frozen_regions.len()
            )));
        }
    }

    // 调度仍以磁盘已验证的冻结字段（数量/slot/roi/style_rule）为真源；仅合并
    // 本次请求中未被冻结的非策略字段（anchor/alignment/wrap/mode），与既有行为兼容。
    let mut scheduling_regions = frozen_regions;
    if !explicit_regions.is_empty() {
        for (scheduled, explicit) in scheduling_regions.iter_mut().zip(explicit_regions.iter()) {
            scheduled.mode = explicit.mode;
            scheduled.alignment = explicit.alignment;
            scheduled.wrap = explicit.wrap.clone();
            scheduled.anchor = explicit.anchor.clone();
            scheduled.name = explicit.name.clone();
        }
    } else {
        if let Some(first) = scheduling_regions.first_mut() {
            if cfg.primary_alignment != SubtitleAlignment::An2 {
                first.alignment = cfg.primary_alignment;
            }
            if !cfg.primary_wrap.is_empty() {
                first.wrap = cfg.primary_wrap.clone();
            }
        }
        if let Some(second) = scheduling_regions.get_mut(1) {
            if cfg.secondary_alignment != SubtitleAlignment::An8 {
                second.alignment = cfg.secondary_alignment;
            }
            if !cfg.secondary_wrap.is_empty() {
                second.wrap = cfg.secondary_wrap.clone();
            }
        }
    }
    Ok(scheduling_regions)
}

/// 解析本次实际要跑的区域列表，兼容旧 manifest 与显式 `regions` 配置。
fn resolve_effective_regions(
    cfg: &RunConfig,
    manifest: Option<&Manifest>,
    task_dir: &Path,
    resuming: bool,
) -> Result<Vec<crate::types::SubtitleRegionConfig>> {
    if !cfg.regions.is_empty() {
        if cfg.regions.len() > crate::types::MAX_SUBTITLE_REGIONS {
            return Err(OcrError::Config(format!(
                "字幕区域最多 {} 个，实际 {} 个",
                crate::types::MAX_SUBTITLE_REGIONS,
                cfg.regions.len()
            )));
        }
        let mut regions = cfg.regions.clone();
        normalize_region_style_rules(&mut regions)?;
        return Ok(regions);
    }
    if resuming {
        if let Some(manifest) = manifest {
            return frozen_regions_from_manifest(manifest, task_dir, &[]);
        }
    }
    let mut regions = cfg.effective_regions();
    normalize_region_style_rules(&mut regions)?;
    Ok(regions)
}

/// 仅底部主字幕区（`An1`/`An2`/`An3`）启用 VAD 后置时间轴精修；
/// 顶部与中部注释/屏幕字区（`An4`..=`An9`）跳过精修，保留原始视觉时间戳。
/// `Note`/`Ost` 语义角色无论对齐方式均跳过人声 VAD。
fn should_apply_vad_post_alignment(alignment: SubtitleAlignment, role: RegionRole) -> bool {
    if role.skips_speech_vad() {
        return false;
    }
    matches!(
        alignment,
        SubtitleAlignment::An1 | SubtitleAlignment::An2 | SubtitleAlignment::An3
    )
}

/// 区域实际生效的前置过滤作用域：`Note`/`Ost` 强制按自由盒纯视觉门控处理，
/// 其余角色保留 `anchor` 判定（无锚点回退 `Box`）。
fn effective_pre_ocr_scope(has_anchor: bool, role: RegionRole) -> PreOcrRegionScope {
    if role.skips_speech_vad() {
        PreOcrRegionScope::Box
    } else if has_anchor {
        PreOcrRegionScope::Anchor
    } else {
        PreOcrRegionScope::Box
    }
}

/// 区域实际生效的前置过滤配置：仅对跳过人声 VAD 的 `Note`/`Ost` 区域
/// 在全局 `box_visual_gate == Off` 时升级为 `Conservative`；绝不改写全局 `mode`。
fn effective_pre_ocr_filter_config(
    cfg: &crate::config::PreOcrFilterConfig,
    role: RegionRole,
) -> crate::config::PreOcrFilterConfig {
    let mut effective = cfg.clone();
    if role.skips_speech_vad() && effective.box_visual_gate == BoxVisualGateProfile::Off {
        effective.box_visual_gate = BoxVisualGateProfile::Conservative;
    }
    effective
}

/// VAD 空窗补抽 JPEG 编码质量（与 `KeyframeCollector` 保持一致）。
const VAD_GAP_RESCUE_JPEG_QUALITY: u8 = 90;

/// 是否启用 VAD 人声空窗补抽：仅主字幕 `anchor` 新跑且全部前置条件成立时启用。
fn should_run_vad_gap_rescue(
    anchor: Option<&SubtitleAnchorLine>,
    pgs_mode: bool,
    cfg: &RunConfig,
    alignment: SubtitleAlignment,
    role: RegionRole,
    vad_segments: Option<&[SpeechSegment]>,
) -> bool {
    !role.skips_speech_vad()
        && anchor.is_some()
        && !pgs_mode
        && cfg.vad.enabled
        && should_apply_vad_post_alignment(alignment, role)
        && vad_segments.is_some_and(|segments| !segments.is_empty())
}

/// 补抽裁剪 ROI 选择顺序：合法 `vlm_safe_roi` → 锚点水平行带 → 锚点源裁剪范围 → 回退 ROI。
fn select_vad_gap_rescue_roi(
    safe_roi: Option<Roi>,
    band_roi: Option<Roi>,
    source_roi: Option<Roi>,
    fallback_roi: Roi,
) -> Option<Roi> {
    [safe_roi, band_roi, source_roi, Some(fallback_roi)]
        .into_iter()
        .flatten()
        .find(|roi| roi.validate().is_ok())
}

/// 写入补抽帧 JPEG 到 `frames/` 下非冲突路径，返回相对任务目录的路径。
fn write_vad_gap_rescue_jpeg(
    task_dir: &Path,
    index: usize,
    sample_ms: u64,
    jpeg: &[u8],
) -> Result<PathBuf> {
    use std::io::Write as _;

    let frames_dir = task_dir.join("frames");
    std::fs::create_dir_all(&frames_dir).map_err(|e| {
        OcrError::Store(format!(
            "创建补抽关键帧目录失败 {}：{e}",
            frames_dir.display()
        ))
    })?;
    for attempt in 0..10_000u32 {
        let file_name = if attempt == 0 {
            format!("rescue_{index:05}_{sample_ms}.jpg")
        } else {
            format!("rescue_{index:05}_{sample_ms}_{attempt}.jpg")
        };
        let abs = frames_dir.join(&file_name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&abs)
        {
            Ok(mut file) => {
                if let Err(err) = file.write_all(jpeg).and_then(|_| file.sync_all()) {
                    drop(file);
                    let _ = std::fs::remove_file(&abs);
                    return Err(OcrError::Store(format!(
                        "写入补抽关键帧失败 {}：{err}",
                        abs.display()
                    )));
                }
                return Ok(PathBuf::from("frames").join(file_name));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(OcrError::Store(format!(
                    "创建补抽关键帧失败 {}：{err}",
                    abs.display()
                )))
            }
        }
    }
    Err(OcrError::Store("补抽关键帧可用文件名耗尽".into()))
}

#[derive(Debug, Default)]
struct VadGapRescueExecOutcome {
    rescued: Vec<(FrameEntry, FrameDetectionMeta)>,
    skipped: usize,
    cancelled: bool,
}

/// 逐目标执行单帧补抽：输入式 seek + 显示方向 ROI 裁剪 → JPEG 编码 → 非冲突落盘。
/// 单目标失败仅记录告警并跳过，不中断整体流程；每个目标 seek 前检查取消。
fn execute_vad_gap_rescues<F, C>(
    task_dir: &Path,
    targets: &[vad_gap_rescue::VadGapRescueTarget],
    mut extract_frame: F,
    mut is_cancelled: C,
) -> VadGapRescueExecOutcome
where
    F: FnMut(u64) -> Result<(Vec<u8>, u32, u32)>,
    C: FnMut() -> bool,
{
    let mut rescued = Vec::with_capacity(targets.len());
    let mut skipped = 0usize;
    let mut cancelled = false;
    for (idx, target) in targets.iter().enumerate() {
        if is_cancelled() {
            skipped += targets.len() - idx;
            cancelled = true;
            break;
        }
        let (cropped_rgb, width, height) = match extract_frame(target.sample_ms) {
            Ok(frame) => frame,
            Err(err) => {
                tracing::warn!(
                    sample_ms = target.sample_ms,
                    error = %err,
                    "VAD 空窗补抽抽取/裁剪单帧失败，跳过该目标"
                );
                skipped += 1;
                continue;
            }
        };
        let jpeg = match encode_rgb_jpeg(&cropped_rgb, width, height, VAD_GAP_RESCUE_JPEG_QUALITY) {
            Ok(jpeg) => jpeg,
            Err(err) => {
                tracing::warn!(
                    sample_ms = target.sample_ms,
                    error = %err,
                    "VAD 空窗补抽 JPEG 编码失败，跳过该目标"
                );
                skipped += 1;
                continue;
            }
        };
        let image = match write_vad_gap_rescue_jpeg(task_dir, idx + 1, target.sample_ms, &jpeg) {
            Ok(image) => image,
            Err(err) => {
                tracing::warn!(
                    sample_ms = target.sample_ms,
                    error = %err,
                    "VAD 空窗补抽写入单帧失败，跳过该目标"
                );
                skipped += 1;
                continue;
            }
        };
        rescued.push((
            FrameEntry {
                id: 0,
                start_ms: target.start_ms,
                end_ms: target.end_ms,
                image,
                source: Some(vad_gap_rescue::FRAME_SOURCE_VAD_GAP_RESCUE.to_string()),
            },
            FrameDetectionMeta {
                start_ms: target.start_ms,
                end_ms: target.end_ms,
                max_det_confidence: 0.0,
                frame_count: 1,
            },
        ));
    }
    VadGapRescueExecOutcome {
        rescued,
        skipped,
        cancelled,
    }
}

struct VadGapRescueStageOutcome {
    frames: Vec<FrameEntry>,
    frame_detection_meta: Vec<FrameDetectionMeta>,
    features: Vec<FrameVisualFeatures>,
    candidates: usize,
    rescued: usize,
    skipped: usize,
    cancelled: bool,
}

/// 执行补抽并按时序合并回原帧/元数据/特征，供流水线与离线测试共用。
#[allow(clippy::too_many_arguments)]
fn apply_vad_gap_rescues_with<F, C>(
    task_dir: &Path,
    frames: Vec<FrameEntry>,
    frame_detection_meta: Vec<FrameDetectionMeta>,
    features: Vec<FrameVisualFeatures>,
    targets: &[vad_gap_rescue::VadGapRescueTarget],
    extract_frame: F,
    is_cancelled: C,
) -> VadGapRescueStageOutcome
where
    F: FnMut(u64) -> Result<(Vec<u8>, u32, u32)>,
    C: FnMut() -> bool,
{
    let exec = execute_vad_gap_rescues(task_dir, targets, extract_frame, is_cancelled);
    let candidates = targets.len();
    let rescued = exec.rescued.len();
    if rescued == 0 {
        return VadGapRescueStageOutcome {
            frames,
            frame_detection_meta,
            features,
            candidates,
            rescued,
            skipped: exec.skipped,
            cancelled: exec.cancelled,
        };
    }
    let (frames, frame_detection_meta, features) =
        vad_gap_rescue::merge_rescued_frames_chronologically(
            frames,
            frame_detection_meta,
            features,
            exec.rescued,
        );
    VadGapRescueStageOutcome {
        frames,
        frame_detection_meta,
        features,
        candidates,
        rescued,
        skipped: exec.skipped,
        cancelled: exec.cancelled,
    }
}

/// 单框区完整流程；`final_export` 为 false 时只返回条目，由双框区调度统一导出。
#[allow(clippy::too_many_arguments)]
async fn run_single(
    cfg: &RunConfig,
    hooks: PipelineHooks,
    alignment: SubtitleAlignment,
    final_export: bool,
    region_index: usize,
    style_rule: Option<String>,
    anchor: Option<SubtitleAnchorLine>,
    role: RegionRole,
    name: Option<String>,
    vad_segments: Option<Vec<SpeechSegment>>,
    vad_timeline: Option<VadTimeline>,
) -> Result<(
    PipelineReport,
    Vec<AlignedSegment>,
    Vec<Segment>,
    Vec<f32>,
    ExtractionDiagnostics,
    PreOcrFilterSummary,
)> {
    let started = Instant::now();
    let effective_style_rule = normalize_region_style_rule(style_rule.as_deref())?;
    let normalized_region_name = normalize_region_name(name.as_deref());
    tracing::debug!(
        region_index,
        role = role.as_str(),
        name = normalized_region_name.as_deref().unwrap_or(""),
        "开始单区域识别流程"
    );
    let effective_pre_ocr_cfg = effective_pre_ocr_filter_config(&cfg.pre_ocr_filter, role);
    let task_dir = resolve_task_dir(cfg);
    let store = TaskStore::open(&task_dir)?;
    let mut report = PipelineReport {
        task_dir: task_dir.clone(),
        ..Default::default()
    };
    let mut stages = StageTimings::default();
    let mut frame_detection_meta: Vec<FrameDetectionMeta> = Vec::new();
    let mut extraction_diagnostics = ExtractionDiagnostics::default();

    let resuming = cfg.resume_dir.is_some();
    if resuming && !store.has_manifest() {
        return Err(OcrError::Store(format!(
            "续跑目录缺少 manifest.json（抽帧尚未完成）：{}",
            task_dir.display()
        )));
    }
    if !resuming {
        let cache_path = task_dir.join(FRAME_FEATURES_CACHE_FILE);
        match std::fs::remove_file(&cache_path) {
            Ok(()) => {
                tracing::info!(path = %cache_path.display(), "新跑已清理残留帧视觉特征缓存");
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    path = %cache_path.display(),
                    "清理残留帧视觉特征缓存失败，将忽略"
                );
            }
        }
    }
    if hooks.is_cancelled() {
        report.cancelled = true;
        report.total = started.elapsed();
        return Ok((
            report,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            extraction_diagnostics,
            PreOcrFilterSummary::new(cfg.pre_ocr_filter.mode),
        ));
    }
    // 实际生效的解码器：新跑时由抽帧探测得出，续跑时未知。
    let mut resolved_decoder: Option<String> = None;
    let mut frame_visual_features: BTreeMap<u32, FrameVisualFeatures> = BTreeMap::new();

    // ---- 阶段一/二：探针 + 抽帧去重（或续跑直接读磁盘） ----
    let (manifest, mode, batch_size) = if store.has_manifest() && resuming {
        let manifest = load_and_validate_manifest(&store, &task_dir)?;
        tracing::info!(
            frames = manifest.frames.len(),
            task = %task_dir.display(),
            "检测到完整 manifest，跳过探针与抽帧"
        );
        let region_scope = effective_pre_ocr_scope(anchor.is_some(), role).as_str();
        let fingerprint = compute_frame_features_fingerprint(
            &manifest.frames,
            region_scope,
            Some(&manifest.roi),
            anchor.as_ref(),
        );
        match load_cached_frame_features(&task_dir, &fingerprint, &manifest.frames) {
            Ok(Some(features)) => {
                tracing::info!(
                    features = features.len(),
                    frames = manifest.frames.len(),
                    "命中帧视觉特征缓存"
                );
                frame_visual_features = features;
            }
            Ok(None) => {
                tracing::info!("未命中帧视觉特征缓存，逐帧视觉证据将降级为 Unknown");
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "读取帧视觉特征缓存失败，逐帧视觉证据将降级为 Unknown"
                );
            }
        }
        let mode = manifest.mode;
        let batch = manifest.batch_size.max(1) as usize;
        (manifest, mode, batch)
    } else {
        let started_probe = Instant::now();
        let tools = FfmpegTools::detect_with(cfg.ffmpeg_path.clone(), cfg.ffprobe_path.clone())?;
        let input = cfg
            .input
            .as_ref()
            .ok_or_else(|| OcrError::Config("缺少输入视频路径".into()))?;
        let probe_tools = tools.clone();
        let probe_input = input.clone();
        let meta =
            tokio::task::spawn_blocking(move || ffmpeg::probe_video(&probe_tools, &probe_input))
                .await
                .map_err(|e| OcrError::Media(format!("探针任务异常：{e}")))??;
        stages.probe = started_probe.elapsed();
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Probe,
            message: Some(format!(
                "{}x{} @{:.3}fps, {} ms",
                meta.width, meta.height, meta.fps, meta.duration_ms
            )),
            ..Default::default()
        });

        let roi = match cfg.roi {
            Some(roi) => roi,
            // PGS 直出不使用 ROI，manifest 需要一个合法占位（全画面）。
            None if cfg.pgs_subtitle_index.is_some() => crate::types::Roi::new(0.0, 0.0, 1.0, 1.0),
            None => return Err(OcrError::Config("缺少字幕区域 --roi".into())),
        };
        let started_extract = Instant::now();
        let mut extraction = if let Some(pgs_index) = cfg.pgs_subtitle_index {
            let pgs_tools = tools.clone();
            let pgs_input = input.clone();
            let pgs_dir = task_dir.clone();
            let pgs_hooks = hooks.clone();
            tokio::task::spawn_blocking(move || {
                extract_pgs_frames(&pgs_tools, &pgs_input, pgs_index, &pgs_dir, &pgs_hooks)
            })
            .await
            .map_err(|e| OcrError::Media(format!("PGS 提取任务异常：{e}")))??
        } else {
            let extract_tools = tools.clone();
            let extract_meta = meta.clone();
            let extract_store = store.clone();
            let extract_dir = task_dir.clone();
            let extract_hooks = hooks.clone();
            let extract_fps = cfg.fps;
            let extract_options = ExtractionOptions {
                text_det_dedup: cfg.text_det_dedup,
                dedup_cfg: DedupConfig {
                    mode: cfg.dedup_mode,
                    iou_threshold: cfg.dedup_iou_threshold.unwrap_or(0.80),
                    mad_threshold: cfg.dedup_mad_threshold.unwrap_or(0.02),
                    min_duration_ms: cfg.min_duration_ms,
                    end_time_mode: cfg.end_time_mode,
                    ..Default::default()
                },
                anchor: anchor.clone(),
                pixel_diff_thresh: cfg.pixel_diff_thresh,
                min_duration_ms: cfg.min_duration_ms,
                end_time_mode: cfg.end_time_mode,
            };
            tokio::task::spawn_blocking(move || {
                extract_keyframes(
                    &extract_tools,
                    &extract_meta,
                    &roi,
                    extract_fps,
                    extract_options,
                    &extract_dir,
                    &extract_store,
                    &extract_hooks,
                )
            })
            .await
            .map_err(|e| OcrError::Media(format!("抽帧任务异常：{e}")))??
        };
        stages.extract = started_extract.elapsed();
        resolved_decoder = Some(extraction.decoder.clone());
        let dedup_stats = extraction.dedup_stats;
        extraction_diagnostics = extraction.diagnostics;

        if extraction.cancelled {
            report.cancelled = true;
            report.frames_extracted = extraction.frames_extracted;
            report.stages = stages;
            report.total = started.elapsed();
            return Ok((
                report,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                extraction_diagnostics,
                PreOcrFilterSummary::new(cfg.pre_ocr_filter.mode),
            ));
        }

        // Bug 10：仅主字幕锚点区新跑且 VAD 可用时，对本地 det 漏检的 VAD 空窗
        // 补抽单帧并按时序并入关键帧/元数据/稀疏特征（续跑绝不补写 manifest）。
        if should_run_vad_gap_rescue(
            anchor.as_ref(),
            cfg.pgs_subtitle_index.is_some(),
            cfg,
            alignment,
            role,
            vad_segments.as_deref(),
        ) {
            let anchor_ref = anchor
                .as_ref()
                .expect("anchor checked by should_run_vad_gap_rescue");
            let segs = vad_segments
                .as_deref()
                .expect("vad_segments checked by should_run_vad_gap_rescue");
            let targets = vad_gap_rescue::plan_vad_gap_rescues(
                &extraction.frames,
                segs,
                vad_gap_rescue::VAD_GAP_RESCUE_MIN_SPEECH_MS,
                cfg.min_gap_ms,
                cfg.min_duration_ms,
            );
            let band_roi = anchor_ref
                .to_horizontal_band_roi(ANCHOR_BAND_VERTICAL_PADDING)
                .ok();
            let crop_roi = select_vad_gap_rescue_roi(
                anchor_ref.vlm_safe_roi,
                band_roi,
                extraction.source_roi,
                cfg.roi.unwrap_or(roi),
            );
            let rescue_frames = std::mem::take(&mut extraction.frames);
            let rescue_meta = std::mem::take(&mut extraction.frame_detection_meta);
            let rescue_features = std::mem::take(&mut extraction.frame_features);
            let rescue_task_dir = task_dir.clone();
            let rescue_tools = tools.clone();
            let rescue_input = input.clone();
            let rescue_cancel = hooks.cancel.clone();
            let outcome = match crop_roi {
                Some(crop_roi) => tokio::task::spawn_blocking(move || {
                    apply_vad_gap_rescues_with(
                        &rescue_task_dir,
                        rescue_frames,
                        rescue_meta,
                        rescue_features,
                        &targets,
                        |sample_ms| {
                            ffmpeg::extract_frame_roi_rgb24(
                                &rescue_tools.ffmpeg,
                                &rescue_input,
                                sample_ms,
                                crop_roi,
                            )
                        },
                        || {
                            rescue_cancel
                                .as_ref()
                                .is_some_and(|flag| flag.load(Ordering::Relaxed))
                        },
                    )
                })
                .await
                .map_err(|e| OcrError::Media(format!("VAD 空窗补抽任务异常：{e}")))?,
                None => VadGapRescueStageOutcome {
                    frames: rescue_frames,
                    frame_detection_meta: rescue_meta,
                    features: rescue_features,
                    candidates: targets.len(),
                    rescued: 0,
                    skipped: targets.len(),
                    cancelled: false,
                },
            };
            tracing::info!(
                vad_gap_candidates = outcome.candidates,
                vad_gap_rescued = outcome.rescued,
                vad_gap_rescue_skipped = outcome.skipped,
                "VAD 人声空窗补帧完成"
            );
            report.vad_gap_rescued_frames = outcome.rescued;
            if outcome.cancelled {
                report.cancelled = true;
                report.frames_extracted = extraction.frames_extracted;
                report.stages = stages;
                report.total = started.elapsed();
                return Ok((
                    report,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    extraction_diagnostics,
                    PreOcrFilterSummary::new(cfg.pre_ocr_filter.mode),
                ));
            }
            extraction.frames = outcome.frames;
            extraction.frame_detection_meta = outcome.frame_detection_meta;
            extraction.frame_features = outcome.features;
        }
        frame_detection_meta = std::mem::take(&mut extraction.frame_detection_meta);

        if extraction.frames.is_empty() {
            tracing::warn!("未检测到任何字幕关键帧，将输出空 SRT");
        }

        // 新跑：清理同名任务目录里上一次的结果，避免误判已完成批次。
        store.reset_results()?;
        // 红线顺序：先确保关键帧全部落盘，再原子写 manifest（唯一完成标记）。
        let mut manifest = Manifest::new(
            meta,
            roi,
            cfg.mode,
            cfg.fps,
            cfg.dedup_mode,
            cfg.stitch_width,
            cfg.batch_size,
            extraction.frames,
        )
        .with_pgs_subtitle_index(cfg.pgs_subtitle_index)
        .with_dual_roi(
            cfg.primary_alignment,
            if cfg.pgs_subtitle_index.is_some() {
                None
            } else {
                cfg.secondary_roi
            },
            cfg.secondary_alignment,
        )
        .with_wrap(cfg.primary_wrap.clone(), cfg.secondary_wrap.clone())
        .with_regions(cfg.regions.clone())
        .with_effective_style_rule(effective_style_rule.clone())
        .with_target_language(cfg.target_language.clone());
        manifest.vad_enabled = Some(cfg.vad.enabled);
        manifest.pixel_diff_thresh = Some(cfg.pixel_diff_thresh);
        manifest.min_duration_ms = Some(cfg.min_duration_ms);
        manifest.end_time_mode = Some(end_time_mode_manifest_str(cfg.end_time_mode).to_string());
        store.save_manifest(&manifest)?;
        let features = std::mem::take(&mut extraction.frame_features);
        if !features.is_empty() {
            let region_scope = effective_pre_ocr_scope(anchor.is_some(), role).as_str();
            let fingerprint = compute_frame_features_fingerprint(
                &manifest.frames,
                region_scope,
                Some(&manifest.roi),
                anchor.as_ref(),
            );
            let cache = FrameFeaturesCache::new(fingerprint, features);
            match save_cached_frame_features(&task_dir, &cache) {
                Ok(()) => {
                    tracing::info!(features = cache.features.len(), "已写入帧视觉特征缓存");
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "写入帧视觉特征缓存失败，将忽略"
                    );
                }
            }
            frame_visual_features = cache
                .features
                .into_iter()
                .map(|feature| (feature.frame_id, feature))
                .collect();
        }
        report.frames_extracted = extraction.frames_extracted;
        let extract_message = if let Some(index) = cfg.pgs_subtitle_index {
            format!(
                "PGS 字幕轨 #{index} 直出完成：{} 条字幕画面，耗时 {} ms，解码器 pgs",
                manifest.frames.len(),
                stages.extract.as_millis()
            )
        } else {
            format!(
                "抽帧完成：采样 {} 帧，去重后 {} 关键帧，耗时 {} ms，解码器 {}",
                extraction.frames_extracted,
                manifest.frames.len(),
                stages.extract.as_millis(),
                resolved_decoder.as_deref().unwrap_or("unknown")
            )
        };
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Extract,
            frames_extracted: extraction.frames_extracted,
            frames_kept: manifest.frames.len(),
            batches_total: plan_batch_count(&manifest.frames, cfg.batch_size),
            message: Some(extract_message),
            decoder: resolved_decoder.clone(),
            ..Default::default()
        });
        // 去重诊断：PGS 直出未经过去重，不输出该行。
        if cfg.pgs_subtitle_index.is_none() {
            report.dedup = Some(dedup_stats);
            hooks.emit(ProgressEvent {
                stage: PipelineStage::Extract,
                frames_extracted: extraction.frames_extracted,
                frames_kept: manifest.frames.len(),
                message: Some(dedup_stats.summary()),
                decoder: resolved_decoder.clone(),
                ..Default::default()
            });
        }
        (manifest, cfg.mode, cfg.batch_size as usize)
    };
    tracing::info!(
        frame_visual_features = frame_visual_features.len(),
        "抽帧帧视觉特征准备完成"
    );

    // PGS 直接采用每条字幕自带的精准 start_ms/end_ms；续跑时以 manifest 为准，
    // 不允许调用方传入的 cfg.pgs_subtitle_index 改变已冻结模式。
    let pgs_mode = manifest.pgs_subtitle_index.is_some();

    let frames = manifest.frames.clone();
    report.frames_kept = frames.len() as u64;

    // ---- 阶段三：帧级断点续跑 + 前置过滤评估 + 切批 ----
    let (loaded, dropped) = store.load_results()?;
    if dropped > 0 {
        tracing::warn!(dropped, "results.jsonl 存在损坏行，已丢弃并重跑对应批次");
    }
    let FrameResumeState {
        mut completed_items,
        max_valid_batch_index,
        all_valid_records_classic,
        invalid_batch_indices,
    } = recover_frame_resume_state(&frames, batch_size, mode, &loaded);
    for batch in invalid_batch_indices {
        tracing::warn!(batch, "results.jsonl 记录与 manifest 不匹配，忽略");
    }

    let filter_mode = cfg.pre_ocr_filter.mode;
    let mut pre_ocr_summary = PreOcrFilterSummary::new(filter_mode);
    let mut filtered_frames: HashSet<u32> = HashSet::new();
    let pre_ocr_decisions: Option<Vec<PreOcrDecisionRecord>> = match filter_mode {
        PreOcrFilterMode::Off => None,
        PreOcrFilterMode::Observe | PreOcrFilterMode::Enforce => {
            let region_scope = effective_pre_ocr_scope(anchor.is_some(), role);
            let vad_segments_slice: &[SpeechSegment] = vad_segments.as_deref().unwrap_or(&[]);
            let mut decisions: Vec<PreOcrDecisionRecord> = Vec::new();
            for frame in &frames {
                if completed_items.contains_key(&frame.id) {
                    continue;
                }
                // Box 区域与音频 / VAD / 时间线完全隔离：不调用 evaluate_window，
                // 音频观测恒为默认值。
                let timeline_usable = region_scope != PreOcrRegionScope::Box
                    && matches!(
                        vad_timeline.as_ref(),
                        Some(timeline)
                            if !pgs_mode && cfg.vad.enabled && timeline.is_structurally_valid()
                    );
                let audio = if timeline_usable {
                    vad_timeline
                        .as_ref()
                        .map(|timeline| {
                            timeline.evaluate_window(
                                frame.start_ms,
                                frame.end_ms,
                                vad_segments_slice,
                                cfg.vad.threshold,
                                cfg.pre_ocr_filter.weak_speech_prob_thresh,
                                cfg.pre_ocr_filter.audio_window_margin_ms,
                            )
                        })
                        .unwrap_or_default()
                } else {
                    PreOcrAudioObservation::default()
                };
                let speech_coverage_ratio = if timeline_usable {
                    vad_timeline
                        .as_ref()
                        .map_or(0.0, |timeline| timeline.speech_coverage_ratio)
                } else {
                    0.0
                };
                let visual = frame_visual_features
                    .get(&frame.id)
                    .map(FrameVisualFeatures::to_visual_observation);
                let input = PreOcrFrameInput {
                    frame_id: frame.id,
                    start_ms: frame.start_ms,
                    end_ms: frame.end_ms,
                    region_scope,
                    pgs_subtitle: pgs_mode,
                    vad_enabled: cfg.vad.enabled,
                    timeline_available: timeline_usable,
                    speech_coverage_ratio,
                    audio,
                    visual,
                };
                let decision = evaluate_frame(&input, &effective_pre_ocr_cfg);
                pre_ocr_summary.record(&decision);
                if decision.verdict == PreOcrVerdict::Filter {
                    filtered_frames.insert(frame.id);
                }
                decisions.push(decision);
            }
            Some(decisions)
        }
    };

    let queue_frames: Vec<FrameEntry> = frames
        .iter()
        .filter(|frame| {
            !completed_items.contains_key(&frame.id) && !filtered_frames.contains(&frame.id)
        })
        .cloned()
        .collect();
    let classic_chunks_aligned = frames.chunks(batch_size).all(|chunk| {
        let completed_in_chunk = chunk
            .iter()
            .filter(|frame| completed_items.contains_key(&frame.id))
            .count();
        completed_in_chunk == 0 || completed_in_chunk == chunk.len()
    });
    let use_classic_batches =
        filtered_frames.is_empty() && all_valid_records_classic && classic_chunks_aligned;
    let mut pending: Vec<(u32, &[FrameEntry])> = Vec::new();
    let (total_batches, skipped_batches);
    if use_classic_batches {
        let batch_count = frames.chunks(batch_size).count();
        for (index, chunk) in frames.chunks(batch_size).enumerate() {
            if chunk
                .iter()
                .all(|frame| completed_items.contains_key(&frame.id))
            {
                continue;
            }
            pending.push((index as u32, chunk));
        }
        total_batches = batch_count;
        skipped_batches = batch_count - pending.len();
    } else {
        skipped_batches = if completed_items.is_empty() {
            0
        } else {
            completed_items.len().div_ceil(batch_size)
        };
        let pending_count = queue_frames.chunks(batch_size).len();
        let first_new_batch_index = if pending_count == 0 {
            0
        } else {
            let start_idx = match max_valid_batch_index {
                Some(max) => max.checked_add(1),
                None => Some(0),
            };
            let end_idx = start_idx.and_then(|start| {
                u32::try_from(pending_count - 1)
                    .ok()
                    .and_then(|offset| start.checked_add(offset))
            });
            match (start_idx, end_idx) {
                (Some(start), Some(_)) => start,
                _ => {
                    return Err(OcrError::Store(format!(
                        "无法分配待跑批次的 batch_index：历史最大编号 {}，待分配 {} 批超出 u32 范围",
                        max_valid_batch_index
                            .map_or_else(|| "无".to_string(), |index| index.to_string()),
                        pending_count
                    )));
                }
            }
        };
        for (offset, chunk) in queue_frames.chunks(batch_size).enumerate() {
            let offset = u32::try_from(offset).map_err(|_| {
                OcrError::Store(format!(
                    "无法分配待跑批次的 batch_index：第 {} 批偏移超出 u32 范围",
                    offset
                ))
            })?;
            let batch_index = first_new_batch_index.checked_add(offset).ok_or_else(|| {
                OcrError::Store(format!(
                    "无法分配待跑批次的 batch_index：起始编号 {} + 偏移 {} 超出 u32 范围",
                    first_new_batch_index, offset
                ))
            })?;
            pending.push((batch_index, chunk));
        }
        total_batches = skipped_batches.saturating_add(pending.len());
    }
    // 待跑批次编号预检全部通过后再落盘/清理前置过滤决策，避免 Store 错误前改写诊断文件。
    match filter_mode {
        PreOcrFilterMode::Off => {
            let path = task_dir.join(PRE_OCR_DECISIONS_FILE);
            if let Err(err) = std::fs::remove_file(&path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    tracing::debug!(
                        error = %err,
                        path = %path.display(),
                        "清理前置过滤决策日志失败，已忽略"
                    );
                }
            }
        }
        PreOcrFilterMode::Observe | PreOcrFilterMode::Enforce => {
            if let Some(decisions) = pre_ocr_decisions.as_deref() {
                save_pre_ocr_decisions(&task_dir, decisions);
            }
        }
    }
    report.batches_total = total_batches;
    report.batches_skipped = skipped_batches;
    report.batches_run = pending.len();

    // 拼图汇总：进入识别前给出 sprite 尺寸/批数，便于排查图片切分问题。
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Recognize,
        frames_extracted: report.frames_extracted,
        frames_kept: frames.len(),
        batches_total: total_batches,
        message: Some(picture_summary_line(
            manifest.stitch_width,
            batch_size,
            total_batches,
        )),
        decoder: resolved_decoder.clone(),
        ..Default::default()
    });

    // 含 `[OCR_FAILED]` 的批次不进入已完成集，续跑时将重新识别，因此已跳过批次的失败数为 0。
    let initial_parse_failed = 0usize;
    report.parse_failed_batches = initial_parse_failed;
    // 续跑进度必须从已完成批次恢复，而不是归零。
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Recognize,
        frames_extracted: report.frames_extracted,
        frames_kept: frames.len(),
        batches_done: skipped_batches,
        batches_total: total_batches,
        message: Some(format!(
            "识别阶段启动：已完成 {}/{} 批，每批 {} 行",
            skipped_batches, total_batches, batch_size
        )),
        decoder: resolved_decoder.clone(),
        ..Default::default()
    });

    let started_recognize = Instant::now();
    let mut newly_completed = 0usize;
    if pending.is_empty() {
        // 全部批次已完成或剩余帧均被前置策略跳过：不构造 HTTP 客户端，直接进入导出。
        if filtered_frames.is_empty() {
            tracing::info!("全部批次均已完成，直接进入导出");
        } else {
            tracing::info!(
                pre_ocr_filtered = filtered_frames.len(),
                "剩余帧已被前置策略跳过，直接进入导出"
            );
        }
    }

    if !pending.is_empty() {
        // 仅在确有未完成批次（Q 非空）时才需要 API 配置与并发识别循环。
        let stitch_cfg = StitchConfig::for_width(manifest.stitch_width, batch_size);
        let mut api = cfg.api.clone();
        if api
            .proxy_url
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            api.proxy_url = cfg.proxy_url.clone();
        }
        let client = Some(Arc::new(
            VlmClient::new(api, RetryConfig::default(), stitch_cfg)?
                .with_target_language(manifest.target_language.clone())
                .with_style_rule(effective_style_rule.clone())
                .map_err(OcrError::Config)?,
        ));

        let accumulated = Arc::new(Mutex::new(RecognitionState {
            done: skipped_batches,
            usage: Usage::default(),
            requests: 0,
            splits: 0,
            retries: 0,
            batch_errors: 0,
            failed_batch_indices: Vec::new(),
            parse_failed_batches: initial_parse_failed,
        }));

        let semaphore = Arc::new(tokio::sync::Semaphore::new(
            cfg.api.concurrency.max(1) as usize
        ));
        let append_lock = Arc::new(Mutex::new(()));
        let progress = hooks.progress.clone();
        let cancel = hooks.cancel.clone();
        let frames_extracted = report.frames_extracted;
        let frames_kept = frames.len();
        let decoder = resolved_decoder.clone();
        let mut join = tokio::task::JoinSet::new();

        for (batch_index, chunk) in pending {
            let permit = loop {
                if hooks.cancelled() {
                    break None;
                }
                tokio::select! {
                    res = semaphore.clone().acquire_owned() => {
                        break Some(res.map_err(|_| OcrError::Store("并发信号量已关闭".into()))?);
                    }
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            };
            let Some(permit) = permit else {
                break;
            };
            let client = client
                .clone()
                .ok_or_else(|| OcrError::Config("缺少 API 客户端".into()))?;
            let accumulated = accumulated.clone();
            let append_lock = append_lock.clone();
            let store = store.clone();
            let task_dir = task_dir.clone();
            let progress = progress.clone();
            let cancel = cancel.clone();
            let decoder = decoder.clone();
            let chunk: Vec<FrameEntry> = chunk.to_vec();
            let total = total_batches;
            join.spawn(async move {
                let _permit = permit;
                let batch_started = Instant::now();
                if cancel
                    .as_ref()
                    .map(|f| f.load(Ordering::Relaxed))
                    .unwrap_or(false)
                {
                    return (batch_index, Ok::<_, String>(None));
                }
                let cancel_for_vlm = cancel.clone();
                let result: std::result::Result<Option<BatchRecord>, OcrError> = async {
                    let rows: Vec<SpriteRow> = chunk
                        .iter()
                        .map(|entry| SpriteRow::from_entry(entry, &task_dir))
                        .collect();
                    let first_id = chunk.first().map(|f| f.id).unwrap_or(1);
                    let last_id = chunk.last().map(|f| f.id).unwrap_or(first_id);
                    let outcome = match client
                        .recognize_batch_with_cancel(&rows, mode, move || {
                            cancel_for_vlm
                                .as_ref()
                                .is_some_and(|f| f.load(Ordering::Relaxed))
                        })
                        .await
                    {
                        Ok(outcome) => outcome,
                        Err(OcrError::Cancelled) => return Ok(None),
                        Err(err) => return Err(err),
                    };
                    let non_empty_rows = outcome
                        .segments
                        .iter()
                        .filter(|seg| !seg.zh.trim().is_empty() || !seg.en.trim().is_empty())
                        .count();
                    let batch_parse_failed = outcome.parse_failures > 0;
                    let record = batch_record_from_outcome(
                        batch_index,
                        first_id,
                        last_id,
                        mode,
                        &chunk,
                        &outcome.segments,
                        &outcome.failures,
                        outcome.requests,
                    );
                    {
                        let _guard = append_lock.lock().await;
                        let store = store.clone();
                        let rec = record.clone();
                        tokio::task::spawn_blocking(move || store.append_result(&rec))
                            .await
                            .map_err(|e| OcrError::Store(format!("写结果任务异常：{e}")))??;
                    }
                    let (
                        done,
                        total_tokens,
                        prompt_tokens,
                        completion_tokens,
                        failed_batches,
                        failed_indices,
                    ) = {
                        let mut state = accumulated.lock().await;
                        state.done += 1;
                        state.usage.prompt_tokens += outcome.usage.prompt_tokens;
                        state.usage.completion_tokens += outcome.usage.completion_tokens;
                        state.usage.total_tokens += outcome.usage.total_tokens;
                        state.requests += outcome.requests;
                        state.splits += outcome.splits;
                        state.retries += outcome.retries;
                        if batch_parse_failed {
                            state.parse_failed_batches += 1;
                        }
                        (
                            state.done,
                            state.usage.total_tokens,
                            state.usage.prompt_tokens,
                            state.usage.completion_tokens,
                            state.batch_errors,
                            state.failed_batch_indices.clone(),
                        )
                    };
                    if let Some(cb) = &progress {
                        cb(&ProgressEvent {
                            stage: PipelineStage::Recognize,
                            frames_extracted,
                            frames_kept,
                            batches_done: done,
                            batches_total: total,
                            tokens: total_tokens,
                            prompt_tokens,
                            completion_tokens,
                            message: Some(batch_completed_line(
                                done,
                                total,
                                batch_started.elapsed().as_millis() as u64,
                                non_empty_rows,
                                outcome.usage.total_tokens,
                            )),
                            batch_index: Some(batch_index),
                            batch_requests: Some(outcome.requests),
                            batch_splits: Some(outcome.splits),
                            batch_retries: Some(outcome.retries),
                            batch_tokens: Some(outcome.usage.total_tokens),
                            batch_elapsed_ms: Some(batch_started.elapsed().as_millis() as u64),
                            batch_failed: false,
                            failed_batches,
                            failed_batch_indices: failed_indices,
                            decoder: decoder.clone(),
                        });
                    }
                    Ok(Some(record))
                }
                .await;
                if let Err(ref err) = result {
                    // 单批整批失败（429/网络耗尽）立即上报并携带当前累计 token，不阻塞其余批次。
                    tracing::error!(
                        batch = u64::from(batch_index) + 1,
                        error = %err,
                        "批次失败，已跳过并继续后续批次"
                    );
                    let (
                        done,
                        total_tokens,
                        prompt_tokens,
                        completion_tokens,
                        failed_batches,
                        failed_indices,
                    ) = {
                        let mut state = accumulated.lock().await;
                        state.batch_errors += 1;
                        state.failed_batch_indices.push(batch_index as usize);
                        state.failed_batch_indices.sort_unstable();
                        (
                            state.done,
                            state.usage.total_tokens,
                            state.usage.prompt_tokens,
                            state.usage.completion_tokens,
                            state.batch_errors,
                            state.failed_batch_indices.clone(),
                        )
                    };
                    if let Some(cb) = &progress {
                        cb(&ProgressEvent {
                            stage: PipelineStage::Recognize,
                            frames_extracted,
                            frames_kept,
                            batches_done: done,
                            batches_total: total,
                            tokens: total_tokens,
                            prompt_tokens,
                            completion_tokens,
                            message: Some(format!(
                                "批次 #{} 失败：{err}",
                                u64::from(batch_index) + 1
                            )),
                            batch_index: Some(batch_index),
                            batch_requests: None,
                            batch_splits: None,
                            batch_retries: None,
                            batch_tokens: None,
                            batch_elapsed_ms: Some(batch_started.elapsed().as_millis() as u64),
                            batch_failed: true,
                            failed_batches,
                            failed_batch_indices: failed_indices,
                            decoder: decoder.clone(),
                        });
                    }
                }
                (batch_index, result.map_err(|e| e.to_string()))
            });
        }

        while let Some(joined) = join.join_next().await {
            match joined {
                Ok((_, Ok(record))) => {
                    if let Some(record) = record {
                        for item in &record.items {
                            completed_items.insert(item.id, item.clone());
                        }
                        newly_completed += 1;
                    }
                }
                Ok((_, Err(_))) => {
                    // 已在任务完成时立即累计统计并上报失败进度事件。
                }
                Err(e) => {
                    return Err(OcrError::Store(format!("识别任务异常终止：{e}")));
                }
            }
        }

        let state = accumulated.lock().await;
        report.requests = state.requests;
        report.splits = state.splits;
        report.retries = state.retries;
        report.usage = state.usage;
        report.batch_errors = state.batch_errors;
        report.failed_batch_indices = state.failed_batch_indices.clone();
        report.parse_failed_batches = state.parse_failed_batches;
        report.batches_skipped = skipped_batches;
        // 实际新完成的批次数（取消/整批失败时小于调度数；且不把旧失败占位记录误算作新完成）。
        report.batches_run = newly_completed;
        if hooks.cancelled() {
            report.cancelled = true;
        }
    }
    stages.recognize = started_recognize.elapsed();

    let batches_done = skipped_batches + newly_completed;

    // 取消：保留已落盘批次，直接返回，等待 `--resume`。
    if report.cancelled || hooks.cancelled() {
        report.cancelled = true;
        report.stages = stages;
        report.total = started.elapsed();
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Recognize,
            frames_extracted: report.frames_extracted,
            frames_kept: frames.len(),
            batches_done,
            batches_total: total_batches,
            tokens: report.usage.total_tokens,
            prompt_tokens: report.usage.prompt_tokens,
            completion_tokens: report.usage.completion_tokens,
            message: Some("收到取消信号，已保留完成批次".into()),
            failed_batches: report.batch_errors,
            failed_batch_indices: report.failed_batch_indices.clone(),
            decoder: resolved_decoder.clone(),
            ..Default::default()
        });
        return Ok((
            report,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            extraction_diagnostics,
            pre_ocr_summary,
        ));
    }

    // 识别总计：所有批次完成后输出真实字幕/空白/失败批次统计。
    // `failed_batches` 字段保持「整批失败」语义；统计行另计入模型返回格式错误批次。
    let export_records = records_from_completed_items(&completed_items, mode);
    let (non_empty_frames, blank_frames) = count_recognized_frames(&frames, &export_records);
    let total_failed_batches = report.batch_errors + report.parse_failed_batches;
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Recognize,
        frames_extracted: report.frames_extracted,
        frames_kept: frames.len(),
        batches_done,
        batches_total: total_batches,
        tokens: report.usage.total_tokens,
        prompt_tokens: report.usage.prompt_tokens,
        completion_tokens: report.usage.completion_tokens,
        failed_batches: report.batch_errors,
        failed_batch_indices: report.failed_batch_indices.clone(),
        decoder: resolved_decoder.clone(),
        message: Some(recognition_summary_line(
            non_empty_frames,
            blank_frames,
            total_failed_batches,
            stages.recognize.as_millis() as u64,
        )),
        ..Default::default()
    });

    // ---- 阶段四：合并 → <300ms 归并 → 时间轴收口 → 位置标签 → SRT 导出 ----
    let started_export = Instant::now();
    let mut raw_segments =
        build_segments_with_meta(&frames, &export_records, &frame_detection_meta, &mut report);
    // 防线 3：仅非 PGS 普通 OCR 轨道启用，过滤与绑定语种不一致的孤立场景文字。
    if !pgs_mode {
        let anchor_lang = anchor.as_ref().and_then(|a| a.language.as_deref());
        if let Some(bound_lang) =
            effective_bound_language(anchor_lang, mode, manifest.target_language.as_deref())
        {
            let (filtered_segments, intercepted) =
                filter_mismatched_scene_segments_with_meta_with_count(raw_segments, bound_lang);
            raw_segments = filtered_segments;
            tracing::debug!(
                ?bound_lang,
                intercepted,
                remaining = raw_segments.len(),
                "自然场景文字误识拦截完成"
            );
        }
    }
    // 先按导出模式投影/过滤空条目，再做 <300ms 合并，条数按实际导出计算。
    let mut items = project_segments_for_export_with_meta(raw_segments, cfg.export);
    // 时间轴收口按单轨道独立执行：多框区各自完成本区收口后再跨区域合并排序，
    // 避免双语上下行同时出现时被 min_gap_ms 互相裁剪。
    let video_duration_ms = manifest.video.duration_ms;
    let (segments, segment_metas): (Vec<Segment>, Vec<Option<FrameDetectionMeta>>) = if pgs_mode {
        let mut segments: Vec<Segment> = items.into_iter().map(|item| item.segment).collect();
        // PGS 仅合并 <= 50ms 且文本完全相同的相邻帧，保留真实间隔重复台词。
        srt::merge_adjacent_pgs(&mut segments);
        // PGS 自带精确轨道时间戳：豁免最短时长过滤与普通 OCR 轨的间隔退让，
        // 只保留已知片长下的合法性裁断。
        let segments = srt::apply_timeline_rules(segments, 0, 0, video_duration_ms);
        let metas = vec![None; segments.len()];
        (segments, metas)
    } else {
        let frame_step_ms = (1000.0 / (manifest.fps.max(0.1) as f64)).round() as u64;
        let blocked = if cfg.vad.enabled && should_apply_vad_post_alignment(alignment, role) {
            match vad_segments.as_deref().filter(|items| !items.is_empty()) {
                Some(vad_segments) => {
                    let segments: Vec<Segment> =
                        items.iter().map(|item| item.segment.clone()).collect();
                    let end_time_mode = manifest
                        .end_time_mode
                        .as_deref()
                        .and_then(end_time_mode_from_manifest_str)
                        .unwrap_or(cfg.end_time_mode);
                    let synthetic_timing: Vec<bool> =
                        items.iter().map(|item| item.is_vad_gap_rescue).collect();
                    srt::compute_vad_merge_block_boundaries_with_synthetic(
                        &segments,
                        vad_segments,
                        frame_step_ms,
                        srt::VAD_MERGE_SILENCE_GAP_MS,
                        end_time_mode,
                        Some(&synthetic_timing),
                    )
                }
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };
        merge_adjacent_with_meta(&mut items, &blocked);
        let (mut segments, metas): (Vec<Segment>, Vec<Option<FrameDetectionMeta>>) = items
            .into_iter()
            .map(|item| (item.segment, item.meta))
            .unzip();
        if cfg.vad.enabled {
            if let Some(vad_segments) = vad_segments.as_deref().filter(|items| !items.is_empty()) {
                if !should_apply_vad_post_alignment(alignment, role) {
                    tracing::info!(
                        region_index,
                        alignment = %alignment,
                        vad_segments = vad_segments.len(),
                        "非底部字幕区域默认跳过 VAD 后置时间轴精修"
                    );
                } else {
                    let policy = srt::VadAlignPolicy::asymmetric_for_frame_step(frame_step_ms);
                    let stats = srt::align_segments_with_vad_policy(
                        &mut segments,
                        vad_segments,
                        policy,
                        cfg.min_duration_ms,
                        cfg.min_gap_ms,
                        (video_duration_ms > 0).then_some(video_duration_ms),
                    );
                    let total_boundaries = stats.total_segments.saturating_mul(2);
                    let avg_shift_ms = if total_boundaries > 0 {
                        stats.total_abs_shift_ms as f64 / total_boundaries as f64
                    } else {
                        0.0
                    };
                    tracing::info!(
                        region_index,
                        total_frames = extraction_diagnostics.total_frames,
                        stage1_prefilter_skipped = extraction_diagnostics.stage1_prefilter_skipped,
                        det_calls = extraction_diagnostics.det_calls,
                        det_elapsed_ms = extraction_diagnostics.det_elapsed_ms,
                        det_blank_filtered = extraction_diagnostics.det_blank_filtered,
                        cloud_keyframes = frames.len(),
                        vad_segments = vad_segments.len(),
                        total_segments = stats.total_segments,
                        vad_covered_segments = stats.covered_segments,
                        vad_uncovered_segments = stats.uncovered_segments,
                        start_snapped_count = stats.start_snapped_count,
                        end_snapped_count = stats.end_snapped_count,
                        end_shrunk_count = stats.end_shrunk_count,
                        end_extended_count = stats.end_extended_count,
                        total_abs_shift_ms = stats.total_abs_shift_ms,
                        avg_shift_ms,
                        max_snap_ms = policy.max_start_snap_ms,
                        max_start_snap_ms = policy.max_start_snap_ms,
                        max_end_extend_ms = policy.max_end_extend_ms,
                        max_end_shrink_ms = policy.max_end_shrink_ms,
                        end_tail_pad_ms = policy.end_tail_pad_ms,
                        "VAD 后置时间轴精修完成"
                    );
                    for detail in &stats.details {
                        let meta = metas
                            .get(detail.segment_index)
                            .and_then(|meta| meta.as_ref());
                        let (max_det_confidence, frame_count) = frame_detection_meta_summary(meta);
                        tracing::debug!(
                            region_index,
                            segment_index = detail.segment_index,
                            orig_start_ms = detail.orig_start_ms,
                            orig_end_ms = detail.orig_end_ms,
                            aligned_start_ms = detail.aligned_start_ms,
                            aligned_end_ms = detail.aligned_end_ms,
                            vad_covered = detail.vad_covered,
                            start_snapped = detail.start_snapped,
                            end_snapped = detail.end_snapped,
                            max_det_confidence = f64::from(max_det_confidence),
                            frame_count,
                            "VAD 后置时间轴精修明细"
                        );
                    }
                }
            }
        }
        let indexed = srt::apply_timeline_rules_indexed(
            &segments,
            cfg.min_duration_ms,
            cfg.min_gap_ms,
            video_duration_ms,
        );
        let mut kept_segments = Vec::with_capacity(indexed.len());
        let mut kept_metas = Vec::with_capacity(indexed.len());
        for (idx, segment) in indexed {
            kept_metas.push(metas.get(idx).cloned().unwrap_or(None));
            kept_segments.push(segment);
        }
        (kept_segments, kept_metas)
    };
    let merged_count = segments.len();
    // 保留未包装正文供跨区域比较；最终导出仍使用包装后的条目。
    let unwrapped_segments = segments.clone();
    // 先按行套壳，再注入 `{\anN}`，保证最终形如 `{\an8}(文本)`。
    let segments = srt::apply_wrap(segments, &cfg.primary_wrap);
    let entries = srt::with_alignment(segments, alignment);
    report.segments_exported = srt::count_exported_segments(&entries, cfg.export);

    if final_export {
        let output = cfg
            .output_path()
            .unwrap_or_else(|| manifest.video.path.with_extension("srt"));
        {
            let out = output.clone();
            let entries = entries.clone();
            let export = cfg.export;
            let encoding = cfg.encoding;
            tokio::task::spawn_blocking(move || {
                srt::write_srt_aligned(&out, &entries, export, encoding)
            })
            .await
            .map_err(|e| OcrError::Store(format!("导出任务异常：{e}")))??;
        }
        report.output = Some(output.clone());
        // 合并汇总：单框区最终 SRT 导出完成后输出。
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Export,
            frames_extracted: report.frames_extracted,
            frames_kept: frames.len(),
            batches_done,
            batches_total: total_batches,
            tokens: report.usage.total_tokens,
            prompt_tokens: report.usage.prompt_tokens,
            completion_tokens: report.usage.completion_tokens,
            failed_batches: report.batch_errors,
            failed_batch_indices: report.failed_batch_indices.clone(),
            decoder: resolved_decoder.clone(),
            message: Some(merge_summary_line(merged_count)),
            ..Default::default()
        });
        report.stages = stages;
        report.total = started.elapsed();
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Done,
            frames_extracted: report.frames_extracted,
            frames_kept: frames.len(),
            batches_done,
            batches_total: total_batches,
            tokens: report.usage.total_tokens,
            prompt_tokens: report.usage.prompt_tokens,
            completion_tokens: report.usage.completion_tokens,
            failed_batches: report.batch_errors,
            failed_batch_indices: report.failed_batch_indices.clone(),
            decoder: resolved_decoder.clone(),
            message: Some(format!("已导出 {}", output.display())),
            ..Default::default()
        });
    } else {
        report.output = None;
    }
    stages.export = started_export.elapsed();
    report.stages = stages;
    report.total = started.elapsed();
    let max_det_confidences: Vec<f32> = segment_metas
        .iter()
        .map(|meta| frame_detection_meta_summary(meta.as_ref()).0)
        .collect();
    tracing::info!(
        region_index,
        kind = if anchor.is_some() { "anchor" } else { "box" },
        det_frames = extraction_diagnostics.det_calls,
        blank_frames_filtered = extraction_diagnostics.det_blank_filtered,
        cloud_keyframes = frames.len(),
        cloud_batches = report.batches_total,
        segments_exported = report.segments_exported,
        pre_ocr_mode = pre_ocr_summary.mode.as_str(),
        pre_ocr_filtered = pre_ocr_summary.filtered,
        pre_ocr_would_filter = pre_ocr_summary.would_filter,
        pre_ocr_visual_rescued = pre_ocr_summary.visual_rescued,
        pre_ocr_weak_speech_rescued = pre_ocr_summary.weak_speech_rescued,
        pre_ocr_box_visual_gate = effective_pre_ocr_cfg.box_visual_gate.as_str(),
        pre_ocr_box_visual_passed = pre_ocr_summary.box_visual_passed,
        pre_ocr_box_visual_unknown = pre_ocr_summary.box_visual_unknown,
        "区域识别完成"
    );
    Ok((
        report,
        entries,
        unwrapped_segments,
        max_det_confidences,
        extraction_diagnostics,
        pre_ocr_summary,
    ))
}

// ---------------------------------------------------------------------------
// 抽帧去重
// ---------------------------------------------------------------------------

struct Extraction {
    frames: Vec<FrameEntry>,
    frames_extracted: u64,
    cancelled: bool,
    /// 实际生效的解码器标签（如 `cuda` / `d3d11va` / `qsv` / `cpu` / `pgs`）。
    decoder: String,
    /// 本次去重统计（PGS 直出为默认零值）。
    dedup_stats: DedupStats,
    /// 与产出关键帧一一对应的本地检测 sidecar 元数据（PGS 直出为空）。
    frame_detection_meta: Vec<FrameDetectionMeta>,
    /// 与产出关键帧一一对应的区域视觉聚合特征（PGS 直出为空）。
    frame_features: Vec<FrameVisualFeatures>,
    /// 抽帧侧本地检测诊断统计（PGS 直出为默认零值）。
    diagnostics: ExtractionDiagnostics,
    /// 锚点模式实际抽帧源裁剪范围（整帧归一化坐标）；自由/PGS 模式为 `None`。
    source_roi: Option<Roi>,
}

/// 将已收口时间线段写入关键帧收集器，并按真实 frame_id 对齐聚合视觉特征。
fn push_closed_timeline_segment(
    collector: &mut KeyframeCollector,
    segment: &TimelineSegment,
    frame_detection_meta: &mut Vec<FrameDetectionMeta>,
    frame_features: &mut Vec<FrameVisualFeatures>,
) -> Result<()> {
    let frame_id = push_timeline_segment(collector, segment)?;
    if let Some(features) = segment.visual.clone().finalize(
        frame_id,
        segment.start_ms,
        segment.end_ms,
        segment.frame_count,
    ) {
        frame_features.push(features);
    }
    frame_detection_meta.push(FrameDetectionMeta {
        start_ms: segment.start_ms,
        end_ms: segment.end_ms,
        max_det_confidence: segment.max_det_confidence,
        frame_count: segment.frame_count,
    });
    Ok(())
}

/// PGS 图形字幕直出：抽取 `.sup` → 渲染每条字幕画面 → 生成带原生时间戳的关键帧清单。
fn extract_pgs_frames(
    tools: &FfmpegTools,
    input: &Path,
    subtitle_index: usize,
    task_dir: &Path,
    hooks: &PipelineHooks,
) -> Result<Extraction> {
    if hooks.is_cancelled() {
        return Ok(Extraction {
            frames: Vec::new(),
            frames_extracted: 0,
            cancelled: true,
            decoder: "pgs".into(),
            dedup_stats: DedupStats::default(),
            frame_detection_meta: Vec::new(),
            frame_features: Vec::new(),
            diagnostics: ExtractionDiagnostics::default(),
            source_roi: None,
        });
    }
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Extract,
        message: Some(format!(
            "使用内封 PGS 字幕轨 #{subtitle_index} 直出 OCR（免视频抽帧）"
        )),
        decoder: Some("pgs".into()),
        ..Default::default()
    });
    let sup_path = task_dir.join("track.sup");
    tools.extract_pgs_sup(input, subtitle_index, &sup_path)?;
    if hooks.is_cancelled() {
        return Ok(Extraction {
            frames: Vec::new(),
            frames_extracted: 0,
            cancelled: true,
            decoder: "pgs".into(),
            dedup_stats: DedupStats::default(),
            frame_detection_meta: Vec::new(),
            frame_features: Vec::new(),
            diagnostics: ExtractionDiagnostics::default(),
            source_roi: None,
        });
    }
    let frames_dir = task_dir.join("frames");
    let outcome =
        crate::pgs::render_pgs_sup_to_frames_with_cancel(&sup_path, &frames_dir, 92, || {
            hooks.is_cancelled()
        })?;
    if outcome.cancelled {
        return Ok(Extraction {
            frames: Vec::new(),
            frames_extracted: outcome.frames.len() as u64,
            cancelled: true,
            decoder: "pgs".into(),
            dedup_stats: DedupStats::default(),
            frame_detection_meta: Vec::new(),
            frame_features: Vec::new(),
            diagnostics: ExtractionDiagnostics::default(),
            source_roi: None,
        });
    }
    let frames = pgs_rendered_to_entries(&outcome.frames)?;
    let count = frames.len() as u64;
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Extract,
        frames_extracted: count,
        frames_kept: frames.len(),
        message: Some(format!(
            "PGS 字幕轨 #{subtitle_index} 解析完成：{count} 条字幕画面"
        )),
        decoder: Some("pgs".into()),
        ..Default::default()
    });
    Ok(Extraction {
        frames,
        frames_extracted: count,
        cancelled: false,
        decoder: "pgs".into(),
        dedup_stats: DedupStats::default(),
        frame_detection_meta: Vec::new(),
        frame_features: Vec::new(),
        diagnostics: ExtractionDiagnostics::default(),
        source_roi: None,
    })
}

/// PGS 渲染结果转关键帧条目；保留每条事件自带的原生 `start_ms` / `end_ms`。
fn pgs_rendered_to_entries(rendered: &[crate::pgs::PgsRenderedFrame]) -> Result<Vec<FrameEntry>> {
    if rendered.is_empty() {
        return Err(OcrError::Media("该 PGS 轨道未解析到有效字幕画面".into()));
    }
    Ok(rendered
        .iter()
        .map(|frame| FrameEntry {
            id: frame.id,
            start_ms: frame.start_ms,
            end_ms: frame.end_ms,
            image: PathBuf::from(format!("frames/{:06}.jpg", frame.id)),
            source: None,
        })
        .collect())
}

struct ExtractionOptions {
    text_det_dedup: bool,
    dedup_cfg: DedupConfig,
    anchor: Option<SubtitleAnchorLine>,
    pixel_diff_thresh: u8,
    min_duration_ms: u64,
    end_time_mode: EndTimeMode,
}

/// 同步抽帧（在 `run_with` 的当前线程执行；调用方负责放进异步运行时）。
#[allow(clippy::too_many_arguments)]
fn extract_keyframes(
    tools: &FfmpegTools,
    meta: &VideoMeta,
    roi: &crate::types::Roi,
    fps: f32,
    options: ExtractionOptions,
    task_dir: &Path,
    store: &TaskStore,
    hooks: &PipelineHooks,
) -> Result<Extraction> {
    let started = Instant::now();
    let (mut mode, pipe_roi) = if let Some(anchor) = options.anchor.clone() {
        let band_roi = anchor.to_horizontal_band_roi(ANCHOR_BAND_VERTICAL_PADDING)?;
        let source_roi = anchor_source_roi(&anchor, band_roi)?;
        (
            ExtractMode::Anchor {
                anchor,
                band_roi,
                source_roi,
            },
            source_roi,
        )
    } else {
        (ExtractMode::Free, *roi)
    };
    let spec = FramePipeSpec::from_roi(&meta.path, &pipe_roi, meta.width, meta.height, fps)?;
    if let ExtractMode::Anchor { source_roi, .. } = &mut mode {
        *source_roi = source_roi_from_crop(spec.crop, meta.width, meta.height);
    }
    let actual_source_roi = match &mode {
        ExtractMode::Anchor { source_roi, .. } => Some(*source_roi),
        ExtractMode::Free => None,
    };
    let mut reader = FrameReader::open(tools, &spec)?;
    let decoder = reader.hwaccel().label().to_string();
    let requested = reader.requested_hwaccel().label().to_string();
    let fallback_reason = reader.fallback_reason().map(str::to_string);
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Extract,
        message: Some(if requested == decoder {
            if decoder == "cpu" {
                "解码器：cpu（CPU 软解）".to_string()
            } else {
                format!("解码器：{decoder}（硬解探测命中）")
            }
        } else {
            let reason = fallback_reason
                .as_deref()
                .map(|r| format!("，原因：{r}"))
                .unwrap_or_default();
            format!("解码器：{requested} 不可用，已回退 {decoder}{reason}")
        }),
        decoder: Some(decoder.clone()),
        ..Default::default()
    });
    let tail_ms = (1000.0 / fps.max(0.001) as f64).round() as u64;
    let threshold = options.dedup_cfg.similarity_threshold();
    let text_det_dedup = options.text_det_dedup;
    let engine_params = ExtractEngineParams {
        mode,
        pixel_diff_thresh: options.pixel_diff_thresh,
        min_duration_ms: options.min_duration_ms,
        end_time_mode: options.end_time_mode,
        video_duration_ms: meta.duration_ms,
        tail_ms,
        text_det_dedup,
    };
    let mut engine = ExtractEngine::new(engine_params, options.dedup_cfg);
    let mut collector = KeyframeCollector::new(task_dir);
    let mut frame_detection_meta: Vec<FrameDetectionMeta> = Vec::new();
    let mut frame_features: Vec<FrameVisualFeatures> = Vec::new();
    let mut extracted = 0u64;
    let mut last_ts = 0u64;
    let mut cancelled = false;
    let mut det_calls = 0u64;
    let mut det_elapsed = Duration::ZERO;
    use std::io::Write as _;
    let mut decisions = std::io::BufWriter::new(std::fs::File::create(store.decisions_path())?);
    let detector = crate::text_detector::TractTextDetector::global();
    let mut detect = |rgb: &[u8], width: u32, height: u32| -> Result<DetectedTextBoxes> {
        det_calls += 1;
        let det_started = Instant::now();
        let result = detector.detect_roi_detail(rgb, width, height);
        det_elapsed = det_elapsed.saturating_add(det_started.elapsed());
        let detail = result?;
        if hooks.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        Ok(DetectedTextBoxes {
            boxes: detail.boxes,
            max_prob: detail.max_prob,
        })
    };

    loop {
        if hooks.cancelled() {
            cancelled = true;
            break;
        }
        let Some(frame) = reader.read_frame()? else {
            break;
        };
        let outcome = match engine.process_frame_with_details(
            frame.timestamp_ms,
            &frame.data,
            frame.width,
            frame.height,
            &mut detect,
        ) {
            Ok(outcome) => outcome,
            Err(OcrError::Cancelled) => {
                cancelled = true;
                break;
            }
            Err(err) => return Err(err),
        };
        for segment in &outcome.closed {
            push_closed_timeline_segment(
                &mut collector,
                segment,
                &mut frame_detection_meta,
                &mut frame_features,
            )?;
        }
        let keep = matches!(outcome.verdict, FrameVerdict::NewSegment);
        let decision = DedupDecision {
            frame_index: frame.index as u32,
            score: outcome.score,
            threshold,
            action: if keep {
                DedupAction::Keep
            } else {
                DedupAction::Drop
            },
        };
        serde_json::to_writer(&mut decisions, &decision)
            .map_err(|e| OcrError::Store(format!("写入去重决策失败：{e}")))?;
        decisions.write_all(b"\n")?;
        extracted += 1;
        last_ts = frame.timestamp_ms;
        if extracted % 50 == 0 {
            hooks.emit(ProgressEvent {
                stage: PipelineStage::Extract,
                frames_extracted: extracted,
                frames_kept: collector.buffer().len(),
                message: None,
                decoder: Some(decoder.clone()),
                ..Default::default()
            });
        }
    }

    drop(detect);

    if cancelled {
        let _ = decisions.flush();
        let (_closed, dedup_stats) = engine.finish();
        let diagnostics = ExtractionDiagnostics {
            total_frames: extracted,
            stage1_prefilter_skipped: engine.stage1_prefilter_skipped(),
            det_calls,
            det_elapsed_ms: det_elapsed.as_millis() as u64,
            det_blank_filtered: dedup_stats.det_blank_filtered,
        };
        tracing::info!(
            text_det_dedup,
            sampled_frames = extracted,
            kept_frames = 0usize,
            stage1_prefilter_skipped = diagnostics.stage1_prefilter_skipped,
            det_calls,
            det_elapsed_ms = diagnostics.det_elapsed_ms,
            det_blank_filtered = dedup_stats.det_blank_filtered,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "抽帧去重结束（已取消）"
        );
        return Ok(Extraction {
            frames: Vec::new(),
            frames_extracted: extracted,
            cancelled: true,
            decoder,
            dedup_stats,
            frame_detection_meta,
            frame_features: Vec::new(),
            diagnostics,
            source_roi: actual_source_roi,
        });
    }

    // 非取消路径必须显式回收 FFmpeg 并校验退出码。
    reader.finish()?;
    decisions.flush()?;
    let (closed, dedup_stats) = engine.finish();
    for segment in &closed {
        push_closed_timeline_segment(
            &mut collector,
            segment,
            &mut frame_detection_meta,
            &mut frame_features,
        )?;
    }
    collector.finish(last_ts)?;
    let diagnostics = ExtractionDiagnostics {
        total_frames: extracted,
        stage1_prefilter_skipped: engine.stage1_prefilter_skipped(),
        det_calls,
        det_elapsed_ms: det_elapsed.as_millis() as u64,
        det_blank_filtered: dedup_stats.det_blank_filtered,
    };
    tracing::info!(
        text_det_dedup,
        sampled_frames = extracted,
        kept_frames = collector.buffer().len(),
        stage1_prefilter_skipped = diagnostics.stage1_prefilter_skipped,
        det_calls,
        det_elapsed_ms = diagnostics.det_elapsed_ms,
        det_blank_filtered = dedup_stats.det_blank_filtered,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "抽帧去重结束"
    );
    let mut buffer = collector.into_buffer();
    // 关键帧必须全部落盘后才能写 manifest。
    buffer.flush()?;
    Ok(Extraction {
        frames: buffer.entries(),
        frames_extracted: extracted,
        cancelled: false,
        decoder,
        dedup_stats,
        frame_detection_meta,
        frame_features,
        diagnostics,
        source_roi: actual_source_roi,
    })
}

// ---------------------------------------------------------------------------
// 续跑校验 / 记录重建
// ---------------------------------------------------------------------------

/// 校验清单结构：版本、id 连续、时间区间合法、关键帧文件均存在。
fn validate_manifest_structure(manifest: &Manifest, task_dir: &Path) -> Result<()> {
    if manifest.schema_version != Manifest::SCHEMA_VERSION {
        return Err(OcrError::Store(format!(
            "manifest schema 版本不兼容：{}（期望 {}）",
            manifest.schema_version,
            Manifest::SCHEMA_VERSION
        )));
    }
    for (index, frame) in manifest.frames.iter().enumerate() {
        if frame.id as usize != index + 1 {
            return Err(OcrError::Store(format!(
                "manifest 帧 id 不连续：第 {} 项为 {}",
                index + 1,
                frame.id
            )));
        }
        if frame.end_ms < frame.start_ms {
            return Err(OcrError::Store(format!(
                "manifest 帧 #{} 时间区间非法：{}..{}",
                frame.id, frame.start_ms, frame.end_ms
            )));
        }
        let image = task_dir.join(&frame.image);
        if !image.is_file() {
            return Err(OcrError::Store(format!(
                "关键帧缺失 {}；请删除任务目录后重新抽帧",
                image.display()
            )));
        }
    }
    Ok(())
}

/// 续跑前校验 manifest：版本、id 连续、关键帧文件均存在。
pub fn load_and_validate_manifest(store: &TaskStore, task_dir: &Path) -> Result<Manifest> {
    let manifest = store.load_manifest()?;
    validate_manifest_structure(&manifest, task_dir)?;
    Ok(manifest)
}

/// 校验帧级续跑记录是否属于当前 manifest 与模式：
/// 要求模式一致、items 非空、批内无重复 id、所有 item.id 均属于 manifest 帧集合，
/// 序列在 manifest.frames 中的位置严格递增（允许跳过中间帧），
/// 且 `first_id` / `last_id` 分别等于 items 首尾 id。
fn record_frames_valid_in_manifest(
    record: &BatchRecord,
    frame_positions: &HashMap<u32, usize>,
    mode: crate::types::OcrMode,
) -> bool {
    if record.mode != mode || record.items.is_empty() {
        return false;
    }
    if record.items.first().map(|item| item.id) != Some(record.first_id)
        || record.items.last().map(|item| item.id) != Some(record.last_id)
    {
        return false;
    }
    let mut last_position: Option<usize> = None;
    for item in &record.items {
        let Some(&position) = frame_positions.get(&item.id) else {
            return false;
        };
        if last_position.is_some_and(|previous| position <= previous) {
            return false;
        }
        last_position = Some(position);
    }
    true
}

pub fn record_in_manifest(
    record: &BatchRecord,
    frames: &[FrameEntry],
    batch_size: usize,
    mode: crate::types::OcrMode,
) -> bool {
    if record.mode != mode || record.items.is_empty() || batch_size == 0 {
        return false;
    }
    let Some(chunk) = frames.chunks(batch_size).nth(record.batch_index as usize) else {
        return false;
    };
    if record.first_id != chunk.first().map(|f| f.id).unwrap_or(0)
        || record.last_id != chunk.last().map(|f| f.id).unwrap_or(0)
    {
        return false;
    }
    // 分片 id 集合必须与记录完全一致（数量与集合双重校验）。
    if record.items.len() != chunk.len() {
        return false;
    }
    let expected: HashSet<u32> = chunk.iter().map(|f| f.id).collect();
    let actual: HashSet<u32> = record.items.iter().map(|i| i.id).collect();
    expected == actual
}

/// 帧级续跑恢复结果：按记录落盘顺序重放后的最终有效帧状态。
struct FrameResumeState {
    completed_items: BTreeMap<u32, SubtitleItem>,
    max_valid_batch_index: Option<u32>,
    all_valid_records_classic: bool,
    invalid_batch_indices: Vec<u32>,
}

/// 统一帧级恢复重放：先宽容经典整批记录（`record_in_manifest`），未命中时再走严格的
/// 子集校验 `record_frames_valid_in_manifest`；两类合法记录遵循同一后写覆盖与
/// `[OCR_FAILED]` 失效语义。
fn recover_frame_resume_state(
    frames: &[FrameEntry],
    batch_size: usize,
    mode: crate::types::OcrMode,
    records: &[BatchRecord],
) -> FrameResumeState {
    let frame_positions: HashMap<u32, usize> = frames
        .iter()
        .enumerate()
        .map(|(position, frame)| (frame.id, position))
        .collect();
    let mut state = FrameResumeState {
        completed_items: BTreeMap::new(),
        max_valid_batch_index: None,
        all_valid_records_classic: true,
        invalid_batch_indices: Vec::new(),
    };
    for record in records {
        let classic = record_in_manifest(record, frames, batch_size, mode);
        if !classic && !record_frames_valid_in_manifest(record, &frame_positions, mode) {
            state.invalid_batch_indices.push(record.batch_index);
            continue;
        }
        if !classic {
            state.all_valid_records_classic = false;
        }
        state.max_valid_batch_index = Some(
            state
                .max_valid_batch_index
                .map_or(record.batch_index, |current| {
                    current.max(record.batch_index)
                }),
        );
        if record_has_ocr_failed(record) {
            for item in &record.items {
                state.completed_items.remove(&item.id);
            }
        } else {
            for item in &record.items {
                state.completed_items.insert(item.id, item.clone());
            }
        }
    }
    state
}

/// 判断批次记录中是否包含 `[OCR_FAILED]` 失败占位（续跑时需重新识别该批次）。
pub fn record_has_ocr_failed(record: &BatchRecord) -> bool {
    record
        .items
        .iter()
        .any(|item| item.zh.contains(OCR_FAILED_MARKER) || item.en.contains(OCR_FAILED_MARKER))
}

/// 统计 `results.jsonl` 中可恢复的已完成批次数（按最终生效的帧级完成状态折算）。
///
/// 同时识别经典整批记录与合法帧级子集记录，按落盘顺序重放后以最终 `completed_items`
/// 计算 `ceil(completed_frames / batch_size)`；与核心续跑路径共用同一恢复口径。
pub fn count_resumable_batches(manifest: &Manifest, records: &[BatchRecord]) -> usize {
    let batch_size = manifest.batch_size.max(1) as usize;
    let state = recover_frame_resume_state(&manifest.frames, batch_size, manifest.mode, records);
    let completed = state.completed_items.len();
    if completed == 0 {
        0
    } else {
        completed.div_ceil(batch_size)
    }
}

/// 统计 `results.jsonl` 中有效已完成批次数（旧公开入口，等价于
/// [`count_resumable_batches`]）。
///
/// 保留既有经典整批记录兼容性，同时识别合法帧级子集记录；模式不符/空 items/错位、
/// 越界或 `[OCR_FAILED]` 记录仍按最终有效帧状态排除。
pub fn count_valid_batches(manifest: &Manifest, records: &[BatchRecord]) -> usize {
    count_resumable_batches(manifest, records)
}

/// 由模型输出构造可续跑的一行记录；`items.id` 使用全局帧 id。
#[allow(clippy::too_many_arguments)]
fn batch_record_from_outcome(
    batch_index: u32,
    first_id: u32,
    last_id: u32,
    mode: crate::types::OcrMode,
    chunk: &[FrameEntry],
    segments: &[RecognizedSegment],
    failures: &[FailedRow],
    requests: u32,
) -> BatchRecord {
    let mut by_id: BTreeMap<u32, (String, String)> = BTreeMap::new();
    for seg in segments {
        by_id.insert(seg.global_id, (seg.zh.clone(), seg.en.clone()));
    }
    for failure in failures {
        by_id.insert(
            failure.global_id,
            (OCR_FAILED_MARKER.to_string(), String::new()),
        );
    }
    let items = chunk
        .iter()
        .map(|entry| {
            let (zh, en) = by_id.remove(&entry.id).unwrap_or_default();
            SubtitleItem {
                id: entry.id,
                zh,
                en,
            }
        })
        .collect();
    BatchRecord {
        batch_index,
        first_id,
        last_id,
        mode,
        attempts: requests.max(1),
        items,
    }
}

/// 将帧级完成结果按 `frame.id` 合并后投影为合成记录映射，供既有导出函数按 `item.id` 消费。
fn records_from_completed_items(
    completed_items: &BTreeMap<u32, SubtitleItem>,
    mode: crate::types::OcrMode,
) -> BTreeMap<u32, BatchRecord> {
    completed_items
        .values()
        .enumerate()
        .map(|(offset, item)| {
            let batch_index = offset as u32;
            (
                batch_index,
                BatchRecord {
                    batch_index,
                    first_id: item.id,
                    last_id: item.id,
                    mode,
                    attempts: 1,
                    items: vec![item.clone()],
                },
            )
        })
        .collect()
}

/// 按 manifest 顺序合并记录 → `SegmentWithMeta`，让每条产出字幕携带其关键帧来源元数据。
///
/// 空白 OCR 帧会被丢弃且其元数据不得进入任何后续字幕段；失败占位与普通段保留来源元数据。
fn build_segments_with_meta(
    frames: &[FrameEntry],
    records: &BTreeMap<u32, BatchRecord>,
    metas: &[FrameDetectionMeta],
    report: &mut PipelineReport,
) -> Vec<SegmentWithMeta> {
    let mut texts: BTreeMap<u32, (String, String)> = BTreeMap::new();
    for record in records.values() {
        for item in &record.items {
            texts.insert(item.id, (item.zh.clone(), item.en.clone()));
        }
    }
    let mut segments = Vec::with_capacity(frames.len());
    for (frame_index, frame) in frames.iter().enumerate() {
        let Some((zh, en)) = texts.remove(&frame.id) else {
            continue;
        };
        let meta = metas.get(frame_index).cloned();
        let is_vad_gap_rescue =
            frame.source.as_deref() == Some(vad_gap_rescue::FRAME_SOURCE_VAD_GAP_RESCUE);
        if zh.trim() == OCR_FAILED_MARKER || en.trim() == OCR_FAILED_MARKER {
            report.failed_rows += 1;
            segments.push(SegmentWithMeta {
                segment: Segment {
                    start_ms: frame.start_ms,
                    end_ms: frame.end_ms,
                    zh: OCR_FAILED_MARKER.to_string(),
                    en: String::new(),
                },
                meta,
                is_vad_gap_rescue,
            });
            continue;
        }
        if zh.trim().is_empty() && en.trim().is_empty() {
            continue;
        }
        report.items_parsed += 1;
        segments.push(SegmentWithMeta {
            segment: Segment {
                start_ms: frame.start_ms,
                end_ms: frame.end_ms,
                zh,
                en,
            },
            meta,
            is_vad_gap_rescue,
        });
    }
    segments
}

/// 按 manifest 顺序合并记录 → `Segment`，并统计失败条数。
#[cfg(test)]
fn build_segments(
    frames: &[FrameEntry],
    records: &BTreeMap<u32, BatchRecord>,
    report: &mut PipelineReport,
) -> Vec<Segment> {
    build_segments_with_meta(frames, records, &[], report)
        .into_iter()
        .map(|item| item.segment)
        .collect()
}

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

/// 任务目录：`--resume`/`--task-dir` 优先，否则 `./tasks/<视频名>-<时间戳>`。
pub fn resolve_task_dir(cfg: &RunConfig) -> PathBuf {
    if let Some(dir) = &cfg.resume_dir {
        return dir.clone();
    }
    if let Some(dir) = &cfg.task_dir {
        return dir.clone();
    }
    let stem = cfg
        .input
        .as_ref()
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "task".into());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    PathBuf::from("tasks").join(format!("{stem}-{stamp}"))
}

/// 解析最终 SRT 输出路径：显式 `--output` 优先，其次视频同名 `.srt`，
/// 续跑且未提供输入时回退到任务目录内的 `output.srt`。
fn resolve_output_path(cfg: &RunConfig, task_dir: &Path) -> PathBuf {
    if let Some(path) = cfg.output.clone() {
        return path;
    }
    if let Some(input) = &cfg.input {
        return input.with_extension("srt");
    }
    TaskStore::open(task_dir)
        .ok()
        .and_then(|store| store.load_manifest().ok())
        .map(|manifest| manifest.video.path.with_extension("srt"))
        .unwrap_or_else(|| task_dir.join("output.srt"))
}

pub fn plan_batch_count(frames: &[FrameEntry], batch_size: u32) -> usize {
    if batch_size == 0 {
        return 0;
    }
    frames.len().div_ceil(batch_size as usize)
}

/// 拼图汇总日志行（进入识别前输出）。
fn picture_summary_line(width: u32, rows_per_img: usize, total_batches: usize) -> String {
    format!(
        "拼图：宽 {width}，每张 {rows_per_img} 帧，共 {total_batches} 张，每批 {rows_per_img} 行，共 {total_batches} 批"
    )
}

/// 单批识别完成日志行（`idx` 为 1-based 批号）。
fn batch_completed_line(
    idx: usize,
    total: usize,
    elapsed_ms: u64,
    non_empty_rows: usize,
    tokens: u64,
) -> String {
    format!(
        "ocr 批次 {idx}/{total} 完成，耗时 {elapsed_ms} ms，识别出字幕 {non_empty_rows} 条（{tokens} token）"
    )
}

/// 识别总计日志行。
fn recognition_summary_line(
    non_empty_frames: usize,
    blank_frames: usize,
    failed_batches: usize,
    elapsed_ms: u64,
) -> String {
    format!(
        "ocr 完成：有字幕 {non_empty_frames} 帧，空白 {blank_frames}，解析失败 {failed_batches} 批，总耗时 {elapsed_ms} ms"
    )
}

/// SRT 合并汇总日志行。
fn merge_summary_line(merged_count: usize) -> String {
    format!("merge 完成：相邻相同字幕合并后 {merged_count} 条")
}

/// 统计 manifest 帧中有字幕 / 空白的帧数（失败占位不计入任一侧）。
fn count_recognized_frames(
    frames: &[FrameEntry],
    records: &BTreeMap<u32, BatchRecord>,
) -> (usize, usize) {
    let mut items: BTreeMap<u32, &SubtitleItem> = BTreeMap::new();
    for record in records.values() {
        for item in &record.items {
            items.insert(item.id, item);
        }
    }
    let mut non_empty = 0usize;
    let mut blank = 0usize;
    for frame in frames {
        let Some(item) = items.get(&frame.id) else {
            continue;
        };
        if item.zh.trim() == OCR_FAILED_MARKER || item.en.trim() == OCR_FAILED_MARKER {
            continue;
        }
        if item.is_empty() {
            blank += 1;
        } else {
            non_empty += 1;
        }
    }
    (non_empty, blank)
}

/// 阶段 1 的「预估批次」：仅依据已知参数给出提示，不读取视频。
pub fn estimate_batches(duration_ms: u64, fps: f32, batch_size: u32) -> u64 {
    let frames = (duration_ms as f64 / 1000.0 * fps as f64).ceil() as u64;
    frames.div_ceil(batch_size.max(1) as u64)
}

/// 批量任务宽高比告警（文档 §1：偏差 > 5% 告警，不强制像素一致）。
#[derive(Debug, Clone, PartialEq)]
pub struct AspectWarning {
    pub path: PathBuf,
    pub deviation_percent: f64,
}

/// 对比一组视频与基准视频的宽高比，返回超过 5% 的告警项。
pub fn check_aspect_ratios(reference: &VideoMeta, batch: &[VideoMeta]) -> Vec<AspectWarning> {
    batch
        .iter()
        .filter_map(|meta| {
            let deviation = aspect_deviation_percent(reference, meta);
            (deviation > ASPECT_WARN_PERCENT).then(|| AspectWarning {
                path: meta.path.clone(),
                deviation_percent: deviation,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DedupMode, Encoding, ExportMode, OcrMode, Roi};

    fn frame(id: u32) -> FrameEntry {
        FrameEntry {
            id,
            start_ms: id as u64 * 1000,
            end_ms: id as u64 * 1000 + 900,
            image: format!("frames/{id:06}.jpg").into(),
            source: None,
        }
    }

    fn record(batch: u32, first: u32, last: u32, zh: &str) -> BatchRecord {
        BatchRecord {
            batch_index: batch,
            first_id: first,
            last_id: last,
            mode: OcrMode::Bilingual,
            attempts: 1,
            items: (first..=last)
                .map(|id| SubtitleItem {
                    id,
                    zh: format!("{zh}{id}"),
                    en: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn batch_count_matches_chunks() {
        let frames: Vec<FrameEntry> = (1..=40).map(frame).collect();
        assert_eq!(plan_batch_count(&frames, 18), 3);
        assert_eq!(plan_batch_count(&[], 18), 0);
        assert_eq!(estimate_batches(60_000, 2.0, 18), 7);
    }

    #[test]
    fn structured_statistics_log_lines_match_required_format() {
        assert_eq!(
            picture_summary_line(1024, 18, 3),
            "拼图：宽 1024，每张 18 帧，共 3 张，每批 18 行，共 3 批"
        );
        assert_eq!(
            batch_completed_line(1, 3, 1234, 5, 678),
            "ocr 批次 1/3 完成，耗时 1234 ms，识别出字幕 5 条（678 token）"
        );
        assert_eq!(
            recognition_summary_line(40, 2, 1, 5000),
            "ocr 完成：有字幕 40 帧，空白 2，解析失败 1 批，总耗时 5000 ms"
        );
        assert_eq!(
            merge_summary_line(12),
            "merge 完成：相邻相同字幕合并后 12 条"
        );
    }

    #[test]
    fn region_pipeline_report_defaults_and_kind_labels() {
        let default_kind = RegionKind::default();
        assert_eq!(default_kind, RegionKind::Box);
        assert_eq!(RegionKind::Box.as_str(), "box");
        assert_eq!(RegionKind::Anchor.as_str(), "anchor");
        let report = RegionPipelineReport::default();
        assert_eq!(report.slot, 0);
        assert_eq!(report.kind, RegionKind::Box);
        assert_eq!(report.det_frames, 0);
        assert_eq!(report.blank_frames_filtered, 0);
        assert_eq!(report.cloud_keyframes, 0);
        assert_eq!(report.cloud_batches, 0);
        assert_eq!(report.segments_exported, 0);
    }

    fn test_api() -> crate::config::ApiConfig {
        crate::config::ApiConfig {
            base_url: "https://example.com/v1".into(),
            api_key: "test-key".into(),
            model: "mock-vl".into(),
            ..Default::default()
        }
    }

    // ---- Phase 3-A2 纯单测：VAD 窗口 / 锚点双轨 / 时间轴收口 ----

    fn solid_rgb(width: u32, height: u32, value: u8) -> Vec<u8> {
        vec![value; (width as usize) * (height as usize) * 3]
    }

    fn gradient_rgb(width: u32, height: u32) -> Vec<u8> {
        let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
        for y in 0..height {
            for x in 0..width {
                rgb.push(((x * 7 + y * 11) % 256) as u8);
                rgb.push(((x * 13 + y * 5 + 40) % 256) as u8);
                rgb.push(((x * 3 + y * 17 + 90) % 256) as u8);
            }
        }
        rgb
    }

    /// 生成单个模拟稀疏汉字笔画（48×48 外框内双横 + 双竖共 188 px，灰差可控）。
    /// `bar_x`/`bar_y` 控制双竖/双横的偏移，用于构造不同笔画形态。
    fn sparse_glyph_pattern_rgb(
        width: u32,
        height: u32,
        origin_x: u32,
        origin_y: u32,
        bg: u8,
        fg: u8,
        bars: (u32, u32),
    ) -> Vec<u8> {
        let (bar_x, bar_y) = bars;
        let mut rgb = solid_rgb(width, height, bg);
        let set = |rgb: &mut [u8], x: u32, y: u32| {
            if x < width && y < height {
                let idx = (y as usize * width as usize + x as usize) * 3;
                rgb[idx] = fg;
                rgb[idx + 1] = fg;
                rgb[idx + 2] = fg;
            }
        };
        for x in origin_x..(origin_x + 48).min(width) {
            set(&mut rgb, x, origin_y + bar_y);
            set(&mut rgb, x, origin_y + bar_y + 1);
        }
        for y in origin_y..(origin_y + 48).min(height) {
            set(&mut rgb, origin_x + bar_x, y);
            set(&mut rgb, origin_x + bar_x + 1, y);
        }
        rgb
    }

    fn sparse_glyph_rgb(
        width: u32,
        height: u32,
        origin_x: u32,
        origin_y: u32,
        bg: u8,
        fg: u8,
    ) -> Vec<u8> {
        sparse_glyph_pattern_rgb(width, height, origin_x, origin_y, bg, fg, (20, 4))
    }

    fn fill_gray_rect_rgb(
        rgb: &mut [u8],
        width: u32,
        height: u32,
        rect: (u32, u32, u32, u32),
        value: u8,
    ) {
        let (x, y, rect_w, rect_h) = rect;
        for py in y..(y + rect_h).min(height) {
            for px in x..(x + rect_w).min(width) {
                let idx = (py as usize * width as usize + px as usize) * 3;
                rgb[idx] = value;
                rgb[idx + 1] = value;
                rgb[idx + 2] = value;
            }
        }
    }

    fn test_anchor() -> SubtitleAnchorLine {
        SubtitleAnchorLine {
            id: 1,
            cx: 0.5,
            cy: 0.5,
            height: 0.1,
            language: None,
            dedup_expand_x: 0.0,
            dedup_expand_y: 0.0,
            vlm_safe_roi: None,
        }
    }

    fn test_band(anchor: &SubtitleAnchorLine) -> Roi {
        anchor
            .to_horizontal_band_roi(ANCHOR_BAND_VERTICAL_PADDING)
            .expect("行带 ROI")
    }

    fn anchor_params(
        anchor: &SubtitleAnchorLine,
        band_roi: Roi,
        pixel_diff_thresh: u8,
        min_duration_ms: u64,
        end_time_mode: EndTimeMode,
        video_duration_ms: u64,
    ) -> ExtractEngineParams {
        ExtractEngineParams {
            mode: ExtractMode::Anchor {
                anchor: anchor.clone(),
                band_roi,
                source_roi: band_roi,
            },
            pixel_diff_thresh,
            min_duration_ms,
            end_time_mode,
            video_duration_ms,
            tail_ms: 500,
            text_det_dedup: true,
        }
    }

    #[test]
    fn anchor_ocr_source_geometry() {
        // 反例 ①：安全区/候选框垂直包络超出窄带时，最终 OCR 裁剪必须同时保留 y=0.34 与 y=0.66 标记。
        let mut anchor = test_anchor();
        anchor.vlm_safe_roi = Some(Roi::new(0.2, 0.32, 0.6, 0.36));
        let band = test_band(&anchor);
        let source_planned = anchor_source_roi(&anchor, band).expect("源裁剪范围");
        assert!(f64::from(source_planned.y) <= 0.29 + 1e-4);
        assert!(f64::from(source_planned.y) + f64::from(source_planned.h) >= 0.71 - 1e-4);

        let plain = test_anchor();
        let plain_band = test_band(&plain);
        let plain_source = anchor_source_roi(&plain, plain_band).expect("纯垂直包络");
        let half = plain.height * (1.95 + 0.15);
        assert!(f64::from(plain_source.y) <= plain.cy - half + 1e-4);
        assert!(f64::from(plain_source.y) + f64::from(plain_source.h) >= plain.cy + half - 1e-4);

        let (full_w, full_h) = (80u32, 100u32);
        let spec = FramePipeSpec::from_roi("dummy.mp4", &source_planned, full_w, full_h, 2.0)
            .expect("抽帧规格");
        let source_roi = source_roi_from_crop(spec.crop, full_w, full_h);
        let (sw, sh) = (spec.crop.2, spec.crop.3);
        let marker_top = [255u8, 0, 0];
        let marker_bottom = [0u8, 0, 255];
        let background = [10u8, 20, 30];
        let mut rgb = vec![0u8; (sw as usize) * (sh as usize) * 3];
        for pixel in rgb.chunks_exact_mut(3) {
            pixel.copy_from_slice(&background);
        }
        let set_full_row = |rgb: &mut [u8], full_y: u32, color: [u8; 3]| {
            for delta in -1i64..=1 {
                let full_row = full_y as i64 + delta;
                let local_y = full_row - spec.crop.1 as i64;
                if local_y < 0 || local_y >= sh as i64 {
                    continue;
                }
                let base = local_y as usize * sw as usize * 3;
                for x in 0..sw as usize {
                    let start = base + x * 3;
                    rgb[start..start + 3].copy_from_slice(&color);
                }
            }
        };
        set_full_row(&mut rgb, 34, marker_top);
        set_full_row(&mut rgb, 66, marker_bottom);

        let full_box = TextBox::new(0.3, 0.45, 0.4, 0.1, 0.95);
        let detect_box = TextBox::new(
            (full_box.x - source_roi.x) / source_roi.w,
            (full_box.y - source_roi.y) / source_roi.h,
            full_box.w / source_roi.w,
            full_box.h / source_roi.h,
            full_box.confidence,
        );
        let mut params = anchor_params(&anchor, band, 0, 0, EndTimeMode::NextFrame, 10_000);
        if let ExtractMode::Anchor { source_roi: sr, .. } = &mut params.mode {
            *sr = source_roi;
        }
        let mut engine = ExtractEngine::new(params, DedupConfig::default());
        let first = engine
            .process_frame(0, &rgb, sw, sh, |_: &[u8], _: u32, _: u32| {
                Ok(vec![detect_box])
            })
            .expect("处理首帧");
        assert_eq!(first.verdict, FrameVerdict::NewSegment);
        let (closed, _) = engine.finish();
        assert_eq!(closed.len(), 1);
        let seg = &closed[0];
        let mut has_top = false;
        let mut has_bottom = false;
        for pixel in seg.rgb.chunks_exact(3) {
            if pixel == marker_top {
                has_top = true;
            } else if pixel == marker_bottom {
                has_bottom = true;
            }
        }
        assert!(has_top, "最终裁剪应保留 y=0.34 标记像素");
        assert!(has_bottom, "最终裁剪应保留 y=0.66 标记像素");

        // 反例 ②：框映射必须使用实际像素裁剪原点，而不是名义 band 顶边。
        let crop_spec =
            FramePipeSpec::from_roi("dummy.mp4", &source_planned, 64, 18, 2.0).expect("抽帧规格");
        let actual_source = source_roi_from_crop(crop_spec.crop, 64, 18);
        let mapped =
            map_band_boxes_to_full_frame(&[TextBox::new(0.0, 0.0, 1.0, 1.0, 0.9)], actual_source);
        let expected_top = crop_spec.crop.1 as f32 / 18.0;
        assert!(
            (mapped[0].y - expected_top).abs() < 1e-5,
            "映射应使用实际裁剪原点：{} != {}",
            mapped[0].y,
            expected_top
        );
    }

    #[test]
    fn anchor_detector_mode_transition() {
        let anchor = test_anchor();
        let band = test_band(&anchor);
        let (w, h) = (64u32, 16u32);
        let rgb = gradient_rgb(w, h);
        let box_in_band = TextBox::new(0.3, 0.3, 0.4, 0.4, 0.95);

        // 反例 ①：Err/Ok/Ok 不得把像素模式首段误切掉。
        let mut engine = ExtractEngine::new(
            anchor_params(&anchor, band, 0, 150, EndTimeMode::LastFrame, 10_000),
            DedupConfig::default(),
        );
        let mut closed = Vec::new();
        for (index, should_fail) in [true, false, false].into_iter().enumerate() {
            let outcome = engine
                .process_frame(
                    index as u64 * 100,
                    &rgb,
                    w,
                    h,
                    |_: &[u8], _: u32, _: u32| {
                        if should_fail {
                            Err(OcrError::Media("det fail".into()))
                        } else {
                            Ok(vec![box_in_band])
                        }
                    },
                )
                .expect("处理帧");
            closed.extend(outcome.closed);
        }
        let (tail, _) = engine.finish();
        closed.extend(tail);
        assert_eq!(closed.len(), 1, "Err/Ok/Ok 应保持同一段：{closed:?}");
        assert_eq!((closed[0].start_ms, closed[0].end_ms), (0, 200));

        // 反例 ②：连续三次失败后稳定转像素模式，第四帧不得调用检测器。
        let mut calls = 0usize;
        let mut pixel_engine = ExtractEngine::new(
            anchor_params(&anchor, band, 0, 0, EndTimeMode::NextFrame, 10_000),
            DedupConfig::default(),
        );
        let mut pixel_closed = Vec::new();
        for index in 0..4u64 {
            let outcome = pixel_engine
                .process_frame(index * 100, &rgb, w, h, |_: &[u8], _: u32, _: u32| {
                    calls += 1;
                    Err(OcrError::Media("det fail".into()))
                })
                .expect("失败帧");
            pixel_closed.extend(outcome.closed);
        }
        assert_eq!(calls, 3, "第三次失败后应降级，第四帧不得再调用检测器");
        let blank = solid_rgb(w, h, 0);
        let outcome = pixel_engine
            .process_frame(400, &blank, w, h, |_: &[u8], _: u32, _: u32| {
                calls += 1;
                Ok(vec![box_in_band])
            })
            .expect("空白收口帧");
        pixel_closed.extend(outcome.closed);
        assert_eq!(calls, 3, "像素模式空白帧也不得调用检测器");
        let (tail, _) = pixel_engine.finish();
        pixel_closed.extend(tail);
        assert_eq!(pixel_closed.len(), 1, "真实空白应正常收口原段");
        assert_eq!((pixel_closed[0].start_ms, pixel_closed[0].end_ms), (0, 400));
    }

    #[test]
    fn anchor_prefilter_rechecks_onset() {
        let anchor = test_anchor();
        let band = test_band(&anchor);
        let (w, h) = (64u32, 16u32);
        let box_in_band = TextBox::new(0.3, 0.3, 0.4, 0.4, 0.95);

        // 反例 ①：慢渐入达到检测阈值后必须在有限帧内开段。
        let mut engine = ExtractEngine::new(
            anchor_params(&anchor, band, 25, 0, EndTimeMode::LastFrame, 10_000),
            DedupConfig::default(),
        );
        let mut opened = false;
        for (index, brightness) in [40u8, 50, 60, 70, 80, 90, 90, 90, 90, 90, 90]
            .into_iter()
            .enumerate()
        {
            let rgb = solid_rgb(w, h, brightness);
            let outcome = engine
                .process_frame(
                    index as u64 * 100,
                    &rgb,
                    w,
                    h,
                    |_: &[u8], _: u32, _: u32| {
                        if brightness >= 90 {
                            Ok(vec![box_in_band])
                        } else {
                            Ok(Vec::new())
                        }
                    },
                )
                .expect("渐入帧");
            if outcome.verdict == FrameVerdict::NewSegment {
                opened = true;
            }
        }
        assert!(opened, "慢渐入在亮度 90 时必须能重新触发检测并开段");
    }

    #[test]
    fn free_prefilter_captures_two_frame_sparse_single_chars_at_2fps() {
        let (w, h) = (1920u32, 160u32);
        let bg = solid_rgb(w, h, 20);
        let hmm_origin = (152u32, 56u32);
        let ai_origin = (700u32, 56u32);
        let hmm = sparse_glyph_rgb(w, h, hmm_origin.0, hmm_origin.1, 20, 170);
        let ai = sparse_glyph_rgb(w, h, ai_origin.0, ai_origin.1, 20, 170);
        let box_for = |(ox, oy): (u32, u32)| {
            TextBox::new(
                ox as f32 / w as f32,
                oy as f32 / h as f32,
                48.0 / w as f32,
                48.0 / h as f32,
                0.95,
            )
        };
        let hmm_box = box_for(hmm_origin);
        let ai_box = box_for(ai_origin);

        let mut frames: Vec<(u64, Vec<u8>, Vec<TextBox>)> = Vec::new();
        for i in 0..3u64 {
            frames.push((i * 500, bg.clone(), Vec::new()));
        }
        for i in 0..2u64 {
            frames.push(((3 + i) * 500, hmm.clone(), vec![hmm_box]));
        }
        for i in 0..3u64 {
            frames.push(((5 + i) * 500, bg.clone(), Vec::new()));
        }
        for i in 0..2u64 {
            frames.push(((8 + i) * 500, ai.clone(), vec![ai_box]));
        }
        for i in 0..3u64 {
            frames.push(((10 + i) * 500, bg.clone(), Vec::new()));
        }

        let params = ExtractEngineParams {
            mode: ExtractMode::Free,
            pixel_diff_thresh: 25,
            min_duration_ms: 0,
            end_time_mode: EndTimeMode::NextFrame,
            video_duration_ms: 10_000,
            tail_ms: 500,
            text_det_dedup: true,
        };
        let mut engine = ExtractEngine::new(params, DedupConfig::default());
        let mut closed = Vec::new();
        for (ts, rgb, boxes) in &frames {
            let outcome = engine
                .process_frame(
                    *ts,
                    rgb,
                    w,
                    h,
                    |_: &[u8], _: u32, _: u32| Ok(boxes.to_vec()),
                )
                .expect("处理 1080p 2fps 稀疏单字帧");
            closed.extend(outcome.closed);
        }
        let (tail, _) = engine.finish();
        closed.extend(tail);
        let ranges: Vec<(u64, u64)> = closed
            .iter()
            .map(|seg| (seg.start_ms, seg.end_ms))
            .collect();
        assert_eq!(
            ranges,
            vec![(1500, 2500), (4000, 5000)],
            "两条独立单字字幕段（各占 2 帧）都应被完整检出，实际 {ranges:?}"
        );
    }

    type SegmentRanges = Vec<(u64, u64)>;

    fn run_low_contrast_lifecycle(
        anchor_mode: bool,
        with_second_glyph: bool,
    ) -> (SegmentRanges, SegmentRanges) {
        let (w, h) = (1920u32, 160u32);
        let bg = solid_rgb(w, h, 100);
        let glyph1 = sparse_glyph_pattern_rgb(w, h, 152, 56, 100, 105, (20, 4));
        let glyph2 = sparse_glyph_pattern_rgb(w, h, 152, 56, 100, 105, (10, 20));
        let glyph_box = TextBox::new(
            152.0 / w as f32,
            56.0 / h as f32,
            48.0 / w as f32,
            48.0 / h as f32,
            0.95,
        );
        let mut frames: Vec<(u64, Vec<u8>, Vec<TextBox>)> = vec![
            (0, bg.clone(), Vec::new()),
            (500, glyph1.clone(), vec![glyph_box]),
            (1000, glyph1, vec![glyph_box]),
            (1500, bg.clone(), Vec::new()),
            (2000, bg.clone(), Vec::new()),
            (2500, bg.clone(), Vec::new()),
        ];
        if with_second_glyph {
            frames.extend([
                (3000, glyph2.clone(), vec![glyph_box]),
                (3500, glyph2, vec![glyph_box]),
                (4000, bg.clone(), Vec::new()),
                (4500, bg, Vec::new()),
            ]);
        }

        let params = if anchor_mode {
            let mut anchor = test_anchor();
            anchor.cx = 176.0 / w as f64;
            anchor.cy = 0.5;
            anchor.height = 0.3;
            let band = Roi::new(0.0, 0.0, 1.0, 1.0);
            ExtractEngineParams {
                mode: ExtractMode::Anchor {
                    anchor,
                    band_roi: band,
                    source_roi: band,
                },
                pixel_diff_thresh: 25,
                min_duration_ms: 0,
                end_time_mode: EndTimeMode::NextFrame,
                video_duration_ms: 10_000,
                tail_ms: 500,
                text_det_dedup: true,
            }
        } else {
            ExtractEngineParams {
                mode: ExtractMode::Free,
                pixel_diff_thresh: 25,
                min_duration_ms: 0,
                end_time_mode: EndTimeMode::NextFrame,
                video_duration_ms: 10_000,
                tail_ms: 500,
                text_det_dedup: true,
            }
        };
        let mut engine = ExtractEngine::new(params, DedupConfig::default());
        let mut closed = Vec::new();
        for (ts, rgb, boxes) in &frames {
            let outcome = engine
                .process_frame(
                    *ts,
                    rgb,
                    w,
                    h,
                    |_: &[u8], _: u32, _: u32| Ok(boxes.to_vec()),
                )
                .expect("处理低对比单字生命周期帧");
            closed.extend(outcome.closed);
        }
        let ranges = |segments: &[TimelineSegment]| -> SegmentRanges {
            segments
                .iter()
                .map(|seg| (seg.start_ms, seg.end_ms))
                .collect()
        };
        let before_finish = ranges(&closed);
        let (tail, _) = engine.finish();
        closed.extend(tail);
        (before_finish, ranges(&closed))
    }

    fn assert_low_contrast_lifecycle(anchor_mode: bool) {
        let (before_finish, final_ranges) = run_low_contrast_lifecycle(anchor_mode, false);
        assert_eq!(
            before_finish,
            vec![(1000, 1500)],
            "低对比单字恢复空白首帧应在 finish() 之前收出 [(1000, 1500)]"
        );
        assert_eq!(
            final_ranges,
            vec![(1000, 1500)],
            "finish() 不得吐出被持续空白延长的尾段"
        );

        let (before_full, final_full) = run_low_contrast_lifecycle(anchor_mode, true);
        assert_eq!(
            final_full.len(),
            2,
            "两个低对比单字应形成恰两条独立段，实际 {final_full:?}"
        );
        assert_eq!(
            final_full[0],
            (1000, 1500),
            "第一段不得被后续空白或第二单字延长/合并，实际 {final_full:?}"
        );
        assert!(
            final_full[1].0 >= 3000 && final_full[1].1 <= 4000 && final_full[1].0 < final_full[1].1,
            "第二段应独立收口于第二单字区间，实际 {final_full:?}"
        );
        assert_eq!(
            before_full, final_full,
            "两条低对比单字段均应在 finish() 前收口"
        );
    }

    #[test]
    fn free_prefilter_recheck_captures_low_contrast_two_frame_glyph_at_2fps() {
        let (w, h) = (1920u32, 160u32);
        let bg = solid_rgb(w, h, 100);
        let glyph = sparse_glyph_rgb(w, h, 152, 56, 100, 105);
        let glyph_box = TextBox::new(
            152.0 / w as f32,
            56.0 / h as f32,
            48.0 / w as f32,
            48.0 / h as f32,
            0.95,
        );
        let params = ExtractEngineParams {
            mode: ExtractMode::Free,
            pixel_diff_thresh: 25,
            min_duration_ms: 0,
            end_time_mode: EndTimeMode::NextFrame,
            video_duration_ms: 10_000,
            tail_ms: 500,
            text_det_dedup: true,
        };
        let mut engine = ExtractEngine::new(params, DedupConfig::default());
        let mut detect_calls = 0usize;
        let mut closed = Vec::new();
        // 首帧空白触发检测后重置跳过计数；随后低对比单字仅占 2 帧（500ms、1000ms），
        // 1500ms 恢复空白必须立刻走真实收段路径。
        let frames = [
            (0u64, bg.clone(), Vec::new()),
            (500, glyph.clone(), vec![glyph_box]),
            (1000, glyph, vec![glyph_box]),
            (1500, bg, Vec::new()),
        ];
        for (ts, rgb, boxes) in &frames {
            let outcome = engine
                .process_frame(*ts, rgb, w, h, |_: &[u8], _: u32, _: u32| {
                    detect_calls += 1;
                    Ok(boxes.to_vec())
                })
                .expect("处理低对比孤立单字帧");
            closed.extend(outcome.closed);
        }
        assert_eq!(
            detect_calls, 3,
            "首帧空白检测 1 次；低对比单字第 2 帧强制复检 1 次；恢复空白首帧立即复检 1 次"
        );
        let ranges: Vec<(u64, u64)> = closed
            .iter()
            .map(|seg| (seg.start_ms, seg.end_ms))
            .collect();
        assert_eq!(
            ranges,
            vec![(1000, 1500)],
            "极低对比度单字在 finish() 前就必须正常收段"
        );
        let (tail, _) = engine.finish();
        assert!(tail.is_empty(), "收段后 finish() 不得再吐尾段");
    }

    #[test]
    fn free_low_contrast_lifecycle_closes_and_isolates_second_glyph() {
        assert_low_contrast_lifecycle(false);
    }

    #[test]
    fn anchor_low_contrast_lifecycle_closes_and_isolates_second_glyph() {
        assert_low_contrast_lifecycle(true);
    }

    #[test]
    fn free_clear_glyph_keeps_fast_path_and_fade_to_low_contrast_closes_on_blank() {
        let (w, h) = (1920u32, 160u32);
        let bg = solid_rgb(w, h, 100);
        let clear = sparse_glyph_rgb(w, h, 152, 56, 100, 180);
        let faint = sparse_glyph_rgb(w, h, 152, 56, 100, 105);
        let glyph_box = TextBox::new(
            152.0 / w as f32,
            56.0 / h as f32,
            48.0 / w as f32,
            48.0 / h as f32,
            0.95,
        );
        let make_params = || ExtractEngineParams {
            mode: ExtractMode::Free,
            pixel_diff_thresh: 25,
            min_duration_ms: 0,
            end_time_mode: EndTimeMode::NextFrame,
            video_duration_ms: 10_000,
            tail_ms: 500,
            text_det_dedup: true,
        };

        // 高对比清晰字幕连续静止：应稳定复用快速路径，仅首帧进入检测。
        let mut static_engine = ExtractEngine::new(make_params(), DedupConfig::default());
        let mut calls = 0usize;
        for ts in [0u64, 500, 1000] {
            static_engine
                .process_frame(ts, &clear, w, h, |_: &[u8], _: u32, _: u32| {
                    calls += 1;
                    Ok(vec![glyph_box])
                })
                .expect("静态清晰字幕帧");
        }
        assert_eq!(calls, 1, "高对比静止字幕应保持快速跳过路径");

        // 清晰大字切到极淡单字后恢复空白：像素预筛未达阈值也必须立即复检收段。
        let mut engine = ExtractEngine::new(make_params(), DedupConfig::default());
        let mut closed = Vec::new();
        for (ts, rgb, boxes) in [
            (0u64, clear, vec![glyph_box]),
            (500, faint, vec![glyph_box]),
            (1000, bg, Vec::new()),
        ] {
            let outcome = engine
                .process_frame(
                    ts,
                    &rgb,
                    w,
                    h,
                    |_: &[u8], _: u32, _: u32| Ok(boxes.to_vec()),
                )
                .expect("清晰到淡字再空白帧");
            closed.extend(outcome.closed);
        }
        assert!(
            closed.iter().any(|seg| seg.end_ms == 1000),
            "恢复空白首帧必须立即收段，实际 {:?}",
            closed
                .iter()
                .map(|seg| (seg.start_ms, seg.end_ms))
                .collect::<Vec<_>>()
        );
        let (tail, _) = engine.finish();
        assert!(tail.is_empty(), "已收段后 finish() 不得再吐尾段");
    }

    fn run_low_contrast_static_bright_spot_lifecycle(
        anchor_mode: bool,
    ) -> (usize, SegmentRanges, SegmentRanges) {
        let (w, h) = (1920u32, 160u32);
        let bg = solid_rgb(w, h, 100);
        let mut clear = sparse_glyph_rgb(w, h, 152, 56, 100, 180);
        let mut faint = sparse_glyph_rgb(w, h, 152, 56, 100, 105);
        let mut blank = bg;
        // 静态亮斑位于字框内且不与笔画重叠，三帧完全不变。
        for frame in [&mut clear, &mut faint, &mut blank] {
            fill_gray_rect_rgb(frame, w, h, (156, 70, 6, 6), 180);
        }
        let glyph_box = TextBox::new(
            152.0 / w as f32,
            56.0 / h as f32,
            48.0 / w as f32,
            48.0 / h as f32,
            0.95,
        );
        let params = if anchor_mode {
            let mut anchor = test_anchor();
            anchor.cx = 176.0 / w as f64;
            anchor.cy = 0.5;
            anchor.height = 0.3;
            ExtractEngineParams {
                mode: ExtractMode::Anchor {
                    anchor,
                    band_roi: Roi::new(0.0, 0.25, 1.0, 0.5),
                    source_roi: Roi::new(0.0, 0.0, 1.0, 1.0),
                },
                pixel_diff_thresh: 25,
                min_duration_ms: 0,
                end_time_mode: EndTimeMode::NextFrame,
                video_duration_ms: 10_000,
                tail_ms: 500,
                text_det_dedup: true,
            }
        } else {
            ExtractEngineParams {
                mode: ExtractMode::Free,
                pixel_diff_thresh: 25,
                min_duration_ms: 0,
                end_time_mode: EndTimeMode::NextFrame,
                video_duration_ms: 10_000,
                tail_ms: 500,
                text_det_dedup: true,
            }
        };
        let mut engine = ExtractEngine::new(params, DedupConfig::default());
        let mut detect_calls = 0usize;
        let mut closed = Vec::new();
        for (ts, rgb) in [(0u64, clear), (500, faint), (1000, blank)] {
            let outcome = engine
                .process_frame(ts, &rgb, w, h, |_: &[u8], _: u32, _: u32| {
                    detect_calls += 1;
                    if detect_calls <= 2 {
                        Ok(vec![glyph_box])
                    } else {
                        Ok(Vec::new())
                    }
                })
                .expect("处理静态亮斑遮蔽淡字生命周期帧");
            closed.extend(outcome.closed);
        }
        let ranges = |segments: &[TimelineSegment]| -> SegmentRanges {
            segments
                .iter()
                .map(|seg| (seg.start_ms, seg.end_ms))
                .collect()
        };
        let before_finish = ranges(&closed);
        let (tail, _) = engine.finish();
        closed.extend(tail);
        (detect_calls, before_finish, ranges(&closed))
    }

    #[test]
    fn free_low_contrast_static_bright_spot_still_closes_on_blank() {
        let (detect_calls, before_finish, final_ranges) =
            run_low_contrast_static_bright_spot_lifecycle(false);
        assert_eq!(
            detect_calls, 3,
            "1000ms 恢复无笔画帧时即使有静态亮斑也必须当帧进入检测"
        );
        assert_eq!(
            before_finish.last().map(|&(_, end)| end),
            Some(1000),
            "1000ms 检测到空框后应立即收段，实际 {before_finish:?}"
        );
        assert!(
            before_finish
                .iter()
                .all(|&(start, end)| start < end && end <= 1000),
            "finish() 前所有已收段都不得越过 1000ms：{before_finish:?}"
        );
        assert_eq!(
            final_ranges, before_finish,
            "finish() 不得再吐尾段，实际 {final_ranges:?}"
        );
    }

    #[test]
    fn anchor_low_contrast_static_bright_spot_still_closes_on_blank() {
        let (detect_calls, before_finish, final_ranges) =
            run_low_contrast_static_bright_spot_lifecycle(true);
        assert_eq!(
            detect_calls, 3,
            "非恒等行带下 1000ms 静态亮斑帧也必须当帧进入检测"
        );
        assert_eq!(
            before_finish.last().map(|&(_, end)| end),
            Some(1000),
            "1000ms 检测到空框后应立即收段，实际 {before_finish:?}"
        );
        assert!(
            before_finish
                .iter()
                .all(|&(start, end)| start < end && end <= 1000),
            "finish() 前所有已收段都不得越过 1000ms：{before_finish:?}"
        );
        assert_eq!(
            final_ranges, before_finish,
            "finish() 不得再吐尾段，实际 {final_ranges:?}"
        );
    }

    #[test]
    fn free_low_contrast_rank_stat_regression_closes_small_block_on_blank() {
        let (w, h) = (64u32, 8u32);
        let bg = solid_rgb(w, h, 0);
        let mut glyph = bg.clone();
        // 4×4 白色块完全落在首个 16×8 区域内。
        fill_gray_rect_rgb(&mut glyph, w, h, (4, 2, 4, 4), 255);
        let glyph_gray = GrayFrame::from_rgb24(&glyph, w, h).expect("构造白色块灰度图");
        let bg_gray = GrayFrame::from_rgb24(&bg, w, h).expect("构造纯黑灰度图");
        assert!(
            frame_local_pixel_diff(&glyph_gray, &bg_gray) < 25,
            "64×8 夹具的主预筛局部差值应低于阈值 25"
        );

        let make_params = || ExtractEngineParams {
            mode: ExtractMode::Free,
            pixel_diff_thresh: 25,
            min_duration_ms: 0,
            end_time_mode: EndTimeMode::NextFrame,
            video_duration_ms: 10_000,
            tail_ms: 500,
            text_det_dedup: true,
        };

        let covering_box = TextBox::new(0.0, 0.0, 0.5, 1.0, 0.95);
        let out_of_bounds_box = TextBox::new(1.1, 0.0, 0.1, 1.0, 0.95);
        let zero_width_box = TextBox::new(0.1, 0.0, 0.0, 1.0, 0.95);

        for (label, first_box) in [
            ("有效覆盖框", covering_box),
            ("越界无效框", out_of_bounds_box),
            ("零宽无效框", zero_width_box),
        ] {
            let mut engine = ExtractEngine::new(make_params(), DedupConfig::default());
            let mut detect_calls = 0usize;
            let mut closed = engine
                .process_frame(0, &glyph, w, h, |_: &[u8], _: u32, _: u32| {
                    detect_calls += 1;
                    Ok(vec![first_box])
                })
                .expect("处理 64×8 白色块首帧")
                .closed;
            let outcome = engine
                .process_frame(500, &bg, w, h, |_: &[u8], _: u32, _: u32| {
                    detect_calls += 1;
                    Ok(Vec::new())
                })
                .expect("处理 64×8 白色块消失帧");
            closed.extend(outcome.closed);
            assert_eq!(
                detect_calls, 2,
                "[{label}] 白色块消失帧虽未过顺序统计量门槛，仍必须进入检测确认空框"
            );
            let ranges: SegmentRanges = closed
                .iter()
                .map(|seg| (seg.start_ms, seg.end_ms))
                .collect();
            assert_eq!(
                ranges,
                vec![(0, 500)],
                "[{label}] 64×8 场景 500ms 当帧应收出 [(0, 500)]"
            );
            let (tail, _) = engine.finish();
            assert!(tail.is_empty(), "[{label}] 收段后 finish() 不得再吐尾段");
        }

        // 坏框与有效框混合且画面静止时，仍应按有效框判定并保留快速路径。
        let mut mixed_engine = ExtractEngine::new(make_params(), DedupConfig::default());
        let mut mixed_detect_calls = 0usize;
        let first = mixed_engine
            .process_frame(0, &glyph, w, h, |_: &[u8], _: u32, _: u32| {
                mixed_detect_calls += 1;
                Ok(vec![
                    out_of_bounds_box,
                    zero_width_box,
                    TextBox::new(f32::NAN, 0.0, 0.1, 0.1, 0.95),
                    covering_box,
                ])
            })
            .expect("处理混合框首帧");
        let second = mixed_engine
            .process_frame(500, &glyph, w, h, |_: &[u8], _: u32, _: u32| {
                mixed_detect_calls += 1;
                Ok(vec![covering_box])
            })
            .expect("处理混合框静止第二帧");
        assert_eq!(first.verdict, FrameVerdict::NewSegment);
        assert_eq!(second.verdict, FrameVerdict::Duplicate);
        assert_eq!(
            mixed_detect_calls, 1,
            "坏框与有效框混合且画面静止时仍必须走快速路径跳过检测"
        );
    }

    #[test]
    fn free_static_subtitle_fast_path_survives_drift_and_isolated_hot_pixels() {
        let (w, h) = (1920u32, 160u32);
        let clear = sparse_glyph_rgb(w, h, 152, 56, 100, 180);
        let drifted: Vec<u8> = clear.iter().map(|v| v.saturating_add(12)).collect();
        let mut hot = clear.clone();
        for (x, y) in [(156u32, 70u32), (162, 70), (168, 70), (156, 76)] {
            fill_gray_rect_rgb(&mut hot, w, h, (x, y, 1, 1), 255);
        }
        let glyph_box = TextBox::new(
            152.0 / w as f32,
            56.0 / h as f32,
            48.0 / w as f32,
            48.0 / h as f32,
            0.95,
        );
        let params = ExtractEngineParams {
            mode: ExtractMode::Free,
            pixel_diff_thresh: 25,
            min_duration_ms: 0,
            end_time_mode: EndTimeMode::NextFrame,
            video_duration_ms: 10_000,
            tail_ms: 500,
            text_det_dedup: true,
        };
        let mut engine = ExtractEngine::new(params, DedupConfig::default());
        let mut detect_calls = 0usize;
        let mut verdicts = Vec::new();
        for (ts, rgb) in [(0u64, clear), (500, drifted), (1000, hot)] {
            let outcome = engine
                .process_frame(ts, &rgb, w, h, |_: &[u8], _: u32, _: u32| {
                    detect_calls += 1;
                    Ok(vec![glyph_box])
                })
                .expect("处理静态清晰字幕加噪声帧");
            verdicts.push(outcome.verdict);
        }
        assert_eq!(
            detect_calls, 1,
            "全框均匀漂移 12 与 4 个孤立坏点都不得破坏静态字幕快速路径"
        );
        assert_eq!(
            verdicts,
            vec![
                FrameVerdict::NewSegment,
                FrameVerdict::Duplicate,
                FrameVerdict::Duplicate
            ]
        );
    }

    #[test]
    fn anchor_dedup_roi_expansion() {
        let anchor = test_anchor();
        let band = test_band(&anchor);
        let full_box = TextBox::new(0.3, 0.45, 0.4, 0.1, 0.95);

        let range_for = |expand_x: f64| -> (f32, f32) {
            let mut a = anchor.clone();
            a.dedup_expand_x = expand_x;
            let probe = probe_anchor_line_box(&a, &[full_box]).expect("命中锚点");
            let boxes = map_probe_boxes_to_band(&probe.matched_boxes, probe.dedup_roi, band);
            assert!(!boxes.is_empty(), "去重框映射不得为空");
            let x0 = boxes.iter().map(|b| b.x).fold(f32::INFINITY, f32::min);
            let x1 = boxes
                .iter()
                .map(|b| b.x + b.w)
                .fold(f32::NEG_INFINITY, f32::max);
            (x0, x1)
        };

        let (x0, x1) = range_for(0.0);
        assert!(
            (x0 - 0.3).abs() < 1e-4 && (x1 - 0.7).abs() < 1e-4,
            "{x0}..{x1}"
        );
        let (x0, x1) = range_for(0.5);
        assert!(
            (x0 - 0.25).abs() < 1e-4 && (x1 - 0.75).abs() < 1e-4,
            "{x0}..{x1}"
        );
    }

    #[test]
    fn finalization_rejects_out_of_duration_start() {
        let (w, h) = (16u32, 8u32);
        let rgb = solid_rgb(w, h, 80);
        let box_in_band = TextBox::new(0.2, 0.25, 0.5, 0.5, 0.95);
        let run = |start_ms: u64, end_mode: EndTimeMode| -> Vec<(u64, u64)> {
            let params = ExtractEngineParams {
                mode: ExtractMode::Free,
                pixel_diff_thresh: 0,
                min_duration_ms: 0,
                end_time_mode: end_mode,
                video_duration_ms: 990,
                tail_ms: 500,
                text_det_dedup: true,
            };
            let mut engine = ExtractEngine::new(params, DedupConfig::default());
            let mut closed = engine
                .process_frame(start_ms, &rgb, w, h, |_: &[u8], _: u32, _: u32| {
                    Ok(vec![box_in_band])
                })
                .expect("处理帧")
                .closed;
            closed.extend(engine.finish().0);
            closed.into_iter().map(|s| (s.start_ms, s.end_ms)).collect()
        };

        for mode in [EndTimeMode::NextFrame, EndTimeMode::LastFrame] {
            assert!(
                run(1000, mode).is_empty(),
                "片外起点不得输出零长段：{mode:?}"
            );
        }
        assert_eq!(run(900, EndTimeMode::NextFrame), vec![(900, 990)]);
    }

    #[test]
    fn anchor_pixel_prefilter_skips_static_frames_and_catches_slow_fade() {
        let anchor = test_anchor();
        let band = test_band(&anchor);
        let (w, h) = (64u32, 16u32);
        let box_in_band = TextBox::new(0.2, 0.3, 0.6, 0.4, 0.95);

        // 10 个完全静止帧：阶段二检测仅首帧触发一次（跳过 90%）。
        let mut calls = 0usize;
        let mut engine = ExtractEngine::new(
            anchor_params(&anchor, band, 25, 0, EndTimeMode::LastFrame, 10_000),
            DedupConfig::default(),
        );
        let static_rgb = solid_rgb(w, h, 80);
        for index in 0..10u64 {
            let mut detect = |_: &[u8], _: u32, _: u32| {
                calls += 1;
                Ok(vec![box_in_band])
            };
            let outcome = engine
                .process_frame(index * 500, &static_rgb, w, h, &mut detect)
                .expect("处理静态帧");
            assert!(outcome.closed.is_empty());
        }
        assert_eq!(calls, 1, "10 个静态帧仅应进入一次阶段二检测");
        let (closed, _) = engine.finish();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].start_ms, 0);
        assert_eq!(closed[0].end_ms, 4500);

        // 慢渐变（单帧差 < 阈值）相对上次检测帧累积跨阈值后才再次触发阶段二。
        calls = 0;
        let mut fade_engine = ExtractEngine::new(
            anchor_params(&anchor, band, 25, 200, EndTimeMode::LastFrame, 10_000),
            DedupConfig::default(),
        );
        for step in 0..4u8 {
            let rgb = solid_rgb(w, h, 40 + step * 10);
            let mut detect = |_: &[u8], _: u32, _: u32| {
                calls += 1;
                Ok(vec![box_in_band])
            };
            fade_engine
                .process_frame(step as u64 * 500, &rgb, w, h, &mut detect)
                .expect("处理渐变帧");
            let expected = if step == 3 { 2 } else { 1 };
            assert_eq!(calls, expected);
        }
        let (closed, _) = fade_engine.finish();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].end_ms, 1500);
    }

    #[test]
    fn anchor_dual_tracks_union_ocr_roi_across_frames() {
        let anchor = test_anchor();
        let band = test_band(&anchor);
        let (w, h) = (200u32, 20u32);
        let rgb = gradient_rgb(w, h);
        let short_box = TextBox::new(0.30, 0.30, 0.40, 0.40, 0.95);
        let wide_box = TextBox::new(0.275, 0.30, 0.45, 0.40, 0.95);

        // 两帧文字框必须满足去重兼容几何阈值，否则会误切新段。
        let width_delta = (short_box.w - wide_box.w).abs();
        let width_ratio = short_box.w.min(wide_box.w) / short_box.w.max(wide_box.w);
        let inter_w =
            (short_box.x + short_box.w).min(wide_box.x + wide_box.w) - short_box.x.max(wide_box.x);
        let inter_h =
            (short_box.y + short_box.h).min(wide_box.y + wide_box.h) - short_box.y.max(wide_box.y);
        let inter = inter_w.max(0.0) * inter_h.max(0.0);
        let union_area = short_box.w * short_box.h + wide_box.w * wide_box.h - inter;
        let geom_iou = inter / union_area;
        assert!(width_delta <= 0.06, "width_delta={width_delta}");
        assert!(width_ratio >= 0.78, "width_ratio={width_ratio}");
        assert!(geom_iou >= 0.70, "geom_iou={geom_iou}");

        let probe_short =
            probe_anchor_line_box(&anchor, &map_band_boxes_to_full_frame(&[short_box], band))
                .expect("短框命中锚点行");
        let probe_wide =
            probe_anchor_line_box(&anchor, &map_band_boxes_to_full_frame(&[wide_box], band))
                .expect("宽框命中锚点行");
        let union = union_roi(probe_short.ocr_roi, probe_wide.ocr_roi).expect("并集框");
        let rel = relative_roi_in_band(union, band).expect("带内并集框");
        let expected = crop_rgb24_subrect(&rgb, w, h, rel).expect("期望裁剪");
        let short_rel = relative_roi_in_band(probe_short.ocr_roi, band).expect("短框带内");
        let short_crop = crop_rgb24_subrect(&rgb, w, h, short_rel).expect("短框裁剪");
        assert!(
            expected.1 > short_crop.1,
            "宽框并集裁剪宽度应大于首帧短框：union={} short={}",
            expected.1,
            short_crop.1
        );

        let mut engine = ExtractEngine::new(
            anchor_params(&anchor, band, 0, 0, EndTimeMode::NextFrame, 10_000),
            DedupConfig::default(),
        );
        let outcome1 = engine
            .process_frame(0, &rgb, w, h, |_: &[u8], _: u32, _: u32| {
                Ok(vec![short_box])
            })
            .expect("帧 1");
        assert_eq!(outcome1.verdict, FrameVerdict::NewSegment);
        let outcome2 = engine
            .process_frame(500, &rgb, w, h, |_: &[u8], _: u32, _: u32| {
                Ok(vec![wide_box])
            })
            .expect("帧 2");
        assert_eq!(outcome2.verdict, FrameVerdict::Duplicate);
        let outcome3 = engine
            .process_frame(1000, &rgb, w, h, |_: &[u8], _: u32, _: u32| Ok(Vec::new()))
            .expect("空白收口");
        assert_eq!(outcome3.verdict, FrameVerdict::SegmentEnd);
        assert_eq!(outcome3.closed.len(), 1);
        let seg = &outcome3.closed[0];
        assert_eq!((seg.start_ms, seg.end_ms), (0, 1000));
        assert_eq!((seg.width, seg.height), (expected.1, expected.2));
        assert_eq!(
            seg.rgb, expected.0,
            "输出应为跨帧 ocr_roi 并集的最大包络裁剪"
        );
        assert!(engine.finish().0.is_empty());
    }

    #[test]
    fn anchor_visual_first_records_detection_confidence_and_blocks_blank_background() {
        let anchor = test_anchor();
        let band = test_band(&anchor);
        let (w, h) = (64u32, 16u32);
        let low_conf = TextBox::new(0.2, 0.3, 0.6, 0.4, 0.62);
        let high_conf = TextBox::new(0.2, 0.3, 0.6, 0.4, 0.87);
        // 非锚点行高分干扰框不得计入字幕行置信度。
        let distractor = TextBox::new(0.8, 0.9, 0.15, 0.3, 0.99);
        let mut engine = ExtractEngine::new(
            anchor_params(&anchor, band, 0, 0, EndTimeMode::NextFrame, 6000),
            DedupConfig::default(),
        );

        // 阶段二先无 VAD 前置过滤：语音窗口外同样必须真实调用检测器。
        let mut calls = 0usize;
        let first = engine
            .process_frame(0, &solid_rgb(w, h, 80), w, h, |_: &[u8], _: u32, _: u32| {
                calls += 1;
                Ok(vec![low_conf, distractor])
            })
            .expect("首帧");
        assert_eq!(first.verdict, FrameVerdict::NewSegment);
        assert_eq!(calls, 1);

        // 几何相同的同字幕框只提高置信度并累加帧数。
        let second = engine
            .process_frame(
                500,
                &solid_rgb(w, h, 100),
                w,
                h,
                |_: &[u8], _: u32, _: u32| {
                    calls += 1;
                    Ok(vec![high_conf, distractor])
                },
            )
            .expect("同字幕第二帧");
        assert_eq!(second.verdict, FrameVerdict::Duplicate);
        assert_eq!(calls, 2);

        // 空框背景帧被检测判空拦截，正常收口上一段且不产生新段。
        let blank = engine
            .process_frame(
                1000,
                &solid_rgb(w, h, 180),
                w,
                h,
                |_: &[u8], _: u32, _: u32| {
                    calls += 1;
                    Ok(Vec::new())
                },
            )
            .expect("空白收口帧");
        assert_eq!(blank.verdict, FrameVerdict::SegmentEnd);
        assert_eq!(blank.closed.len(), 1);
        assert_eq!(
            (blank.closed[0].start_ms, blank.closed[0].end_ms),
            (0, 1000)
        );
        assert!(
            (blank.closed[0].max_det_confidence - 0.87).abs() < 1e-6,
            "锚点置信度必须取 probe.matched_boxes 最大值，实际 {}",
            blank.closed[0].max_det_confidence
        );
        assert_eq!(blank.closed[0].frame_count, 2);

        let background = engine
            .process_frame(
                1500,
                &solid_rgb(w, h, 220),
                w,
                h,
                |_: &[u8], _: u32, _: u32| {
                    calls += 1;
                    Ok(Vec::new())
                },
            )
            .expect("后续空框背景帧");
        assert!(background.closed.is_empty());
        assert_eq!(background.verdict, FrameVerdict::Blank);
        assert_eq!(calls, 4, "无 VAD 前置跳帧时每帧都应进入检测器");

        let (tail, stats) = engine.finish();
        assert!(tail.is_empty(), "空白背景帧不得开启新段");
        assert_eq!(stats.det_blank_filtered, 2);
        assert_eq!(engine.stage1_prefilter_skipped(), 0);
    }

    #[test]
    fn free_visual_features_aggregate_strongest_evidence_without_cross_segment_leak() {
        let (w, h) = (64u32, 16u32);
        let rgb = solid_rgb(w, h, 80);
        let strong = vec![
            TextBox::new(0.10, 0.20, 0.30, 0.12, 0.90),
            TextBox::new(0.50, 0.20, 0.35, 0.10, 0.75),
        ];
        // 与 strong 的并集几何接近（不触发切段），但字段全面更弱。
        let weak_duplicate = vec![
            TextBox::new(0.12, 0.20, 0.30, 0.11, 0.22),
            TextBox::new(0.50, 0.20, 0.33, 0.09, 0.20),
        ];
        let second_strong = vec![TextBox::new(0.50, 0.50, 0.30, 0.05, 0.55)];
        let second_weak = vec![TextBox::new(0.50, 0.50, 0.30, 0.05, 0.30)];
        let empty: &[TextBox] = &[];
        let frames: Vec<(u64, &[TextBox], f32)> = vec![
            (0, &strong, 0.82),
            (500, &weak_duplicate, 0.11),
            (1000, &second_strong, 0.42),
            (1500, &second_weak, 0.20),
            (2000, empty, 0.0),
        ];
        let params = ExtractEngineParams {
            mode: ExtractMode::Free,
            pixel_diff_thresh: 0,
            min_duration_ms: 0,
            end_time_mode: EndTimeMode::NextFrame,
            video_duration_ms: 10_000,
            tail_ms: 500,
            text_det_dedup: true,
        };
        let mut engine = ExtractEngine::new(params, DedupConfig::default());
        let mut closed = Vec::new();
        for (ts, boxes, max_prob) in frames {
            let outcome = engine
                .process_frame_with_details(ts, &rgb, w, h, |_: &[u8], _: u32, _: u32| {
                    Ok(DetectedTextBoxes {
                        boxes: boxes.to_vec(),
                        max_prob,
                    })
                })
                .expect("处理自由区视觉特征帧");
            match ts {
                0 | 1000 => assert_eq!(outcome.verdict, FrameVerdict::NewSegment),
                500 | 1500 => assert_eq!(outcome.verdict, FrameVerdict::Duplicate),
                2000 => assert_eq!(outcome.verdict, FrameVerdict::SegmentEnd),
                _ => {}
            }
            closed.extend(outcome.closed);
        }
        let (tail, _) = engine.finish();
        closed.extend(tail);
        assert_eq!(closed.len(), 2, "应形成两个独立字幕段：{closed:?}");
        assert_eq!(
            closed
                .iter()
                .map(|seg| (seg.start_ms, seg.end_ms))
                .collect::<Vec<_>>(),
            vec![(0, 1000), (1000, 2000)]
        );

        let legacy_entries = push_segments_to_entries(&closed);
        let (entries, features) = push_segments_to_entries_and_features(&closed);
        assert_eq!(
            entries, legacy_entries,
            "FrameEntry 集合与时间戳必须保持原逻辑"
        );
        assert_eq!(features.len(), 2, "两个有效字幕段都应产出视觉特征");
        assert_eq!(
            features.iter().map(|f| f.frame_id).collect::<Vec<_>>(),
            entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            "视觉特征的 frame_id 必须与最终 FrameEntry id 对齐"
        );
        for (feature, entry) in features.iter().zip(&entries) {
            assert_eq!(feature.start_ms, entry.start_ms);
            assert_eq!(feature.end_ms, entry.end_ms);
            assert!(feature.is_valid());
        }

        let first = &features[0];
        assert_eq!(first.box_count, 2, "后弱帧不得覆盖首帧多框证据");
        assert!((first.max_det_confidence - 0.90).abs() < 1e-6);
        assert!((first.max_prob - 0.82).abs() < 1e-6);
        assert!((first.max_box_height_ratio - 0.12).abs() < 1e-6);
        assert!((first.max_horizontal_coverage - 0.65).abs() < 1e-6);
        assert_eq!(first.valid_det_frames, 2);
        assert_eq!(first.frame_count, 2);

        // 第二段只包含自己的检测，不得继承上一段的强证据，也保持多帧 max 聚合。
        let second = &features[1];
        assert_eq!(second.box_count, 1);
        assert!((second.max_det_confidence - 0.55).abs() < 1e-6);
        assert!((second.max_prob - 0.42).abs() < 1e-6);
        assert!((second.max_box_height_ratio - 0.05).abs() < 1e-6);
        assert!((second.max_horizontal_coverage - 0.30).abs() < 1e-6);
        assert_eq!(second.valid_det_frames, 2);
        assert_eq!(second.frame_count, 2);
    }

    #[test]
    fn anchor_visual_features_aggregate_matched_boxes_and_isolate_segments() {
        let anchor = test_anchor();
        let band = test_band(&anchor);
        let (w, h) = (64u32, 16u32);
        let rgb = solid_rgb(w, h, 80);
        let strong = vec![
            TextBox::new(0.15, 0.30, 0.25, 0.40, 0.75),
            TextBox::new(0.45, 0.30, 0.30, 0.40, 0.90),
        ];
        let weak_duplicate = vec![
            TextBox::new(0.15, 0.30, 0.25, 0.40, 0.22),
            TextBox::new(0.45, 0.30, 0.30, 0.40, 0.20),
        ];
        let second_strong = vec![TextBox::new(0.45, 0.375, 0.25, 0.25, 0.55)];
        let second_weak = vec![TextBox::new(0.45, 0.375, 0.25, 0.25, 0.30)];
        let empty: &[TextBox] = &[];
        let frames: Vec<(u64, &[TextBox], f32)> = vec![
            (0, &strong, 0.82),
            (500, &weak_duplicate, 0.11),
            (1000, &second_strong, 0.42),
            (1500, &second_weak, 0.20),
            (2000, empty, 0.0),
        ];
        let mut engine = ExtractEngine::new(
            anchor_params(&anchor, band, 0, 0, EndTimeMode::NextFrame, 10_000),
            DedupConfig::default(),
        );
        let mut closed = Vec::new();
        for (ts, boxes, max_prob) in frames {
            let outcome = engine
                .process_frame_with_details(ts, &rgb, w, h, |_: &[u8], _: u32, _: u32| {
                    Ok(DetectedTextBoxes {
                        boxes: boxes.to_vec(),
                        max_prob,
                    })
                })
                .expect("处理锚点视觉特征帧");
            match ts {
                0 | 1000 => assert_eq!(outcome.verdict, FrameVerdict::NewSegment),
                500 | 1500 => assert_eq!(outcome.verdict, FrameVerdict::Duplicate),
                2000 => assert_eq!(outcome.verdict, FrameVerdict::SegmentEnd),
                _ => {}
            }
            closed.extend(outcome.closed);
        }
        let (tail, _) = engine.finish();
        closed.extend(tail);
        assert_eq!(closed.len(), 2, "应形成两个独立字幕段：{closed:?}");
        assert_eq!(
            closed
                .iter()
                .map(|seg| (seg.start_ms, seg.end_ms))
                .collect::<Vec<_>>(),
            vec![(0, 1000), (1000, 2000)]
        );

        let legacy_entries = push_segments_to_entries(&closed);
        let (entries, features) = push_segments_to_entries_and_features(&closed);
        assert_eq!(
            entries, legacy_entries,
            "FrameEntry 集合与时间戳必须保持原逻辑"
        );
        assert_eq!(features.len(), 2, "两个有效字幕段都应产出视觉特征");
        assert_eq!(
            features.iter().map(|f| f.frame_id).collect::<Vec<_>>(),
            entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            "视觉特征的 frame_id 必须与最终 FrameEntry id 对齐"
        );
        for (feature, entry) in features.iter().zip(&entries) {
            assert_eq!(feature.start_ms, entry.start_ms);
            assert_eq!(feature.end_ms, entry.end_ms);
            assert!(feature.is_valid());
        }

        let first = &features[0];
        assert_eq!(
            first.box_count, 2,
            "锚点模式应统计全部 matched_boxes，不能退化为单一 dedup 框"
        );
        assert!((first.max_det_confidence - 0.90).abs() < 1e-6);
        assert!((first.max_prob - 0.82).abs() < 1e-6);
        assert!(
            (first.max_box_height_ratio - 0.40).abs() < 1e-5,
            "框高比应按实际检测裁剪坐标还原，实际 {}",
            first.max_box_height_ratio
        );
        assert!((first.max_horizontal_coverage - 0.55).abs() < 1e-5);
        assert_eq!(first.valid_det_frames, 2);
        assert_eq!(first.frame_count, 2);

        let second = &features[1];
        assert_eq!(second.box_count, 1);
        assert!((second.max_det_confidence - 0.55).abs() < 1e-6);
        assert!((second.max_prob - 0.42).abs() < 1e-6);
        assert!(
            (second.max_box_height_ratio - 0.25).abs() < 1e-5,
            "第二段不得继承上一段更高的框高证据，实际 {}",
            second.max_box_height_ratio
        );
        assert!((second.max_horizontal_coverage - 0.25).abs() < 1e-5);
        assert_eq!(second.valid_det_frames, 2);
        assert_eq!(second.frame_count, 2);
    }

    #[test]
    fn anchor_visual_features_use_source_roi_denominator_not_full_frame() {
        use crate::config::PreOcrFilterConfig;
        use crate::pre_ocr_filter::{classify_visual_evidence, VisualEvidence};

        let anchor = test_anchor();
        let band = test_band(&anchor);
        let source_roi = Roi::new(0.25, 0.45, 0.50, 0.10);
        let (w, h) = (64u32, 16u32);
        let rgb = solid_rgb(w, h, 80);
        // 检测裁剪内唯一命中框：w=0.20, h=0.40, conf=0.35。
        let box_in_source = TextBox::new(0.25, 0.25, 0.20, 0.40, 0.35);
        let mut params = anchor_params(&anchor, band, 0, 0, EndTimeMode::NextFrame, 10_000);
        if let ExtractMode::Anchor { source_roi: sr, .. } = &mut params.mode {
            *sr = source_roi;
        }
        let mut engine = ExtractEngine::new(params, DedupConfig::default());
        let outcome = engine
            .process_frame_with_details(0, &rgb, w, h, |_: &[u8], _: u32, _: u32| {
                Ok(DetectedTextBoxes {
                    boxes: vec![box_in_source],
                    max_prob: 0.40,
                })
            })
            .expect("处理锚点源裁剪反例帧");
        assert_eq!(outcome.verdict, FrameVerdict::NewSegment);
        let (tail, _) = engine.finish();
        let mut closed = outcome.closed;
        closed.extend(tail);
        assert_eq!(closed.len(), 1, "应形成一个有效字幕段：{closed:?}");
        let (_, features) = push_segments_to_entries_and_features(&closed);
        assert_eq!(features.len(), 1);
        let feature = &features[0];
        assert!(
            (feature.max_horizontal_coverage - 0.20).abs() < 1e-6,
            "缓存横向覆盖率应按实际 source_roi 分母还原为 0.20，实际 {}",
            feature.max_horizontal_coverage
        );
        assert!(
            (feature.max_box_height_ratio - 0.40).abs() < 1e-6,
            "框高比应按实际 source_roi 分母还原为 0.40，实际 {}",
            feature.max_box_height_ratio
        );
        assert!((feature.max_det_confidence - 0.35).abs() < 1e-6);
        assert!((feature.max_prob - 0.40).abs() < 1e-6);
        assert_eq!(feature.box_count, 1);
        assert_eq!(feature.valid_det_frames, 1);
        assert_eq!(feature.frame_count, 1);
        assert_eq!(
            classify_visual_evidence(
                Some(&feature.to_visual_observation()),
                &PreOcrFilterConfig::default()
            ),
            VisualEvidence::Ambiguous,
            "按 source_roi 分母还原后默认视觉阈值下应为 Ambiguous"
        );
    }

    fn push_segments_to_entries(segments: &[TimelineSegment]) -> Vec<FrameEntry> {
        let task_dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-timeline-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut collector = KeyframeCollector::new(&task_dir);
        for segment in segments {
            push_timeline_segment(&mut collector, segment).expect("写入关键帧");
        }
        collector.finish(0).expect("收口");
        collector.entries()
    }

    fn push_segments_to_entries_and_features(
        segments: &[TimelineSegment],
    ) -> (Vec<FrameEntry>, Vec<FrameVisualFeatures>) {
        let task_dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-features-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut collector = KeyframeCollector::new(&task_dir);
        let mut meta = Vec::new();
        let mut features = Vec::new();
        for segment in segments {
            push_closed_timeline_segment(&mut collector, segment, &mut meta, &mut features)
                .expect("写入关键帧与视觉特征");
        }
        collector.finish(0).expect("收口");
        (collector.entries(), features)
    }

    fn run_finalization_scenario(
        end_time_mode: EndTimeMode,
    ) -> (Vec<TimelineSegment>, Vec<FrameEntry>) {
        let (w, h) = (16u32, 8u32);
        let box_a = TextBox::new(0.2, 0.25, 0.5, 0.5, 0.95);
        let box_b = TextBox::new(0.2, 0.25, 0.5, 0.5, 0.95);
        let frames: Vec<(u64, Vec<u8>, Vec<TextBox>)> = vec![
            (0, solid_rgb(w, h, 80), vec![box_a]),
            // 与首帧像素完全相同：在 pixel_diff_thresh=25 下跳过二级检测并延续上一段。
            (500, solid_rgb(w, h, 80), vec![box_a]),
            // 画面变化（空帧）：触发检测并收口上一段。
            (1000, solid_rgb(w, h, 180), Vec::new()),
            // 瞬态闪现：时长 100ms，应被 min_duration_ms=200 过滤。
            (
                1200,
                solid_rgb(w, h, 100),
                vec![TextBox::new(0.2, 0.25, 0.3, 0.5, 0.95)],
            ),
            (1300, solid_rgb(w, h, 60), Vec::new()),
            (2000, solid_rgb(w, h, 140), vec![box_b]),
            (2500, solid_rgb(w, h, 140), vec![box_b]),
        ];
        let params = ExtractEngineParams {
            mode: ExtractMode::Free,
            pixel_diff_thresh: 25,
            min_duration_ms: 200,
            end_time_mode,
            video_duration_ms: 2800,
            tail_ms: 500,
            text_det_dedup: true,
        };
        let mut engine = ExtractEngine::new(params, DedupConfig::default());
        let mut all_closed = Vec::new();
        for (ts, rgb, boxes) in frames {
            let outcome = engine
                .process_frame(ts, &rgb, w, h, |_: &[u8], _: u32, _: u32| Ok(boxes.clone()))
                .expect("处理帧");
            all_closed.extend(outcome.closed);
        }
        let (tail_closed, _) = engine.finish();
        all_closed.extend(tail_closed);
        let entries = push_segments_to_entries(&all_closed);
        (all_closed, entries)
    }

    #[test]
    fn finalization_end_time_modes_clamp_duration_filter_and_contiguous_ids() {
        let (next_segments, next_entries) = run_finalization_scenario(EndTimeMode::NextFrame);
        let next_ranges: Vec<(u64, u64)> = next_segments
            .iter()
            .map(|s| (s.start_ms, s.end_ms))
            .collect();
        assert_eq!(
            next_ranges,
            vec![(0, 1000), (2000, 2800)],
            "NextFrame 末段应 last_ts+tail 后截断到视频总时长，瞬态段被过滤"
        );
        assert_eq!(
            next_entries
                .iter()
                .map(|e| (e.id, e.start_ms, e.end_ms))
                .collect::<Vec<_>>(),
            vec![(1, 0, 1000), (2, 2000, 2800)],
            "过滤后关键帧 id 必须从 1 严格连续"
        );

        let (last_segments, last_entries) = run_finalization_scenario(EndTimeMode::LastFrame);
        let last_ranges: Vec<(u64, u64)> = last_segments
            .iter()
            .map(|s| (s.start_ms, s.end_ms))
            .collect();
        assert_eq!(
            last_ranges,
            vec![(0, 500), (2000, 2500)],
            "LastFrame 每段结束时间应为段内最后有效帧时间"
        );
        assert_eq!(
            last_entries
                .iter()
                .map(|e| (e.id, e.start_ms, e.end_ms))
                .collect::<Vec<_>>(),
            vec![(1, 0, 500), (2, 2000, 2500)]
        );
        assert!(next_entries.iter().all(|e| e.end_ms <= 2800));
    }

    #[test]
    fn phase3_dedup_options() {
        let (w, h) = (64u32, 16u32);
        let rgb = solid_rgb(w, h, 80);
        let box_in_roi = TextBox::new(0.2, 0.25, 0.5, 0.5, 0.95);

        let run = |pixel_diff_thresh: u8| -> (usize, FrameVerdict, FrameVerdict) {
            let params = ExtractEngineParams {
                mode: ExtractMode::Free,
                pixel_diff_thresh,
                min_duration_ms: 0,
                end_time_mode: EndTimeMode::NextFrame,
                video_duration_ms: 10_000,
                tail_ms: 500,
                text_det_dedup: true,
            };
            let mut engine = ExtractEngine::new(params, DedupConfig::default());
            let mut calls = 0usize;
            let first = engine
                .process_frame(0, &rgb, w, h, |_: &[u8], _: u32, _: u32| {
                    calls += 1;
                    Ok(vec![box_in_roi])
                })
                .expect("首帧");
            let second = engine
                .process_frame(100, &rgb, w, h, |_: &[u8], _: u32, _: u32| {
                    calls += 1;
                    Ok(vec![box_in_roi])
                })
                .expect("相同连续帧");
            (calls, first.verdict, second.verdict)
        };

        let (calls, first, second) = run(0);
        assert_eq!(calls, 2, "pixel_diff_thresh=0 应关闭预筛，每帧进二级检测");
        assert_eq!(first, FrameVerdict::NewSegment);
        assert_eq!(second, FrameVerdict::Duplicate);

        let (calls, first, second) = run(25);
        assert_eq!(
            calls, 1,
            "相同连续帧在 pixel_diff_thresh=25 时应跳过第二次检测"
        );
        assert_eq!(first, FrameVerdict::NewSegment);
        assert_eq!(second, FrameVerdict::Duplicate);
    }

    #[test]
    fn free_rectangle_mode_matches_legacy_single_roi_pipeline() {
        let (w, h) = (24u32, 12u32);
        let box_c = TextBox::new(0.2, 0.25, 0.2, 0.5, 0.95);
        let box_d = TextBox::new(0.6, 0.25, 0.2, 0.5, 0.95);
        let frames: Vec<(u64, Vec<u8>, Vec<TextBox>)> = vec![
            (0, solid_rgb(w, h, 70), vec![box_c]),
            (500, solid_rgb(w, h, 70), vec![box_c]),
            (1000, solid_rgb(w, h, 20), Vec::new()),
            (1500, solid_rgb(w, h, 120), vec![box_c]),
            (2000, solid_rgb(w, h, 30), Vec::new()),
            (2500, solid_rgb(w, h, 170), vec![box_c]),
            (3000, solid_rgb(w, h, 200), vec![box_d]),
            (3500, solid_rgb(w, h, 200), vec![box_d]),
        ];
        let video_duration_ms = 10_000u64;
        let tail_ms = 500u64;
        let dedup_cfg = DedupConfig::default();

        // 旧实现语义：固定 ROI + DedupStream + KeyframeCollector。
        let legacy_dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-legacy-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut legacy_stream = DedupStream::new(dedup_cfg);
        let mut legacy_collector = KeyframeCollector::new(&legacy_dir);
        let mut legacy_last_ts = 0u64;
        for (ts, rgb, boxes) in &frames {
            let gray = GrayFrame::from_rgb24(rgb, w, h).unwrap();
            let verdict = legacy_stream.push_with_text_boxes(gray, *ts, boxes);
            match verdict.verdict {
                FrameVerdict::NewSegment => {
                    legacy_collector.start_segment_rgb(*ts, rgb, w, h).unwrap();
                }
                FrameVerdict::SegmentEnd => legacy_collector.close_segment(verdict.timestamp_ms),
                _ => {}
            }
            legacy_last_ts = *ts;
        }
        legacy_collector.finish(legacy_last_ts + tail_ms).unwrap();
        let legacy_entries = legacy_collector.entries();

        // 新状态机自由框模式：VAD 关闭、默认收口参数，应与旧流程完全一致。
        let params = ExtractEngineParams {
            mode: ExtractMode::Free,
            pixel_diff_thresh: 25,
            min_duration_ms: 100,
            end_time_mode: EndTimeMode::NextFrame,
            video_duration_ms,
            tail_ms,
            text_det_dedup: true,
        };
        let mut engine = ExtractEngine::new(params, dedup_cfg);
        let mut segments = Vec::new();
        for (ts, rgb, boxes) in &frames {
            let outcome = engine
                .process_frame(*ts, rgb, w, h, |_: &[u8], _: u32, _: u32| Ok(boxes.clone()))
                .expect("自由框处理帧");
            segments.extend(outcome.closed);
        }
        let (tail_closed, _) = engine.finish();
        segments.extend(tail_closed);
        for segment in &segments {
            assert_eq!((segment.width, segment.height), (w, h));
        }
        assert_eq!(
            segments[0].rgb, frames[0].1,
            "自由框模式保留首帧完整 RGB 区域"
        );
        let new_entries = push_segments_to_entries(&segments);
        assert_eq!(new_entries, legacy_entries);
        assert_eq!(
            new_entries
                .iter()
                .map(|e| (e.id, e.start_ms, e.end_ms))
                .collect::<Vec<_>>(),
            vec![
                (1, 0, 1000),
                (2, 1500, 2000),
                (3, 2500, 3000),
                (4, 3000, 4000)
            ]
        );
    }

    #[tokio::test]
    async fn export_only_run_emits_picture_recognition_and_merge_logs() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-logs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("frames")).unwrap();

        let frames: Vec<FrameEntry> = (1..=2u32)
            .map(|id| {
                std::fs::write(dir.join(format!("frames/{id:06}.jpg")), b"img").unwrap();
                FrameEntry {
                    id,
                    start_ms: id as u64 * 1000,
                    end_ms: id as u64 * 1000 + 500,
                    image: PathBuf::from(format!("frames/{id:06}.jpg")),
                    source: None,
                }
            })
            .collect();
        let store = TaskStore::open(&dir).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 3000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            2,
            frames,
        );
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 2,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "第一句".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "第二句".into(),
                        en: String::new(),
                    },
                ],
            })
            .unwrap();

        let messages = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = messages.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            if let Some(message) = &ev.message {
                sink.lock().unwrap().push(message.clone());
            }
        });
        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ..Default::default()
        };
        let report = run_with(&cfg, hooks).await.expect("仅导出应成功");
        let logs = messages.lock().unwrap().clone();

        assert!(
            logs.iter()
                .any(|m| m == "拼图：宽 512，每张 2 帧，共 1 张，每批 2 行，共 1 批"),
            "缺少拼图汇总：{logs:?}"
        );
        assert!(
            logs.iter()
                .any(|m| m.starts_with("ocr 完成：有字幕 2 帧，空白 0，解析失败 0 批，总耗时 ")),
            "缺少识别总计：{logs:?}"
        );
        assert!(
            logs.iter()
                .any(|m| m == "merge 完成：相邻相同字幕合并后 2 条"),
            "缺少合并汇总：{logs:?}"
        );
        assert_eq!(report.segments_exported, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn records_merge_in_manifest_order() {
        let frames: Vec<FrameEntry> = (1..=4).map(frame).collect();
        let mut records = BTreeMap::new();
        records.insert(1, record(1, 3, 4, "b"));
        records.insert(0, record(0, 1, 2, "a"));
        let mut report = PipelineReport::default();
        let segments = build_segments(&frames, &records, &mut report);
        assert_eq!(segments.len(), 4);
        assert_eq!(segments[0].zh, "a1");
        assert_eq!(segments[3].zh, "b4");
        assert_eq!(report.items_parsed, 4);
    }

    #[test]
    fn failed_marker_counted_and_kept() {
        let frames: Vec<FrameEntry> = (1..=2).map(frame).collect();
        let mut records = BTreeMap::new();
        records.insert(
            0,
            BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 2,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "正常".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: OCR_FAILED_MARKER.into(),
                        en: String::new(),
                    },
                ],
            },
        );
        let mut report = PipelineReport::default();
        let segments = build_segments(&frames, &records, &mut report);
        assert_eq!(segments.len(), 2);
        assert_eq!(report.failed_rows, 1);
        assert_eq!(report.items_parsed, 1);
        assert_eq!(segments[1].zh, OCR_FAILED_MARKER);
    }

    fn segment_at(start_ms: u64, zh: &str, en: &str) -> Segment {
        Segment {
            start_ms,
            end_ms: start_ms + 900,
            zh: zh.to_string(),
            en: en.to_string(),
        }
    }

    #[test]
    fn effective_bound_language_prioritizes_anchor_and_respects_modes() {
        assert_eq!(
            effective_bound_language(Some("ko"), OcrMode::Zh, None),
            Some(BoundLanguage::Ko)
        );
        assert_eq!(
            effective_bound_language(Some("中文"), OcrMode::Auto, None),
            Some(BoundLanguage::Zh)
        );
        assert_eq!(
            effective_bound_language(Some("ja"), OcrMode::Bilingual, None),
            Some(BoundLanguage::Ja)
        );
        assert_eq!(
            effective_bound_language(Some("auto"), OcrMode::Auto, None),
            None
        );
        assert_eq!(
            effective_bound_language(Some("泰语"), OcrMode::Auto, None),
            None
        );
        // 显式但不支持的锚点关闭过滤，绝不回退到模式或目标语言误删整轨。
        assert_eq!(
            effective_bound_language(Some(" FR "), OcrMode::Zh, None),
            None
        );
        assert_eq!(
            effective_bound_language(Some("fr"), OcrMode::En, Some("ko")),
            None
        );
        assert_eq!(
            effective_bound_language(Some("en/garbage"), OcrMode::Zh, None),
            None
        );
        assert_eq!(
            effective_bound_language(Some("zh-"), OcrMode::Zh, None),
            None
        );
        assert_eq!(
            effective_bound_language(Some("en-\u{212A}R"), OcrMode::Zh, None),
            None
        );
        // 缺失/空白/auto 才允许按模式回退。
        assert_eq!(
            effective_bound_language(None, OcrMode::Zh, None),
            Some(BoundLanguage::Zh)
        );
        assert_eq!(
            effective_bound_language(Some("  "), OcrMode::Zh, None),
            Some(BoundLanguage::Zh)
        );
        assert_eq!(
            effective_bound_language(Some(" AUTO "), OcrMode::Zh, None),
            Some(BoundLanguage::Zh)
        );
        assert_eq!(
            effective_bound_language(Some("zho"), OcrMode::Auto, None),
            Some(BoundLanguage::Zh)
        );
        assert_eq!(
            effective_bound_language(Some("en_US"), OcrMode::Auto, None),
            Some(BoundLanguage::En)
        );
        assert_eq!(effective_bound_language(None, OcrMode::En, None), None);
        assert_eq!(
            effective_bound_language(None, OcrMode::En, Some("韩语")),
            Some(BoundLanguage::Ko)
        );
        assert_eq!(
            effective_bound_language(None, OcrMode::En, Some("ja")),
            Some(BoundLanguage::Ja)
        );
        assert_eq!(
            effective_bound_language(None, OcrMode::En, Some("泰语")),
            None
        );
        assert_eq!(effective_bound_language(None, OcrMode::Auto, None), None);
        assert_eq!(
            effective_bound_language(None, OcrMode::Bilingual, None),
            None
        );
    }

    #[test]
    fn filter_mismatched_scene_segments_blocks_props_and_keeps_dialogue() {
        let filtered = filter_mismatched_scene_segments(
            vec![
                segment_at(1000, "我去了 KFC", ""),
                segment_at(2000, "THEY", ""),
                segment_at(3000, "NIKE", ""),
                segment_at(4000, "OK", ""),
                segment_at(5000, OCR_FAILED_MARKER, ""),
                segment_at(6000, "THEY", "NIKE"),
                segment_at(7000, "THEY", "好的"),
                segment_at(8000, "好的", "hello"),
                segment_at(9000, "", "hello"),
            ],
            BoundLanguage::Zh,
        );
        let texts: Vec<(&str, &str)> = filtered
            .iter()
            .map(|s| (s.zh.as_str(), s.en.as_str()))
            .collect();
        assert_eq!(
            texts,
            vec![
                ("我去了 KFC", ""),
                ("OK", ""),
                (OCR_FAILED_MARKER, ""),
                ("", "好的"),
                ("好的", ""),
            ]
        );

        let en_filtered = filter_mismatched_scene_segments(
            vec![
                segment_at(1000, "你好", "hello"),
                segment_at(2000, "你好", ""),
                segment_at(3000, "", "THEY"),
            ],
            BoundLanguage::En,
        );
        let en_texts: Vec<(&str, &str)> = en_filtered
            .iter()
            .map(|s| (s.zh.as_str(), s.en.as_str()))
            .collect();
        assert_eq!(en_texts, vec![("", "hello"), ("", "THEY")]);
    }

    #[test]
    fn filter_mismatched_scene_segments_marker_substring_and_clear_count() {
        let (filtered, intercepted) = filter_mismatched_scene_segments_with_count(
            vec![
                segment_at(1000, "[ocr_failed]", ""),
                segment_at(1500, "[ocr_failed]", "NIKE"),
                segment_at(2000, "prefix[OcR_FaIlEd]suffix", "NIKE"),
                segment_at(3000, OCR_FAILED_MARKER, "NIKE"),
                segment_at(4000, "好的 OK", ""),
            ],
            BoundLanguage::Zh,
        );
        let texts: Vec<(&str, &str)> = filtered
            .iter()
            .map(|s| (s.zh.as_str(), s.en.as_str()))
            .collect();
        assert_eq!(
            texts,
            vec![
                ("[ocr_failed]", ""),
                ("[ocr_failed]", ""),
                ("prefix[OcR_FaIlEd]suffix", ""),
                (OCR_FAILED_MARKER, ""),
                ("好的 OK", ""),
            ],
            "无论失败标记大小写，普通双槽段仅豁免所在槽位，另一槽位独立清空"
        );
        assert_eq!(intercepted, 3, "仅统计实际发生清空的段");

        // 单槽失败标记（含大小写变体与规范大写）且另一槽为空，或双槽均为空失败标记：原样保留，拦截计数为 0。
        let (filtered, intercepted) = filter_mismatched_scene_segments_with_count(
            vec![
                segment_at(1000, "[ocr_failed]", ""),
                segment_at(2000, OCR_FAILED_MARKER, ""),
                segment_at(3000, OCR_FAILED_MARKER, OCR_FAILED_MARKER),
            ],
            BoundLanguage::Zh,
        );
        assert_eq!(
            filtered
                .iter()
                .map(|s| (s.zh.as_str(), s.en.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("[ocr_failed]", ""),
                (OCR_FAILED_MARKER, ""),
                (OCR_FAILED_MARKER, OCR_FAILED_MARKER),
            ]
        );
        assert_eq!(intercepted, 0);
        // 显式核对单个规范双槽反例计数 == 1。
        let (single_filtered, single_intercepted) = filter_mismatched_scene_segments_with_count(
            vec![segment_at(3000, OCR_FAILED_MARKER, "NIKE")],
            BoundLanguage::Zh,
        );
        assert_eq!(
            single_filtered
                .iter()
                .map(|s| (s.zh.as_str(), s.en.as_str()))
                .collect::<Vec<_>>(),
            vec![(OCR_FAILED_MARKER, "")]
        );
        assert_eq!(single_intercepted, 1);
    }

    #[test]
    fn anchor_bound_zh_and_ko_tracks_each_filter_foreign_scene_text() {
        let zh_bound = effective_bound_language(Some("zh"), OcrMode::Auto, None).expect("zh 锚点");
        let ko_bound = effective_bound_language(Some("ko"), OcrMode::Auto, None).expect("ko 锚点");

        let zh_filtered = filter_mismatched_scene_segments(
            vec![
                segment_at(1000, "好的 OK", ""),
                segment_at(2000, "THEY", ""),
                segment_at(3000, "EXIT", ""),
                segment_at(4000, "안녕", ""),
            ],
            zh_bound,
        );
        assert_eq!(
            zh_filtered
                .iter()
                .map(|s| s.zh.as_str())
                .collect::<Vec<_>>(),
            vec!["好的 OK"]
        );

        let ko_filtered = filter_mismatched_scene_segments(
            vec![
                segment_at(1000, "안녕하세요", ""),
                segment_at(2000, "招牌", ""),
                segment_at(3000, "NIKE", ""),
                segment_at(4000, "OK", ""),
            ],
            ko_bound,
        );
        assert_eq!(
            ko_filtered
                .iter()
                .map(|s| s.zh.as_str())
                .collect::<Vec<_>>(),
            vec!["안녕하세요", "OK"]
        );
    }

    #[test]
    fn record_validation_rejects_misaligned_batches() {
        let frames: Vec<FrameEntry> = (1..=40).map(frame).collect();
        let good = record(0, 1, 18, "a");
        assert!(record_in_manifest(&good, &frames, 18, OcrMode::Bilingual));

        // 越界批次
        let mut out_of_range = record(3, 37, 40, "d");
        out_of_range.batch_index = 9;
        assert!(!record_in_manifest(
            &out_of_range,
            &frames,
            18,
            OcrMode::Bilingual
        ));

        // first/last 与分片不符
        let mut wrong_edges = good.clone();
        wrong_edges.first_id = 2;
        assert!(!record_in_manifest(
            &wrong_edges,
            &frames,
            18,
            OcrMode::Bilingual
        ));

        // items id 集合不完整
        let mut missing = good.clone();
        missing.items.pop();
        assert!(!record_in_manifest(
            &missing,
            &frames,
            18,
            OcrMode::Bilingual
        ));

        // 错位 id（数量相同但集合不同）
        let mut shifted = good.clone();
        for (i, item) in shifted.items.iter_mut().enumerate() {
            item.id = 2 + i as u32;
        }
        assert!(!record_in_manifest(
            &shifted,
            &frames,
            18,
            OcrMode::Bilingual
        ));

        // 模式不符
        assert!(!record_in_manifest(&good, &frames, 18, OcrMode::Zh));

        // 合法最后一批
        let tail = record(2, 37, 40, "c");
        assert!(record_in_manifest(&tail, &frames, 18, OcrMode::Bilingual));
    }

    #[test]
    fn count_valid_batches_excludes_ocr_failed_and_uses_latest_record() {
        let frames: Vec<FrameEntry> = (1..=4).map(frame).collect();
        let manifest = Manifest::new(
            VideoMeta {
                path: PathBuf::from("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 4000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            2,
            frames,
        );
        let failed_rec = BatchRecord {
            batch_index: 0,
            first_id: 1,
            last_id: 2,
            mode: OcrMode::Bilingual,
            attempts: 1,
            items: vec![
                SubtitleItem {
                    id: 1,
                    zh: "第一句".into(),
                    en: String::new(),
                },
                SubtitleItem {
                    id: 2,
                    zh: OCR_FAILED_MARKER.into(),
                    en: String::new(),
                },
            ],
        };
        let ok_rec_0 = record(0, 1, 2, "重试");
        let ok_rec_1 = record(1, 3, 4, "第二批");

        assert!(record_has_ocr_failed(&failed_rec));
        assert!(!record_has_ocr_failed(&ok_rec_0));
        // 仅有失败记录时不计入已完成批次数。
        assert_eq!(
            count_valid_batches(&manifest, std::slice::from_ref(&failed_rec)),
            0
        );
        // 失败后被成功记录覆盖则计入。
        assert_eq!(
            count_valid_batches(
                &manifest,
                &[failed_rec.clone(), ok_rec_0.clone(), ok_rec_1.clone()]
            ),
            2
        );
        // 若同批次最新记录再次失败，按最新记录为准不得计为完成。
        assert_eq!(
            count_valid_batches(&manifest, &[ok_rec_0, failed_rec, ok_rec_1]),
            1
        );
    }

    #[tokio::test]
    async fn ocr_failed_batch_is_retried_on_resume_and_replaces_old_record() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir =
            std::env::temp_dir().join(format!("ocr-pipeline-retry-failed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("frames")).unwrap();

        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=2u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            img.save(dir.join(&rel)).unwrap();
            frames.push(FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: id as u64 * 1000 + 500,
                image: rel,
                source: None,
            });
        }
        let store = TaskStore::open(&dir).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 3000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            frames,
        );
        store.save_manifest(&manifest).unwrap();
        // 批次 0 含 `[OCR_FAILED]`，批次 1 已成功；续跑应仅重跑批次 0。
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: OCR_FAILED_MARKER.into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 1,
                first_id: 2,
                last_id: 2,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 2,
                    zh: "第二句".into(),
                    en: "second".into(),
                }],
            })
            .unwrap();

        let (before_records, _) = store.load_results().unwrap();
        assert_eq!(count_valid_batches(&manifest, &before_records), 1);

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hits_srv = hits_srv.clone();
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
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let content = serde_json::json!({
                        "items": [{ "id": 1, "zh": "重试成功", "en": "retried" }]
                    })
                    .to_string();
                    let payload = serde_json::json!({
                        "choices": [{ "message": { "role": "assistant", "content": content } }],
                        "usage": { "prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60 }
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

        let output = dir.join("out.srt");
        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(output.clone()),
            api: crate::config::ApiConfig {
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

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("续跑重跑失败批次应成功");
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 1, "仅应重跑失败的批次 0");
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(report.batches_run, 1);
        assert_eq!(report.parse_failed_batches, 0);
        assert_eq!(report.failed_rows, 0);
        assert_eq!(report.items_parsed, 2);
        assert_eq!(report.segments_exported, 2);

        let srt = std::fs::read_to_string(&output).unwrap();
        assert!(
            !srt.contains(OCR_FAILED_MARKER),
            "旧失败占位不应残留在 SRT：{srt}"
        );
        assert!(srt.contains("重试成功"), "{srt}");
        assert!(srt.contains("第二句"), "{srt}");
        assert_eq!(srt.matches(" --> ").count(), 2, "不应重复输出：{srt}");

        let (after_records, _) = store.load_results().unwrap();
        assert_eq!(count_valid_batches(&manifest, &after_records), 2);

        // 再次续跑：此时全部批次均已成功，不再发 HTTP 请求（无需连通服务器）。
        let report2 = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("二次续跑应直接跳过全部批次");
        assert_eq!(report2.batches_skipped, 2);
        assert_eq!(report2.batches_run, 0);
        assert_eq!(report2.segments_exported, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn segments_exported_ignores_arrow_text_in_subtitle_body() {
        let dir = std::env::temp_dir().join(format!("ocr-pipeline-arrow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        std::fs::write(dir.join("frames/000001.jpg"), b"img").unwrap();
        let frames = vec![FrameEntry {
            id: 1,
            start_ms: 1000,
            end_ms: 2000,
            image: PathBuf::from("frames/000001.jpg"),
            source: None,
        }];
        let store = TaskStore::open(&dir).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 3000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            frames,
        );
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "A --> B".into(),
                    en: "C --> D".into(),
                }],
            })
            .unwrap();

        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ..Default::default()
        };
        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("导出应成功");
        assert_eq!(
            report.segments_exported, 1,
            "正文中的 ' --> ' 不得计为字幕段数"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- PGS 直出：合成 .sup + 原生时间戳导出 ----

    fn pgs_packet(pts: u32, segment_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(13 + payload.len());
        bytes.extend_from_slice(b"PG");
        bytes.extend_from_slice(&pts.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.push(segment_type);
        bytes.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn pgs_pcs(width: u16, height: u16, state: u8, object_count: u8) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&width.to_be_bytes());
        payload.extend_from_slice(&height.to_be_bytes());
        payload.push(0x10);
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.push(state);
        payload.push(0);
        payload.push(0);
        payload.push(object_count);
        if object_count > 0 {
            payload.extend_from_slice(&1u16.to_be_bytes());
            payload.push(0);
            payload.push(0);
            payload.extend_from_slice(&10u16.to_be_bytes());
            payload.extend_from_slice(&10u16.to_be_bytes());
        }
        payload
    }

    fn pgs_pds() -> Vec<u8> {
        vec![0, 0, 0, 16, 128, 128, 0, 1, 235, 128, 128, 255]
    }

    fn pgs_ods() -> Vec<u8> {
        let data = [
            0, 4, 0, 2, 0x00, 0x84, 0x01, 0x00, 0x00, 0x00, 0x84, 0x01, 0x00, 0x00,
        ];
        let mut payload = Vec::with_capacity(7 + data.len());
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.push(0);
        payload.push(0xc0);
        let len = data.len() as u32;
        payload.push((len >> 16) as u8);
        payload.push((len >> 8) as u8);
        payload.push(len as u8);
        payload.extend_from_slice(&data);
        payload
    }

    fn pgs_display(pts: u32, composition_state: u8) -> Vec<u8> {
        let mut sup = Vec::new();
        sup.extend(pgs_packet(
            pts,
            0x16,
            &pgs_pcs(100, 100, composition_state, 1),
        ));
        sup.extend(pgs_packet(pts, 0x14, &pgs_pds()));
        sup.extend(pgs_packet(pts, 0x15, &pgs_ods()));
        sup.extend(pgs_packet(pts, 0x80, &[]));
        sup
    }

    fn pgs_clear(pts: u32) -> Vec<u8> {
        let mut sup = Vec::new();
        sup.extend(pgs_packet(pts, 0x16, &pgs_pcs(100, 100, 0, 0)));
        sup.extend(pgs_packet(pts, 0x80, &[]));
        sup
    }

    /// 两条 PGS 字幕：1000–2000ms、2100–3000ms（文本相同且间隔仅 100ms）。
    fn sample_pgs_sup() -> Vec<u8> {
        let mut sup = Vec::new();
        sup.extend(pgs_display(90_000, 0x80));
        sup.extend(pgs_clear(180_000));
        sup.extend(pgs_display(189_000, 0x00));
        sup.extend(pgs_clear(270_000));
        sup
    }

    #[tokio::test]
    async fn pgs_native_timestamps_are_exported_without_merging() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-pgs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let task_dir = dir.join("task");
        std::fs::create_dir_all(&task_dir).unwrap();

        // 1) 合成 .sup → 渲染为 frames/000001.jpg、frames/000002.jpg。
        let sup_path = dir.join("track.sup");
        std::fs::write(&sup_path, sample_pgs_sup()).unwrap();
        let rendered =
            crate::pgs::render_pgs_sup_to_frames(&sup_path, &task_dir.join("frames"), 90).unwrap();
        assert_eq!(rendered.len(), 2);
        assert_eq!((rendered[0].start_ms, rendered[0].end_ms), (1000, 2000));
        assert_eq!((rendered[1].start_ms, rendered[1].end_ms), (2100, 3000));

        // 2) 与真实流水线一致：PGS 渲染结果 → manifest（记录 pgs_subtitle_index）。
        let entries = pgs_rendered_to_entries(&rendered).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mkv"),
                width: 100,
                height: 100,
                duration_ms: 4000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.0, 0.0, 1.0, 1.0),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            18,
            entries,
        )
        .with_pgs_subtitle_index(Some(0));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        // 文本完全相同、间隔 100ms：普通流水线会合并，PGS 必须保留两条原生时间轴。
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 2,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "同一句话".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "同一句话".into(),
                        en: String::new(),
                    },
                ],
            })
            .unwrap();

        // 3) 续跑仅导出：pgs_mode 必须从 manifest 恢复，且不触发任何网络请求。
        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ..Default::default()
        };
        let report = run(&cfg).await.expect("PGS 续跑导出");
        assert_eq!(report.segments_exported, 2, "PGS 原生时间戳不得被合并");
        assert_eq!(report.frames_kept, 2);

        let text = std::fs::read_to_string(dir.join("out.srt")).unwrap();
        assert!(
            text.contains("00:00:01,000 --> 00:00:02,000"),
            "缺少第一条原生时间戳：{text}"
        );
        assert!(
            text.contains("00:00:02,100 --> 00:00:03,000"),
            "缺少第二条原生时间戳：{text}"
        );

        // 4) 空 PGS 必须给出清晰可读错误。
        let err = pgs_rendered_to_entries(&[]).unwrap_err();
        assert!(err.to_string().contains("未解析到有效字幕画面"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pgs_native_timestamps_are_exported_without_merging_adjacent_boundaries() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-pgs-adjacent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let task_dir = dir.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        for id in 1..=2u32 {
            std::fs::write(task_dir.join(format!("frames/{id:06}.jpg")), b"stub").unwrap();
        }
        let entries = vec![
            FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 1050,
                image: "frames/000001.jpg".into(),
                source: None,
            },
            FrameEntry {
                id: 2,
                start_ms: 1050,
                end_ms: 1200,
                image: "frames/000002.jpg".into(),
                source: None,
            },
        ];
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mkv"),
                width: 100,
                height: 100,
                duration_ms: 4000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.0, 0.0, 1.0, 1.0),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            18,
            entries,
        )
        .with_pgs_subtitle_index(Some(0));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 2,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "第一句".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "第二句".into(),
                        en: String::new(),
                    },
                ],
            })
            .unwrap();

        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            min_duration_ms: 100,
            min_gap_ms: 1,
            ..Default::default()
        };
        let report = run(&cfg).await.expect("PGS 续跑导出");
        assert_eq!(report.segments_exported, 2);
        let text = std::fs::read_to_string(dir.join("out.srt")).unwrap();
        assert!(
            text.contains("00:00:01,000 --> 00:00:01,050"),
            "PGS 首条原生结束时间不得被 min_gap_ms 改写：{text}"
        );
        assert!(
            text.contains("00:00:01,050 --> 00:00:01,200"),
            "PGS 第二条原生时间轴应保留：{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pgs_export_merges_50ms_gap_only_and_keeps_1460ms_repeat() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-pgs-merge-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let task_dir = dir.join("task");
        let frames_dir = task_dir.join("frames");
        std::fs::create_dir_all(&frames_dir).unwrap();

        let entries = vec![
            FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: "frames/000001.jpg".into(),
                source: None,
            },
            FrameEntry {
                id: 2,
                start_ms: 2040,
                end_ms: 3000,
                image: "frames/000002.jpg".into(),
                source: None,
            },
            FrameEntry {
                id: 3,
                start_ms: 4460,
                end_ms: 5200,
                image: "frames/000003.jpg".into(),
                source: None,
            },
        ];
        for entry in &entries {
            std::fs::write(task_dir.join(&entry.image), b"stub").unwrap();
        }
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mkv"),
                width: 100,
                height: 100,
                duration_ms: 6000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.0, 0.0, 1.0, 1.0),
            OcrMode::Auto,
            2.0,
            DedupMode::Iou,
            512,
            18,
            entries,
        )
        .with_pgs_subtitle_index(Some(0));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 3,
                mode: OcrMode::Auto,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "重复台词".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "重复台词".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 3,
                        zh: "重复台词".into(),
                        en: String::new(),
                    },
                ],
            })
            .unwrap();

        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ..Default::default()
        };
        let report = run(&cfg).await.expect("PGS 导出兜底合并");
        assert_eq!(report.segments_exported, 2, "40ms 应合并，1460ms 应保留");
        let text = std::fs::read_to_string(dir.join("out.srt")).unwrap();
        assert!(text.contains("00:00:01,000 --> 00:00:03,000"), "{text}");
        assert!(text.contains("00:00:04,460 --> 00:00:05,200"), "{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn non_pgs_export_filters_mismatched_scene_segments() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-scene-filter-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let task_dir = dir.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        let entries = vec![
            FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: "frames/000001.jpg".into(),
                source: None,
            },
            FrameEntry {
                id: 2,
                start_ms: 2100,
                end_ms: 3000,
                image: "frames/000002.jpg".into(),
                source: None,
            },
            FrameEntry {
                id: 3,
                start_ms: 3100,
                end_ms: 4000,
                image: "frames/000003.jpg".into(),
                source: None,
            },
        ];
        for entry in &entries {
            std::fs::write(task_dir.join(&entry.image), b"stub").unwrap();
        }
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mkv"),
                width: 100,
                height: 100,
                duration_ms: 5000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.0, 0.0, 1.0, 1.0),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            entries,
        );
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 3,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "THEY".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "好的 OK".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 3,
                        zh: "OK".into(),
                        en: String::new(),
                    },
                ],
            })
            .unwrap();

        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ..Default::default()
        };
        let report = run(&cfg).await.expect("普通 OCR 续跑导出");
        assert_eq!(report.segments_exported, 2, "孤立场景词 THEY 应被拦截");
        let text = std::fs::read_to_string(dir.join("out.srt")).unwrap();
        assert!(!text.contains("THEY"), "{text}");
        assert!(text.contains("好的 OK"), "{text}");
        assert!(text.contains("OK"), "{text}");

        let _ = std::fs::remove_dir_all(&dir);

        // 显式但不支持的锚点语种（fr）不得回退到 Zh 误删法语字幕。
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-scene-filter-unsupported-anchor-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let task_dir = dir.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        let entries = vec![FrameEntry {
            id: 1,
            start_ms: 1000,
            end_ms: 2000,
            image: "frames/000001.jpg".into(),
            source: None,
        }];
        for entry in &entries {
            std::fs::write(task_dir.join(&entry.image), b"stub").unwrap();
        }
        let mut anchor = test_anchor();
        anchor.language = Some("fr".into());
        let mut region = crate::types::SubtitleRegionConfig::new(
            1,
            Roi::new(0.0, 0.0, 1.0, 1.0),
            SubtitleAlignment::default(),
        );
        region.mode = Some(OcrMode::Zh);
        region.anchor = Some(anchor);
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mkv"),
                width: 100,
                height: 100,
                duration_ms: 4000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.0, 0.0, 1.0, 1.0),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            entries,
        )
        .with_regions(vec![region]);
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "Bonjour".into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ..Default::default()
        };
        let report = run(&cfg).await.expect("不支持锚点的普通 OCR 续跑导出");
        assert_eq!(report.segments_exported, 1);
        let text = std::fs::read_to_string(dir.join("out.srt")).unwrap();
        assert!(text.contains("Bonjour"), "{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pgs_export_is_exempt_from_mismatched_scene_text_filter() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-pgs-scene-filter-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let task_dir = dir.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        let entries = vec![FrameEntry {
            id: 1,
            start_ms: 1000,
            end_ms: 2000,
            image: "frames/000001.jpg".into(),
            source: None,
        }];
        std::fs::write(task_dir.join("frames/000001.jpg"), b"stub").unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mkv"),
                width: 100,
                height: 100,
                duration_ms: 4000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.0, 0.0, 1.0, 1.0),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            entries,
        )
        .with_pgs_subtitle_index(Some(0));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "THEY".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ..Default::default()
        };
        let report = run(&cfg).await.expect("PGS 续跑导出");
        assert_eq!(report.segments_exported, 1, "PGS 轨道应豁免场景文字过滤");
        let text = std::fs::read_to_string(dir.join("out.srt")).unwrap();
        assert!(text.contains("THEY"), "PGS 原文应保留：{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn extract_pgs_frames_respects_cancellation_at_every_step() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-pgs-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let video = dir.join("movie.mkv");
        std::fs::write(&video, b"dummy").unwrap();

        let sup_source = dir.join("source.sup");
        std::fs::write(&sup_source, sample_pgs_sup()).unwrap();

        // 假 ffmpeg：直接把最后一个参数作为输出路径，写入合成 .sup。
        let fake_ffmpeg = dir.join("fake-ffmpeg.sh");
        std::fs::write(
            &fake_ffmpeg,
            format!(
                "#!/bin/sh\nfor arg do out=\"$arg\"; done\ncp \"{}\" \"$out\"\n",
                sup_source.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let tools = FfmpegTools {
            ffmpeg: fake_ffmpeg,
            ffprobe: PathBuf::from("/bin/true"),
        };

        // 1) 进入提取前已取消：绝不调用 ffmpeg，也不创建 track.sup。
        let task_pre = dir.join("task-pre");
        std::fs::create_dir_all(&task_pre).unwrap();
        let cancel_pre = Arc::new(AtomicBool::new(true));
        let hooks_pre = PipelineHooks::default().with_cancel(cancel_pre);
        let res_pre = extract_pgs_frames(&tools, &video, 0, &task_pre, &hooks_pre).unwrap();
        assert!(res_pre.cancelled);
        assert!(!task_pre.join("track.sup").exists());

        // 2) 提取 .sup 后取消：用 ProgressCallback 在 Extract 开始后置位取消，模拟“提取 .sup 完成后检测到取消”。
        let task_post = dir.join("task-post");
        std::fs::create_dir_all(&task_post).unwrap();
        let cancel_post = Arc::new(AtomicBool::new(false));
        let cancel_trigger = cancel_post.clone();
        let hooks_post = PipelineHooks::default()
            .with_cancel(cancel_post)
            .with_progress(move |_| {
                cancel_trigger.store(true, Ordering::Relaxed);
            });
        let res_post = extract_pgs_frames(&tools, &video, 0, &task_post, &hooks_post).unwrap();
        assert!(res_post.cancelled);
        assert!(task_post.join("track.sup").is_file());
        assert!(!task_post.join("frames").join("000001.jpg").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aspect_warning_threshold_is_five_percent() {
        let base = VideoMeta {
            path: "a.mkv".into(),
            width: 1920,
            height: 800,
            duration_ms: 0,
            fps: 24.0,
            bit_depth: None,
            codec: None,
            pix_fmt: None,
            subtitle_streams: Vec::new(),
            container: None,
            audio_codec: None,
        };
        let same = VideoMeta {
            path: "b.mkv".into(),
            ..base.clone()
        };
        let off = VideoMeta {
            path: "c.mkv".into(),
            height: 900,
            ..base.clone()
        };
        let warnings = check_aspect_ratios(&base, &[same, off]);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].path, PathBuf::from("c.mkv"));
        assert!(warnings[0].deviation_percent > 5.0);
    }

    #[test]
    fn resolve_task_dir_prefers_resume_then_explicit() {
        let mut cfg = RunConfig {
            input: Some("/tmp/movie.mkv".into()),
            task_dir: Some("/tmp/task-x".into()),
            ..Default::default()
        };
        assert_eq!(resolve_task_dir(&cfg), PathBuf::from("/tmp/task-x"));
        cfg.resume_dir = Some("/tmp/task-resume".into());
        assert_eq!(resolve_task_dir(&cfg), PathBuf::from("/tmp/task-resume"));
    }

    #[test]
    fn stitch_and_export_config_are_carried() {
        let cfg = RunConfig {
            roi: Some(Roi::new(0.1, 0.85, 0.8, 0.1)),
            export: ExportMode::Zh,
            encoding: Encoding::Utf8Bom,
            ..Default::default()
        };
        assert_eq!(cfg.export, ExportMode::Zh);
        assert_eq!(cfg.encoding, Encoding::Utf8Bom);
        assert_eq!(cfg.dedup_mode, DedupMode::Iou);
    }

    #[tokio::test]
    async fn failed_batch_emits_immediately_with_accumulated_tokens() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let dir =
            std::env::temp_dir().join(format!("ocr-pipeline-fail-event-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let frames_dir = dir.join("frames");
        std::fs::create_dir_all(&frames_dir).unwrap();

        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=5u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            img.save(dir.join(&rel)).unwrap();
            frames.push(FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: id as u64 * 1000 + 500,
                image: rel,
                source: None,
            });
        }
        let store = TaskStore::open(&dir).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 6000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            frames,
        );
        store.save_manifest(&manifest).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let req_seq = Arc::new(AtomicUsize::new(0));
        let first_ok_done = Arc::new(Notify::new());
        let fail_event_seen = Arc::new(Notify::new());

        let seq_srv = req_seq.clone();
        let first_ok_srv = first_ok_done.clone();
        let fail_seen_srv = fail_event_seen.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let seq_srv = seq_srv.clone();
                let first_ok_srv = first_ok_srv.clone();
                let fail_seen_srv = fail_seen_srv.clone();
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
                    let idx = seq_srv.fetch_add(1, Ordering::SeqCst);
                    if idx == 1 {
                        // 等待首个成功批次累计到 token 后，再触发失败响应。
                        let _ =
                            tokio::time::timeout(Duration::from_secs(2), first_ok_srv.notified())
                                .await;
                        let body = r#"{"error":{"message":"invalid api key"}}"#;
                        let resp = format!(
                            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else {
                        if idx >= 2 {
                            // 后续并发批次阻塞至失败事件被回调立即收到，验证失败不等待全部调度结束。
                            let _ = tokio::time::timeout(
                                Duration::from_secs(2),
                                fail_seen_srv.notified(),
                            )
                            .await;
                        }
                        let content = serde_json::json!({
                            "items": [{ "id": 1, "zh": format!("行{idx}"), "en": "line" }]
                        })
                        .to_string();
                        let payload = serde_json::json!({
                            "choices": [{ "message": { "role": "assistant", "content": content } }],
                            "usage": { "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120 }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                    let _ = stream.flush().await;
                });
            }
        });

        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let first_ok_cb = first_ok_done.clone();
        let fail_seen_cb = fail_event_seen.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
            if ev.stage == PipelineStage::Recognize && !ev.batch_failed && ev.tokens >= 120 {
                first_ok_cb.notify_waiters();
            }
            if ev.batch_failed {
                fail_seen_cb.notify_waiters();
            }
        });

        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(dir.join("out.srt")),
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 3,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let report = run_with(&cfg, hooks).await.expect("流水线应完成其余批次");
        server.abort();

        let captured = events.lock().unwrap();
        let failed_ev = captured
            .iter()
            .find(|ev| ev.batch_failed)
            .expect("应收到失败批次实时事件");
        assert!(
            failed_ev.tokens >= 120,
            "失败事件必须携带已累计 token，实际为 {}",
            failed_ev.tokens
        );
        assert_eq!(failed_ev.failed_batches, 1);
        assert_eq!(failed_ev.failed_batch_indices.len(), 1);
        assert_eq!(report.batch_errors, 1);
        assert_eq!(report.usage.total_tokens, 480);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dual_roi_resume_accumulates_progress_and_handles_missing_secondary_manifest() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir =
            std::env::temp_dir().join(format!("ocr-pipeline-dual-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let primary_frames_dir = dir.join("frames");
        let secondary_dir = dir.join("secondary");
        let secondary_frames_dir = secondary_dir.join("frames");
        std::fs::create_dir_all(&primary_frames_dir).unwrap();
        std::fs::create_dir_all(&secondary_frames_dir).unwrap();

        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let make_frames = |base_dir: &Path, count: u32, offset_ms: u64| -> Vec<FrameEntry> {
            (1..=count)
                .map(|id| {
                    let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
                    img.save(base_dir.join(&rel)).unwrap();
                    FrameEntry {
                        id,
                        start_ms: offset_ms + id as u64 * 1000,
                        end_ms: offset_ms + id as u64 * 1000 + 500,
                        image: rel,
                        source: None,
                    }
                })
                .collect()
        };

        let video_meta = VideoMeta {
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
        };

        // 1) 主框 manifest 持久化双框配置（2 批），且已完成第 1 批；副框 manifest 已存在（1 批未完成）。
        let primary_store = TaskStore::open(&dir).unwrap();
        let primary_manifest = Manifest::new(
            video_meta.clone(),
            Roi::new(0.0, 0.5, 1.0, 0.5),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            make_frames(&dir, 2, 0),
        )
        .with_dual_roi(
            SubtitleAlignment::An1,
            Some(Roi::new(0.0, 0.0, 1.0, 0.5)),
            SubtitleAlignment::An9,
        );
        primary_store.save_manifest(&primary_manifest).unwrap();
        primary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "主旧".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let secondary_store = TaskStore::open(&secondary_dir).unwrap();
        let secondary_manifest = Manifest::new(
            video_meta.clone(),
            Roi::new(0.0, 0.0, 1.0, 0.5),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            make_frames(&secondary_dir, 1, 5000),
        );
        secondary_store.save_manifest(&secondary_manifest).unwrap();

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
                        "items": [{ "id": 1, "zh": "识别", "en": "ok" }]
                    })
                    .to_string();
                    let payload = serde_json::json!({
                        "choices": [{ "message": { "role": "assistant", "content": content } }],
                        "usage": { "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120 }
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

        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
        });

        // 续跑配置不显式传 secondary_roi / alignment，应从主框 manifest.json 自动恢复。
        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(dir.join("out.srt")),
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 3,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let report = run_with(&cfg, hooks).await.expect("双框续跑应成功");

        assert_eq!(report.batches_total, 3);
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(report.batches_run, 2);
        assert_eq!(report.usage.total_tokens, 240);
        assert_eq!(report.usage.prompt_tokens, 200);
        assert_eq!(report.usage.completion_tokens, 40);

        let srt = std::fs::read_to_string(dir.join("out.srt")).unwrap();
        assert!(srt.contains("{\\an1}主旧"), "主框位置标签应恢复：{srt}");
        assert!(srt.contains("{\\an9}识别"), "副框位置标签应恢复：{srt}");

        // 副框阶段所有进度事件必须在主框已完成基数上累加，绝不归零。
        {
            let captured = events.lock().unwrap();
            let after_primary = captured
                .iter()
                .skip_while(|e| e.batches_total == 2)
                .collect::<Vec<_>>();
            assert!(!after_primary.is_empty());
            for ev in &after_primary {
                assert!(
                    ev.batches_done >= 2 && ev.batches_total >= 2,
                    "副框进度不应归零：{ev:?}"
                );
                assert!(
                    ev.tokens >= 120 && ev.prompt_tokens >= 100 && ev.completion_tokens >= 20,
                    "副框 Token 不应归零：{ev:?}"
                );
            }
        }

        // 2) 当 secondary/manifest.json 缺失但仍留有旧产物时，必须前置拒绝续跑并保持旧产物完好。
        let secondary_results_path = secondary_dir.join(crate::RESULTS_FILE);
        let secondary_frame_path = secondary_dir.join("frames/000001.jpg");
        let secondary_results_before = std::fs::read(&secondary_results_path).unwrap();
        let secondary_frame_before = std::fs::read(&secondary_frame_path).unwrap();
        std::fs::remove_file(secondary_dir.join(crate::MANIFEST_FILE)).unwrap();
        let err = run_with(&cfg, PipelineHooks::default()).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            matches!(err, OcrError::Config(_)),
            "缺子清单且存在旧产物应返回 Config 错误：{msg}"
        );
        assert!(
            msg.contains("旧产物")
                && msg.contains("缺少 manifest.json")
                && msg.contains("请新建任务目录"),
            "错误文案应明确提示旧产物与新建任务目录，实际：{msg}"
        );
        assert_eq!(
            std::fs::read(&secondary_results_path).unwrap(),
            secondary_results_before,
            "拒绝续跑不得清除或改写旧 results.jsonl"
        );
        assert_eq!(
            std::fs::read(&secondary_frame_path).unwrap(),
            secondary_frame_before,
            "拒绝续跑不得删除旧 frames 产物"
        );

        // 3) 缺子清单且无任何旧产物时，应允许从主清单恢复配置并重建子区域。
        #[cfg(unix)]
        {
            std::fs::remove_dir_all(&secondary_dir).unwrap();
            let fake_root = dir.join("fake_video_src");
            std::fs::create_dir_all(&fake_root).unwrap();
            let (fake_video, ffmpeg, ffprobe) = setup_fake_extract_video(&fake_root);
            let mut rebuild_cfg = cfg.clone();
            rebuild_cfg.input = Some(fake_video);
            rebuild_cfg.ffmpeg_path = Some(ffmpeg);
            rebuild_cfg.ffprobe_path = Some(ffprobe);
            rebuild_cfg.fps = 2.0;
            rebuild_cfg.min_duration_ms = 0;
            rebuild_cfg.min_gap_ms = 0;
            rebuild_cfg.text_det_dedup = false;
            rebuild_cfg.pixel_diff_thresh = 0;
            rebuild_cfg.batch_size = 4;
            rebuild_cfg.stitch_width = 512;
            let report = run_with(&rebuild_cfg, PipelineHooks::default())
                .await
                .expect("缺子清单且无旧产物时应从主清单恢复并重建子区域");
            assert!(!report.cancelled);
            assert!(report.segments_exported >= 1);
            let rebuilt = TaskStore::open(&secondary_dir)
                .unwrap()
                .load_manifest()
                .unwrap();
            assert!(
                rebuilt.regions.is_empty(),
                "重建的副区域清单仍应保持 regions=[]"
            );
            assert_eq!(
                rebuilt.effective_style_rule, None,
                "旧清单缺 style_rule / effective_style_rule 时应按 None 兼容恢复"
            );
        }

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multi_region_export_applies_per_track_timeline_rules_independently() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-multi-track-timeline-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let primary_frames_dir = dir.join("frames");
        let secondary_dir = dir.join("secondary");
        let secondary_frames_dir = secondary_dir.join("frames");
        std::fs::create_dir_all(&primary_frames_dir).unwrap();
        std::fs::create_dir_all(&secondary_frames_dir).unwrap();

        let write_frame = |base: &Path, id: u32, start_ms: u64, end_ms: u64| {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            std::fs::write(base.join(&rel), b"stub").unwrap();
            FrameEntry {
                id,
                start_ms,
                end_ms,
                image: rel,
                source: None,
            }
        };
        let video_meta = VideoMeta {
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
        };
        // 主轨同轨道连续字幕 [1000,2000]、[2000,3000]；副轨双语行 [1000,3000] 横跨二者。
        let primary_store = TaskStore::open(&dir).unwrap();
        let primary_manifest = Manifest::new(
            video_meta.clone(),
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            2,
            vec![
                write_frame(&dir, 1, 1000, 2000),
                write_frame(&dir, 2, 2000, 3000),
            ],
        )
        .with_dual_roi(
            SubtitleAlignment::An2,
            Some(Roi::new(0.1, 0.05, 0.8, 0.1)),
            SubtitleAlignment::An8,
        );
        primary_store.save_manifest(&primary_manifest).unwrap();
        primary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 2,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "上行一".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "上行二".into(),
                        en: String::new(),
                    },
                ],
            })
            .unwrap();

        let secondary_store = TaskStore::open(&secondary_dir).unwrap();
        let secondary_manifest = Manifest::new(
            video_meta,
            Roi::new(0.1, 0.05, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            vec![write_frame(&secondary_dir, 1, 1000, 3000)],
        );
        secondary_store.save_manifest(&secondary_manifest).unwrap();
        secondary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "下行一".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let output = dir.join("out.srt");
        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(output.clone()),
            api: test_api(),
            ..Default::default()
        };
        let report = run(&cfg).await.expect("多框区续跑导出应成功");
        assert_eq!(report.segments_exported, 3);
        let srt = std::fs::read_to_string(&output).unwrap();
        assert!(
            srt.contains("1\n00:00:01,000 --> 00:00:03,000\n{\\an8}下行一\n\n"),
            "副轨位于画面上方应排在最前，且不得被主轨相邻段误裁剪：{srt}"
        );
        assert!(
            srt.contains("2\n00:00:01,000 --> 00:00:01,999\n上行一\n\n"),
            "主轨相邻同轨段应退让 1ms：{srt}"
        );
        assert!(
            srt.contains("3\n00:00:02,000 --> 00:00:03,000\n上行二\n\n"),
            "主轨第二段不得被跨轨重叠裁剪：{srt}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn low_rpm_pipeline_cancellation_stops_without_marking_batch_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir =
            std::env::temp_dir().join(format!("ocr-pipeline-rpm-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let frames_dir = dir.join("frames");
        std::fs::create_dir_all(&frames_dir).unwrap();

        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=4u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            img.save(dir.join(&rel)).unwrap();
            frames.push(FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: id as u64 * 1000 + 500,
                image: rel,
                source: None,
            });
        }
        let store = TaskStore::open(&dir).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 5000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            frames,
        );
        store.save_manifest(&manifest).unwrap();

        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hits_srv = hits_srv.clone();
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
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let content = serde_json::json!({
                        "items": [{ "id": 1, "zh": "第一批", "en": "one" }]
                    })
                    .to_string();
                    let payload = serde_json::json!({
                        "choices": [{ "message": { "role": "assistant", "content": content } }],
                        "usage": { "prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60 }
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

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_cb = cancel.clone();
        let hooks = PipelineHooks::default()
            .with_cancel(cancel)
            .with_progress(move |ev| {
                if ev.stage == PipelineStage::Recognize && ev.batches_done >= 1 {
                    cancel_cb.store(true, Ordering::Relaxed);
                }
            });

        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(dir.join("out.srt")),
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 4,
                timeout_secs: 5,
                json_object: true,
                rpm: Some(1), // 60s 间隔
                ..Default::default()
            },
            ..Default::default()
        };

        let started = Instant::now();
        let report = run_with(&cfg, hooks).await.expect("低 RPM 取消不应报错");
        server.abort();

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "取消耗时过长：{:?}",
            started.elapsed()
        );
        assert!(report.cancelled);
        assert_eq!(report.batch_errors, 0, "取消不得被记为批次失败");
        assert!(report.failed_batch_indices.is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 1, "取消后不得继续发包");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn write_fake_vad_ffprobe(script_path: &Path, log_path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let log = log_path.display();
        std::fs::write(
            script_path,
            format!(
                r#"#!/bin/sh
printf 'ffprobe %s\n' "$*" >> '{log}'
case " $* " in
  *" -show_format "*)
    printf '%s\n' '{{"format":{{"duration":"30.0"}},"streams":[{{"codec_type":"video","width":320,"height":240,"r_frame_rate":"25/1","avg_frame_rate":"25/1"}}]}}'
    ;;
  *" -select_streams a:0 "*)
    printf 'audio\n'
    ;;
  *)
    printf '0\n'
    ;;
esac
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vad_partial_resume_uses_primary_manifest_video_path_once() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-vad-partial-resume-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let video = dir.join("primary-manifest-video.mp4");
        std::fs::write(&video, b"dummy").unwrap();
        let log = dir.join("tools.log");
        let fake_ffprobe = dir.join("fake-ffprobe.sh");
        write_fake_vad_ffprobe(&fake_ffprobe, &log);
        let fake_ffmpeg = dir.join("fake-ffmpeg.sh");
        std::fs::write(
            &fake_ffmpeg,
            format!(
                "#!/bin/sh\nprintf 'ffmpeg %s\\n' \"$*\" >> '{}'\nexit 0\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let video_meta = VideoMeta {
            path: video.clone(),
            width: 320,
            height: 240,
            duration_ms: 30_000,
            fps: 25.0,
            bit_depth: None,
            codec: None,
            pix_fmt: None,
            subtitle_streams: Vec::new(),
            container: None,
            audio_codec: None,
        };
        let primary_manifest = Manifest::new(
            video_meta.clone(),
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            8,
            Vec::new(),
        )
        .with_dual_roi(
            SubtitleAlignment::An2,
            Some(Roi::new(0.1, 0.05, 0.8, 0.1)),
            SubtitleAlignment::An8,
        );
        TaskStore::open(&dir)
            .unwrap()
            .save_manifest(&primary_manifest)
            .unwrap();

        let mut cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ffmpeg_path: Some(fake_ffmpeg.clone()),
            ffprobe_path: Some(fake_ffprobe.clone()),
            ..Default::default()
        };
        cfg.vad.enabled = true;

        // 反例 ①：主区有 manifest、次区缺失，input=None 时 VAD 与次区抽帧都应使用主 manifest 的 video.path。
        let err = run_with(&cfg, PipelineHooks::default())
            .await
            .expect_err("假 ffmpeg 无 rawvideo 帧，次区抽帧应失败");
        let logs = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(!logs.is_empty(), "次区抽帧应调用假工具：{err}");

        let pcm_lines: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("pcm_f32le"))
            .collect();
        assert_eq!(pcm_lines.len(), 1, "VAD 音频解码应恰好调用一次：{logs}");
        assert!(
            pcm_lines[0].contains(video.to_string_lossy().as_ref()),
            "VAD 应使用主 manifest 的 video.path：{}",
            pcm_lines[0]
        );
        let extract_lines: Vec<&str> = logs
            .lines()
            .filter(|line| line.starts_with("ffmpeg ") && line.contains("rawvideo"))
            .collect();
        assert!(!extract_lines.is_empty(), "次区抽帧应启动：{logs}");
        assert!(
            extract_lines
                .iter()
                .all(|line| line.contains(video.to_string_lossy().as_ref())),
            "次区抽帧应使用主 manifest 的 video.path：{extract_lines:?}"
        );

        // 反例 ②：补上次区 manifest 后，全部区域命中续跑，VAD 与抽帧调用均为零。
        let dir2 = dir.join("both-hit");
        let secondary_dir = dir2.join("secondary");
        std::fs::create_dir_all(&secondary_dir).unwrap();
        let video2 = dir.join("both-hit-video.mp4");
        std::fs::write(&video2, b"dummy").unwrap();
        let log2 = dir.join("tools-both-hit.log");
        let fake_ffprobe2 = dir.join("fake-ffprobe2.sh");
        write_fake_vad_ffprobe(&fake_ffprobe2, &log2);
        let fake_ffmpeg2 = dir.join("fake-ffmpeg2.sh");
        std::fs::write(
            &fake_ffmpeg2,
            format!(
                "#!/bin/sh\nprintf 'ffmpeg %s\\n' \"$*\" >> '{}'\nexit 0\n",
                log2.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ffmpeg2, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut video_meta2 = video_meta;
        video_meta2.path = video2;
        let primary_manifest2 = Manifest::new(
            video_meta2.clone(),
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            8,
            Vec::new(),
        )
        .with_dual_roi(
            SubtitleAlignment::An2,
            Some(Roi::new(0.1, 0.05, 0.8, 0.1)),
            SubtitleAlignment::An8,
        );
        TaskStore::open(&dir2)
            .unwrap()
            .save_manifest(&primary_manifest2)
            .unwrap();
        let secondary_manifest = Manifest::new(
            video_meta2,
            Roi::new(0.1, 0.05, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            8,
            Vec::new(),
        );
        TaskStore::open(&secondary_dir)
            .unwrap()
            .save_manifest(&secondary_manifest)
            .unwrap();

        let mut cfg2 = RunConfig {
            resume_dir: Some(dir2.clone()),
            output: Some(dir.join("out2.srt")),
            api: test_api(),
            ffmpeg_path: Some(fake_ffmpeg2),
            ffprobe_path: Some(fake_ffprobe2),
            ..Default::default()
        };
        cfg2.vad.enabled = true;
        let report = run_with(&cfg2, PipelineHooks::default())
            .await
            .expect("全部区域命中 manifest 时应直接续跑成功");
        assert_eq!(report.segments_exported, 0);
        let logs2 = std::fs::read_to_string(&log2).unwrap_or_default();
        // 反例 ② 新契约：无缓存老任务的纯续跑仍须检测 VAD 一次以保障后置精修，
        // 但不得重新抽帧；检测成功后写任务级缓存。
        let pcm_lines2: Vec<&str> = logs2
            .lines()
            .filter(|line| line.contains("pcm_f32le"))
            .collect();
        assert_eq!(
            pcm_lines2.len(),
            1,
            "无缓存纯续跑应恰好检测一次 VAD：{logs2}"
        );
        assert!(
            pcm_lines2[0].contains("both-hit-video.mp4"),
            "纯续跑 VAD 应使用主 manifest 的 video.path：{}",
            pcm_lines2[0]
        );
        assert!(
            !logs2
                .lines()
                .any(|line| line.starts_with("ffmpeg ") && line.contains("rawvideo")),
            "全部区域命中 manifest 时不应重新抽帧：{logs2}"
        );
        assert!(
            dir2.join("vad_segments.json").is_file(),
            "VAD 检测成功后应原子写入任务级缓存"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vad_cancellation_pre_set_and_mid_stream_reaps_worker() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-vad-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let video = dir.join("movie.mp4");
        std::fs::write(&video, b"dummy").unwrap();

        // ① 调用前已取消：不启动 VAD 与区域抽帧，报告 cancelled=true，不写 manifest。
        let pre_task = dir.join("pre-task");
        let pre_log = dir.join("pre.log");
        let fake_ffprobe_pre = dir.join("fake-ffprobe-pre.sh");
        write_fake_vad_ffprobe(&fake_ffprobe_pre, &pre_log);
        let fake_ffmpeg_pre = dir.join("fake-ffmpeg-pre.sh");
        std::fs::write(
            &fake_ffmpeg_pre,
            format!(
                "#!/bin/sh\nprintf 'ffmpeg %s\\n' \"$*\" >> '{}'\nexit 0\n",
                pre_log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ffmpeg_pre, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg_pre = RunConfig {
            input: Some(video.clone()),
            roi: Some(Roi::new(0.1, 0.8, 0.8, 0.1)),
            task_dir: Some(pre_task.clone()),
            output: Some(dir.join("pre.srt")),
            api: test_api(),
            ffmpeg_path: Some(fake_ffmpeg_pre),
            ffprobe_path: Some(fake_ffprobe_pre),
            ..Default::default()
        };
        cfg_pre.vad.enabled = true;
        let cancel_pre = Arc::new(AtomicBool::new(true));
        let report_pre = run_with(&cfg_pre, PipelineHooks::default().with_cancel(cancel_pre))
            .await
            .expect("预先取消应按取消语义返回");
        assert!(report_pre.cancelled);
        assert!(!pre_task.join(crate::MANIFEST_FILE).exists());
        let pre_logs = std::fs::read_to_string(&pre_log).unwrap_or_default();
        assert!(
            pre_logs.is_empty(),
            "预先取消不应调用 VAD/抽帧工具：{pre_logs}"
        );

        // ② 首块 PCM 之后取消且不主动 EOF：阻塞读应被立即唤醒，子进程被回收。
        let marker = dir.join("first-chunk.marker");
        let pid_file = dir.join("fake-ffmpeg.pid");
        let mid_task = dir.join("mid-task");
        let mid_log = dir.join("mid.log");
        let fake_ffprobe = dir.join("fake-ffprobe.sh");
        write_fake_vad_ffprobe(&fake_ffprobe, &mid_log);
        let fake_ffmpeg = dir.join("fake-ffmpeg.sh");
        std::fs::write(
            &fake_ffmpeg,
            format!(
                r#"#!/bin/sh
printf 'ffmpeg %s\n' "$*" >> '{}'
case " $* " in
  *" -acodec pcm_f32le "*)
    echo $$ > '{}'
    head -c 2048 /dev/zero
    sleep 1
    touch '{}'
    exec sleep 30
    ;;
esac
exit 0
"#,
                mid_log.display(),
                pid_file.display(),
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = RunConfig {
            input: Some(video),
            roi: Some(Roi::new(0.1, 0.8, 0.8, 0.1)),
            task_dir: Some(mid_task.clone()),
            output: Some(dir.join("mid.srt")),
            api: test_api(),
            ffmpeg_path: Some(fake_ffmpeg),
            ffprobe_path: Some(fake_ffprobe),
            ..Default::default()
        };
        cfg.vad.enabled = true;
        let cancel = Arc::new(AtomicBool::new(false));
        let hooks = PipelineHooks::default().with_cancel(cancel.clone());

        let started = Instant::now();
        let trigger = {
            let marker = marker.clone();
            let cancel = cancel.clone();
            async move {
                for _ in 0..500 {
                    if marker.is_file() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert!(marker.is_file(), "假 ffmpeg 未写出首块 PCM");
                tokio::time::sleep(Duration::from_millis(150)).await;
                cancel.store(true, Ordering::Relaxed);
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(run_with(&cfg, hooks), trigger)
        })
        .await
        .expect("VAD 阶段取消应在测试时限内返回");
        let report = result.expect("VAD 阶段取消应按取消语义返回");
        assert!(report.cancelled, "取消应返回 cancelled=true");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "取消响应过慢：{:?}",
            started.elapsed()
        );
        assert!(
            !mid_task.join(crate::MANIFEST_FILE).exists(),
            "取消后不得写完成 manifest"
        );
        let mid_logs = std::fs::read_to_string(&mid_log).unwrap_or_default();
        let pcm_lines: Vec<&str> = mid_logs
            .lines()
            .filter(|line| line.contains("pcm_f32le"))
            .collect();
        assert_eq!(pcm_lines.len(), 1, "VAD 音频解码应只启动一次：{mid_logs}");
        assert!(
            !mid_logs
                .lines()
                .any(|line| line.starts_with("ffmpeg ") && line.contains("rawvideo")),
            "取消后不得启动区域抽帧：{mid_logs}"
        );

        let pid_text = std::fs::read_to_string(&pid_file).expect("假 ffmpeg 应写出 PID");
        let pid = pid_text.trim();
        assert!(!pid.is_empty());
        let proc_path = PathBuf::from(format!("/proc/{pid}"));
        if Path::new("/proc").is_dir() {
            assert!(
                !proc_path.exists(),
                "取消后 FFmpeg 子进程未回收（仍存在 {:?}）",
                proc_path
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn frame_detection_meta_excludes_filtered_keyframes_after_merge() {
        let frames = vec![
            FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 1500,
                image: "frames/000001.jpg".into(),
                source: None,
            },
            FrameEntry {
                id: 2,
                start_ms: 1500,
                end_ms: 1700,
                image: "frames/000002.jpg".into(),
                source: None,
            },
            FrameEntry {
                id: 3,
                start_ms: 1700,
                end_ms: 2000,
                image: "frames/000003.jpg".into(),
                source: None,
            },
        ];
        let metadatas = vec![
            FrameDetectionMeta {
                start_ms: 1000,
                end_ms: 1500,
                max_det_confidence: 0.60,
                frame_count: 3,
            },
            FrameDetectionMeta {
                start_ms: 1500,
                end_ms: 1700,
                max_det_confidence: 0.99,
                frame_count: 2,
            },
            FrameDetectionMeta {
                start_ms: 1700,
                end_ms: 2000,
                max_det_confidence: 0.70,
                frame_count: 4,
            },
        ];
        let mut records = BTreeMap::new();
        records.insert(
            0,
            BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 3,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "A".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "   ".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 3,
                        zh: "A".into(),
                        en: String::new(),
                    },
                ],
            },
        );
        let mut report = PipelineReport::default();
        let raw = build_segments_with_meta(&frames, &records, &metadatas, &mut report);
        let projected = project_segments_for_export_with_meta(raw, ExportMode::Zh);
        let mut items = projected;
        merge_adjacent_with_meta(&mut items, &[]);
        assert_eq!(items.len(), 1);
        assert_eq!(
            (items[0].segment.start_ms, items[0].segment.end_ms),
            (1000, 2000)
        );
        let (confidence, count) = frame_detection_meta_summary(items[0].meta.as_ref());
        assert!((confidence - 0.70).abs() < 1e-6, "confidence={confidence}");
        assert_eq!(count, 7);

        // 空 sidecar / 缺失元数据必须安全返回 (0.0, 0) 且不影响 SRT 生成。
        let (empty_confidence, empty_count) = frame_detection_meta_summary(None);
        assert_eq!((empty_confidence, empty_count), (0.0, 0));
        let srt = srt::render_srt(&[items[0].segment.clone()], ExportMode::Zh);
        assert!(srt.contains("00:00:01,000 --> 00:00:02,000"));
        assert!(srt.contains("A"));
    }

    fn segment_item(
        start_ms: u64,
        end_ms: u64,
        zh: &str,
        confidence: f32,
        frame_count: u32,
    ) -> SegmentWithMeta {
        SegmentWithMeta {
            segment: Segment {
                start_ms,
                end_ms,
                zh: zh.into(),
                en: String::new(),
            },
            meta: Some(FrameDetectionMeta {
                start_ms,
                end_ms,
                max_det_confidence: confidence,
                frame_count,
            }),
            is_vad_gap_rescue: false,
        }
    }

    #[test]
    fn vad_merge_blocked_pipeline_preserves_quote_case_and_identical_gap() {
        let vads = [
            SpeechSegment {
                start_ms: 26_876,
                end_ms: 27_556,
            },
            SpeechSegment {
                start_ms: 28_124,
                end_ms: 29_156,
            },
        ];
        let build = |second_text: &str| {
            vec![
                segment_item(27_000, 28_333, "是吗", 0.9, 1),
                segment_item(28_333, 30_667, second_text, 0.8, 1),
            ]
        };
        // 3358 + 3359（后句带引号）：保留两条与后句引号。
        let mut quoted = build("\"是吗\"");
        let segments: Vec<Segment> = quoted.iter().map(|item| item.segment.clone()).collect();
        let blocked = srt::compute_vad_merge_block_boundaries(
            &segments,
            &vads,
            500,
            srt::VAD_MERGE_SILENCE_GAP_MS,
            EndTimeMode::NextFrame,
        );
        assert_eq!(blocked, vec![true]);
        merge_adjacent_with_meta(&mut quoted, &blocked);
        assert_eq!(quoted.len(), 2);
        assert_eq!(quoted[0].segment.zh, "是吗");
        assert_eq!(quoted[1].segment.zh, "\"是吗\"");
        assert_eq!(
            (
                quoted[0].segment.start_ms,
                quoted[0].segment.end_ms,
                quoted[1].segment.start_ms,
                quoted[1].segment.end_ms
            ),
            (27_000, 28_333, 28_333, 30_667)
        );

        // 同组 VAD 下两条完全同文：209ms 竞争剔除 + 568ms 静音断档同样禁合并。
        let mut same_text = build("是吗");
        let segments: Vec<Segment> = same_text.iter().map(|item| item.segment.clone()).collect();
        let blocked = srt::compute_vad_merge_block_boundaries(
            &segments,
            &vads,
            500,
            srt::VAD_MERGE_SILENCE_GAP_MS,
            EndTimeMode::NextFrame,
        );
        assert_eq!(blocked, vec![true]);
        merge_adjacent_with_meta(&mut same_text, &blocked);
        assert_eq!(same_text.len(), 2);
        assert_eq!(same_text[0].segment.end_ms, 28_333);
        assert_eq!(same_text[1].segment.start_ms, 28_333);
    }

    #[test]
    fn vad_merge_allows_same_voice_positive_cases_with_meta() {
        let vads = [SpeechSegment {
            start_ms: 900,
            end_ms: 3_100,
        }];
        // 228 + 229：仅空格差异、同人声段，正常合并并聚合元数据。
        let mut space_pair = vec![
            segment_item(1_000, 2_000, "你好 世界", 0.6, 3),
            segment_item(2_100, 3_000, "你好世界", 0.95, 2),
        ];
        let segments: Vec<Segment> = space_pair.iter().map(|item| item.segment.clone()).collect();
        let blocked = srt::compute_vad_merge_block_boundaries(
            &segments,
            &vads,
            500,
            srt::VAD_MERGE_SILENCE_GAP_MS,
            EndTimeMode::NextFrame,
        );
        assert_eq!(blocked, vec![false]);
        merge_adjacent_with_meta(&mut space_pair, &blocked);
        assert_eq!(space_pair.len(), 1);
        assert_eq!(
            (
                space_pair[0].segment.start_ms,
                space_pair[0].segment.end_ms,
                space_pair[0].segment.zh.as_str()
            ),
            (1_000, 3_000, "你好 世界")
        );
        let (confidence, frame_count) = frame_detection_meta_summary(space_pair[0].meta.as_ref());
        assert!((confidence - 0.95).abs() < 1e-6);
        assert_eq!(frame_count, 5);

        // 3360 + 3361：同文同人声段，正常合并。
        let mut same_pair = vec![
            segment_item(1_000, 2_000, "是吗", 0.6, 1),
            segment_item(2_100, 3_000, "是吗", 0.7, 1),
        ];
        let segments: Vec<Segment> = same_pair.iter().map(|item| item.segment.clone()).collect();
        let blocked = srt::compute_vad_merge_block_boundaries(
            &segments,
            &vads,
            500,
            srt::VAD_MERGE_SILENCE_GAP_MS,
            EndTimeMode::NextFrame,
        );
        assert_eq!(blocked, vec![false]);
        merge_adjacent_with_meta(&mut same_pair, &blocked);
        assert_eq!(same_pair.len(), 1);
        assert_eq!(same_pair[0].segment.end_ms, 3_000);
    }

    #[test]
    fn vad_merge_chain_precomputed_boundaries_keep_meta_and_timeline() {
        let vads = [
            SpeechSegment {
                start_ms: 500,
                end_ms: 900,
            },
            SpeechSegment {
                start_ms: 1_000,
                end_ms: 1_060,
            },
            SpeechSegment {
                start_ms: 1_420,
                end_ms: 2_000,
            },
        ];
        let mut items = vec![
            segment_item(500, 900, "嗯", 0.6, 3),
            segment_item(1_000, 1_120, "嗯", 0.95, 2),
            segment_item(1_300, 2_000, "嗯", 0.7, 4),
        ];
        let segments: Vec<Segment> = items.iter().map(|item| item.segment.clone()).collect();
        let blocked = srt::compute_vad_merge_block_boundaries(
            &segments,
            &vads,
            500,
            srt::VAD_MERGE_SILENCE_GAP_MS,
            EndTimeMode::NextFrame,
        );
        assert_eq!(blocked, vec![false, true]);
        merge_adjacent_with_meta(&mut items, &blocked);
        assert_eq!(items.len(), 2);
        assert_eq!(
            (
                items[0].segment.start_ms,
                items[0].segment.end_ms,
                items[1].segment.start_ms,
                items[1].segment.end_ms
            ),
            (500, 1_120, 1_300, 2_000)
        );
        // 仅 A+B 聚合元数据，被阻断的 C 保持独立。
        let (conf_ab, count_ab) = frame_detection_meta_summary(items[0].meta.as_ref());
        assert!((conf_ab - 0.95).abs() < 1e-6);
        assert_eq!(count_ab, 5);
        let (conf_c, count_c) = frame_detection_meta_summary(items[1].meta.as_ref());
        assert!((conf_c - 0.7).abs() < 1e-6);
        assert_eq!(count_c, 4);

        let merged_segments: Vec<Segment> = items.iter().map(|item| item.segment.clone()).collect();
        let indexed = srt::apply_timeline_rules_indexed(&merged_segments, 500, 0, 0);
        assert_eq!(indexed.len(), 2);
        assert_eq!(
            indexed.iter().map(|(idx, _)| *idx).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn vad_merge_split_short_segments_flow_through_timeline_rules() {
        let vads = [
            SpeechSegment {
                start_ms: 1_000,
                end_ms: 1_100,
            },
            SpeechSegment {
                start_ms: 1_400,
                end_ms: 1_500,
            },
        ];
        let mut items = vec![
            segment_item(1_000, 1_200, "嗯", 0.6, 2),
            segment_item(1_300, 1_500, "嗯", 0.8, 4),
        ];
        let segments: Vec<Segment> = items.iter().map(|item| item.segment.clone()).collect();
        let blocked = srt::compute_vad_merge_block_boundaries(
            &segments,
            &vads,
            500,
            srt::VAD_MERGE_SILENCE_GAP_MS,
            EndTimeMode::NextFrame,
        );
        assert_eq!(blocked, vec![true]);
        merge_adjacent_with_meta(&mut items, &blocked);
        assert_eq!(items.len(), 2);
        let (conf_a, count_a) = frame_detection_meta_summary(items[0].meta.as_ref());
        assert!((conf_a - 0.6).abs() < 1e-6);
        assert_eq!(count_a, 2);
        let (conf_b, count_b) = frame_detection_meta_summary(items[1].meta.as_ref());
        assert!((conf_b - 0.8).abs() < 1e-6);
        assert_eq!(count_b, 4);

        let segments: Vec<Segment> = items.iter().map(|item| item.segment.clone()).collect();
        let indexed = srt::apply_timeline_rules_indexed(&segments, 150, 0, 5_000);
        assert_eq!(indexed.len(), 2);
        assert_eq!(
            indexed.iter().map(|(idx, _)| *idx).collect::<Vec<_>>(),
            vec![0, 1]
        );
        let indexed = srt::apply_timeline_rules_indexed(&segments, 250, 0, 5_000);
        assert!(
            indexed.is_empty(),
            "拆开后各段仅 200ms，小于 250ms 最短时长门槛应被最终收口过滤"
        );
    }

    #[cfg(unix)]
    fn write_exec_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn log_pcm_call_count(log: &Path) -> usize {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains("pcm_f32le"))
            .count()
    }

    fn write_vad_segments_cache(
        dir: &Path,
        vad: &crate::vad::VadConfig,
        video_path: &Path,
        segments: &[(u64, u64)],
    ) {
        let fingerprint = serde_json::to_string(&(vad, video_path.to_string_lossy())).unwrap();
        let payload = serde_json::json!({
            "fingerprint": fingerprint,
            "segments": segments
                .iter()
                .map(|&(start_ms, end_ms)| {
                    serde_json::json!({"start_ms": start_ms, "end_ms": end_ms})
                })
                .collect::<Vec<_>>(),
        });
        std::fs::write(
            dir.join("vad_segments.json"),
            serde_json::to_vec(&payload).unwrap(),
        )
        .unwrap();
    }

    async fn spawn_mock_ocr_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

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
                        "items": [{ "id": 1, "zh": "A", "en": "" }]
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
        (addr, server)
    }

    async fn spawn_capturing_mock_ocr_server() -> (
        std::net::SocketAddr,
        Arc<std::sync::Mutex<Vec<String>>>,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let bodies_server = bodies.clone();
        let hits_server = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let bodies_server = bodies_server.clone();
                let hits_server = hits_server.clone();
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
                    hits_server.fetch_add(1, Ordering::SeqCst);
                    let body_end = buf.len().min(headers_end + len);
                    let body_text =
                        String::from_utf8_lossy(&buf[headers_end..body_end]).to_string();
                    bodies_server.lock().unwrap().push(body_text.clone());
                    let row_count = body_text
                        .find("本批共 ")
                        .and_then(|pos| {
                            let rest = &body_text[pos + "本批共 ".len()..];
                            rest.split(' ').next().and_then(|s| s.parse::<usize>().ok())
                        })
                        .unwrap_or(1)
                        .max(1);
                    let items: Vec<_> = (1..=row_count)
                        .map(
                            |id| serde_json::json!({"id": id, "zh": format!("识别{id}"), "en": ""}),
                        )
                        .collect();
                    let content = serde_json::json!({ "items": items }).to_string();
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
        (addr, bodies, hits, server)
    }

    #[cfg(unix)]
    fn setup_fake_extract_video_with_pcm(
        root: &Path,
        pcm: Option<&Path>,
    ) -> (PathBuf, PathBuf, PathBuf) {
        let log = root.join("tools.log");
        let blank = root.join("blank.bin");
        let glyph = root.join("glyph.bin");
        let (width, height) = (16u32, 16u32);
        let blank_rgb = vec![0u8; (width * height * 3) as usize];
        let mut glyph_rgb = vec![0u8; (width * height * 3) as usize];
        for y in 4..12 {
            for x in 4..12 {
                let idx = ((y * width + x) * 3) as usize;
                glyph_rgb[idx] = 255;
                glyph_rgb[idx + 1] = 255;
                glyph_rgb[idx + 2] = 255;
            }
        }
        std::fs::write(&blank, &blank_rgb).unwrap();
        std::fs::write(&glyph, &glyph_rgb).unwrap();
        let video = root.join("movie.mp4");
        std::fs::write(&video, b"dummy").unwrap();
        let ffmpeg = root.join("fake-ffmpeg.sh");
        let pcm_branch = match pcm {
            Some(path) => format!("  *\" pcm_f32le \"*) cat '{}' ;;\n", path.display()),
            None => "  *\" pcm_f32le \"*) exit 0 ;;\n".to_string(),
        };
        write_exec_script(
            &ffmpeg,
            &format!(
                "#!/bin/sh\nprintf 'ffmpeg %s\\n' \"$*\" >> '{}'\ncase \" $* \" in\n{}{}",
                log.display(),
                pcm_branch,
                format_args!(
                    "  *\" rawvideo \"*) cat '{}' '{}' '{}' '{}' '{}' '{}' '{}' ;;\nesac\nexit 0\n",
                    blank.display(),
                    blank.display(),
                    glyph.display(),
                    glyph.display(),
                    blank.display(),
                    blank.display(),
                    blank.display()
                )
            ),
        );
        let ffprobe = root.join("fake-ffprobe.sh");
        write_exec_script(
            &ffprobe,
            &format!(
                "#!/bin/sh\nprintf 'ffprobe %s\\n' \"$*\" >> '{}'\ncase \" $* \" in\n  *\" -show_format \"*) printf '%s\\n' '{{\"format\":{{\"duration\":\"3.0\"}},\"streams\":[{{\"codec_type\":\"video\",\"width\":16,\"height\":16,\"r_frame_rate\":\"25/1\",\"avg_frame_rate\":\"25/1\"}}]}}' ;;\n  *\" -select_streams a:0 \"*) printf 'audio\\n' ;;\n  *) printf '0\\n' ;;\nesac\n",
                log.display()
            ),
        );
        (video, ffmpeg, ffprobe)
    }

    #[cfg(unix)]
    fn setup_fake_extract_video(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        setup_fake_extract_video_with_pcm(root, None)
    }

    /// 生成 16kHz 合成人声 PCM（目标窗口外静音，窗口内高置信人声），用于真实 Silero VAD 检出。
    #[cfg(unix)]
    fn synthetic_speech_pcm() -> Vec<f32> {
        use crate::vad::SAMPLE_RATE;
        let duration_ms = 3000u64;
        let speech_start_ms = 1000usize;
        let speech_end_ms = 2000usize;
        let sr = SAMPLE_RATE as f64;
        let total = (duration_ms as usize * SAMPLE_RATE as usize) / 1000;
        let mut out = vec![0.0f32; total];
        let start = (speech_start_ms * SAMPLE_RATE as usize) / 1000;
        let end = ((speech_end_ms * SAMPLE_RATE as usize) / 1000).min(total);
        let mut seed: u32 = 12345;
        for (offset, slot) in out[start..end].iter_mut().enumerate() {
            let t = offset as f64 / sr;
            let f0 = 150.0 + 60.0 * (2.0 * std::f64::consts::PI * 2.2 * t).sin();
            let mut sample = 0.0f64;
            for k in 1..=18 {
                let f = f0 * k as f64;
                if f >= sr / 2.0 {
                    break;
                }
                let formant = 1.0
                    + 2.5 * (-((f - 650.0) / 220.0).powi(2)).exp()
                    + 2.0 * (-((f - 1300.0) / 300.0).powi(2)).exp()
                    + 1.2 * (-((f - 2600.0) / 400.0).powi(2)).exp();
                sample += (1.0 / k as f64) * formant * (2.0 * std::f64::consts::PI * f * t).sin();
            }
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = ((seed >> 8) as f64 / 16777216.0 - 0.5) * 0.05;
            let syll = 0.35 + 0.65 * (2.0 * std::f64::consts::PI * 4.0 * t).cos().abs();
            *slot = ((sample * syll) * 0.05 + noise) as f32;
        }
        out
    }

    #[cfg(unix)]
    fn setup_fake_extract_video_with_speech(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let pcm_path = root.join("speech.pcm");
        let mut bytes = Vec::new();
        for sample in synthetic_speech_pcm() {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(&pcm_path, &bytes).unwrap();
        setup_fake_extract_video_with_pcm(root, Some(&pcm_path))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vad_post_alignment_resume_all_manifest_hit_exports_cached_refined_timeline() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-post-hit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let task_dir = dir.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        std::fs::write(task_dir.join("frames/000001.jpg"), b"img").unwrap();
        let video = dir.join("movie.mp4");
        std::fs::write(&video, b"dummy").unwrap();
        let log = dir.join("tools.log");
        let fake_ffmpeg = dir.join("fake-ffmpeg.sh");
        write_exec_script(
            &fake_ffmpeg,
            &format!(
                "#!/bin/sh\nprintf 'ffmpeg %s\\n' \"$*\" >> '{}'\nexit 0\n",
                log.display()
            ),
        );
        let fake_ffprobe = dir.join("fake-ffprobe.sh");
        write_fake_vad_ffprobe(&fake_ffprobe, &log);

        let manifest = Manifest::new(
            VideoMeta {
                path: video.clone(),
                width: 320,
                height: 240,
                duration_ms: 3000,
                fps: 2.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            8,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: "frames/000001.jpg".into(),
                source: None,
            }],
        );
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "A".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let success_output = dir.join("out.srt");
        let mut cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(success_output.clone()),
            api: test_api(),
            ffmpeg_path: Some(fake_ffmpeg),
            ffprobe_path: Some(fake_ffprobe),
            min_duration_ms: 0,
            min_gap_ms: 0,
            ..Default::default()
        };
        cfg.vad.enabled = true;
        write_vad_segments_cache(&task_dir, &cfg.vad, &video, &[(900, 2100)]);

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("全部 manifest 命中的续跑应导出成功");
        assert_eq!(report.segments_exported, 1);
        let text = std::fs::read_to_string(&success_output).unwrap();
        assert!(
            text.contains("00:00:00,900 --> 00:00:02,100"),
            "续跑应保留 VAD 精修时间轴：{text}"
        );
        let logs = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            logs.is_empty(),
            "命中 VAD 缓存时不应重复调用检测工具：{logs}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vad_post_alignment_resume_first_run_and_cancel_after_extract_consistent() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-post-flow-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let (addr, server) = spawn_mock_ocr_server().await;

        let make_cfg = |video: &Path,
                        task_dir: &Path,
                        output: &Path,
                        ffmpeg: &Path,
                        ffprobe: &Path|
         -> RunConfig {
            let mut cfg = RunConfig {
                input: Some(video.to_path_buf()),
                roi: Some(Roi::new(0.0, 0.0, 1.0, 1.0)),
                task_dir: Some(task_dir.to_path_buf()),
                output: Some(output.to_path_buf()),
                api: crate::config::ApiConfig {
                    base_url: format!("http://{addr}/v1"),
                    api_key: "test-key".into(),
                    model: "mock-vl".into(),
                    concurrency: 2,
                    timeout_secs: 5,
                    json_object: true,
                    ..Default::default()
                },
                ffmpeg_path: Some(ffmpeg.to_path_buf()),
                ffprobe_path: Some(ffprobe.to_path_buf()),
                mode: OcrMode::Bilingual,
                fps: 2.0,
                min_duration_ms: 0,
                min_gap_ms: 0,
                text_det_dedup: false,
                pixel_diff_thresh: 0,
                batch_size: 4,
                stitch_width: 512,
                ..Default::default()
            };
            cfg.vad.enabled = true;
            cfg
        };

        // 首跑：无预置缓存，由假 ffmpeg 输出合成人声 PCM 触发真实 Silero VAD 检出并落盘缓存。
        let run_root = dir.join("run");
        let run_task = run_root.join("task");
        std::fs::create_dir_all(&run_task).unwrap();
        let (video1, ffmpeg1, ffprobe1) = setup_fake_extract_video_with_speech(&run_root);
        let cfg_run = make_cfg(
            &video1,
            &run_task,
            &run_root.join("out.srt"),
            &ffmpeg1,
            &ffprobe1,
        );
        let report_run = run_with(&cfg_run, PipelineHooks::default())
            .await
            .expect("首跑应成功");
        assert!(!report_run.cancelled);
        assert_eq!(report_run.segments_exported, 1);
        assert_eq!(
            log_pcm_call_count(&run_root.join("tools.log")),
            1,
            "首跑应真实调用 VAD 音频解码一次"
        );
        let cache_path = run_task.join("vad_segments.json");
        assert!(cache_path.is_file(), "首跑应真实写出 vad_segments.json");
        let cache_bytes = std::fs::read(&cache_path).unwrap();
        let cache: VadSegmentsCache = serde_json::from_slice(&cache_bytes).unwrap();
        assert_eq!(
            cache.fingerprint,
            vad_cache_fingerprint(&cfg_run.vad, &video1).unwrap(),
            "缓存指纹应绑定 VAD 配置与视频路径"
        );
        assert!(!cache.segments.is_empty(), "真实 VAD 应检出非空人声段");
        let first_srt = std::fs::read_to_string(run_root.join("out.srt")).unwrap();
        assert!(
            !first_srt.contains("00:00:01,000 --> 00:00:02,000"),
            "首跑应导出区别于原始 [1000,2000] 的 VAD 精修时间轴：{first_srt}"
        );
        assert!(first_srt.contains("-->"), "首跑应导出有效 SRT：{first_srt}");

        // 抽帧完成后取消：manifest/frames 已落盘且 VAD 缓存已生成，随后删除原视频并续跑。
        let cancel_root = dir.join("cancel");
        let cancel_task = cancel_root.join("task");
        std::fs::create_dir_all(&cancel_task).unwrap();
        let (video2, ffmpeg2, ffprobe2) = setup_fake_extract_video_with_speech(&cancel_root);
        let cancel_output = cancel_root.join("out.srt");
        let cfg_cancel = make_cfg(&video2, &cancel_task, &cancel_output, &ffmpeg2, &ffprobe2);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_cb = cancel.clone();
        let hooks = PipelineHooks::default()
            .with_cancel(cancel)
            .with_progress(move |ev| {
                if ev.stage == PipelineStage::Extract
                    && ev
                        .message
                        .as_deref()
                        .is_some_and(|m| m.starts_with("抽帧完成"))
                {
                    cancel_cb.store(true, Ordering::Relaxed);
                }
            });
        let report_cancel = run_with(&cfg_cancel, hooks)
            .await
            .expect("抽帧完成后取消应正常返回");
        assert!(report_cancel.cancelled, "应保留取消标记");
        assert!(
            cancel_task.join(crate::MANIFEST_FILE).is_file(),
            "取消前 manifest 应已落盘"
        );
        assert!(
            cancel_task.join("vad_segments.json").is_file(),
            "取消前 VAD 缓存应已落盘"
        );
        assert!(!cancel_output.exists(), "识别未完成时不应导出最终 SRT");
        let cancel_log = cancel_root.join("tools.log");
        assert_eq!(
            log_pcm_call_count(&cancel_log),
            1,
            "抽帧后取消的首跑应完成一次 VAD 检测"
        );

        std::fs::remove_file(&video2).unwrap();
        let resume_output = cancel_root.join("resume.srt");
        let mut cfg_resume = cfg_cancel.clone();
        cfg_resume.task_dir = None;
        cfg_resume.input = None;
        cfg_resume.resume_dir = Some(cancel_task);
        cfg_resume.output = Some(resume_output.clone());
        let report_resume = run_with(&cfg_resume, PipelineHooks::default())
            .await
            .expect("抽帧完成后续跑识别应成功");
        assert!(!report_resume.cancelled);
        assert_eq!(report_resume.segments_exported, 1);
        assert_eq!(
            log_pcm_call_count(&cancel_log),
            1,
            "续跑命中 VAD 缓存时不应再次调用 pcm_f32le（续跑阶段调用数为 0）"
        );
        let resumed_srt = std::fs::read_to_string(&resume_output).unwrap();
        assert_eq!(resumed_srt, first_srt, "续跑导出 SRT 应与首跑逐字节一致");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn seed_completed_resume_task(root: &Path, task_dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let log = root.join("tools.log");
        let video = root.join("resume-video.mp4");
        std::fs::write(&video, b"dummy").unwrap();
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        std::fs::write(task_dir.join("frames/000001.jpg"), b"img").unwrap();
        let fake_ffprobe = root.join("fake-ffprobe.sh");
        write_fake_vad_ffprobe(&fake_ffprobe, &log);
        let fake_ffmpeg = root.join("fake-ffmpeg.sh");
        std::fs::write(
            &fake_ffmpeg,
            format!(
                "#!/bin/sh\nprintf 'ffmpeg %s\\n' \"$*\" >> '{}'\nexit 0\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let manifest = Manifest::new(
            VideoMeta {
                path: video.clone(),
                width: 320,
                height: 240,
                duration_ms: 3000,
                fps: 2.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            8,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: "frames/000001.jpg".into(),
                source: None,
            }],
        );
        let store = TaskStore::open(task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "A".into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        (video, fake_ffmpeg, fake_ffprobe)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vad_post_alignment_resume_new_run_reusing_task_dir_ignores_stale_cache() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-post-new-run-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (addr, server) = spawn_mock_ocr_server().await;

        let root = dir.join("run");
        std::fs::create_dir_all(&root).unwrap();
        let task_dir = root.join("task");
        std::fs::create_dir_all(&task_dir).unwrap();
        // 假 ffmpeg 对 pcm_f32le 输出空音频（全静音），视觉字幕为 [1000,2000]。
        let (silent_video_b, ffmpeg, ffprobe) = setup_fake_extract_video(&root);
        let output = root.join("out.srt");
        let mut cfg = RunConfig {
            input: Some(silent_video_b.clone()),
            roi: Some(Roi::new(0.0, 0.0, 1.0, 1.0)),
            task_dir: Some(task_dir.clone()),
            output: Some(output.clone()),
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 2,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            ffmpeg_path: Some(ffmpeg),
            ffprobe_path: Some(ffprobe),
            mode: OcrMode::Bilingual,
            fps: 2.0,
            min_duration_ms: 0,
            min_gap_ms: 0,
            text_det_dedup: false,
            pixel_diff_thresh: 0,
            batch_size: 4,
            stitch_width: 512,
            ..Default::default()
        };
        cfg.vad.enabled = true;

        let stale_video = dir.join("old-video.mp4");
        let stale_fp = vad_cache_fingerprint(&cfg.vad, &stale_video).unwrap();
        write_vad_segments_cache(&task_dir, &cfg.vad, &stale_video, &[(900, 2100)]);
        assert_eq!(
            load_cached_vad_segments(&task_dir, &stale_fp),
            Some(vec![SpeechSegment {
                start_ms: 900,
                end_ms: 2100
            }])
        );

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("新跑复用旧 task_dir 应成功");
        assert!(!report.cancelled);
        assert_eq!(report.segments_exported, 1);
        assert_eq!(
            log_pcm_call_count(&root.join("tools.log")),
            1,
            "新跑不得读旧缓存，必须重新调用 pcm_f32le 一次"
        );
        let srt_text = std::fs::read_to_string(&output).unwrap();
        assert!(
            srt_text.contains("00:00:01,000 --> 00:00:02,000"),
            "新跑应保留视觉时间轴 [1000,2000]，不得串用旧视频 VAD 缓存：{srt_text}"
        );
        let new_fp = vad_cache_fingerprint(&cfg.vad, &silent_video_b).unwrap();
        assert_eq!(
            load_cached_vad_segments(&task_dir, &stale_fp),
            None,
            "盘上旧视频指纹缓存必须被覆盖"
        );
        assert_eq!(
            load_cached_vad_segments(&task_dir, &new_fp),
            Some(vec![]),
            "盘上缓存应被覆盖为 silent_video_b 的空段缓存"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vad_post_alignment_resume_invalid_json_and_changed_config_recheck() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-post-recheck-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 子用例 1：损坏 JSON 触发重检并覆写缓存。
        let corrupt_root = dir.join("corrupt");
        let corrupt_task = corrupt_root.join("task");
        std::fs::create_dir_all(&corrupt_task).unwrap();
        let (corrupt_video, corrupt_ffmpeg, corrupt_ffprobe) =
            seed_completed_resume_task(&corrupt_root, &corrupt_task);
        std::fs::write(corrupt_task.join("vad_segments.json"), b"{corrupt").unwrap();
        let corrupt_output = corrupt_root.join("out.srt");
        let mut cfg_corrupt = RunConfig {
            resume_dir: Some(corrupt_task.clone()),
            output: Some(corrupt_output.clone()),
            api: test_api(),
            ffmpeg_path: Some(corrupt_ffmpeg),
            ffprobe_path: Some(corrupt_ffprobe),
            min_duration_ms: 0,
            min_gap_ms: 0,
            ..Default::default()
        };
        cfg_corrupt.vad = VadConfig::default();
        cfg_corrupt.vad.enabled = true;
        cfg_corrupt.vad.threshold = 0.35;
        let report = run_with(&cfg_corrupt, PipelineHooks::default())
            .await
            .expect("损坏缓存续跑应重检并导出成功");
        assert_eq!(report.segments_exported, 1);
        assert_eq!(
            log_pcm_call_count(&corrupt_root.join("tools.log")),
            1,
            "损坏 JSON 缓存应触发 pcm_f32le 恰好一次"
        );
        let corrupt_fp = vad_cache_fingerprint(&cfg_corrupt.vad, &corrupt_video).unwrap();
        assert_eq!(
            load_cached_vad_segments(&corrupt_task, &corrupt_fp),
            Some(vec![]),
            "重检后应覆写为新指纹缓存"
        );
        let corrupt_srt = std::fs::read_to_string(&corrupt_output).unwrap();
        assert!(corrupt_srt.contains("00:00:01,000 --> 00:00:02,000"));

        // 子用例 2：旧阈值缓存与新阈值不匹配，触发重检并覆写新指纹缓存。
        let old_root = dir.join("old-threshold");
        let old_task = old_root.join("task");
        std::fs::create_dir_all(&old_task).unwrap();
        let (old_video, old_ffmpeg, old_ffprobe) = seed_completed_resume_task(&old_root, &old_task);
        let old_output = old_root.join("out.srt");
        let mut cfg_old = RunConfig {
            resume_dir: Some(old_task.clone()),
            output: Some(old_output.clone()),
            api: test_api(),
            ffmpeg_path: Some(old_ffmpeg),
            ffprobe_path: Some(old_ffprobe),
            min_duration_ms: 0,
            min_gap_ms: 0,
            ..Default::default()
        };
        cfg_old.vad = VadConfig::default();
        cfg_old.vad.enabled = true;
        cfg_old.vad.threshold = 0.35;
        let mut stale_vad = cfg_old.vad.clone();
        stale_vad.threshold = 0.50;
        let stale_fp = vad_cache_fingerprint(&stale_vad, &old_video).unwrap();
        write_vad_segments_cache(&old_task, &stale_vad, &old_video, &[(900, 2100)]);
        assert_eq!(
            load_cached_vad_segments(&old_task, &stale_fp),
            Some(vec![SpeechSegment {
                start_ms: 900,
                end_ms: 2100
            }])
        );

        let report = run_with(&cfg_old, PipelineHooks::default())
            .await
            .expect("阈值变更续跑应重检并导出成功");
        assert_eq!(report.segments_exported, 1);
        assert_eq!(
            log_pcm_call_count(&old_root.join("tools.log")),
            1,
            "参数变更缓存失效应触发 pcm_f32le 恰好一次"
        );
        let new_fp = vad_cache_fingerprint(&cfg_old.vad, &old_video).unwrap();
        assert_eq!(load_cached_vad_segments(&old_task, &stale_fp), None);
        assert_eq!(
            load_cached_vad_segments(&old_task, &new_fp),
            Some(vec![]),
            "重检后应覆写为新阈值指纹缓存"
        );
        let old_srt = std::fs::read_to_string(&old_output).unwrap();
        assert!(old_srt.contains("00:00:01,000 --> 00:00:02,000"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vad_post_alignment_resume_empty_cached_segments_skips_detection() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-post-empty-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let root = dir.join("run");
        let task = root.join("task");
        std::fs::create_dir_all(&task).unwrap();
        let (video, ffmpeg, ffprobe) = seed_completed_resume_task(&root, &task);
        let output = root.join("out.srt");
        let mut cfg = RunConfig {
            resume_dir: Some(task.clone()),
            output: Some(output.clone()),
            api: test_api(),
            ffmpeg_path: Some(ffmpeg),
            ffprobe_path: Some(ffprobe),
            min_duration_ms: 0,
            min_gap_ms: 0,
            ..Default::default()
        };
        cfg.vad = VadConfig::default();
        cfg.vad.enabled = true;
        let fingerprint = vad_cache_fingerprint(&cfg.vad, &video).unwrap();
        write_vad_segments_cache(&task, &cfg.vad, &video, &[]);
        assert_eq!(load_cached_vad_segments(&task, &fingerprint), Some(vec![]));

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("命中空段缓存续跑应直接导出成功");
        assert_eq!(report.segments_exported, 1);
        assert_eq!(
            log_pcm_call_count(&root.join("tools.log")),
            0,
            "命中空段缓存时不得再次调用 pcm_f32le"
        );
        let srt_text = std::fs::read_to_string(&output).unwrap();
        assert!(
            srt_text.contains("00:00:01,000 --> 00:00:02,000"),
            "空段缓存应保留原始视觉时间轴：{srt_text}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vad_post_alignment_only_applies_to_bottom_subtitle_alignments() {
        let general = RegionRole::General;
        assert!(should_apply_vad_post_alignment(
            SubtitleAlignment::An1,
            general
        ));
        assert!(should_apply_vad_post_alignment(
            SubtitleAlignment::An2,
            general
        ));
        assert!(should_apply_vad_post_alignment(
            SubtitleAlignment::An3,
            general
        ));
        assert!(!should_apply_vad_post_alignment(
            SubtitleAlignment::An4,
            general
        ));
        assert!(!should_apply_vad_post_alignment(
            SubtitleAlignment::An5,
            general
        ));
        assert!(!should_apply_vad_post_alignment(
            SubtitleAlignment::An6,
            general
        ));
        assert!(!should_apply_vad_post_alignment(
            SubtitleAlignment::An7,
            general
        ));
        assert!(!should_apply_vad_post_alignment(
            SubtitleAlignment::An8,
            general
        ));
        assert!(!should_apply_vad_post_alignment(
            SubtitleAlignment::An9,
            general
        ));
        assert!(should_apply_vad_post_alignment(
            SubtitleAlignment::An2,
            RegionRole::Dialogue
        ));
        for role in [RegionRole::Note, RegionRole::Ost] {
            assert!(!should_apply_vad_post_alignment(
                SubtitleAlignment::An2,
                role
            ));
        }
    }

    #[test]
    fn effective_pre_ocr_scope_and_box_visual_gate_for_skipping_vad_roles() {
        assert_eq!(
            effective_pre_ocr_scope(true, RegionRole::General),
            PreOcrRegionScope::Anchor
        );
        assert_eq!(
            effective_pre_ocr_scope(true, RegionRole::Dialogue),
            PreOcrRegionScope::Anchor
        );
        assert_eq!(
            effective_pre_ocr_scope(false, RegionRole::General),
            PreOcrRegionScope::Box
        );
        for role in [RegionRole::Note, RegionRole::Ost] {
            assert_eq!(
                effective_pre_ocr_scope(true, role),
                PreOcrRegionScope::Box,
                "{role:?}"
            );
            assert_eq!(
                effective_pre_ocr_scope(false, role),
                PreOcrRegionScope::Box,
                "{role:?}"
            );
        }
        let low_conf = crate::pre_ocr_filter::PreOcrVisualObservation {
            box_count: 1,
            max_det_confidence: 0.50,
            max_prob: 0.60,
            max_box_height_ratio: 0.30,
            max_horizontal_coverage: 0.30,
            valid_det_frames: 1,
            frame_count: 1,
        };
        for role in [RegionRole::Note, RegionRole::Ost] {
            for (mode, expected_verdict, expected_reason) in [
                (
                    PreOcrFilterMode::Observe,
                    PreOcrVerdict::WouldFilter,
                    crate::pre_ocr_filter::PreOcrReason::BoxLowDetConf,
                ),
                (
                    PreOcrFilterMode::Enforce,
                    PreOcrVerdict::Filter,
                    crate::pre_ocr_filter::PreOcrReason::BoxLowDetConf,
                ),
                (
                    PreOcrFilterMode::Off,
                    PreOcrVerdict::Pass,
                    crate::pre_ocr_filter::PreOcrReason::ModeOff,
                ),
            ] {
                let global = crate::config::PreOcrFilterConfig {
                    mode,
                    box_visual_gate: BoxVisualGateProfile::Off,
                    ..Default::default()
                };
                let effective = effective_pre_ocr_filter_config(&global, role);
                assert_eq!(
                    effective.box_visual_gate,
                    BoxVisualGateProfile::Conservative,
                    "{role:?} {mode:?}"
                );
                assert_eq!(effective.mode, mode, "绝不改写全局 mode：{role:?} {mode:?}");
                let input = PreOcrFrameInput {
                    frame_id: 1,
                    start_ms: 1000,
                    end_ms: 2000,
                    region_scope: effective_pre_ocr_scope(true, role),
                    pgs_subtitle: false,
                    vad_enabled: false,
                    timeline_available: false,
                    speech_coverage_ratio: 0.0,
                    audio: PreOcrAudioObservation::default(),
                    visual: Some(low_conf),
                };
                let decision = evaluate_frame(&input, &effective);
                assert_eq!(decision.verdict, expected_verdict, "{role:?} {mode:?}");
                assert_eq!(decision.reason, expected_reason, "{role:?} {mode:?}");
            }
        }
        let general_global = crate::config::PreOcrFilterConfig {
            mode: PreOcrFilterMode::Observe,
            box_visual_gate: BoxVisualGateProfile::Off,
            ..Default::default()
        };
        let general_effective =
            effective_pre_ocr_filter_config(&general_global, RegionRole::General);
        assert_eq!(general_effective.box_visual_gate, BoxVisualGateProfile::Off);
        assert_eq!(general_effective.mode, PreOcrFilterMode::Observe);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vad_merge_block_skips_top_an8_region_but_keeps_quote_protection() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-merge-an8-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        for id in 1..=3 {
            std::fs::write(dir.join(format!("frames/{id:06}.jpg")), b"stub").unwrap();
        }
        let video = dir.join("dummy.mp4");
        std::fs::write(&video, b"dummy").unwrap();
        let log = dir.join("tools.log");
        let fake_ffmpeg = dir.join("fake-ffmpeg.sh");
        write_exec_script(
            &fake_ffmpeg,
            &format!(
                "#!/bin/sh\nprintf 'ffmpeg %s\\n' \"$*\" >> '{}'\nexit 0\n",
                log.display()
            ),
        );
        let fake_ffprobe = dir.join("fake-ffprobe.sh");
        write_fake_vad_ffprobe(&fake_ffprobe, &log);

        let manifest = Manifest::new(
            VideoMeta {
                path: video.clone(),
                width: 320,
                height: 240,
                duration_ms: 40_000,
                fps: 2.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.05, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            8,
            vec![
                FrameEntry {
                    id: 1,
                    start_ms: 27_000,
                    end_ms: 28_333,
                    image: "frames/000001.jpg".into(),
                    source: None,
                },
                FrameEntry {
                    id: 2,
                    start_ms: 28_333,
                    end_ms: 30_667,
                    image: "frames/000002.jpg".into(),
                    source: None,
                },
                FrameEntry {
                    id: 3,
                    start_ms: 30_667,
                    end_ms: 31_500,
                    image: "frames/000003.jpg".into(),
                    source: None,
                },
            ],
        )
        .with_dual_roi(SubtitleAlignment::An8, None, SubtitleAlignment::An8);
        let store = TaskStore::open(&dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 3,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "是吗".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "是吗".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 3,
                        zh: "\"是吗\"".into(),
                        en: String::new(),
                    },
                ],
            })
            .unwrap();

        let output = dir.join("out.srt");
        let mut cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(output.clone()),
            export: ExportMode::Zh,
            api: test_api(),
            ffmpeg_path: Some(fake_ffmpeg),
            ffprobe_path: Some(fake_ffprobe),
            min_duration_ms: 0,
            min_gap_ms: 0,
            ..Default::default()
        };
        cfg.vad.enabled = true;
        write_vad_segments_cache(
            &dir,
            &cfg.vad,
            &video,
            &[(26_876, 27_556), (28_124, 29_156)],
        );

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("An8 顶部区域合并导出应成功");
        assert_eq!(
            report.segments_exported, 2,
            "An8 不受 VAD 断档阻断，但仍受引号区分保护"
        );
        let srt_text = std::fs::read_to_string(&output).unwrap();
        assert!(
            srt_text.contains("00:00:27,000 --> 00:00:30,667\n{\\an8}是吗"),
            "An8 同文应跨 VAD 静音断档正常合并：{srt_text}"
        );
        assert!(
            srt_text.contains("00:00:30,667 --> 00:00:31,500\n{\\an8}\"是吗\""),
            "An8 带引号条目不得与无引号条目合并：{srt_text}"
        );
        let logs = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            logs.is_empty(),
            "命中 VAD 缓存续跑时不应调用检测工具：{logs}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn vad_post_alignment_multi_region_refines_bottom_and_skips_top_without_cache_invalidation(
    ) {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-post-multi-region-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let secondary_dir = dir.join("secondary");
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        std::fs::create_dir_all(secondary_dir.join("frames")).unwrap();
        std::fs::write(dir.join("frames/000001.jpg"), b"stub").unwrap();
        std::fs::write(secondary_dir.join("frames/000001.jpg"), b"stub").unwrap();
        let video = dir.join("dummy.mp4");
        std::fs::write(&video, b"dummy").unwrap();
        let log = dir.join("tools.log");
        let fake_ffmpeg = dir.join("fake-ffmpeg.sh");
        write_exec_script(
            &fake_ffmpeg,
            &format!(
                "#!/bin/sh\nprintf 'ffmpeg %s\\n' \"$*\" >> '{}'\nexit 0\n",
                log.display()
            ),
        );
        let fake_ffprobe = dir.join("fake-ffprobe.sh");
        write_fake_vad_ffprobe(&fake_ffprobe, &log);

        let video_meta = VideoMeta {
            path: video.clone(),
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
        };
        // 主轨底部 An2：视觉时间轴 [1000, 2740]，VAD 人声段 [1000, 2000]，
        // 需要非对称策略放宽后的 740ms 尾缩（旧对称 500ms 上限会失效），并叠加 200ms 尾缓冲至 2200ms。
        let primary_manifest = Manifest::new(
            video_meta.clone(),
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2740,
                image: PathBuf::from("frames/000001.jpg"),
                source: None,
            }],
        )
        .with_dual_roi(
            SubtitleAlignment::An2,
            Some(Roi::new(0.1, 0.05, 0.8, 0.1)),
            SubtitleAlignment::An8,
        );
        let primary_store = TaskStore::open(&dir).unwrap();
        primary_store.save_manifest(&primary_manifest).unwrap();
        primary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "主字幕".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        // 副轨顶部 An8 注释区：原始 [1200, 2400]，若误做 VAD 精修会被缩到 [1200, 2000]。
        let secondary_manifest = Manifest::new(
            video_meta,
            Roi::new(0.1, 0.05, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![FrameEntry {
                id: 1,
                start_ms: 1200,
                end_ms: 2400,
                image: PathBuf::from("frames/000001.jpg"),
                source: None,
            }],
        );
        let secondary_store = TaskStore::open(&secondary_dir).unwrap();
        secondary_store.save_manifest(&secondary_manifest).unwrap();
        secondary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "顶部注释".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let output = dir.join("out.srt");
        let mut cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(output.clone()),
            export: ExportMode::Zh,
            api: test_api(),
            ffmpeg_path: Some(fake_ffmpeg),
            ffprobe_path: Some(fake_ffprobe),
            min_duration_ms: 0,
            min_gap_ms: 0,
            ..Default::default()
        };
        cfg.vad.enabled = true;
        let vad_segments = vec![SpeechSegment {
            start_ms: 1000,
            end_ms: 2000,
        }];
        write_vad_segments_cache(&dir, &cfg.vad, &video, &[(1000, 2000)]);
        let fingerprint = vad_cache_fingerprint(&cfg.vad, &video).unwrap();
        let cache_path = dir.join("vad_segments.json");
        let cache_bytes_before = std::fs::read(&cache_path).unwrap();

        let report = run(&cfg).await.expect("多区域 VAD 精修应成功");
        assert_eq!(report.segments_exported, 2);
        let srt = std::fs::read_to_string(&output).unwrap();
        assert!(
            srt.contains("00:00:01,000 --> 00:00:02,200\n主字幕"),
            "底部 An2 应执行非对称两阶段尾缩并叠加 200ms 尾缓冲（未加 pad 740ms > 500ms）：{srt}"
        );
        assert!(
            !srt.contains("00:00:02,740"),
            "底部 An2 不应保留超长静音尾巴：{srt}"
        );
        assert!(
            srt.contains("00:00:01,200 --> 00:00:02,400\n{\\an8}顶部注释"),
            "顶部 An8 应跳过 VAD 精修并保持原时间戳：{srt}"
        );

        let cache_bytes_after = std::fs::read(&cache_path).unwrap();
        assert_eq!(
            cache_bytes_after, cache_bytes_before,
            "命中 vad_segments.json 缓存后不得改写缓存文件"
        );
        assert_eq!(
            load_cached_vad_segments(&dir, &fingerprint),
            Some(vad_segments),
            "vad_segments.json 缓存指纹应保持不变并可正常复用"
        );
        let logs = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            logs.is_empty(),
            "命中 VAD 缓存续跑时不应调用检测工具：{logs}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vad_cache_save_overwrites_atomically_without_tmp_leftovers() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-cache-save-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let rounds: Vec<(&str, Vec<SpeechSegment>)> = vec![
            (
                "fp-1",
                vec![SpeechSegment {
                    start_ms: 900,
                    end_ms: 2100,
                }],
            ),
            ("fp-2", vec![]),
            (
                "fp-3",
                vec![
                    SpeechSegment {
                        start_ms: 100,
                        end_ms: 450,
                    },
                    SpeechSegment {
                        start_ms: 1200,
                        end_ms: 1950,
                    },
                ],
            ),
            (
                "fp-4",
                vec![SpeechSegment {
                    start_ms: 3000,
                    end_ms: 4200,
                }],
            ),
        ];

        for (idx, (fp, expected)) in rounds.iter().enumerate() {
            save_cached_vad_segments(&dir, fp, expected);
            for (prev_idx, (prev_fp, _)) in rounds.iter().enumerate() {
                if prev_idx < idx {
                    assert_eq!(
                        load_cached_vad_segments(&dir, prev_fp),
                        None,
                        "第 {idx} 次覆写后旧指纹 {prev_fp} 应失效"
                    );
                }
            }
            assert_eq!(
                load_cached_vad_segments(&dir, fp),
                Some(expected.clone()),
                "第 {idx} 次覆写后新指纹 {fp} 应立即命中"
            );

            let mut entries: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            entries.sort();
            assert_eq!(
                entries,
                vec!["vad_segments.json".to_string()],
                "第 {idx} 次覆写后目录中仅应有 vad_segments.json，不得残留 .tmp. 文件"
            );
            assert!(
                entries.iter().all(|name| !name.contains(".tmp.")),
                "不应存在任何 .tmp. 临时文件：{entries:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample_vad_timeline() -> VadTimeline {
        VadTimeline {
            sample_rate: crate::vad::SAMPLE_RATE,
            chunk_ms: 32,
            video_duration_ms: 96,
            audio_covered_end_ms: 96,
            valid_samples: 1536,
            complete: true,
            speech_coverage_ratio: 1.0 / 3.0,
            probs_u8: vec![10, 40, 200],
            rms_db_i8: vec![-80, -40, -5],
        }
    }

    #[test]
    fn vad_timeline_cache_save_load_and_safe_validation() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-timeline-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let vad = VadConfig::default();
        let video = dir.join("movie.mp4");
        std::fs::write(&video, b"dummy").unwrap();
        let timeline = sample_vad_timeline();
        assert!(timeline.is_structurally_valid());
        let fingerprint = vad_timeline_cache_fingerprint(&vad, &video, 96).unwrap();
        let other_fingerprint = vad_timeline_cache_fingerprint(&vad, &video, 128).unwrap();
        assert_ne!(fingerprint, other_fingerprint);

        // 缺失文件安全返回 Ok(None)。
        assert_eq!(
            load_cached_vad_timeline(&dir, &vad, &video, Some(96)).unwrap(),
            None
        );

        // 写入后可读回，且为紧凑 base64 与 schema_version=1。
        save_cached_vad_timeline(&dir, &fingerprint, &timeline);
        let path = dir.join("vad_timeline.json");
        assert!(path.is_file());
        let raw = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert!(value["timeline"]["probs_u8"].is_string());
        assert!(value["timeline"]["rms_db_i8"].is_string());
        assert_eq!(
            load_cached_vad_timeline(&dir, &vad, &video, Some(96)).unwrap(),
            Some(timeline.clone())
        );
        let mut entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec!["movie.mp4".to_string(), "vad_timeline.json".to_string()],
            "写入后目录只应有视频文件与 vad_timeline.json，不得残留 .tmp. 文件"
        );

        // 缺少可信外部时长时无法验证时长身份，必须安全降级为 None。
        assert_eq!(
            load_cached_vad_timeline(&dir, &vad, &video, None).unwrap(),
            None
        );

        // 时长不匹配导致指纹不符，安全返回 None。
        assert_eq!(
            load_cached_vad_timeline(&dir, &vad, &video, Some(128)).unwrap(),
            None
        );

        // 文件损坏安全返回 None。
        std::fs::write(&path, b"{corrupt").unwrap();
        assert_eq!(
            load_cached_vad_timeline(&dir, &vad, &video, Some(96)).unwrap(),
            None
        );

        // 版本不符安全返回 None。
        let wrong_version: VadTimelineCache = VadTimelineCache {
            schema_version: VAD_TIMELINE_SCHEMA_VERSION + 1,
            fingerprint: fingerprint.clone(),
            timeline: timeline.clone(),
        };
        std::fs::write(&path, serde_json::to_vec(&wrong_version).unwrap()).unwrap();
        assert_eq!(
            load_cached_vad_timeline(&dir, &vad, &video, Some(96)).unwrap(),
            None
        );

        // 缓存内 fingerprint 字段不符安全返回 None。
        let wrong_fp: VadTimelineCache = VadTimelineCache {
            schema_version: VAD_TIMELINE_SCHEMA_VERSION,
            fingerprint: "other".into(),
            timeline: timeline.clone(),
        };
        std::fs::write(&path, serde_json::to_vec(&wrong_fp).unwrap()).unwrap();
        assert_eq!(
            load_cached_vad_timeline(&dir, &vad, &video, Some(96)).unwrap(),
            None
        );

        // timeline 内部 probs/rms 长度不一致安全返回 None。
        let mut bad_timeline = timeline.clone();
        bad_timeline.probs_u8.push(0);
        let inconsistent = VadTimelineCache {
            schema_version: VAD_TIMELINE_SCHEMA_VERSION,
            fingerprint: fingerprint.clone(),
            timeline: bad_timeline,
        };
        std::fs::write(&path, serde_json::to_vec(&inconsistent).unwrap()).unwrap();
        assert_eq!(
            load_cached_vad_timeline(&dir, &vad, &video, Some(96)).unwrap(),
            None
        );

        // High 1 边界：valid_samples=512 与 audio_covered_end_ms=96 不一致，
        // 即使外层指纹匹配也拒绝该旁路缓存。
        let mut invalid_coverage = sample_vad_timeline();
        invalid_coverage.valid_samples = 512;
        invalid_coverage.audio_covered_end_ms = 96;
        invalid_coverage.probs_u8 = vec![0, 0, 0];
        let inconsistent_coverage = VadTimelineCache {
            schema_version: VAD_TIMELINE_SCHEMA_VERSION,
            fingerprint: fingerprint.clone(),
            timeline: invalid_coverage,
        };
        std::fs::write(&path, serde_json::to_vec(&inconsistent_coverage).unwrap()).unwrap();
        assert_eq!(
            load_cached_vad_timeline(&dir, &vad, &video, Some(96)).unwrap(),
            None
        );

        // High 2 边界②：保留按 96ms 生成的外层指纹，仅把正文时长改为 128ms，
        // 必须拒绝该旁路缓存（且正文仍结构合法，确保由时长身份校验拦截）。
        let mut rewritten_duration = sample_vad_timeline();
        rewritten_duration.video_duration_ms = 128;
        assert!(rewritten_duration.is_structurally_valid());
        let rewritten_duration_cache = VadTimelineCache {
            schema_version: VAD_TIMELINE_SCHEMA_VERSION,
            fingerprint: fingerprint.clone(),
            timeline: rewritten_duration,
        };
        std::fs::write(
            &path,
            serde_json::to_vec(&rewritten_duration_cache).unwrap(),
        )
        .unwrap();
        assert_eq!(
            load_cached_vad_timeline(&dir, &vad, &video, Some(96)).unwrap(),
            None
        );

        // High 2 边界：源视频元信息变化（即便路径与时长一致）也必须拒绝旧指纹缓存。
        save_cached_vad_timeline(&dir, &fingerprint, &timeline);
        std::fs::write(&video, b"different-size-video").unwrap();
        assert_eq!(
            load_cached_vad_timeline(&dir, &vad, &video, Some(96)).unwrap(),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_run_vad_analysis_writes_timeline_and_resume_legacy_cache_degrades() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-analysis-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("run");
        let task_dir = root.join("task");
        std::fs::create_dir_all(&task_dir).unwrap();
        // 新跑前预置残留时间线缓存，验证清理/覆写。
        std::fs::write(task_dir.join("vad_timeline.json"), b"stale").unwrap();

        let (video, ffmpeg, ffprobe) = setup_fake_extract_video_with_speech(&root);
        let mut cfg = RunConfig {
            input: Some(video.clone()),
            ffmpeg_path: Some(ffmpeg),
            ffprobe_path: Some(ffprobe),
            ..Default::default()
        };
        cfg.vad = VadConfig::default();
        cfg.vad.enabled = true;

        let hooks = PipelineHooks::default();
        let analysis = resolve_run_vad_analysis(&cfg, &task_dir, None, &[], false, false, &hooks)
            .await
            .expect("新跑 VAD 解析应成功")
            .expect("新跑应产出 VAD 分析");
        assert!(!analysis.segments.is_empty(), "合成人声应检出语音段");
        let timeline = analysis.timeline.clone().expect("新跑应产出时间线");
        assert_eq!(timeline.video_duration_ms, 3000);
        assert_eq!(timeline.sample_rate, crate::vad::SAMPLE_RATE);
        assert_eq!(timeline.probs_u8.len(), timeline.rms_db_i8.len());
        assert!(task_dir.join("vad_segments.json").is_file());
        assert!(task_dir.join("vad_timeline.json").is_file());
        assert_eq!(
            log_pcm_call_count(&root.join("tools.log")),
            1,
            "新跑应调用一次 VAD 音频解码"
        );
        assert_eq!(
            load_cached_vad_timeline(&task_dir, &cfg.vad, &video, Some(3000)).unwrap(),
            Some(timeline)
        );

        // 模拟旧缓存：仅保留 vad_segments.json，删除旁路 vad_timeline.json。
        std::fs::remove_file(task_dir.join("vad_timeline.json")).unwrap();
        let resumed = resolve_run_vad_analysis(&cfg, &task_dir, None, &[], true, false, &hooks)
            .await
            .expect("旧缓存续跑解析应成功")
            .expect("命中旧段缓存应返回分析");
        assert_eq!(resumed.segments, analysis.segments);
        assert!(
            resumed.timeline.is_none(),
            "旧缓存缺少 vad_timeline.json 时 timeline 必须安全降级为 None"
        );
        assert_eq!(
            log_pcm_call_count(&root.join("tools.log")),
            1,
            "旧缓存兼容降级不得强迫重跑 VAD"
        );
        assert!(
            !task_dir.join("vad_timeline.json").exists(),
            "旧缓存续跑不应伪造 timeline 文件"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_run_vad_analysis_replaced_source_reuses_segments_but_drops_timeline() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-analysis-replaced-source-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("run");
        let task_dir = root.join("task");
        std::fs::create_dir_all(&task_dir).unwrap();

        let (video, ffmpeg, ffprobe) = setup_fake_extract_video_with_speech(&root);
        let mut cfg = RunConfig {
            input: Some(video.clone()),
            ffmpeg_path: Some(ffmpeg),
            ffprobe_path: Some(ffprobe),
            ..Default::default()
        };
        cfg.vad = VadConfig::default();
        cfg.vad.enabled = true;
        let hooks = PipelineHooks::default();

        let analysis = resolve_run_vad_analysis(&cfg, &task_dir, None, &[], false, false, &hooks)
            .await
            .expect("新跑 VAD 解析应成功")
            .expect("新跑应产出 VAD 分析");
        assert!(analysis.timeline.is_some());
        assert!(task_dir.join("vad_segments.json").is_file());
        assert!(task_dir.join("vad_timeline.json").is_file());
        let old_timeline_fp = vad_timeline_cache_fingerprint(&cfg.vad, &video, 3000).unwrap();

        // 同路径替换为时长相同但大小不同的视频，配置与旧 manifest 保持不变。
        std::fs::write(&video, b"replaced-video-with-different-size").unwrap();
        let new_timeline_fp = vad_timeline_cache_fingerprint(&cfg.vad, &video, 3000).unwrap();
        assert_ne!(
            old_timeline_fp, new_timeline_fp,
            "源视频文件大小变化必须改变时间线缓存指纹"
        );
        let manifest = Manifest::new(
            VideoMeta {
                path: video.clone(),
                width: 16,
                height: 16,
                duration_ms: 3000,
                fps: 25.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                container: None,
                audio_codec: None,
                subtitle_streams: Vec::new(),
            },
            Roi::new(0.1, 0.1, 0.8, 0.8),
            OcrMode::Bilingual,
            25.0,
            DedupMode::Iou,
            512,
            8,
            Vec::new(),
        );
        let resumed_with_manifest =
            resolve_run_vad_analysis(&cfg, &task_dir, Some(&manifest), &[], true, false, &hooks)
                .await
                .expect("有 manifest 续跑解析应成功")
                .expect("旧段缓存应命中");
        assert_eq!(
            resumed_with_manifest.segments, analysis.segments,
            "视频内容替换后旧 vad_segments.json 仍应按原语义复用"
        );
        assert!(
            resumed_with_manifest.timeline.is_none(),
            "源视频元信息变化后旧 vad_timeline.json 必须降级为 None"
        );
        assert_eq!(
            log_pcm_call_count(&root.join("tools.log")),
            1,
            "旁路时间线失效不得强迫重跑 VAD"
        );

        // 无主 manifest 的同类续跑：缺少可信外部时长，不得命中旧时间线。
        let resumed_without_manifest =
            resolve_run_vad_analysis(&cfg, &task_dir, None, &[], true, false, &hooks)
                .await
                .expect("无 manifest 续跑解析应成功")
                .expect("旧段缓存应命中");
        assert_eq!(resumed_without_manifest.segments, analysis.segments);
        assert!(
            resumed_without_manifest.timeline.is_none(),
            "无主 manifest 时缺少可信外部时长，不得命中旧时间线"
        );
        assert_eq!(
            log_pcm_call_count(&root.join("tools.log")),
            1,
            "无主 manifest 续跑也不得因旁路降级而重跑 VAD"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_run_vad_analysis_source_replaced_during_decode_skips_timeline_publish() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-analysis-replace-during-decode-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("run");
        let task_dir = root.join("task");
        std::fs::create_dir_all(&task_dir).unwrap();

        let (video, ffmpeg, ffprobe) = setup_fake_extract_video_with_speech(&root);
        let identity_before = video_source_identity(&video).expect("初始源视频身份可读");
        let original_script = std::fs::read_to_string(&ffmpeg).unwrap();
        let pcm_path = root.join("speech.pcm");
        let cat_pcm = format!("cat '{}' ;;", pcm_path.display());
        let replace_after_pcm = format!(
            "cat '{}'; printf 'replaced-video-B-with-larger-size' > '{}' ;;",
            pcm_path.display(),
            video.display()
        );
        assert!(
            original_script.contains(&cat_pcm),
            "夹具脚本应包含 PCM 输出分支：{original_script}"
        );
        write_exec_script(
            &ffmpeg,
            &original_script.replacen(&cat_pcm, &replace_after_pcm, 1),
        );

        let mut cfg = RunConfig {
            input: Some(video.clone()),
            ffmpeg_path: Some(ffmpeg),
            ffprobe_path: Some(ffprobe),
            ..Default::default()
        };
        cfg.vad = VadConfig::default();
        cfg.vad.enabled = true;
        let hooks = PipelineHooks::default();

        let analysis = resolve_run_vad_analysis(&cfg, &task_dir, None, &[], false, false, &hooks)
            .await
            .expect("新跑 VAD 解析应成功")
            .expect("新跑应产出 VAD 分析");
        assert!(analysis.timeline.is_some());
        let identity_after = video_source_identity(&video).expect("替换后的源视频身份可读");
        assert_ne!(
            identity_before, identity_after,
            "解码期间同路径视频应已被替换为不同身份"
        );
        assert!(
            !task_dir.join("vad_timeline.json").exists(),
            "解码前后源身份变化时不得发布 vad_timeline.json"
        );
        assert_eq!(
            load_cached_vad_timeline(&task_dir, &cfg.vad, &video, Some(3000)).unwrap(),
            None,
            "以替换后的当前源身份与可信时长读取时间线缓存必须为 None"
        );
        let fingerprint = vad_cache_fingerprint(&cfg.vad, &video).unwrap();
        assert_eq!(
            load_cached_vad_segments(&task_dir, &fingerprint),
            Some(analysis.segments.clone()),
            "vad_segments.json 仍按旧规则写入并被复用"
        );

        let resumed = resolve_run_vad_analysis(&cfg, &task_dir, None, &[], true, false, &hooks)
            .await
            .expect("续跑 VAD 解析应成功")
            .expect("旧段缓存应命中");
        assert_eq!(resumed.segments, analysis.segments);
        assert!(
            resumed.timeline.is_none(),
            "源视频替换后续跑不得复用或伪造时间线"
        );
        assert_eq!(
            log_pcm_call_count(&root.join("tools.log")),
            1,
            "段缓存命中后续跑不得重新解码 PCM"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pgs_resolve_run_vad_segments_preserves_existing_cache() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pgs-resolve-vad-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cache_path = dir.join("vad_segments.json");
        let sentinel = br#"{"fingerprint":"keep-me","segments":[{"start_ms":123,"end_ms":456}]}"#;
        std::fs::write(&cache_path, sentinel).unwrap();

        let mut cfg = RunConfig {
            input: Some(dir.join("movie.mkv")),
            pgs_subtitle_index: Some(0),
            resume_dir: None,
            api: test_api(),
            ..Default::default()
        };
        cfg.vad.enabled = true;

        let res = resolve_run_vad_segments(
            &cfg,
            &dir,
            None,
            &[],
            false,
            true,
            &PipelineHooks::default(),
        )
        .await
        .expect("PGS 模式应直接返回 Ok(None)");
        assert_eq!(res, None);
        assert!(cache_path.is_file(), "PGS 模式不得删除 vad_segments.json");
        assert_eq!(
            std::fs::read(&cache_path).unwrap(),
            sentinel,
            "PGS 模式不得修改 vad_segments.json 内容"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pgs_new_run_preserves_existing_vad_cache_and_skips_detection() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ocr-pgs-vad-preserve-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let task_dir = dir.join("task");
        std::fs::create_dir_all(&task_dir).unwrap();

        let cache_path = task_dir.join("vad_segments.json");
        let sentinel =
            br#"{"fingerprint":"sentinel-pgs","segments":[{"start_ms":123,"end_ms":456}]}"#;
        std::fs::write(&cache_path, sentinel).unwrap();

        let video = dir.join("movie.mkv");
        std::fs::write(&video, b"dummy").unwrap();
        let sup_source = dir.join("source.sup");
        let mut single_sup = Vec::new();
        single_sup.extend(pgs_display(90_000, 0x80));
        single_sup.extend(pgs_clear(180_000));
        std::fs::write(&sup_source, &single_sup).unwrap();

        let log = dir.join("tools.log");
        let fake_ffmpeg = dir.join("fake-ffmpeg.sh");
        std::fs::write(
            &fake_ffmpeg,
            format!(
                "#!/bin/sh\nprintf 'ffmpeg %s\\n' \"$*\" >> '{}'\ncase \" $* \" in\n  *\" pcm_f32le \"*) exit 1 ;;\nesac\nfor arg do out=\"$arg\"; done\ncp \"{}\" \"$out\"\n",
                log.display(),
                sup_source.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fake_ffprobe = dir.join("fake-ffprobe.sh");
        write_fake_vad_ffprobe(&fake_ffprobe, &log);

        let (addr, server) = spawn_mock_ocr_server().await;
        let output = dir.join("out.srt");
        let mut cfg = RunConfig {
            input: Some(video),
            task_dir: Some(task_dir.clone()),
            resume_dir: None,
            pgs_subtitle_index: Some(0),
            output: Some(output.clone()),
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 2,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            ffmpeg_path: Some(fake_ffmpeg),
            ffprobe_path: Some(fake_ffprobe),
            mode: OcrMode::Bilingual,
            min_duration_ms: 0,
            min_gap_ms: 0,
            ..Default::default()
        };
        cfg.vad.enabled = true;

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("PGS 新跑应成功");
        assert!(!report.cancelled);
        assert_eq!(report.segments_exported, 1);
        assert_eq!(
            log_pcm_call_count(&log),
            0,
            "PGS 新跑即使启用 VAD 也不得触发 pcm_f32le 检测"
        );
        assert!(
            cache_path.is_file(),
            "PGS 新跑后原有 vad_segments.json 必须保留"
        );
        assert_eq!(
            std::fs::read(&cache_path).unwrap(),
            sentinel,
            "PGS 新跑后 vad_segments.json 内容必须逐字节不变"
        );
        let srt_text = std::fs::read_to_string(&output).unwrap();
        assert!(
            srt_text.contains("00:00:01,000 --> 00:00:02,000"),
            "PGS 应导出原生时间轴：{srt_text}"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pgs_region_metadata_new_and_resume_are_general_none() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ocr-pgs-region-meta-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let task_dir = dir.join("task");
        std::fs::create_dir_all(&task_dir).unwrap();

        let video = dir.join("movie.mkv");
        std::fs::write(&video, b"dummy").unwrap();
        let sup_source = dir.join("source.sup");
        let mut single_sup = Vec::new();
        single_sup.extend(pgs_display(90_000, 0x80));
        single_sup.extend(pgs_clear(180_000));
        std::fs::write(&sup_source, &single_sup).unwrap();

        let log = dir.join("tools.log");
        let fake_ffmpeg = dir.join("fake-ffmpeg.sh");
        std::fs::write(
            &fake_ffmpeg,
            format!(
                "#!/bin/sh\nprintf 'ffmpeg %s\\n' \"$*\" >> '{}'\nfor arg do out=\"$arg\"; done\ncp \"{}\" \"$out\"\n",
                log.display(),
                sup_source.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake_ffprobe = dir.join("fake-ffprobe.sh");
        write_fake_vad_ffprobe(&fake_ffprobe, &log);

        let (addr, server) = spawn_mock_ocr_server().await;
        let output = dir.join("out.srt");
        let roi = Roi::new(0.0, 0.0, 1.0, 1.0);
        let mut region = style_test_region(1, roi, SubtitleAlignment::An2, None);
        region.role = RegionRole::Note;
        region.name = Some("  注释  ".into());
        let mut cfg = RunConfig {
            input: Some(video),
            task_dir: Some(task_dir.clone()),
            resume_dir: None,
            pgs_subtitle_index: Some(0),
            output: Some(output.clone()),
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 2,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            ffmpeg_path: Some(fake_ffmpeg),
            ffprobe_path: Some(fake_ffprobe),
            mode: OcrMode::Bilingual,
            min_duration_ms: 0,
            min_gap_ms: 0,
            regions: vec![region],
            ..Default::default()
        };
        cfg.vad.enabled = false;

        let first = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("PGS 新跑应成功");
        assert_eq!(first.regions.len(), 1);
        assert_eq!(first.regions[0].role, RegionRole::General);
        assert_eq!(first.regions[0].name, None);
        assert!(
            first.regions[0].pre_ocr_mode.is_empty()
                || first.regions[0].pre_ocr_mode == "observe"
                || first.regions[0].pre_ocr_mode == "off"
                || first.regions[0].pre_ocr_mode == "enforce"
        );

        let resume_output = dir.join("resume.srt");
        let resume_cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(resume_output.clone()),
            api: test_api(),
            ..Default::default()
        };
        let resumed = run_with(&resume_cfg, PipelineHooks::default())
            .await
            .expect("PGS 仅续跑导出应成功");
        assert_eq!(resumed.regions.len(), 1);
        assert_eq!(resumed.regions[0].role, RegionRole::General);
        assert_eq!(resumed.regions[0].name, None);
        let srt = std::fs::read_to_string(&resume_output).unwrap();
        assert!(srt.contains("00:00:01,000 --> 00:00:02,000"), "{srt}");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pgs_region_metadata_legacy_manifest_without_regions_is_general_none() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pgs-region-meta-legacy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let task_dir = dir.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        for id in 1..=2u32 {
            std::fs::write(task_dir.join(format!("frames/{id:06}.jpg")), b"stub").unwrap();
        }
        let entries = vec![
            FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: "frames/000001.jpg".into(),
                source: None,
            },
            FrameEntry {
                id: 2,
                start_ms: 2100,
                end_ms: 3000,
                image: "frames/000002.jpg".into(),
                source: None,
            },
        ];
        let manifest = Manifest::new(
            style_test_video_meta(dir.join("dummy.mkv")),
            Roi::new(0.0, 0.0, 1.0, 1.0),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            entries,
        )
        .with_pgs_subtitle_index(Some(0));
        assert!(manifest.regions.is_empty(), "旧 PGS 清单无 regions 字段");
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 2,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "第一句".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "第二句".into(),
                        en: String::new(),
                    },
                ],
            })
            .unwrap();

        let output = dir.join("out.srt");
        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(output.clone()),
            api: test_api(),
            ..Default::default()
        };
        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("旧 PGS 清单续跑应成功");
        assert_eq!(report.regions.len(), 1);
        assert_eq!(report.regions[0].role, RegionRole::General);
        assert_eq!(report.regions[0].name, None);
        let srt = std::fs::read_to_string(&output).unwrap();
        assert!(srt.contains("00:00:01,000 --> 00:00:02,000"), "{srt}");
        assert!(srt.contains("00:00:02,100 --> 00:00:03,000"), "{srt}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn single_region_run_populates_region_pipeline_report() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-single-region-report-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let task_dir = dir.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        let rel = PathBuf::from("frames/000001.jpg");
        std::fs::write(task_dir.join(&rel), b"stub").unwrap();
        let entries = vec![FrameEntry {
            id: 1,
            start_ms: 1000,
            end_ms: 2000,
            image: rel,
            source: None,
        }];
        let mut region = crate::types::SubtitleRegionConfig::new(
            1,
            Roi::new(0.1, 0.8, 0.8, 0.1),
            SubtitleAlignment::An2,
        );
        region.mode = Some(OcrMode::Zh);
        region.anchor = Some(test_anchor());
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 4000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            entries,
        )
        .with_regions(vec![region]);
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "单区字幕".into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        let output = dir.join("out.srt");
        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(output.clone()),
            export: ExportMode::Zh,
            api: test_api(),
            ..Default::default()
        };
        let report = run(&cfg).await.expect("单区域续跑导出应成功");
        assert_eq!(report.segments_exported, 1);
        assert_eq!(report.regions.len(), 1);
        let row = &report.regions[0];
        assert_eq!(row.slot, 1);
        assert_eq!(row.kind, RegionKind::Anchor);
        assert_eq!(row.det_frames, 0);
        assert_eq!(row.blank_frames_filtered, 0);
        assert_eq!(row.cloud_keyframes, 1);
        assert_eq!(row.cloud_batches, 1);
        assert_eq!(row.segments_exported, 1);
        assert!(std::fs::read_to_string(&output)
            .unwrap()
            .contains("单区字幕"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multi_region_run_aggregates_sorted_reports_and_cross_region_dedup() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-multi-region-report-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let secondary_dir = dir.join("secondary");
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        std::fs::create_dir_all(secondary_dir.join("frames")).unwrap();
        std::fs::write(dir.join("frames/000001.jpg"), b"stub").unwrap();
        std::fs::write(secondary_dir.join("frames/000001.jpg"), b"stub").unwrap();
        let video_meta = VideoMeta {
            path: dir.join("dummy.mp4"),
            width: 320,
            height: 240,
            duration_ms: 8000,
            fps: 24.0,
            bit_depth: None,
            codec: None,
            pix_fmt: None,
            subtitle_streams: Vec::new(),
            container: None,
            audio_codec: None,
        };
        let primary_manifest = Manifest::new(
            video_meta.clone(),
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: PathBuf::from("frames/000001.jpg"),
                source: None,
            }],
        )
        .with_dual_roi(
            SubtitleAlignment::An2,
            Some(Roi::new(0.1, 0.05, 0.8, 0.1)),
            SubtitleAlignment::An8,
        );
        let primary_store = TaskStore::open(&dir).unwrap();
        primary_store.save_manifest(&primary_manifest).unwrap();
        primary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "跨区重复字幕".into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        let secondary_manifest = Manifest::new(
            video_meta,
            Roi::new(0.1, 0.05, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: PathBuf::from("frames/000001.jpg"),
                source: None,
            }],
        );
        let secondary_store = TaskStore::open(&secondary_dir).unwrap();
        secondary_store.save_manifest(&secondary_manifest).unwrap();
        secondary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "跨区重复字幕".into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        let output = dir.join("out.srt");
        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(output.clone()),
            export: ExportMode::Zh,
            api: test_api(),
            ..Default::default()
        };
        let report = run(&cfg).await.expect("多区域续跑导出应成功");
        assert_eq!(report.segments_exported, 1, "跨区域重复应只保留一条");
        assert_eq!(report.regions.len(), 2, "每个区域必须挂入一条诊断统计");
        assert_eq!(report.regions[0].slot, 1);
        assert_eq!(report.regions[1].slot, 2);
        assert_eq!(report.regions[0].kind, RegionKind::Box);
        assert_eq!(report.regions[1].kind, RegionKind::Box);
        assert_eq!(report.regions[0].segments_exported, 1);
        assert_eq!(report.regions[1].segments_exported, 0);
        assert_eq!(report.regions[0].cloud_keyframes, 1);
        assert_eq!(report.regions[1].cloud_keyframes, 1);
        assert_eq!(report.regions[0].cloud_batches, 1);
        assert_eq!(report.regions[1].cloud_batches, 1);
        assert_eq!(
            report
                .regions
                .iter()
                .map(|r| r.segments_exported)
                .sum::<usize>(),
            report.segments_exported
        );
        let srt_text = std::fs::read_to_string(&output).unwrap();
        assert_eq!(srt_text.matches("跨区重复字幕").count(), 1, "{srt_text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multi_region_cancel_preserves_region_reports() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-multi-region-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let secondary_dir = dir.join("secondary");
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        std::fs::create_dir_all(secondary_dir.join("frames")).unwrap();
        std::fs::write(dir.join("frames/000001.jpg"), b"stub").unwrap();
        std::fs::write(secondary_dir.join("frames/000001.jpg"), b"stub").unwrap();
        let video_meta = VideoMeta {
            path: dir.join("dummy.mp4"),
            width: 320,
            height: 240,
            duration_ms: 8000,
            fps: 24.0,
            bit_depth: None,
            codec: None,
            pix_fmt: None,
            subtitle_streams: Vec::new(),
            container: None,
            audio_codec: None,
        };
        let primary_manifest = Manifest::new(
            video_meta.clone(),
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: PathBuf::from("frames/000001.jpg"),
                source: None,
            }],
        )
        .with_dual_roi(
            SubtitleAlignment::An2,
            Some(Roi::new(0.1, 0.05, 0.8, 0.1)),
            SubtitleAlignment::An8,
        );
        let primary_store = TaskStore::open(&dir).unwrap();
        primary_store.save_manifest(&primary_manifest).unwrap();
        primary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "主区已完成字幕".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let secondary_manifest = Manifest::new(
            video_meta,
            Roi::new(0.1, 0.05, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: PathBuf::from("frames/000001.jpg"),
                source: None,
            }],
        );
        let secondary_store = TaskStore::open(&secondary_dir).unwrap();
        secondary_store.save_manifest(&secondary_manifest).unwrap();

        let output = dir.join("out.srt");
        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(output.clone()),
            export: ExportMode::Zh,
            api: test_api(),
            ..Default::default()
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_cb = cancel.clone();
        let recognize_started = Arc::new(AtomicBool::new(false));
        let started_cb = recognize_started.clone();
        let hooks = PipelineHooks::default()
            .with_cancel(cancel)
            .with_progress(move |ev| {
                if ev.stage == PipelineStage::Recognize
                    && ev
                        .message
                        .as_deref()
                        .is_some_and(|message| message.contains("识别阶段启动"))
                    && started_cb.swap(true, Ordering::SeqCst)
                {
                    cancel_cb.store(true, Ordering::Relaxed);
                }
            });
        let report = run_with(&cfg, hooks).await.expect("多区域取消应返回报告");
        assert!(report.cancelled);
        assert!(report.output.is_none());
        assert!(!output.exists(), "取消时不得写出 SRT");
        assert_eq!(report.segments_exported, 0);
        assert_eq!(report.regions.len(), 2);
        assert_eq!(
            report
                .regions
                .iter()
                .map(|row| row.slot)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(
            report.regions.iter().all(|row| row.segments_exported == 0),
            "{:?}",
            report.regions
        );
        let slot1 = report
            .regions
            .iter()
            .find(|row| row.slot == 1)
            .expect("应保留已完成区域统计");
        assert_eq!(slot1.cloud_keyframes, 1);
        assert_eq!(slot1.cloud_batches, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn completed_dual_region_resume_fixture(tag: &str) -> (PathBuf, PathBuf, RunConfig) {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-multi-region-cancel-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let secondary_dir = dir.join("secondary");
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        std::fs::create_dir_all(secondary_dir.join("frames")).unwrap();
        std::fs::write(dir.join("frames/000001.jpg"), b"stub").unwrap();
        std::fs::write(secondary_dir.join("frames/000001.jpg"), b"stub").unwrap();
        let video_meta = VideoMeta {
            path: dir.join("dummy.mp4"),
            width: 320,
            height: 240,
            duration_ms: 8000,
            fps: 24.0,
            bit_depth: None,
            codec: None,
            pix_fmt: None,
            subtitle_streams: Vec::new(),
            container: None,
            audio_codec: None,
        };
        let primary_manifest = Manifest::new(
            video_meta.clone(),
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: PathBuf::from("frames/000001.jpg"),
                source: None,
            }],
        )
        .with_dual_roi(
            SubtitleAlignment::An2,
            Some(Roi::new(0.1, 0.05, 0.8, 0.1)),
            SubtitleAlignment::An8,
        );
        let primary_store = TaskStore::open(&dir).unwrap();
        primary_store.save_manifest(&primary_manifest).unwrap();
        primary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "主区已完成字幕".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let secondary_manifest = Manifest::new(
            video_meta,
            Roi::new(0.1, 0.05, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: PathBuf::from("frames/000001.jpg"),
                source: None,
            }],
        );
        let secondary_store = TaskStore::open(&secondary_dir).unwrap();
        secondary_store.save_manifest(&secondary_manifest).unwrap();
        secondary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "副区已完成字幕".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let output = dir.join("out.srt");
        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(output.clone()),
            export: ExportMode::Zh,
            api: test_api(),
            ..Default::default()
        };
        (dir, output, cfg)
    }

    async fn run_dual_region_cancel_at_summary(
        tag: &str,
        cancel_on_summary: usize,
    ) -> (PipelineReport, PathBuf, PathBuf) {
        let (dir, output, cfg) = completed_dual_region_resume_fixture(tag);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_cb = cancel.clone();
        let summaries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let summaries_cb = summaries.clone();
        let hooks = PipelineHooks::default()
            .with_cancel(cancel)
            .with_progress(move |ev| {
                if ev.stage == PipelineStage::Recognize
                    && ev
                        .message
                        .as_deref()
                        .is_some_and(|message| message.starts_with("ocr 完成："))
                    && summaries_cb.fetch_add(1, Ordering::SeqCst) + 1 == cancel_on_summary
                {
                    cancel_cb.store(true, Ordering::Relaxed);
                }
            });
        let report = run_with(&cfg, hooks)
            .await
            .expect("多区域汇总事件取消应返回报告");
        (report, dir, output)
    }

    #[tokio::test]
    async fn multi_region_cancel_at_first_region_summary_stops_before_next_region() {
        let (report, dir, output) = run_dual_region_cancel_at_summary("first-summary", 1).await;
        assert!(report.cancelled);
        assert!(report.output.is_none());
        assert!(!output.exists(), "首区取消不得写出 SRT");
        assert_eq!(report.segments_exported, 0);
        assert_eq!(report.regions.len(), 1);
        assert_eq!(report.regions[0].slot, 1);
        assert_eq!(report.regions[0].cloud_keyframes, 1);
        assert_eq!(report.regions[0].cloud_batches, 1);
        assert_eq!(report.regions[0].segments_exported, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multi_region_cancel_at_last_region_summary_skips_final_export() {
        let (report, dir, output) = run_dual_region_cancel_at_summary("last-summary", 2).await;
        assert!(report.cancelled);
        assert!(report.output.is_none());
        assert!(!output.exists(), "末区取消不得写出 SRT");
        assert_eq!(report.segments_exported, 0);
        assert_eq!(
            report
                .regions
                .iter()
                .map(|row| row.slot)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(
            report.regions.iter().all(|row| row.segments_exported == 0),
            "{:?}",
            report.regions
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct PreOcrTestFixture {
        root: PathBuf,
        task_dir: PathBuf,
        video: PathBuf,
        manifest: Manifest,
    }

    fn unique_pre_ocr_dir(prefix: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "ocr-pre-ocr-{prefix}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_pre_ocr_fixture(prefix: &str, frame_count: u32, batch_size: u32) -> PreOcrTestFixture {
        let root = unique_pre_ocr_dir(prefix);
        let task_dir = root.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        let video = root.join("movie.mp4");
        std::fs::write(&video, b"dummy").unwrap();
        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=frame_count {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            img.save(task_dir.join(&rel)).unwrap();
            let start_ms = u64::from(id) * 1000;
            frames.push(FrameEntry {
                id,
                start_ms,
                end_ms: start_ms + 400,
                image: rel,
                source: None,
            });
        }
        let manifest = Manifest::new(
            VideoMeta {
                path: video.clone(),
                width: 320,
                height: 240,
                duration_ms: 5000,
                fps: 2.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            batch_size,
            frames,
        );
        TaskStore::open(&task_dir)
            .unwrap()
            .save_manifest(&manifest)
            .unwrap();
        PreOcrTestFixture {
            root,
            task_dir,
            video,
            manifest,
        }
    }

    fn pre_ocr_test_cfg(
        fixture: &PreOcrTestFixture,
        addr: std::net::SocketAddr,
        mode: PreOcrFilterMode,
        anchor: bool,
    ) -> RunConfig {
        let mut cfg = RunConfig {
            resume_dir: Some(fixture.task_dir.clone()),
            output: Some(fixture.root.join("out.srt")),
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 2,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            mode: OcrMode::Bilingual,
            min_duration_ms: 0,
            min_gap_ms: 0,
            regions: vec![crate::types::SubtitleRegionConfig {
                slot: 1,
                roi: fixture.manifest.roi,
                mode: Some(OcrMode::Bilingual),
                alignment: SubtitleAlignment::An2,
                wrap: Default::default(),
                anchor: if anchor { Some(test_anchor()) } else { None },
                style_rule: None,
                role: RegionRole::General,
                name: None,
            }],
            ..Default::default()
        };
        cfg.vad.enabled = true;
        cfg.pre_ocr_filter = crate::config::PreOcrFilterConfig {
            mode,
            ..Default::default()
        };
        cfg
    }

    fn silent_vad_timeline(duration_ms: u64, speech_coverage_ratio: f32) -> VadTimeline {
        let valid_samples = duration_ms * u64::from(crate::vad::SAMPLE_RATE) / 1000;
        let chunks = valid_samples.div_ceil(crate::vad::CHUNK_SAMPLES as u64) as usize;
        VadTimeline {
            sample_rate: crate::vad::SAMPLE_RATE,
            chunk_ms: crate::vad::CHUNK_MS.round() as u32,
            video_duration_ms: duration_ms,
            audio_covered_end_ms: valid_samples * 1000 / u64::from(crate::vad::SAMPLE_RATE),
            valid_samples,
            complete: true,
            speech_coverage_ratio,
            probs_u8: vec![0; chunks],
            rms_db_i8: vec![-80; chunks],
        }
    }

    fn seed_pre_ocr_vad_cache(fixture: &PreOcrTestFixture, cfg: &RunConfig, with_timeline: bool) {
        write_vad_segments_cache(&fixture.task_dir, &cfg.vad, &fixture.video, &[]);
        if with_timeline {
            let timeline = silent_vad_timeline(fixture.manifest.video.duration_ms, 0.5);
            let fingerprint = vad_timeline_cache_fingerprint(
                &cfg.vad,
                &fixture.video,
                fixture.manifest.video.duration_ms,
            )
            .unwrap();
            save_cached_vad_timeline(&fixture.task_dir, &fingerprint, &timeline);
        }
    }

    fn negative_visual_feature(frame: &FrameEntry) -> FrameVisualFeatures {
        FrameVisualFeatures {
            frame_id: frame.id,
            start_ms: frame.start_ms,
            end_ms: frame.end_ms,
            box_count: 0,
            max_det_confidence: 0.30,
            max_prob: 0.20,
            max_box_height_ratio: 0.10,
            max_horizontal_coverage: 0.05,
            valid_det_frames: 0,
            frame_count: 1,
        }
    }

    fn box_low_conf_visual_feature(frame: &FrameEntry) -> FrameVisualFeatures {
        FrameVisualFeatures {
            frame_id: frame.id,
            start_ms: frame.start_ms,
            end_ms: frame.end_ms,
            box_count: 1,
            max_det_confidence: 0.50,
            max_prob: 0.60,
            max_box_height_ratio: 0.30,
            max_horizontal_coverage: 0.30,
            valid_det_frames: 1,
            frame_count: 1,
        }
    }

    fn box_passing_visual_feature(frame: &FrameEntry) -> FrameVisualFeatures {
        FrameVisualFeatures {
            frame_id: frame.id,
            start_ms: frame.start_ms,
            end_ms: frame.end_ms,
            box_count: 2,
            max_det_confidence: 0.92,
            max_prob: 0.999,
            max_box_height_ratio: 0.50,
            max_horizontal_coverage: 0.50,
            valid_det_frames: 2,
            frame_count: 2,
        }
    }

    fn seed_pre_ocr_box_features(fixture: &PreOcrTestFixture, features: Vec<FrameVisualFeatures>) {
        let fingerprint = compute_frame_features_fingerprint(
            &fixture.manifest.frames,
            PreOcrRegionScope::Box.as_str(),
            Some(&fixture.manifest.roi),
            None,
        );
        save_cached_frame_features(
            &fixture.task_dir,
            &FrameFeaturesCache::new(fingerprint, features),
        )
        .unwrap();
    }

    fn seed_pre_ocr_box_low_conf_features(fixture: &PreOcrTestFixture, frame_ids: &[u32]) {
        let features = fixture
            .manifest
            .frames
            .iter()
            .filter(|frame| frame_ids.contains(&frame.id))
            .map(box_low_conf_visual_feature)
            .collect();
        seed_pre_ocr_box_features(fixture, features);
    }

    fn seed_pre_ocr_negative_features(
        fixture: &PreOcrTestFixture,
        anchor: bool,
        frame_ids: &[u32],
    ) {
        let anchor_line = if anchor { Some(test_anchor()) } else { None };
        let region_scope = if anchor {
            PreOcrRegionScope::Anchor
        } else {
            PreOcrRegionScope::Box
        };
        let features = fixture
            .manifest
            .frames
            .iter()
            .filter(|frame| frame_ids.contains(&frame.id))
            .map(negative_visual_feature)
            .collect();
        let fingerprint = compute_frame_features_fingerprint(
            &fixture.manifest.frames,
            region_scope.as_str(),
            Some(&fixture.manifest.roi),
            anchor_line.as_ref(),
        );
        save_cached_frame_features(
            &fixture.task_dir,
            &FrameFeaturesCache::new(fingerprint, features),
        )
        .unwrap();
    }

    fn read_pre_ocr_decisions(task_dir: &Path) -> Vec<PreOcrDecisionRecord> {
        std::fs::read_to_string(task_dir.join(PRE_OCR_DECISIONS_FILE))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn stored_result_items(task_dir: &Path) -> Vec<SubtitleItem> {
        let store = TaskStore::open(task_dir).unwrap();
        let (records, _) = store.load_results().unwrap();
        records
            .into_iter()
            .flat_map(|record| record.items)
            .collect()
    }

    async fn spawn_counting_mock_ocr_server() -> (
        std::net::SocketAddr,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_server = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hits_server = hits_server.clone();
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
                    hits_server.fetch_add(1, Ordering::SeqCst);
                    let content = serde_json::json!({
                        "items": [{ "id": 1, "zh": "识别", "en": "ok" }]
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
        (addr, hits, server)
    }

    fn assert_no_pre_ocr_tmp_files(task_dir: &Path) {
        let leftovers: Vec<String> = std::fs::read_dir(task_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件：{leftovers:?}");
    }

    #[tokio::test]
    async fn pre_ocr_observe_sends_all_frames_and_writes_decisions() {
        let fixture = seed_pre_ocr_fixture("observe", 2, 1);
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Observe, true);
        seed_pre_ocr_vad_cache(&fixture, &cfg, true);
        seed_pre_ocr_negative_features(&fixture, true, &[1, 2]);

        let report = run_with(&cfg, PipelineHooks::default()).await.unwrap();
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 2, "Observe 应全量送 OCR");
        assert_eq!(report.batches_run, 2);
        assert_eq!(report.segments_exported, 2);
        let region = &report.regions[0];
        assert_eq!(region.pre_ocr_mode, "observe");
        assert_eq!(region.pre_ocr_filtered, 0);
        assert_eq!(region.pre_ocr_would_filter, 2);

        let decisions = read_pre_ocr_decisions(&fixture.task_dir);
        assert_eq!(decisions.len(), 2);
        assert!(decisions.iter().all(|decision| {
            decision.mode == PreOcrFilterMode::Observe
                && decision.verdict == PreOcrVerdict::WouldFilter
        }));
        assert_no_pre_ocr_tmp_files(&fixture.task_dir);
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_enforce_skips_dual_negative_frame_and_preserves_other_timestamps() {
        let fixture = seed_pre_ocr_fixture("enforce", 3, 1);
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Enforce, true);
        seed_pre_ocr_vad_cache(&fixture, &cfg, true);
        seed_pre_ocr_negative_features(&fixture, true, &[2]);

        let report = run_with(&cfg, PipelineHooks::default()).await.unwrap();
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 2, "仅非跳过帧应请求 VLM");
        assert_eq!(report.batches_total, 2);
        assert_eq!(report.batches_run, 2);
        let region = &report.regions[0];
        assert_eq!(region.pre_ocr_mode, "enforce");
        assert_eq!(region.pre_ocr_filtered, 1);
        assert_eq!(region.pre_ocr_would_filter, 1);

        let mut ids: Vec<u32> = stored_result_items(&fixture.task_dir)
            .into_iter()
            .map(|item| item.id)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 3], "跳过帧不得写入 results.jsonl");

        let decisions = read_pre_ocr_decisions(&fixture.task_dir);
        assert_eq!(decisions.len(), 3);
        let filtered: Vec<u32> = decisions
            .iter()
            .filter(|decision| decision.verdict == PreOcrVerdict::Filter)
            .map(|decision| decision.frame_id)
            .collect();
        assert_eq!(filtered, vec![2]);

        let srt = std::fs::read_to_string(fixture.root.join("out.srt")).unwrap();
        assert!(srt.contains("00:00:01,000 -->"), "{srt}");
        assert!(srt.contains("00:00:03,000 -->"), "{srt}");
        assert!(!srt.contains("00:00:02,000"), "跳过帧不应导出：{srt}");
        assert_eq!(srt.matches("识别").count(), 2, "{srt}");
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_enforce_then_off_resume_only_fills_previously_skipped_frames() {
        let fixture = seed_pre_ocr_fixture("enforce-off", 3, 1);
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let mut cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Enforce, true);
        seed_pre_ocr_vad_cache(&fixture, &cfg, true);
        seed_pre_ocr_negative_features(&fixture, true, &[2]);

        let first = run_with(&cfg, PipelineHooks::default()).await.unwrap();
        assert_eq!(first.batches_run, 2);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(fixture.task_dir.join(PRE_OCR_DECISIONS_FILE).is_file());

        cfg.pre_ocr_filter.mode = PreOcrFilterMode::Off;
        let second = run_with(&cfg, PipelineHooks::default()).await.unwrap();
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 3, "仅应补跑此前被跳过的帧");
        assert_eq!(second.batches_skipped, 2);
        assert_eq!(second.batches_run, 1);
        assert_eq!(second.regions[0].pre_ocr_mode, "off");
        assert_eq!(second.regions[0].pre_ocr_filtered, 0);

        let mut ids: Vec<u32> = stored_result_items(&fixture.task_dir)
            .into_iter()
            .map(|item| item.id)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3]);
        assert!(
            !fixture.task_dir.join(PRE_OCR_DECISIONS_FILE).exists(),
            "Off 模式应清理决策日志"
        );
        let srt = std::fs::read_to_string(fixture.root.join("out.srt")).unwrap();
        for needle in ["00:00:01,000 -->", "00:00:02,000 -->", "00:00:03,000 -->"] {
            assert!(srt.contains(needle), "缺少 {needle}：{srt}");
        }
        assert_eq!(srt.matches("识别").count(), 3, "{srt}");
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_enforce_second_resume_with_empty_queue_skips_all_requests() {
        let fixture = seed_pre_ocr_fixture("enforce-rerun", 3, 1);
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Enforce, true);
        seed_pre_ocr_vad_cache(&fixture, &cfg, true);
        seed_pre_ocr_negative_features(&fixture, true, &[2]);

        let first = run_with(&cfg, PipelineHooks::default()).await.unwrap();
        assert_eq!(first.batches_run, 2);
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        let second = run_with(&cfg, PipelineHooks::default()).await.unwrap();
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 2, "Q 为空时不得再发请求");
        assert_eq!(second.batches_total, 2);
        assert_eq!(second.batches_skipped, 2);
        assert_eq!(second.batches_run, 0);
        assert_eq!(second.regions[0].pre_ocr_filtered, 1);
        let decisions = read_pre_ocr_decisions(&fixture.task_dir);
        assert_eq!(decisions.len(), 1, "仅评估仍未完成的帧");
        assert_eq!(decisions[0].frame_id, 2);
        assert_eq!(decisions[0].verdict, PreOcrVerdict::Filter);

        let srt = std::fs::read_to_string(fixture.root.join("out.srt")).unwrap();
        assert!(srt.contains("00:00:01,000 -->"), "{srt}");
        assert!(!srt.contains("00:00:02,000"), "{srt}");
        assert!(srt.contains("00:00:03,000 -->"), "{srt}");
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_enforce_all_filtered_skips_client_and_exports_empty_srt() {
        let fixture = seed_pre_ocr_fixture("all-filtered", 2, 1);
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Enforce, true);
        seed_pre_ocr_vad_cache(&fixture, &cfg, true);
        seed_pre_ocr_negative_features(&fixture, true, &[1, 2]);
        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
        });

        let report = run_with(&cfg, hooks).await.unwrap();
        server.abort();

        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "全跳过时不得构造客户端发请求"
        );
        assert_eq!(report.batches_total, 0);
        assert_eq!(report.batches_skipped, 0);
        assert_eq!(report.batches_run, 0);
        assert_eq!(report.segments_exported, 0);
        assert_eq!(report.regions[0].pre_ocr_filtered, 2);
        assert!(fixture.root.join("out.srt").is_file(), "全跳过应正常导出");
        let captured = events.lock().unwrap();
        assert!(!captured.is_empty());
        assert!(
            captured
                .iter()
                .all(|ev| ev.batches_done <= ev.batches_total),
            "进度不得出现 done > total"
        );
        assert!(captured.iter().any(|ev| {
            ev.message
                .as_deref()
                .is_some_and(|message| message.starts_with("ocr 完成："))
                && ev.batches_done == ev.batches_total
        }));
        let decisions = read_pre_ocr_decisions(&fixture.task_dir);
        assert_eq!(decisions.len(), 2);
        assert!(decisions
            .iter()
            .all(|decision| decision.verdict == PreOcrVerdict::Filter));
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_enforce_box_region_is_fully_exempt() {
        let fixture = seed_pre_ocr_fixture("box-exempt", 2, 1);
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Enforce, false);
        seed_pre_ocr_vad_cache(&fixture, &cfg, true);
        seed_pre_ocr_negative_features(&fixture, false, &[1, 2]);

        let report = run_with(&cfg, PipelineHooks::default()).await.unwrap();
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 2, "Box 区域应全量放行");
        assert_eq!(report.segments_exported, 2);
        let region = &report.regions[0];
        assert_eq!(region.pre_ocr_mode, "enforce");
        assert_eq!(region.pre_ocr_filtered, 0);
        assert_eq!(region.pre_ocr_would_filter, 0);
        assert_eq!(region.pre_ocr_visual_rescued, 0);
        assert_eq!(region.pre_ocr_weak_speech_rescued, 0);
        let decisions = read_pre_ocr_decisions(&fixture.task_dir);
        assert_eq!(decisions.len(), 2);
        assert!(decisions.iter().all(|decision| {
            decision.verdict == PreOcrVerdict::Pass
                && decision.reason == crate::pre_ocr_filter::PreOcrReason::BoxRegionExempt
        }));
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_enforce_box_visual_gate_conservative_filters_low_conf_without_vad() {
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        for (tag, vad_enabled, speech_timeline) in [
            ("box-gate-vad-off", false, false),
            ("box-gate-speech", true, true),
        ] {
            let fixture = seed_pre_ocr_fixture(tag, 3, 1);
            let mut cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Enforce, false);
            cfg.vad.enabled = vad_enabled;
            cfg.pre_ocr_filter.box_visual_gate = crate::config::BoxVisualGateProfile::Conservative;
            if speech_timeline {
                write_vad_segments_cache(&fixture.task_dir, &cfg.vad, &fixture.video, &[]);
                let mut timeline = silent_vad_timeline(fixture.manifest.video.duration_ms, 0.5);
                timeline.probs_u8.fill(255);
                let fingerprint = vad_timeline_cache_fingerprint(
                    &cfg.vad,
                    &fixture.video,
                    fixture.manifest.video.duration_ms,
                )
                .unwrap();
                save_cached_vad_timeline(&fixture.task_dir, &fingerprint, &timeline);
            }
            seed_pre_ocr_box_low_conf_features(&fixture, &[1, 3]);
            let hits_before = hits.load(Ordering::SeqCst);

            let report = run_with(&cfg, PipelineHooks::default()).await.unwrap();

            assert_eq!(
                hits.load(Ordering::SeqCst) - hits_before,
                1,
                "{tag}: 仅未拦截帧进入 OCR 队列"
            );
            assert_eq!(report.frames_kept, 3, "{tag}");
            assert_eq!(report.segments_exported, 1, "{tag}");
            assert_eq!(report.batches_total, 1, "{tag}");
            assert_eq!(report.batches_run, 1, "{tag}");
            let region = &report.regions[0];
            assert_eq!(region.kind, RegionKind::Box, "{tag}");
            assert_eq!(region.pre_ocr_mode, "enforce", "{tag}");
            assert_eq!(region.pre_ocr_filtered, 2, "{tag}");
            assert_eq!(region.pre_ocr_would_filter, 2, "{tag}");
            assert_eq!(region.pre_ocr_visual_rescued, 0, "{tag}");
            assert_eq!(region.cloud_keyframes, 1, "{tag}");
            assert_eq!(region.cloud_batches, 1, "{tag}");

            let decisions = read_pre_ocr_decisions(&fixture.task_dir);
            assert_eq!(decisions.len(), 3, "{tag}");
            for decision in &decisions {
                assert_eq!(decision.region_scope, PreOcrRegionScope::Box, "{tag}");
                assert!(
                    decision.audio_observation == PreOcrAudioObservation::default(),
                    "{tag}: Box 帧不得携带音频观测"
                );
                assert_eq!(
                    decision.audio_evidence,
                    crate::pre_ocr_filter::AudioEvidence::Unknown,
                    "{tag}"
                );
                if decision.frame_id == 2 {
                    assert_eq!(decision.verdict, PreOcrVerdict::Pass, "{tag}");
                    assert_eq!(
                        decision.reason,
                        crate::pre_ocr_filter::PreOcrReason::BoxVisualUnknown,
                        "{tag}"
                    );
                } else {
                    assert_eq!(decision.verdict, PreOcrVerdict::Filter, "{tag}");
                    assert_eq!(
                        decision.reason,
                        crate::pre_ocr_filter::PreOcrReason::BoxLowDetConf,
                        "{tag}"
                    );
                }
            }
            let _ = std::fs::remove_dir_all(&fixture.root);
        }
        server.abort();
    }

    #[tokio::test]
    async fn pre_ocr_box_visual_report_counts_single_region() {
        let fixture = seed_pre_ocr_fixture("box-visual-single-report", 3, 1);
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let mut cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Enforce, false);
        cfg.vad.enabled = false;
        cfg.pre_ocr_filter.box_visual_gate = crate::config::BoxVisualGateProfile::Conservative;
        let features = fixture
            .manifest
            .frames
            .iter()
            .filter_map(|frame| match frame.id {
                1 => Some(box_passing_visual_feature(frame)),
                3 => Some(box_low_conf_visual_feature(frame)),
                _ => None,
            })
            .collect();
        seed_pre_ocr_box_features(&fixture, features);

        let report = run_with(&cfg, PipelineHooks::default()).await.unwrap();
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 2, "2 帧进入 OCR 队列");
        assert_eq!(report.frames_kept, 3);
        assert_eq!(report.batches_total, 2);
        assert_eq!(report.batches_run, 2);
        let region = &report.regions[0];
        assert_eq!(region.kind, RegionKind::Box);
        assert_eq!(region.pre_ocr_box_visual_passed, 1);
        assert_eq!(region.pre_ocr_box_visual_unknown, 1);
        assert_eq!(region.pre_ocr_filtered, 1);
        assert_eq!(region.pre_ocr_would_filter, 1);
        assert_eq!(region.pre_ocr_visual_rescued, 0);
        assert_eq!(region.cloud_keyframes, 2);

        let decisions = read_pre_ocr_decisions(&fixture.task_dir);
        assert_eq!(decisions.len(), 3);
        let frame1 = decisions.iter().find(|d| d.frame_id == 1).unwrap();
        assert_eq!(frame1.verdict, PreOcrVerdict::Pass);
        assert_eq!(
            frame1.reason,
            crate::pre_ocr_filter::PreOcrReason::BoxVisualPassed
        );
        let frame2 = decisions.iter().find(|d| d.frame_id == 2).unwrap();
        assert_eq!(frame2.verdict, PreOcrVerdict::Pass);
        assert_eq!(
            frame2.reason,
            crate::pre_ocr_filter::PreOcrReason::BoxVisualUnknown
        );
        let frame3 = decisions.iter().find(|d| d.frame_id == 3).unwrap();
        assert_eq!(frame3.verdict, PreOcrVerdict::Filter);
        assert_eq!(
            frame3.reason,
            crate::pre_ocr_filter::PreOcrReason::BoxLowDetConf
        );
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_box_visual_report_counts_multi_region_observe() {
        let fixture = seed_pre_ocr_fixture("box-visual-multi-report", 3, 1);
        let secondary_dir = fixture.task_dir.join("secondary");
        std::fs::create_dir_all(secondary_dir.join("frames")).unwrap();
        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let anchor_rel = PathBuf::from("frames/000001.jpg");
        img.save(secondary_dir.join(&anchor_rel)).unwrap();
        let anchor_roi = Roi::new(0.1, 0.05, 0.8, 0.1);
        let anchor_manifest = Manifest::new(
            fixture.manifest.video.clone(),
            anchor_roi,
            OcrMode::Bilingual,
            fixture.manifest.fps,
            DedupMode::Iou,
            fixture.manifest.stitch_width,
            1,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 1400,
                image: anchor_rel,
                source: None,
            }],
        );
        TaskStore::open(&secondary_dir)
            .unwrap()
            .save_manifest(&anchor_manifest)
            .unwrap();

        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let anchor_line = test_anchor();
        let mut cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Observe, true);
        cfg.pre_ocr_filter.box_visual_gate = crate::config::BoxVisualGateProfile::Conservative;
        cfg.regions = vec![
            crate::types::SubtitleRegionConfig {
                slot: 1,
                roi: fixture.manifest.roi,
                mode: Some(OcrMode::Bilingual),
                alignment: SubtitleAlignment::An2,
                wrap: Default::default(),
                anchor: None,
                style_rule: None,
                role: RegionRole::General,
                name: None,
            },
            crate::types::SubtitleRegionConfig {
                slot: 2,
                roi: anchor_roi,
                mode: Some(OcrMode::Bilingual),
                alignment: SubtitleAlignment::An2,
                wrap: Default::default(),
                anchor: Some(anchor_line),
                style_rule: None,
                role: RegionRole::General,
                name: None,
            },
        ];
        seed_pre_ocr_vad_cache(&fixture, &cfg, true);
        let features = fixture
            .manifest
            .frames
            .iter()
            .filter_map(|frame| match frame.id {
                1 => Some(box_passing_visual_feature(frame)),
                3 => Some(box_low_conf_visual_feature(frame)),
                _ => None,
            })
            .collect();
        seed_pre_ocr_box_features(&fixture, features);

        let report = run_with(&cfg, PipelineHooks::default()).await.unwrap();
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 4, "Box 3 帧 + Anchor 1 帧");
        let box_row = report
            .regions
            .iter()
            .find(|row| row.slot == 1)
            .expect("应有 Box 区域报告");
        let anchor_row = report
            .regions
            .iter()
            .find(|row| row.slot == 2)
            .expect("应有 Anchor 区域报告");
        assert_eq!(box_row.kind, RegionKind::Box);
        assert_eq!(anchor_row.kind, RegionKind::Anchor);
        assert_eq!(box_row.pre_ocr_box_visual_passed, 1);
        assert_eq!(box_row.pre_ocr_box_visual_unknown, 1);
        assert_eq!(box_row.pre_ocr_filtered, 0);
        assert_eq!(box_row.pre_ocr_would_filter, 1);
        assert_eq!(box_row.pre_ocr_visual_rescued, 0);
        assert_eq!(box_row.cloud_keyframes, 3);
        assert_eq!(box_row.cloud_batches, 3);
        assert_eq!(anchor_row.pre_ocr_box_visual_passed, 0);
        assert_eq!(anchor_row.pre_ocr_box_visual_unknown, 0);
        assert_eq!(anchor_row.pre_ocr_filtered, 0);
        assert_eq!(anchor_row.cloud_keyframes, 1);
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_enforce_degrades_when_legacy_timeline_or_features_cache_missing() {
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;

        let timeline_missing = seed_pre_ocr_fixture("missing-timeline", 2, 1);
        let cfg_timeline =
            pre_ocr_test_cfg(&timeline_missing, addr, PreOcrFilterMode::Enforce, true);
        seed_pre_ocr_vad_cache(&timeline_missing, &cfg_timeline, false);
        seed_pre_ocr_negative_features(&timeline_missing, true, &[1, 2]);
        let report_timeline = run_with(&cfg_timeline, PipelineHooks::default())
            .await
            .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(report_timeline.segments_exported, 2);
        assert_eq!(report_timeline.regions[0].pre_ocr_filtered, 0);
        let decisions = read_pre_ocr_decisions(&timeline_missing.task_dir);
        assert_eq!(decisions.len(), 2);
        assert!(decisions.iter().all(|decision| {
            decision.verdict == PreOcrVerdict::Pass
                && decision.reason == crate::pre_ocr_filter::PreOcrReason::AudioTimelineUnavailable
        }));
        let _ = std::fs::remove_dir_all(&timeline_missing.root);

        let features_missing = seed_pre_ocr_fixture("missing-features", 2, 1);
        let cfg_features =
            pre_ocr_test_cfg(&features_missing, addr, PreOcrFilterMode::Enforce, true);
        seed_pre_ocr_vad_cache(&features_missing, &cfg_features, true);
        let report_features = run_with(&cfg_features, PipelineHooks::default())
            .await
            .unwrap();
        server.abort();
        assert_eq!(hits.load(Ordering::SeqCst), 4);
        assert_eq!(report_features.segments_exported, 2);
        assert_eq!(report_features.regions[0].pre_ocr_filtered, 0);
        let decisions = read_pre_ocr_decisions(&features_missing.task_dir);
        assert_eq!(decisions.len(), 2);
        assert!(decisions.iter().all(|decision| {
            decision.verdict == PreOcrVerdict::Pass
                && decision.reason == crate::pre_ocr_filter::PreOcrReason::VisualUnknown
        }));
        let _ = std::fs::remove_dir_all(&features_missing.root);
    }

    #[tokio::test]
    async fn pre_ocr_real_empty_ocr_frame_counts_as_completed_and_is_not_rerun() {
        let fixture = seed_pre_ocr_fixture("empty-ocr", 2, 1);
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Enforce, true);
        seed_pre_ocr_vad_cache(&fixture, &cfg, true);
        let store = TaskStore::open(&fixture.task_dir).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: String::new(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let report = run_with(&cfg, PipelineHooks::default()).await.unwrap();
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 1, "真实空 OCR 帧不应重跑");
        assert_eq!(report.batches_total, 2);
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(report.batches_run, 1);
        let decisions = read_pre_ocr_decisions(&fixture.task_dir);
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].frame_id, 2, "已完成帧不参与前置评估");

        let items = stored_result_items(&fixture.task_dir);
        assert!(
            items
                .iter()
                .any(|item| item.id == 1 && item.zh.is_empty() && item.en.is_empty()),
            "真实空识别记录应保留：{items:?}"
        );
        assert!(items.iter().any(|item| item.id == 2 && item.zh == "识别"));
        let srt = std::fs::read_to_string(fixture.root.join("out.srt")).unwrap();
        assert!(!srt.contains("00:00:01,000"), "{srt}");
        assert!(srt.contains("00:00:02,000 -->"), "{srt}");
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    async fn spawn_status_mock_ocr_server(
        status: u16,
        reason: &'static str,
    ) -> (
        std::net::SocketAddr,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_server = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hits_server = hits_server.clone();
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
                        .find_map(|line| {
                            line.to_ascii_lowercase()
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
                    hits_server.fetch_add(1, Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (addr, hits, server)
    }

    fn seed_single_frame_record(task_dir: &Path, batch_index: u32, zh: &str) -> BatchRecord {
        let record = BatchRecord {
            batch_index,
            first_id: 1,
            last_id: 1,
            mode: OcrMode::Bilingual,
            attempts: 1,
            items: vec![SubtitleItem {
                id: 1,
                zh: zh.into(),
                en: String::new(),
            }],
        };
        TaskStore::open(task_dir)
            .unwrap()
            .append_result(&record)
            .unwrap();
        record
    }

    #[tokio::test]
    async fn pre_ocr_batch_index_boundary_rejects_exhausted_history() {
        let fixture = seed_pre_ocr_fixture("batch-index-max", 2, 1);
        seed_single_frame_record(&fixture.task_dir, u32::MAX, "旧完成");
        let results_path = fixture.task_dir.join(crate::RESULTS_FILE);
        let before = std::fs::read(&results_path).unwrap();
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let mut cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Off, false);
        cfg.vad.enabled = false;

        let result = run_with(&cfg, PipelineHooks::default()).await;
        server.abort();

        let err = match result {
            Ok(_) => panic!("历史最大 batch_index=u32::MAX 且 Q 非空时必须拒绝运行"),
            Err(err) => err,
        };
        assert!(matches!(&err, OcrError::Store(_)), "{err:?}");
        assert!(err.to_string().contains("batch_index"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "编号耗尽时不得请求 VLM");
        assert_eq!(
            std::fs::read(&results_path).unwrap(),
            before,
            "编号耗尽时不得追加 results.jsonl"
        );
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_batch_index_boundary_exhausted_history_preserves_decision_log() {
        for mode in [PreOcrFilterMode::Off, PreOcrFilterMode::Observe] {
            let fixture = seed_pre_ocr_fixture("batch-index-preserve-decisions", 2, 1);
            seed_single_frame_record(&fixture.task_dir, u32::MAX, "旧完成");
            let results_path = fixture.task_dir.join(crate::RESULTS_FILE);
            let decisions_path = fixture.task_dir.join(PRE_OCR_DECISIONS_FILE);
            let preset = b"{\"frame_id\":7,\"verdict\":\"filter\"}\n";
            std::fs::write(&decisions_path, preset).unwrap();
            let before_results = std::fs::read(&results_path).unwrap();
            let before_decisions = std::fs::read(&decisions_path).unwrap();
            let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
            let mut cfg = pre_ocr_test_cfg(&fixture, addr, mode, false);
            cfg.vad.enabled = false;

            let result = run_with(&cfg, PipelineHooks::default()).await;
            server.abort();

            let err = match result {
                Ok(_) => panic!(
                    "{}: 历史最大 batch_index=u32::MAX 且 Q 非空时必须拒绝运行",
                    mode.as_str()
                ),
                Err(err) => err,
            };
            assert!(matches!(&err, OcrError::Store(_)), "{mode:?}: {err:?}");
            assert!(err.to_string().contains("batch_index"), "{mode:?}: {err}");
            assert_eq!(
                hits.load(Ordering::SeqCst),
                0,
                "{}: 编号耗尽时不得请求 VLM",
                mode.as_str()
            );
            assert_eq!(
                std::fs::read(&results_path).unwrap(),
                before_results,
                "{}: 编号耗尽时不得改写 results.jsonl",
                mode.as_str()
            );
            assert_eq!(
                std::fs::read(&decisions_path).unwrap(),
                before_decisions,
                "{}: 编号耗尽时不得改写 pre_ocr_decisions.jsonl",
                mode.as_str()
            );
            let _ = std::fs::remove_dir_all(&fixture.root);
        }
    }

    #[tokio::test]
    async fn pre_ocr_batch_index_boundary_rejects_two_batch_overflow() {
        let fixture = seed_pre_ocr_fixture("batch-index-two-overflow", 3, 1);
        seed_single_frame_record(&fixture.task_dir, u32::MAX - 1, "旧完成");
        let results_path = fixture.task_dir.join(crate::RESULTS_FILE);
        let before = std::fs::read(&results_path).unwrap();
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let mut cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Off, false);
        cfg.vad.enabled = false;

        let result = run_with(&cfg, PipelineHooks::default()).await;
        server.abort();

        let err = match result {
            Ok(_) => panic!("历史最大 batch_index=u32::MAX-1 且 Q=2 批时必须拒绝运行"),
            Err(err) => err,
        };
        assert!(matches!(&err, OcrError::Store(_)), "{err:?}");
        assert!(err.to_string().contains("batch_index"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "编号区间越界时不得请求 VLM");
        assert_eq!(
            std::fs::read(&results_path).unwrap(),
            before,
            "编号区间越界时不得追加 results.jsonl"
        );
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_batch_index_boundary_single_slot_failure_is_observable() {
        let fixture = seed_pre_ocr_fixture("batch-index-max-fail", 2, 1);
        seed_single_frame_record(&fixture.task_dir, u32::MAX - 1, "旧完成");
        let results_path = fixture.task_dir.join(crate::RESULTS_FILE);
        let before = std::fs::read(&results_path).unwrap();
        let (addr, hits, server) = spawn_status_mock_ocr_server(401, "Unauthorized").await;
        let mut cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Off, false);
        cfg.vad.enabled = false;
        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
        });

        let report = run_with(&cfg, hooks)
            .await
            .expect("Q 仅 1 批时请求失败应走普通批次失败路径而非 panic");
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(report.batch_errors, 1);
        assert_eq!(report.failed_batch_indices, vec![u32::MAX as usize]);
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(report.batches_run, 0);
        assert_eq!(std::fs::read(&results_path).unwrap(), before);
        let captured = events.lock().unwrap();
        let failure = captured
            .iter()
            .find(|ev| ev.batch_failed)
            .expect("应上报失败进度事件");
        assert_eq!(failure.batch_index, Some(u32::MAX));
        let message = failure.message.as_deref().unwrap_or("");
        let expected_display = (u64::from(u32::MAX) + 1).to_string();
        assert!(
            message.contains(&expected_display),
            "失败日志序号不得溢出/回绕：{message}"
        );
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_classic_record_compat_restores_unordered_classic_items() {
        let fixture = seed_pre_ocr_fixture("classic-unordered", 2, 2);
        let store = TaskStore::open(&fixture.task_dir).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 2,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 2,
                        zh: "第二帧".into(),
                        en: "second".into(),
                    },
                    SubtitleItem {
                        id: 1,
                        zh: "第一帧".into(),
                        en: "first".into(),
                    },
                ],
            })
            .unwrap();
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let mut cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Off, false);
        cfg.vad.enabled = false;

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("乱序 items 的经典整批记录应恢复");
        server.abort();

        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "经典记录恢复后不得再请求 VLM"
        );
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(report.batches_run, 0);
        let srt = std::fs::read_to_string(fixture.root.join("out.srt")).unwrap();
        let first = srt.find("第一帧").expect("应恢复第一帧字幕");
        let second = srt.find("第二帧").expect("应恢复第二帧字幕");
        assert!(first < second, "字幕应按时间轴映射：{srt}");
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    fn pre_ocr_classic_compat_manifest(frames: Vec<FrameEntry>, batch_size: u32) -> Manifest {
        Manifest::new(
            VideoMeta {
                path: PathBuf::from("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 5000,
                fps: 2.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            batch_size,
            frames,
        )
    }

    fn pre_ocr_classic_compat_record(ids: &[u32]) -> BatchRecord {
        BatchRecord {
            batch_index: 5,
            first_id: *ids.first().unwrap(),
            last_id: *ids.last().unwrap(),
            mode: OcrMode::Bilingual,
            attempts: 1,
            items: ids
                .iter()
                .map(|&id| SubtitleItem {
                    id,
                    zh: format!("帧{id}"),
                    en: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn pre_ocr_classic_record_compat_rejects_unordered_nonclassic_subset() {
        let frames: Vec<FrameEntry> = (1..=4).map(frame).collect();
        let manifest = pre_ocr_classic_compat_manifest(frames, 4);
        let record = pre_ocr_classic_compat_record(&[1, 3, 2, 4]);
        assert!(!record_in_manifest(
            &record,
            &manifest.frames,
            4,
            OcrMode::Bilingual
        ));
        let frame_positions: HashMap<u32, usize> = manifest
            .frames
            .iter()
            .enumerate()
            .map(|(position, entry)| (entry.id, position))
            .collect();
        assert!(!record_frames_valid_in_manifest(
            &record,
            &frame_positions,
            OcrMode::Bilingual
        ));
        let state = recover_frame_resume_state(
            &manifest.frames,
            4,
            OcrMode::Bilingual,
            std::slice::from_ref(&record),
        );
        assert!(
            state.completed_items.is_empty(),
            "中间条目逆序的非经典子集不得恢复任何完成帧"
        );
        assert_eq!(count_resumable_batches(&manifest, &[record]), 0);
    }

    #[test]
    fn pre_ocr_classic_record_compat_restores_ordered_nonclassic_subset() {
        let frames: Vec<FrameEntry> = (1..=4).map(frame).collect();
        let manifest = pre_ocr_classic_compat_manifest(frames, 4);
        let record = pre_ocr_classic_compat_record(&[1, 3, 4]);
        assert!(!record_in_manifest(
            &record,
            &manifest.frames,
            4,
            OcrMode::Bilingual
        ));
        let frame_positions: HashMap<u32, usize> = manifest
            .frames
            .iter()
            .enumerate()
            .map(|(position, entry)| (entry.id, position))
            .collect();
        assert!(record_frames_valid_in_manifest(
            &record,
            &frame_positions,
            OcrMode::Bilingual
        ));
        let state = recover_frame_resume_state(
            &manifest.frames,
            4,
            OcrMode::Bilingual,
            std::slice::from_ref(&record),
        );
        let restored: Vec<u32> = state.completed_items.keys().copied().collect();
        assert_eq!(restored, vec![1, 3, 4]);
        assert_eq!(count_resumable_batches(&manifest, &[record]), 1);
    }

    #[tokio::test]
    async fn pre_ocr_resume_progress_failed_override_clears_skipped_count() {
        let fixture = seed_pre_ocr_fixture("resume-progress-fail", 1, 1);
        seed_single_frame_record(&fixture.task_dir, 5, "旧成功");
        seed_single_frame_record(&fixture.task_dir, 6, OCR_FAILED_MARKER);
        let (before_records, _) = TaskStore::open(&fixture.task_dir)
            .unwrap()
            .load_results()
            .unwrap();
        assert_eq!(
            count_resumable_batches(&fixture.manifest, &before_records),
            0,
            "最终生效完成帧为空时公开统计不得计入已完成批"
        );
        assert_eq!(count_valid_batches(&fixture.manifest, &before_records), 0);
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let mut cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Off, false);
        cfg.vad.enabled = false;

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("失败覆盖后帧 1 应重新识别");
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 1, "帧 1 应仅补跑一次");
        assert_eq!(
            report.batches_skipped, 0,
            "完成帧被失败记录覆盖后不得计入已完成批"
        );
        assert_eq!(report.batches_run, 1);
        assert_eq!(report.batches_total, 1);
        let records = TaskStore::open(&fixture.task_dir)
            .unwrap()
            .load_results()
            .unwrap()
            .0;
        assert_eq!(count_resumable_batches(&fixture.manifest, &records), 1);
        assert_eq!(count_valid_batches(&fixture.manifest, &records), 1);
        assert_eq!(records.last().unwrap().batch_index, 7);
        assert!(records
            .last()
            .unwrap()
            .items
            .iter()
            .any(|item| item.id == 1 && item.zh == "识别"));
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_resume_progress_sparse_batch_index_uses_actual_done() {
        let fixture = seed_pre_ocr_fixture("resume-progress-sparse", 2, 1);
        seed_single_frame_record(&fixture.task_dir, 40, "第一帧");
        let (before_records, _) = TaskStore::open(&fixture.task_dir)
            .unwrap()
            .load_results()
            .unwrap();
        assert_eq!(
            count_resumable_batches(&fixture.manifest, &before_records),
            1,
            "核心公开统计应识别编号 40 的合法非经典子集记录"
        );
        assert_eq!(
            count_valid_batches(&fixture.manifest, &before_records),
            1,
            "兼容入口 count_valid_batches 应识别编号 40 的合法非经典子集记录"
        );
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let mut cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Off, false);
        cfg.vad.enabled = false;
        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
        });

        let report = run_with(&cfg, hooks)
            .await
            .expect("编号 40 的合法子集记录应正常续跑");
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(report.batches_total, 2);
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(report.batches_run, 1);
        let records = TaskStore::open(&fixture.task_dir)
            .unwrap()
            .load_results()
            .unwrap()
            .0;
        assert_eq!(
            records.last().unwrap().batch_index,
            41,
            "新落盘编号应从历史最大 40 递增为 41"
        );
        assert_eq!(count_resumable_batches(&fixture.manifest, &records), 2);
        assert_eq!(count_valid_batches(&fixture.manifest, &records), 2);
        let captured = events.lock().unwrap();
        let completion = captured
            .iter()
            .find(|ev| {
                ev.stage == PipelineStage::Recognize
                    && ev
                        .message
                        .as_deref()
                        .is_some_and(|message| message.starts_with("ocr 批次 "))
            })
            .expect("应有单批完成进度事件");
        let message = completion.message.as_deref().unwrap_or("");
        assert!(
            message.contains("2/2"),
            "完成进度应为实际完成批数 2/2：{message}"
        );
        assert!(
            !message.contains("42/2"),
            "不得把持久化 batch_index 当进度分子：{message}"
        );
        assert_eq!(completion.batches_done, 2);
        assert_eq!(completion.batches_total, 2);
        assert!(
            captured
                .iter()
                .filter_map(|ev| ev.message.as_deref())
                .all(|message| !message.contains("42/2")),
            "所有进度文案均不得出现 42/2"
        );
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_cloud_keyframes_single_anchor_all_filtered_is_zero() {
        let fixture = seed_pre_ocr_fixture("cloud-keyframes-single", 2, 1);
        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Enforce, true);
        seed_pre_ocr_vad_cache(&fixture, &cfg, true);
        seed_pre_ocr_negative_features(&fixture, true, &[1, 2]);

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("Enforce 全拦截应正常导出空 SRT");
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 0, "全拦截时不得请求 VLM");
        assert_eq!(report.frames_kept, 2);
        let region = &report.regions[0];
        assert_eq!(region.pre_ocr_filtered, 2);
        assert_eq!(region.cloud_keyframes, 0);
        assert_eq!(region.cloud_batches, 0);
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    #[tokio::test]
    async fn pre_ocr_cloud_keyframes_multi_region_excludes_filtered_frames() {
        let fixture = seed_pre_ocr_fixture("cloud-keyframes-multi", 2, 1);
        let secondary_dir = fixture.task_dir.join("secondary");
        std::fs::create_dir_all(secondary_dir.join("frames")).unwrap();
        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let mut anchor_frames = Vec::new();
        for id in 1..=3u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            img.save(secondary_dir.join(&rel)).unwrap();
            let start_ms = u64::from(id) * 1000;
            anchor_frames.push(FrameEntry {
                id,
                start_ms,
                end_ms: start_ms + 400,
                image: rel,
                source: None,
            });
        }
        let anchor_roi = Roi::new(0.1, 0.05, 0.8, 0.1);
        let secondary_manifest = Manifest::new(
            fixture.manifest.video.clone(),
            anchor_roi,
            OcrMode::Bilingual,
            fixture.manifest.fps,
            DedupMode::Iou,
            fixture.manifest.stitch_width,
            1,
            anchor_frames,
        );
        let secondary_store = TaskStore::open(&secondary_dir).unwrap();
        secondary_store.save_manifest(&secondary_manifest).unwrap();
        secondary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "锚点已完成".into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        let anchor_line = test_anchor();
        let features: Vec<FrameVisualFeatures> = secondary_manifest
            .frames
            .iter()
            .filter(|entry| entry.id == 3)
            .map(negative_visual_feature)
            .collect();
        let fingerprint = compute_frame_features_fingerprint(
            &secondary_manifest.frames,
            PreOcrRegionScope::Anchor.as_str(),
            Some(&secondary_manifest.roi),
            Some(&anchor_line),
        );
        save_cached_frame_features(
            &secondary_dir,
            &FrameFeaturesCache::new(fingerprint, features),
        )
        .unwrap();

        let (addr, hits, server) = spawn_counting_mock_ocr_server().await;
        let mut cfg = pre_ocr_test_cfg(&fixture, addr, PreOcrFilterMode::Enforce, true);
        cfg.regions = vec![
            crate::types::SubtitleRegionConfig {
                slot: 1,
                roi: fixture.manifest.roi,
                mode: Some(OcrMode::Bilingual),
                alignment: SubtitleAlignment::An2,
                wrap: Default::default(),
                anchor: None,
                style_rule: None,
                role: RegionRole::General,
                name: None,
            },
            crate::types::SubtitleRegionConfig {
                slot: 2,
                roi: anchor_roi,
                mode: Some(OcrMode::Bilingual),
                alignment: SubtitleAlignment::An2,
                wrap: Default::default(),
                anchor: Some(anchor_line),
                style_rule: None,
                role: RegionRole::General,
                name: None,
            },
        ];
        seed_pre_ocr_vad_cache(&fixture, &cfg, true);

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("多区域续跑应成功");
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 3);
        let box_row = report
            .regions
            .iter()
            .find(|row| row.slot == 1)
            .expect("应有 Box 区域报告");
        let anchor_row = report
            .regions
            .iter()
            .find(|row| row.slot == 2)
            .expect("应有 Anchor 区域报告");
        assert_eq!(box_row.kind, RegionKind::Box);
        assert_eq!(anchor_row.kind, RegionKind::Anchor);
        assert_eq!(box_row.cloud_keyframes, 2);
        assert_eq!(box_row.pre_ocr_filtered, 0);
        assert_eq!(anchor_row.cloud_keyframes, 2);
        assert_eq!(anchor_row.pre_ocr_filtered, 1);
        let _ = std::fs::remove_dir_all(&fixture.root);
    }

    fn style_test_region(
        slot: u8,
        roi: Roi,
        alignment: SubtitleAlignment,
        style_rule: Option<&str>,
    ) -> crate::types::SubtitleRegionConfig {
        crate::types::SubtitleRegionConfig {
            slot,
            roi,
            mode: None,
            alignment,
            wrap: Default::default(),
            anchor: None,
            style_rule: style_rule.map(str::to_string),
            role: RegionRole::General,
            name: None,
        }
    }

    fn style_test_video_meta(path: PathBuf) -> VideoMeta {
        VideoMeta {
            path,
            width: 16,
            height: 16,
            duration_ms: 3000,
            fps: 25.0,
            bit_depth: None,
            codec: None,
            pix_fmt: None,
            subtitle_streams: Vec::new(),
            container: None,
            audio_codec: None,
        }
    }

    fn seed_style_resume_dual_task(
        tag: &str,
        primary_rule: Option<&str>,
        secondary_rule: Option<&str>,
        with_secondary_manifest: bool,
    ) -> (PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ocr-style-resume-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let task_dir = root.join("task");
        let secondary_dir = task_dir.join("secondary");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        std::fs::create_dir_all(secondary_dir.join("frames")).unwrap();
        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        img.save(task_dir.join("frames/000001.jpg")).unwrap();
        img.save(secondary_dir.join("frames/000001.jpg")).unwrap();
        let primary_roi = Roi::new(0.0, 0.0, 1.0, 1.0);
        let secondary_roi = Roi::new(0.0, 0.0, 1.0, 1.0);
        let video_meta = style_test_video_meta(root.join("dummy.mp4"));
        let frame_entry = || FrameEntry {
            id: 1,
            start_ms: 1000,
            end_ms: 2000,
            image: PathBuf::from("frames/000001.jpg"),
            source: None,
        };
        let primary_manifest = Manifest::new(
            video_meta.clone(),
            primary_roi,
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![frame_entry()],
        )
        .with_dual_roi(
            SubtitleAlignment::An2,
            Some(secondary_roi),
            SubtitleAlignment::An8,
        )
        .with_regions(vec![
            style_test_region(1, primary_roi, SubtitleAlignment::An2, primary_rule),
            style_test_region(2, secondary_roi, SubtitleAlignment::An8, secondary_rule),
        ])
        .with_effective_style_rule(primary_rule.map(str::to_string));
        let primary_store = TaskStore::open(&task_dir).unwrap();
        primary_store.save_manifest(&primary_manifest).unwrap();
        primary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "主旧".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let secondary_manifest = Manifest::new(
            video_meta,
            secondary_roi,
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![frame_entry()],
        )
        .with_effective_style_rule(secondary_rule.map(str::to_string));
        let secondary_store = TaskStore::open(&secondary_dir).unwrap();
        if with_secondary_manifest {
            secondary_store.save_manifest(&secondary_manifest).unwrap();
            secondary_store
                .append_result(&BatchRecord {
                    batch_index: 0,
                    first_id: 1,
                    last_id: 1,
                    mode: OcrMode::Zh,
                    attempts: 1,
                    items: vec![SubtitleItem {
                        id: 1,
                        zh: "副旧".into(),
                        en: String::new(),
                    }],
                })
                .unwrap();
        }
        (root, task_dir)
    }

    fn add_pending_primary_batch(task_dir: &Path) {
        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let rel = PathBuf::from("frames/000002.jpg");
        img.save(task_dir.join(&rel)).unwrap();
        let store = TaskStore::open(task_dir).unwrap();
        let mut manifest = store.load_manifest().unwrap();
        manifest.frames.push(FrameEntry {
            id: 2,
            start_ms: 2000,
            end_ms: 3000,
            image: rel,
            source: None,
        });
        store.save_manifest(&manifest).unwrap();
    }

    fn style_resume_cfg(task_dir: &Path, output: &Path, addr: std::net::SocketAddr) -> RunConfig {
        RunConfig {
            resume_dir: Some(task_dir.to_path_buf()),
            output: Some(output.to_path_buf()),
            export: ExportMode::Zh,
            fps: 2.0,
            min_duration_ms: 0,
            min_gap_ms: 0,
            text_det_dedup: false,
            pixel_diff_thresh: 0,
            batch_size: 4,
            stitch_width: 512,
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 2,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    async fn assert_resume_style_rejected(
        tag: &str,
        addr: std::net::SocketAddr,
        hits: &Arc<std::sync::atomic::AtomicUsize>,
        bodies: &Arc<std::sync::Mutex<Vec<String>>>,
        mutate: impl FnOnce(&Path, &Path, &mut RunConfig),
    ) -> String {
        let (root, task_dir) =
            seed_style_resume_dual_task(tag, Some("主区域规则"), Some("副区域规则"), true);
        // 让主区域留有待跑批次，确保一旦前置校验失效会真的发出 VLM 请求/进度事件。
        add_pending_primary_batch(&task_dir);
        let output = root.join("out.srt");
        let primary_results = task_dir.join(crate::RESULTS_FILE);
        let secondary_results = task_dir.join("secondary").join(crate::RESULTS_FILE);
        let primary_before = std::fs::read(&primary_results).unwrap();
        let secondary_before = std::fs::read(&secondary_results).unwrap();
        let hits_before = hits.load(Ordering::SeqCst);
        let mut cfg = style_resume_cfg(&task_dir, &output, addr);
        cfg.vad.enabled = true;
        mutate(&task_dir, &output, &mut cfg);
        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
        });

        let err = run_with(&cfg, hooks)
            .await
            .expect_err("冻结校验不通过必须拒绝续跑");
        let msg = err.to_string();
        assert!(
            matches!(err, OcrError::Config(_)),
            "[{tag}] 应返回 Config 错误：{msg}"
        );
        assert!(
            msg.contains("请新建任务目录"),
            "[{tag}] 错误文案应提示新建任务目录：{msg}"
        );
        assert!(
            events.lock().unwrap().is_empty(),
            "[{tag}] 前置拒绝不得产生任何区域进度事件"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            hits_before,
            "[{tag}] 不得发起任何 VLM 请求"
        );
        assert!(
            bodies.lock().unwrap().is_empty(),
            "[{tag}] 不应产生任何请求体"
        );
        assert_eq!(
            std::fs::read(&primary_results).unwrap(),
            primary_before,
            "[{tag}] 原主 results.jsonl 不得被清除或改写"
        );
        assert_eq!(
            std::fs::read(&secondary_results).unwrap(),
            secondary_before,
            "[{tag}] 原副 results.jsonl 不得被清除或改写"
        );
        assert!(
            !task_dir.join("vad_segments.json").exists()
                && !task_dir.join("vad_timeline.json").exists(),
            "[{tag}] 前置校验失败时不得写入 VAD 缓存"
        );
        assert!(!output.exists(), "[{tag}] 前置校验失败时不得导出 SRT");
        let _ = std::fs::remove_dir_all(&root);
        msg
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn multi_region_style_rules_pass_to_vlm_and_persist_in_manifests() {
        const RULE_B: &str = "忽略紧贴硬黑描边的顶部注释黑名单";
        const RULE_C: &str = "仅保留倾斜连笔花体的OST歌词白名单";
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ocr-style-multi-new-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let task_dir = root.join("task");
        let fake_root = root.join("fake_video_src");
        std::fs::create_dir_all(&fake_root).unwrap();
        let (video, ffmpeg, ffprobe) = setup_fake_extract_video(&fake_root);
        let bottom_roi = Roi::new(0.0, 0.0, 1.0, 1.0);
        let comment_roi = Roi::new(0.0, 0.0, 1.0, 1.0);
        let ost_roi = Roi::new(0.0, 0.0, 1.0, 1.0);
        let output = root.join("out.srt");
        let mut region_b = style_test_region(2, comment_roi, SubtitleAlignment::An8, Some(RULE_B));
        region_b.mode = Some(OcrMode::Auto);
        let mut region_c = style_test_region(3, ost_roi, SubtitleAlignment::An9, Some(RULE_C));
        region_c.mode = Some(OcrMode::Bilingual);
        let mut cfg = RunConfig {
            input: Some(video),
            task_dir: Some(task_dir.clone()),
            output: Some(output.clone()),
            regions: vec![
                style_test_region(1, bottom_roi, SubtitleAlignment::An2, None),
                region_b,
                region_c,
            ],
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 2,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            ffmpeg_path: Some(ffmpeg),
            ffprobe_path: Some(ffprobe),
            mode: OcrMode::Zh,
            fps: 2.0,
            min_duration_ms: 0,
            min_gap_ms: 0,
            text_det_dedup: false,
            pixel_diff_thresh: 0,
            batch_size: 4,
            stitch_width: 512,
            ..Default::default()
        };
        cfg.vad.enabled = false;

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("多区域新跑应成功");
        server.abort();

        assert!(report.segments_exported >= 1);
        let captured = bodies.lock().unwrap().clone();
        let mut none_count = 0usize;
        let mut rule_b_count = 0usize;
        let mut rule_c_count = 0usize;
        for body in &captured {
            let has_b = body.contains(RULE_B);
            let has_c = body.contains(RULE_C);
            assert!(
                !(has_b && has_c),
                "单次请求不得混入多个区域的 style_rule：{body}"
            );
            // 按区域专属 mode 标记绑定请求，确保能捕获“两区域规则对调”的回归。
            if body.contains("模式：auto") {
                assert!(
                    has_b && !has_c,
                    "auto 区域（区域 2）请求必须携带 RULE_B 且不得串入 RULE_C：{body}"
                );
                rule_b_count += 1;
            } else if body.contains("模式：bilingual") {
                assert!(
                    has_c && !has_b,
                    "bilingual 区域（区域 3）请求必须携带 RULE_C 且不得串入 RULE_B：{body}"
                );
                rule_c_count += 1;
            } else {
                assert!(
                    body.contains("模式：zh"),
                    "请求应携带所属区域的 mode 标记：{body}"
                );
                assert!(
                    !has_b && !has_c,
                    "无规则底部主字幕框请求不得混入任何 style_rule：{body}"
                );
                none_count += 1;
            }
        }
        assert!(
            none_count > 0,
            "无规则底部主字幕框请求不得混入任何 style_rule：{captured:?}"
        );
        assert!(
            rule_b_count > 0 && rule_c_count > 0,
            "两个不同规则区域应分别携带各自规则：{captured:?}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            captured.len(),
            "命中计数应与捕获请求数一致"
        );

        let primary = TaskStore::open(&task_dir).unwrap().load_manifest().unwrap();
        assert_eq!(primary.regions.len(), 3);
        assert_eq!(primary.regions[0].style_rule, None);
        assert_eq!(primary.regions[1].style_rule.as_deref(), Some(RULE_B));
        assert_eq!(primary.regions[2].style_rule.as_deref(), Some(RULE_C));
        assert_eq!(primary.effective_style_rule, None, "主目录规则应为首框规则");

        let secondary = TaskStore::open(task_dir.join("secondary"))
            .unwrap()
            .load_manifest()
            .unwrap();
        assert!(
            secondary.regions.is_empty(),
            "非首框子目录清单应保持 regions=[]"
        );
        assert_eq!(
            secondary.effective_style_rule.as_deref(),
            Some(RULE_B),
            "副目录 effective_style_rule 应落盘其区域 style_rule"
        );

        let third = TaskStore::open(task_dir.join("region_3"))
            .unwrap()
            .load_manifest()
            .unwrap();
        assert!(
            third.regions.is_empty(),
            "第 3 个区域目录清单应保持 regions=[]"
        );
        assert_eq!(
            third.effective_style_rule.as_deref(),
            Some(RULE_C),
            "第 3 个区域目录 effective_style_rule 应落盘其区域 style_rule"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn resume_without_explicit_regions_inherits_frozen_style_rule_for_pending_batch() {
        const RULE: &str = "冻结的续跑花体规则";
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ocr-style-resume-pending-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let task_dir = root.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=2u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            img.save(task_dir.join(&rel)).unwrap();
            frames.push(FrameEntry {
                id,
                start_ms: u64::from(id) * 1000,
                end_ms: u64::from(id) * 1000 + 500,
                image: rel,
                source: None,
            });
        }
        let roi = Roi::new(0.1, 0.8, 0.8, 0.1);
        let raw_rule = " 冻结的续跑花体规则 \r\n ";
        let manifest = Manifest::new(
            style_test_video_meta(root.join("dummy.mp4")),
            roi,
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            1,
            frames,
        )
        .with_regions(vec![style_test_region(
            1,
            roi,
            SubtitleAlignment::An2,
            Some(raw_rule),
        )])
        .with_effective_style_rule(Some(raw_rule.to_string()));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "旧已完成".into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        let output = root.join("out.srt");
        let cfg = style_resume_cfg(&task_dir, &output, addr);
        assert!(cfg.regions.is_empty(), "本用例不显式提交 cfg.regions");

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("续跑应继承冻结 style_rule 并完成待跑批次");
        server.abort();

        assert_eq!(report.batches_total, 2);
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(report.batches_run, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let captured = bodies.lock().unwrap().clone();
        assert_eq!(captured.len(), 1);
        assert!(
            captured[0].contains(RULE) && captured[0].contains("STYLE_RULE_DATA"),
            "pending 批次请求必须携带继承的冻结 style_rule：{}",
            captured[0]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_frozen_region_validation_rejects_role_change_but_allows_name_change() {
        let (_root, task_dir) =
            seed_style_resume_dual_task("role-freeze", Some("规则A"), Some("规则B"), true);
        let manifest = TaskStore::open(&task_dir).unwrap().load_manifest().unwrap();
        let mut cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            ..Default::default()
        };

        // 允许仅修改显示名称。
        cfg.regions = manifest.regions.clone();
        cfg.regions[0].name = Some("  主对白区  ".into());
        let scheduled = validate_resume_frozen_regions(&cfg, &manifest, &task_dir)
            .expect("修改 name 应允许续跑");
        assert_eq!(scheduled[0].name.as_deref(), Some("主对白区"));

        // 拒绝冻结 role 变更。
        cfg.regions = manifest.regions.clone();
        cfg.regions[0].role = RegionRole::Note;
        let err = validate_resume_frozen_regions(&cfg, &manifest, &task_dir)
            .expect_err("修改 role 必须拒绝续跑");
        assert!(err.to_string().contains("role"), "{err}");
        let _ = std::fs::remove_dir_all(&_root);
    }

    #[tokio::test]
    async fn resume_frozen_style_validation_rejects_any_mismatch_before_any_region_starts() {
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;

        assert_resume_style_rejected(
            "style-changed",
            addr,
            &hits,
            &bodies,
            |task_dir, _output, cfg| {
                let manifest = TaskStore::open(task_dir).unwrap().load_manifest().unwrap();
                cfg.regions = manifest.regions.clone();
                cfg.regions[0].style_rule = Some("篡改后的规则".into());
            },
        )
        .await;

        assert_resume_style_rejected(
            "explicit-none-conflict",
            addr,
            &hits,
            &bodies,
            |task_dir, _output, cfg| {
                let manifest = TaskStore::open(task_dir).unwrap().load_manifest().unwrap();
                cfg.regions = manifest.regions.clone();
                cfg.regions[0].style_rule = None;
            },
        )
        .await;

        assert_resume_style_rejected("slot-changed", addr, &hits, &bodies, |task_dir, _, cfg| {
            let manifest = TaskStore::open(task_dir).unwrap().load_manifest().unwrap();
            cfg.regions = manifest.regions.clone();
            cfg.regions[1].slot = 3;
        })
        .await;

        assert_resume_style_rejected("roi-changed", addr, &hits, &bodies, |task_dir, _, cfg| {
            let manifest = TaskStore::open(task_dir).unwrap().load_manifest().unwrap();
            cfg.regions = manifest.regions.clone();
            cfg.regions[1].roi = Roi::new(0.2, 0.1, 0.5, 0.2);
        })
        .await;

        assert_resume_style_rejected("count-changed", addr, &hits, &bodies, |task_dir, _, cfg| {
            let manifest = TaskStore::open(task_dir).unwrap().load_manifest().unwrap();
            cfg.regions = manifest.regions[..1].to_vec();
        })
        .await;

        assert_resume_style_rejected(
            "primary-effective-mismatch",
            addr,
            &hits,
            &bodies,
            |task_dir, _output, _cfg| {
                let store = TaskStore::open(task_dir).unwrap();
                let mut manifest = store.load_manifest().unwrap();
                manifest.effective_style_rule = Some("与主区域不一致的规则".into());
                store.save_manifest(&manifest).unwrap();
            },
        )
        .await;

        assert_resume_style_rejected(
            "secondary-effective-mismatch",
            addr,
            &hits,
            &bodies,
            |task_dir, _output, _cfg| {
                let secondary_dir = task_dir.join("secondary");
                let store = TaskStore::open(&secondary_dir).unwrap();
                let mut manifest = store.load_manifest().unwrap();
                manifest.effective_style_rule = Some("与冻结副区域不一致的规则".into());
                store.save_manifest(&manifest).unwrap();
            },
        )
        .await;

        server.abort();
    }

    #[tokio::test]
    async fn resume_frozen_style_validation_rejects_secondary_manifest_roi_mismatch() {
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;
        let msg = assert_resume_style_rejected(
            "secondary-manifest-roi-mismatch",
            addr,
            &hits,
            &bodies,
            |task_dir, _output, _cfg| {
                let secondary_dir = task_dir.join("secondary");
                let store = TaskStore::open(&secondary_dir).unwrap();
                let mut manifest = store.load_manifest().unwrap();
                manifest.roi = Roi::new(0.1, 0.1, 0.8, 0.8);
                store.save_manifest(&manifest).unwrap();
            },
        )
        .await;
        server.abort();
        assert!(
            msg.contains("顶层 roi 与冻结清单不一致"),
            "应明确报告顶层 roi 不一致：{msg}"
        );
    }

    #[tokio::test]
    async fn resume_frozen_style_validation_rejects_unregistered_region_manifest() {
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;
        let msg = assert_resume_style_rejected(
            "unregistered-region-manifest",
            addr,
            &hits,
            &bodies,
            |task_dir, _output, _cfg| {
                let region_3 = task_dir.join("region_3");
                std::fs::create_dir_all(&region_3).unwrap();
                std::fs::write(region_3.join(crate::MANIFEST_FILE), b"{").unwrap();
            },
        )
        .await;
        server.abort();
        assert!(
            msg.contains("未登记") && msg.contains("manifest.json"),
            "未登记子目录存在损坏 manifest 也必须显式拒绝：{msg}"
        );
    }

    #[tokio::test]
    async fn resume_frozen_style_validation_rejects_invalid_secondary_manifest_structure() {
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;
        let msg = assert_resume_style_rejected(
            "secondary-frame-id-gap",
            addr,
            &hits,
            &bodies,
            |task_dir, _output, _cfg| {
                let secondary_dir = task_dir.join("secondary");
                let store = TaskStore::open(&secondary_dir).unwrap();
                let mut manifest = store.load_manifest().unwrap();
                manifest.frames[0].id = 2;
                store.save_manifest(&manifest).unwrap();
            },
        )
        .await;
        assert!(
            msg.contains("清单结构校验失败") && msg.contains("帧 id 不连续"),
            "副清单帧 ID 不连续必须在前置阶段拒绝：{msg}"
        );
        let msg = assert_resume_style_rejected(
            "secondary-missing-keyframe",
            addr,
            &hits,
            &bodies,
            |task_dir, _output, _cfg| {
                std::fs::remove_file(task_dir.join("secondary/frames/000001.jpg")).unwrap();
            },
        )
        .await;
        server.abort();
        assert!(
            msg.contains("清单结构校验失败") && msg.contains("关键帧缺失"),
            "副清单关键帧缺失必须在前置阶段拒绝：{msg}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resume_missing_secondary_manifest_with_artifacts_rejected_and_clean_dir_rebuilds() {
        const PRIMARY_RULE: &str = "主区域黑名单规则";
        const SECONDARY_RULE: &str = "副区域白名单规则";
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;

        // 1) 缺子清单且有旧产物：显式拒绝且旧产物完好。
        let (root, task_dir) = seed_style_resume_dual_task(
            "secondary-artifact",
            Some(PRIMARY_RULE),
            Some(SECONDARY_RULE),
            false,
        );
        let secondary_dir = task_dir.join("secondary");
        let secondary_results = secondary_dir.join(crate::RESULTS_FILE);
        std::fs::write(&secondary_results, b"{\"legacy\":true}\n").unwrap();
        let results_before = std::fs::read(&secondary_results).unwrap();
        let frame_before = std::fs::read(secondary_dir.join("frames/000001.jpg")).unwrap();
        let output = root.join("out.srt");
        let mut cfg = style_resume_cfg(&task_dir, &output, addr);
        cfg.vad.enabled = true;
        let err = run_with(&cfg, PipelineHooks::default())
            .await
            .expect_err("缺子清单且存在旧产物必须拒绝续跑");
        let msg = err.to_string();
        assert!(matches!(err, OcrError::Config(_)), "{msg}");
        assert!(
            msg.contains("旧产物")
                && msg.contains("缺少 manifest.json")
                && msg.contains("请新建任务目录"),
            "错误文案应明确提示旧产物与新建任务目录：{msg}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(bodies.lock().unwrap().is_empty());
        assert_eq!(
            std::fs::read(&secondary_results).unwrap(),
            results_before,
            "拒绝续跑不得改写旧 results.jsonl"
        );
        assert_eq!(
            std::fs::read(secondary_dir.join("frames/000001.jpg")).unwrap(),
            frame_before,
            "拒绝续跑不得删除旧 frames 产物"
        );
        assert!(!task_dir.join("vad_segments.json").exists());
        let _ = std::fs::remove_dir_all(&root);

        // 2) 缺子清单且无旧产物：从主清单恢复该区域配置并重建，继续沿用 style_rule。
        let (root, task_dir) = seed_style_resume_dual_task(
            "secondary-clean",
            Some(PRIMARY_RULE),
            Some(SECONDARY_RULE),
            false,
        );
        std::fs::remove_dir_all(task_dir.join("secondary")).unwrap();
        let fake_root = root.join("fake_video_src");
        std::fs::create_dir_all(&fake_root).unwrap();
        let (fake_video, ffmpeg, ffprobe) = setup_fake_extract_video(&fake_root);
        let primary_store = TaskStore::open(&task_dir).unwrap();
        let mut primary = primary_store.load_manifest().unwrap();
        primary.video = style_test_video_meta(fake_video);
        primary_store.save_manifest(&primary).unwrap();
        let output = root.join("out.srt");
        let mut cfg = style_resume_cfg(&task_dir, &output, addr);
        cfg.ffmpeg_path = Some(ffmpeg);
        cfg.ffprobe_path = Some(ffprobe);

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("缺子清单且无旧产物应从主清单恢复重建");
        assert!(!report.cancelled);
        assert!(report.segments_exported >= 1);
        let rebuilt = TaskStore::open(task_dir.join("secondary"))
            .unwrap()
            .load_manifest()
            .unwrap();
        assert!(rebuilt.regions.is_empty());
        assert_eq!(
            rebuilt.effective_style_rule.as_deref(),
            Some(SECONDARY_RULE),
            "重建子清单应写入从主清单恢复的 effective_style_rule"
        );
        let captured = bodies.lock().unwrap().clone();
        assert!(!captured.is_empty(), "重建后应发起副区域 VLM 请求");
        assert!(
            captured
                .iter()
                .all(|body| body.contains(SECONDARY_RULE) && !body.contains(PRIMARY_RULE)),
            "重建请求应沿用副区域冻结 style_rule 且不串入主区域规则：{captured:?}"
        );
        server.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn resume_accepts_legacy_manifests_missing_style_rule_fields_as_none() {
        let (root, task_dir) =
            seed_style_resume_dual_task("legacy-missing-fields", None, None, true);
        let primary_json = std::fs::read_to_string(task_dir.join(crate::MANIFEST_FILE)).unwrap();
        assert!(
            !primary_json.contains("\"effective_style_rule\""),
            "旧主清单不应包含 effective_style_rule 字段：{primary_json}"
        );
        assert!(
            !primary_json.contains("\"style_rule\""),
            "旧主清单区域不应包含 style_rule 字段：{primary_json}"
        );
        let secondary_json =
            std::fs::read_to_string(task_dir.join("secondary").join(crate::MANIFEST_FILE)).unwrap();
        assert!(
            !secondary_json.contains("\"effective_style_rule\""),
            "旧子清单不应包含 effective_style_rule 字段：{secondary_json}"
        );

        let output = root.join("out.srt");
        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(output.clone()),
            export: ExportMode::Zh,
            api: test_api(),
            ..Default::default()
        };
        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("旧清单缺 style_rule / effective_style_rule 应按 None 兼容续跑");
        assert_eq!(report.segments_exported, 2);
        let srt = std::fs::read_to_string(&output).unwrap();
        assert!(srt.contains("主旧"), "{srt}");
        assert!(srt.contains("副旧"), "{srt}");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn unique_resume_preflight_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ocr-resume-preflight-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[tokio::test]
    async fn resume_pgs_frozen_ordinary_manifest_rejects_cfg_pgs_and_rule_override() {
        const RULE_A: &str = "冻结普通任务规则A";
        const RULE_B: &str = "篡改普通任务规则B";
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;
        let root = unique_resume_preflight_root("pgs-frozen-ordinary-conflict");
        let task_dir = root.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=2u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            img.save(task_dir.join(&rel)).unwrap();
            frames.push(FrameEntry {
                id,
                start_ms: u64::from(id) * 1000,
                end_ms: u64::from(id) * 1000 + 500,
                image: rel,
                source: None,
            });
        }
        let roi = Roi::new(0.0, 0.0, 1.0, 1.0);
        let manifest = Manifest::new(
            style_test_video_meta(root.join("dummy.mp4")),
            roi,
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            1,
            frames,
        )
        .with_regions(vec![style_test_region(
            1,
            roi,
            SubtitleAlignment::An2,
            Some(RULE_A),
        )])
        .with_effective_style_rule(Some(RULE_A.to_string()));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "已完成旧批次".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let output = root.join("out.srt");
        let mut cfg = style_resume_cfg(&task_dir, &output, addr);
        cfg.vad.enabled = false;
        cfg.pgs_subtitle_index = Some(0);
        cfg.regions = vec![style_test_region(
            1,
            roi,
            SubtitleAlignment::An2,
            Some(RULE_B),
        )];
        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
        });

        let err = run_with(&cfg, hooks)
            .await
            .expect_err("普通 OCR 续跑传 PGS 标志必须前置拒绝");
        server.abort();

        let msg = err.to_string();
        assert!(matches!(err, OcrError::Config(_)), "{msg}");
        assert!(msg.contains("请新建任务目录"), "{msg}");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "前置拒绝不得请求 VLM");
        assert!(bodies.lock().unwrap().is_empty(), "不得产生任何请求体");
        assert!(
            events.lock().unwrap().is_empty(),
            "前置拒绝不得产生任何区域进度事件"
        );
        assert!(!output.exists(), "前置拒绝不得导出 SRT");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn resume_pgs_frozen_legacy_manifest_ignores_corrupt_secondary() {
        let root = unique_resume_preflight_root("pgs-frozen-legacy");
        let task_dir = root.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        std::fs::write(task_dir.join("frames/000001.jpg"), b"stub").unwrap();
        let manifest = Manifest::new(
            style_test_video_meta(root.join("dummy.mp4")),
            Roi::new(0.0, 0.0, 1.0, 1.0),
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: PathBuf::from("frames/000001.jpg"),
                source: None,
            }],
        )
        .with_pgs_subtitle_index(Some(0));
        let primary_json = serde_json::to_string_pretty(&manifest).unwrap();
        assert!(primary_json.contains("\"pgs_subtitle_index\""));
        assert!(!primary_json.contains("\"effective_style_rule\""));
        assert!(!primary_json.contains("\"style_rule\""));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "旧PGS".into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        let secondary_dir = task_dir.join("secondary");
        std::fs::create_dir_all(&secondary_dir).unwrap();
        let corrupt_secondary = secondary_dir.join(crate::MANIFEST_FILE);
        std::fs::write(&corrupt_secondary, b"{").unwrap();

        let output = root.join("out.srt");
        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(output.clone()),
            api: test_api(),
            ..Default::default()
        };
        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("旧 PGS 主清单续跑不得探测或解析无关副目录清单");
        assert_eq!(report.segments_exported, 1);
        let srt = std::fs::read_to_string(&output).unwrap();
        assert!(srt.contains("旧PGS"), "{srt}");
        assert_eq!(
            std::fs::read(&corrupt_secondary).unwrap(),
            b"{",
            "无关副清单不应被改写"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn resume_manifest_preflight_secondary_manifest_directory_rejected() {
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;
        let root = unique_resume_preflight_root("secondary-manifest-dir");
        let task_dir = root.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        img.save(task_dir.join("frames/000001.jpg")).unwrap();
        let primary_roi = Roi::new(0.0, 0.5, 1.0, 0.5);
        let secondary_roi = Roi::new(0.0, 0.0, 1.0, 0.5);
        let manifest = Manifest::new(
            style_test_video_meta(root.join("dummy.mp4")),
            primary_roi,
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            vec![FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: PathBuf::from("frames/000001.jpg"),
                source: None,
            }],
        )
        .with_dual_roi(
            SubtitleAlignment::An2,
            Some(secondary_roi),
            SubtitleAlignment::An8,
        )
        .with_regions(vec![
            style_test_region(1, primary_roi, SubtitleAlignment::An2, None),
            style_test_region(2, secondary_roi, SubtitleAlignment::An8, None),
        ]);
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        let secondary_manifest_path = task_dir.join("secondary").join(crate::MANIFEST_FILE);
        std::fs::create_dir_all(&secondary_manifest_path).unwrap();
        assert!(secondary_manifest_path.is_dir());

        let output = root.join("out.srt");
        let mut cfg = style_resume_cfg(&task_dir, &output, addr);
        cfg.vad.enabled = false;
        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
        });

        let err = run_with(&cfg, hooks)
            .await
            .expect_err("副清单路径为目录时必须在抽帧与 VLM 前明确拒绝");
        server.abort();

        let msg = err.to_string();
        assert!(matches!(err, OcrError::Config(_)), "{msg}");
        assert!(
            msg.contains("不是普通文件") && msg.contains("请新建任务目录"),
            "错误文案应明确提示非普通文件并建议新建任务目录：{msg}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0, "不得请求 VLM");
        assert!(bodies.lock().unwrap().is_empty(), "不得产生任何请求体");
        assert!(
            events.lock().unwrap().is_empty(),
            "前置拒绝不得产生任何区域进度事件（不能进入抽帧）"
        );
        assert!(!output.exists(), "前置拒绝不得导出 SRT");
        assert!(
            !task_dir.join(crate::RESULTS_FILE).exists(),
            "前置拒绝不得写主区域 results.jsonl"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resume_manifest_preflight_missing_primary_manifest_skips_vad_cache() {
        let root = unique_resume_preflight_root("missing-primary-manifest");
        let task_dir = root.join("task");
        std::fs::create_dir_all(&task_dir).unwrap();
        let (video, ffmpeg, ffprobe) = setup_fake_extract_video_with_speech(&root);
        let mut cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            input: Some(video),
            ffmpeg_path: Some(ffmpeg),
            ffprobe_path: Some(ffprobe),
            api: test_api(),
            ..Default::default()
        };
        cfg.vad.enabled = true;

        let err = run_with(&cfg, PipelineHooks::default())
            .await
            .expect_err("主清单缺失必须在 VAD 与抽帧前前置拒绝");
        let msg = err.to_string();
        assert!(
            msg.contains("缺少 manifest.json"),
            "应优先报告主清单缺失：{msg}"
        );
        assert!(
            !task_dir.join(VAD_SEGMENTS_CACHE_FILE).exists(),
            "前置拒绝不得创建 vad_segments.json"
        );
        assert!(
            !task_dir.join(VAD_TIMELINE_CACHE_FILE).exists(),
            "前置拒绝不得创建 vad_timeline.json"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resume_frozen_legacy_missing_secondary_rejects_new_rule_and_rebuilds_when_none() {
        const NEW_SECONDARY_RULE: &str = "旧任务副区新增规则";
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;
        let (root, task_dir) =
            seed_style_resume_dual_task("legacy-frozen-secondary", None, None, false);
        let primary_store = TaskStore::open(&task_dir).unwrap();
        let mut primary = primary_store.load_manifest().unwrap();
        let primary_roi = primary.roi;
        let secondary_roi = primary
            .secondary_roi
            .expect("旧主清单应持久化 secondary_roi");
        primary.regions.clear();
        primary.effective_style_rule = None;
        primary_store.save_manifest(&primary).unwrap();
        // 副目录整体缺失且无旧产物：除冻结 secondary_roi 外无任何副区规则基线。
        std::fs::remove_dir_all(task_dir.join("secondary")).unwrap();

        let output = root.join("out.srt");
        let primary_results = task_dir.join(crate::RESULTS_FILE);
        let results_before = std::fs::read(&primary_results).unwrap();
        let mut cfg = style_resume_cfg(&task_dir, &output, addr);
        cfg.vad.enabled = true;
        cfg.regions = vec![
            style_test_region(1, primary_roi, SubtitleAlignment::An2, None),
            style_test_region(
                2,
                secondary_roi,
                SubtitleAlignment::An8,
                Some(NEW_SECONDARY_RULE),
            ),
        ];
        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
        });

        let err = run_with(&cfg, hooks)
            .await
            .expect_err("旧清单缺失副清单时显式新增副区规则必须前置拒绝");
        let msg = err.to_string();
        assert!(matches!(err, OcrError::Config(_)), "{msg}");
        assert!(
            msg.contains("第 2 个区域") && msg.contains("请新建任务目录"),
            "应明确报告副区域配置与冻结清单冲突：{msg}"
        );
        assert!(
            events.lock().unwrap().is_empty(),
            "前置拒绝不得产生任何区域进度事件"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0, "前置拒绝不得请求 VLM");
        assert!(bodies.lock().unwrap().is_empty(), "不得产生任何请求体");
        assert_eq!(
            std::fs::read(&primary_results).unwrap(),
            results_before,
            "前置拒绝不得改写原主 results.jsonl"
        );
        assert!(
            !task_dir.join("vad_segments.json").exists()
                && !task_dir.join("vad_timeline.json").exists(),
            "前置拒绝不得写入 VAD 缓存"
        );
        assert!(!output.exists(), "前置拒绝不得导出 SRT");

        // 改为 None（与缺失副清单的冻结规则一致）后允许按冻结基线重建副区域。
        cfg.regions[1].style_rule = None;
        let fake_root = root.join("fake_video_src");
        std::fs::create_dir_all(&fake_root).unwrap();
        let (fake_video, ffmpeg, ffprobe) = setup_fake_extract_video(&fake_root);
        let mut updated_primary = primary_store.load_manifest().unwrap();
        updated_primary.video = style_test_video_meta(fake_video);
        primary_store.save_manifest(&updated_primary).unwrap();
        cfg.ffmpeg_path = Some(ffmpeg);
        cfg.ffprobe_path = Some(ffprobe);

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("副区显式规则为 None 时应允许按冻结基线重建");
        server.abort();
        assert!(!report.cancelled);
        let rebuilt = TaskStore::open(task_dir.join("secondary"))
            .unwrap()
            .load_manifest()
            .unwrap();
        assert!(rebuilt.regions.is_empty());
        assert_eq!(rebuilt.roi, secondary_roi);
        assert_eq!(
            rebuilt.effective_style_rule, None,
            "缺失副清单且无旧产物时副区冻结规则应为 None"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn resume_frozen_legacy_rejects_cfg_roi_conflict_and_inherits_frozen_rule() {
        const FROZEN_RULE: &str = "旧任务冻结主区规则";
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;
        let root = unique_resume_preflight_root("legacy-cfg-roi");
        let task_dir = root.join("task");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=2u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            img.save(task_dir.join(&rel)).unwrap();
            let start_ms = u64::from(id) * 1000;
            frames.push(FrameEntry {
                id,
                start_ms,
                end_ms: start_ms + 500,
                image: rel,
                source: None,
            });
        }
        let roi_a = Roi::new(0.1, 0.7, 0.8, 0.2);
        let roi_b = Roi::new(0.2, 0.5, 0.6, 0.3);
        let manifest = Manifest::new(
            style_test_video_meta(root.join("dummy.mp4")),
            roi_a,
            OcrMode::Zh,
            2.0,
            DedupMode::Iou,
            512,
            18,
            frames,
        )
        .with_effective_style_rule(Some(FROZEN_RULE.to_string()));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Zh,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "旧已完成".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let output = root.join("out.srt");
        let primary_results = task_dir.join(crate::RESULTS_FILE);
        let results_before = std::fs::read(&primary_results).unwrap();
        let mut cfg = style_resume_cfg(&task_dir, &output, addr);
        cfg.vad.enabled = true;
        assert!(cfg.regions.is_empty(), "本用例不显式提交 cfg.regions");
        cfg.roi = Some(roi_b);
        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
        });

        let err = run_with(&cfg, hooks)
            .await
            .expect_err("cfg.regions 为空时显式旧 cfg.roi 冲突必须前置拒绝");
        let msg = err.to_string();
        assert!(matches!(err, OcrError::Config(_)), "{msg}");
        assert!(
            msg.contains("roi") && msg.contains("请新建任务目录"),
            "应明确报告旧 roi 与冻结主区域冲突：{msg}"
        );
        assert!(
            events.lock().unwrap().is_empty(),
            "前置拒绝不得产生任何进度事件"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0, "前置拒绝不得请求 VLM");
        assert!(bodies.lock().unwrap().is_empty(), "不得产生任何请求体");
        assert_eq!(
            std::fs::read(&primary_results).unwrap(),
            results_before,
            "前置拒绝不得改写原 results.jsonl"
        );
        assert!(
            !task_dir.join("vad_segments.json").exists()
                && !task_dir.join("vad_timeline.json").exists(),
            "前置拒绝不得写入 VAD 缓存"
        );
        assert!(!output.exists(), "前置拒绝不得导出 SRT");

        cfg.roi = Some(roi_a);
        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("旧 roi 与冻结主区域一致时续跑应成功");
        server.abort();
        assert_eq!(report.batches_run, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let captured = bodies.lock().unwrap().clone();
        assert_eq!(captured.len(), 1);
        assert!(
            captured[0].contains(FROZEN_RULE) && captured[0].contains("STYLE_RULE_DATA"),
            "待跑批次请求必须继续携带冻结 style_rule：{}",
            captured[0]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn resume_frozen_legacy_rejects_unregistered_third_region() {
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;
        let msg = assert_resume_style_rejected(
            "legacy-unregistered-third-region",
            addr,
            &hits,
            &bodies,
            |task_dir, _output, _cfg| {
                let store = TaskStore::open(task_dir).unwrap();
                let mut primary = store.load_manifest().unwrap();
                primary.regions.clear();
                store.save_manifest(&primary).unwrap();

                let region_3 = task_dir.join("region_3");
                std::fs::create_dir_all(region_3.join("frames")).unwrap();
                let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
                img.save(region_3.join("frames/000001.jpg")).unwrap();
                let manifest = Manifest::new(
                    style_test_video_meta(task_dir.join("dummy.mp4")),
                    Roi::new(0.0, 0.0, 1.0, 1.0),
                    OcrMode::Zh,
                    2.0,
                    DedupMode::Iou,
                    512,
                    18,
                    vec![FrameEntry {
                        id: 1,
                        start_ms: 1000,
                        end_ms: 2000,
                        image: PathBuf::from("frames/000001.jpg"),
                        source: None,
                    }],
                );
                TaskStore::open(&region_3)
                    .unwrap()
                    .save_manifest(&manifest)
                    .unwrap();
            },
        )
        .await;
        server.abort();
        assert!(
            msg.contains("未登记"),
            "旧清单禁止自动登记 region_3，必须按未登记拒绝：{msg}"
        );
    }

    #[tokio::test]
    async fn resume_pgs_frozen_rejects_pgs_child_in_ordinary_task() {
        let (addr, bodies, hits, server) = spawn_capturing_mock_ocr_server().await;
        let msg = assert_resume_style_rejected(
            "ordinary-task-pgs-child",
            addr,
            &hits,
            &bodies,
            |task_dir, _output, _cfg| {
                let secondary_dir = task_dir.join("secondary");
                let store = TaskStore::open(&secondary_dir).unwrap();
                let mut manifest = store.load_manifest().unwrap();
                manifest.pgs_subtitle_index = Some(0);
                store.save_manifest(&manifest).unwrap();
            },
        )
        .await;
        server.abort();
        assert!(
            msg.contains("模式冲突") && msg.contains("PGS"),
            "普通 OCR 任务的副清单不得标记 PGS 直出：{msg}"
        );
    }

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn vad_gap_test_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "ocr-vad-gap-rescue-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn vad_gap_target(
        sample_ms: u64,
        start_ms: u64,
        end_ms: u64,
    ) -> vad_gap_rescue::VadGapRescueTarget {
        vad_gap_rescue::VadGapRescueTarget {
            sample_ms,
            start_ms,
            end_ms,
            vad_start_ms: start_ms,
            vad_end_ms: end_ms,
        }
    }

    fn vad_gap_frame(
        id: u32,
        start_ms: u64,
        end_ms: u64,
        image: &str,
        source: Option<&str>,
    ) -> FrameEntry {
        FrameEntry {
            id,
            start_ms,
            end_ms,
            image: PathBuf::from(image),
            source: source.map(str::to_string),
        }
    }

    fn vad_gap_feature(frame_id: u32, start_ms: u64, end_ms: u64) -> FrameVisualFeatures {
        FrameVisualFeatures {
            frame_id,
            start_ms,
            end_ms,
            box_count: 1,
            max_det_confidence: 0.8,
            max_prob: 0.7,
            max_box_height_ratio: 0.2,
            max_horizontal_coverage: 0.5,
            valid_det_frames: 1,
            frame_count: 1,
        }
    }

    #[test]
    fn vad_gap_rescue_scope_guard_checks_anchor_pgs_vad_and_alignment() {
        let anchor = test_anchor();
        let segments = vec![SpeechSegment {
            start_ms: 1000,
            end_ms: 1600,
        }];
        let cfg = RunConfig::default();
        assert!(cfg.vad.enabled);
        for alignment in [
            SubtitleAlignment::An1,
            SubtitleAlignment::An2,
            SubtitleAlignment::An3,
        ] {
            assert!(
                should_run_vad_gap_rescue(
                    Some(&anchor),
                    false,
                    &cfg,
                    alignment,
                    RegionRole::General,
                    Some(&segments)
                ),
                "{alignment:?}"
            );
        }
        for alignment in [
            SubtitleAlignment::An4,
            SubtitleAlignment::An5,
            SubtitleAlignment::An6,
            SubtitleAlignment::An7,
            SubtitleAlignment::An8,
            SubtitleAlignment::An9,
        ] {
            assert!(
                !should_run_vad_gap_rescue(
                    Some(&anchor),
                    false,
                    &cfg,
                    alignment,
                    RegionRole::General,
                    Some(&segments)
                ),
                "{alignment:?}"
            );
        }
        for role in [RegionRole::Note, RegionRole::Ost] {
            assert!(!should_run_vad_gap_rescue(
                Some(&anchor),
                false,
                &cfg,
                SubtitleAlignment::An2,
                role,
                Some(&segments)
            ));
        }
        assert!(should_run_vad_gap_rescue(
            Some(&anchor),
            false,
            &cfg,
            SubtitleAlignment::An2,
            RegionRole::Dialogue,
            Some(&segments)
        ));
        assert!(!should_run_vad_gap_rescue(
            None,
            false,
            &cfg,
            SubtitleAlignment::An2,
            RegionRole::General,
            Some(&segments)
        ));
        assert!(!should_run_vad_gap_rescue(
            Some(&anchor),
            true,
            &cfg,
            SubtitleAlignment::An2,
            RegionRole::General,
            Some(&segments)
        ));
        let mut vad_disabled = RunConfig::default();
        vad_disabled.vad.enabled = false;
        assert!(!should_run_vad_gap_rescue(
            Some(&anchor),
            false,
            &vad_disabled,
            SubtitleAlignment::An2,
            RegionRole::General,
            Some(&segments)
        ));
        assert!(!should_run_vad_gap_rescue(
            Some(&anchor),
            false,
            &cfg,
            SubtitleAlignment::An2,
            RegionRole::General,
            Some(&[])
        ));
        assert!(!should_run_vad_gap_rescue(
            Some(&anchor),
            false,
            &cfg,
            SubtitleAlignment::An2,
            RegionRole::General,
            None
        ));
    }

    #[test]
    fn vad_gap_rescue_roi_prefers_safe_then_band_then_source_then_fallback() {
        let fallback = Roi::new(0.05, 0.75, 0.9, 0.2);
        let safe = Roi::new(0.1, 0.35, 0.8, 0.3);
        let band = Roi::new(0.0, 0.42, 1.0, 0.16);
        let source = Roi::new(0.0, 0.2, 1.0, 0.75);
        let invalid = Roi::new(0.9, 0.9, 0.5, 0.5);
        assert_ne!(source, fallback);
        assert_ne!(band, source);

        // 优先级：safe → band → source → fallback。
        assert_eq!(
            select_vad_gap_rescue_roi(Some(safe), Some(band), Some(source), fallback),
            Some(safe)
        );
        assert_eq!(
            select_vad_gap_rescue_roi(None, Some(band), Some(source), fallback),
            Some(band),
            "合法 band 与合法 source 同时存在时必须优先 band"
        );
        assert_eq!(
            select_vad_gap_rescue_roi(Some(invalid), Some(band), Some(source), fallback),
            Some(band)
        );

        // band 缺失/非法时，独立的 source 候选必须生效，不能直接落到 fallback。
        assert_eq!(
            select_vad_gap_rescue_roi(None, None, Some(source), fallback),
            Some(source)
        );
        assert_eq!(
            select_vad_gap_rescue_roi(None, Some(invalid), Some(source), fallback),
            Some(source)
        );
        assert_eq!(
            select_vad_gap_rescue_roi(Some(invalid), Some(invalid), Some(source), fallback),
            Some(source)
        );

        // source 也缺失/非法时才回退 fallback。
        assert_eq!(
            select_vad_gap_rescue_roi(None, None, None, fallback),
            Some(fallback)
        );
        assert_eq!(
            select_vad_gap_rescue_roi(None, Some(invalid), Some(invalid), fallback),
            Some(fallback)
        );
        assert_eq!(
            select_vad_gap_rescue_roi(Some(invalid), None, Some(invalid), invalid),
            None
        );
    }

    #[test]
    fn vad_gap_rescue_rotated_frame() {
        let Ok(tools) = FfmpegTools::detect() else {
            eprintln!("跳过旋转视频补抽测试：本机未安装 ffmpeg/ffprobe");
            return;
        };
        let dir = vad_gap_test_dir("rotated-frame");
        let _guard = TempDirGuard(dir.clone());
        let base = dir.join("base.mp4");
        let rotated = dir.join("rotated.mp4");

        // 4 象限纯色 320x240：左上蓝、右上绿、左下黄、右下品红。
        let output = tools
            .command(&tools.ffmpeg)
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=320x240:r=10:d=1",
                "-vf",
                "drawbox=x=0:y=0:w=160:h=120:color=blue:t=fill,\
                 drawbox=x=160:y=0:w=160:h=120:color=green:t=fill,\
                 drawbox=x=0:y=120:w=160:h=120:color=yellow:t=fill,\
                 drawbox=x=160:y=120:w=160:h=120:color=magenta:t=fill",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-preset",
                "ultrafast",
                "-crf",
                "16",
            ])
            .arg(&base)
            .output()
            .expect("启动 ffmpeg 生成 4 象限测试视频");
        assert!(
            output.status.success(),
            "生成 4 象限测试视频失败：{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = tools
            .command(&tools.ffmpeg)
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-display_rotation",
                "90",
                "-i",
            ])
            .arg(&base)
            .args(["-c", "copy"])
            .arg(&rotated)
            .output()
            .expect("启动 ffmpeg 写入 90° 显示旋转");
        assert!(
            output.status.success(),
            "写入 90° 显示旋转失败：{}",
            String::from_utf8_lossy(&output.stderr)
        );

        // ffprobe 原始流仍为编码尺寸 320x240 + rotation=90；解码显示方向为 240x320。
        let probe = tools
            .command(&tools.ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height:stream_side_data=rotation",
                "-of",
                "json",
            ])
            .arg(&rotated)
            .output()
            .expect("启动 ffprobe 校验旋转元数据");
        assert!(probe.status.success());
        let probe_json: serde_json::Value =
            serde_json::from_slice(&probe.stdout).expect("ffprobe 输出合法 JSON");
        let stream = &probe_json["streams"][0];
        assert_eq!(
            (
                stream["width"].as_u64(),
                stream["height"].as_u64(),
                stream["side_data_list"][0]["rotation"].as_f64()
            ),
            (Some(320), Some(240), Some(90.0)),
            "测试夹具必须是编码 320x240 且显示旋转 90°"
        );

        let meta = ffmpeg::probe_video(&tools, &rotated).expect("探测旋转视频元数据");
        assert_eq!(
            (meta.width, meta.height),
            (240, 320),
            "probe_video 应返回显示方向尺寸"
        );
        let roi = Roi::new(0.0, 0.75, 1.0, 0.25);
        let spec = FramePipeSpec::from_roi(&rotated, &roi, meta.width, meta.height, 2.0)
            .expect("常规抽帧规格");
        assert_eq!(spec.crop, (0, 240, 240, 80));

        let (rgb, width, height) = ffmpeg::extract_frame_roi_rgb24(&tools.ffmpeg, &rotated, 0, roi)
            .expect("抽取旋转视频底部四分之一 ROI");
        assert_eq!(
            (width, height),
            (240, 80),
            "应输出显示方向 240x80，而不是编码方向的 320x60"
        );
        assert_eq!(rgb.len(), 240 * 80 * 3);
        let pixel = |x: u32, y: u32| -> (u8, u8, u8) {
            let idx = ((y as usize) * (width as usize) + x as usize) * 3;
            (rgb[idx], rgb[idx + 1], rgb[idx + 2])
        };
        // 90° 旋转后显示帧底部四分之一：左半为蓝，右半为黄。
        for (x, y, name) in [
            (60u32, 10u32, "左上蓝"),
            (60, 70, "左下蓝"),
            (180, 10, "右上黄"),
            (180, 70, "右下黄"),
        ] {
            let (r, g, b) = pixel(x, y);
            if name.contains('蓝') {
                assert!(
                    b > 180 && r < 80 && g < 80,
                    "{name} 区域应接近蓝色，实际 rgb=({r},{g},{b})"
                );
            } else {
                assert!(
                    r > 180 && g > 180 && b < 80,
                    "{name} 区域应接近黄色，实际 rgb=({r},{g},{b})"
                );
            }
        }
    }

    #[test]
    fn vad_gap_rescue_apply_inserts_head_middle_tail_and_remaps_ids_features_meta() {
        let dir = vad_gap_test_dir("apply");
        let task_dir = dir.join("task");
        let frames = vec![
            vad_gap_frame(5, 2000, 3000, "frames/old_a.jpg", None),
            vad_gap_frame(9, 4000, 5000, "frames/old_b.jpg", None),
        ];
        let metas = vec![
            FrameDetectionMeta {
                start_ms: 2000,
                end_ms: 3000,
                max_det_confidence: 0.9,
                frame_count: 1,
            },
            FrameDetectionMeta {
                start_ms: 4000,
                end_ms: 5000,
                max_det_confidence: 0.8,
                frame_count: 1,
            },
        ];
        let features = vec![
            vad_gap_feature(5, 2000, 3000),
            vad_gap_feature(9, 4000, 5000),
        ];
        let targets = vec![
            vad_gap_target(1000, 500, 1500),
            vad_gap_target(3450, 3100, 3800),
            vad_gap_target(6250, 6000, 6500),
        ];
        let mut seen_samples = Vec::new();
        let outcome = apply_vad_gap_rescues_with(
            &task_dir,
            frames,
            metas,
            features,
            &targets,
            |sample_ms| {
                seen_samples.push(sample_ms);
                Ok((vec![128u8; 16 * 16 * 3], 16, 16))
            },
            || false,
        );

        assert_eq!(seen_samples, vec![1000, 3450, 6250]);
        assert_eq!(outcome.candidates, 3);
        assert_eq!(outcome.rescued, 3);
        assert_eq!(outcome.skipped, 0);
        assert!(!outcome.cancelled);
        assert_eq!(outcome.frames.len(), 5);
        assert_eq!(outcome.frame_detection_meta.len(), 5);
        assert_eq!(outcome.features.len(), 2);

        let expected_times = [
            (500, 1500),
            (2000, 3000),
            (3100, 3800),
            (4000, 5000),
            (6000, 6500),
        ];
        for (idx, frame) in outcome.frames.iter().enumerate() {
            assert_eq!(frame.id, (idx + 1) as u32);
            assert_eq!((frame.start_ms, frame.end_ms), expected_times[idx]);
            let meta = &outcome.frame_detection_meta[idx];
            assert_eq!((meta.start_ms, meta.end_ms), (frame.start_ms, frame.end_ms));
        }
        for idx in [0usize, 2, 4] {
            let frame = &outcome.frames[idx];
            assert_eq!(
                frame.source.as_deref(),
                Some(vad_gap_rescue::FRAME_SOURCE_VAD_GAP_RESCUE)
            );
            let bytes = std::fs::read(task_dir.join(&frame.image)).expect("JPEG 存在");
            assert!(bytes.len() > 2 && bytes[0] == 0xFF && bytes[1] == 0xD8);
            assert_eq!(outcome.frame_detection_meta[idx].frame_count, 1);
        }
        for idx in [1usize, 3] {
            assert_eq!(outcome.frames[idx].source, None);
        }
        assert_eq!(outcome.frame_detection_meta[1].max_det_confidence, 0.9);
        assert_eq!(outcome.frame_detection_meta[3].max_det_confidence, 0.8);
        assert_eq!(outcome.features[0].frame_id, 2);
        assert_eq!(outcome.features[1].frame_id, 4);
        assert_eq!(
            outcome
                .features
                .iter()
                .map(|f| f.frame_id)
                .collect::<Vec<_>>(),
            vec![2, 4]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vad_gap_rescue_apply_skips_errors_and_honors_cancel() {
        let dir = vad_gap_test_dir("errors-cancel");
        let targets = vec![
            vad_gap_target(1200, 1000, 1400),
            vad_gap_target(2200, 2000, 2400),
            vad_gap_target(3200, 3000, 3400),
        ];
        let pixel = |w: u32, h: u32| (vec![32u8; (w as usize) * (h as usize) * 3], w, h);
        let outcome = apply_vad_gap_rescues_with(
            &dir.join("errors"),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            &targets,
            |sample_ms| {
                if sample_ms == 2200 {
                    Err(OcrError::Store("mock extract failure".into()))
                } else {
                    Ok(pixel(8, 8))
                }
            },
            || false,
        );
        assert_eq!(outcome.rescued, 2);
        assert_eq!(outcome.skipped, 1);
        assert!(!outcome.cancelled);
        assert_eq!(outcome.frames.len(), 2);
        assert_eq!(outcome.frame_detection_meta.len(), 2);
        let rescued_starts: Vec<u64> = outcome.frames.iter().map(|f| f.start_ms).collect();
        assert_eq!(rescued_starts, vec![1000, 3000]);

        let checks = std::cell::Cell::new(0usize);
        let extracted = std::cell::Cell::new(0usize);
        let cancel_outcome = apply_vad_gap_rescues_with(
            &dir.join("cancel"),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            &targets,
            |_sample_ms| {
                extracted.set(extracted.get() + 1);
                Ok(pixel(8, 8))
            },
            || {
                let current = checks.get();
                checks.set(current + 1);
                current >= 1
            },
        );
        assert_eq!(cancel_outcome.rescued, 1);
        assert_eq!(cancel_outcome.skipped, 2);
        assert!(cancel_outcome.cancelled);
        assert_eq!(extracted.get(), 1);
        assert_eq!(cancel_outcome.frames.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vad_gap_rescue_manifest_roundtrip_and_resume_recovery() {
        let dir = vad_gap_test_dir("manifest");
        let task_dir = dir.join("task");
        let frames = vec![
            vad_gap_frame(
                1,
                1000,
                1400,
                "frames/000001.jpg",
                Some(vad_gap_rescue::FRAME_SOURCE_VAD_GAP_RESCUE),
            ),
            vad_gap_frame(2, 2000, 2400, "frames/000002.jpg", None),
            vad_gap_frame(
                3,
                3000,
                3400,
                "frames/000003.jpg",
                Some(vad_gap_rescue::FRAME_SOURCE_VAD_GAP_RESCUE),
            ),
            vad_gap_frame(4, 4000, 4400, "frames/000004.jpg", None),
        ];
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        for frame in &frames {
            std::fs::write(task_dir.join(&frame.image), b"fake-jpeg").unwrap();
        }
        let video = VideoMeta {
            path: dir.join("movie.mp4"),
            width: 320,
            height: 240,
            duration_ms: 5000,
            fps: 2.0,
            bit_depth: None,
            codec: None,
            pix_fmt: None,
            container: None,
            audio_codec: None,
            subtitle_streams: Vec::new(),
        };
        let manifest = Manifest::new(
            video,
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            2,
            frames.clone(),
        );
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        validate_manifest_structure(&manifest, &task_dir).unwrap();
        let loaded = load_and_validate_manifest(&store, &task_dir).unwrap();
        assert_eq!(loaded.frames, frames);

        let classic = BatchRecord {
            batch_index: 0,
            first_id: 1,
            last_id: 2,
            mode: OcrMode::Bilingual,
            attempts: 1,
            items: vec![
                SubtitleItem {
                    id: 1,
                    zh: "c1".into(),
                    en: String::new(),
                },
                SubtitleItem {
                    id: 2,
                    zh: "c2".into(),
                    en: String::new(),
                },
            ],
        };
        let filtered = BatchRecord {
            batch_index: 1,
            first_id: 3,
            last_id: 3,
            mode: OcrMode::Bilingual,
            attempts: 1,
            items: vec![SubtitleItem {
                id: 3,
                zh: "f3".into(),
                en: String::new(),
            }],
        };
        store.append_result(&classic).unwrap();
        store.append_result(&filtered).unwrap();
        let (records, dropped) = store.load_results().unwrap();
        assert_eq!(dropped, 0);
        assert_eq!(records.len(), 2);

        let classic_only = recover_frame_resume_state(
            &loaded.frames,
            2,
            loaded.mode,
            std::slice::from_ref(&classic),
        );
        assert_eq!(
            classic_only
                .completed_items
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(classic_only.all_valid_records_classic);
        assert_eq!(classic_only.max_valid_batch_index, Some(0));
        assert!(classic_only.invalid_batch_indices.is_empty());

        let partial = recover_frame_resume_state(&loaded.frames, 2, loaded.mode, &records);
        assert_eq!(
            partial.completed_items.keys().copied().collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(!partial.all_valid_records_classic);
        assert_eq!(partial.max_valid_batch_index, Some(1));
        assert!(partial.invalid_batch_indices.is_empty());

        let legacy_dir = dir.join("legacy");
        std::fs::create_dir_all(legacy_dir.join("frames")).unwrap();
        for frame in &frames {
            std::fs::write(legacy_dir.join(&frame.image), b"fake-jpeg").unwrap();
        }
        let mut legacy_json = serde_json::to_value(&manifest).unwrap();
        for frame in legacy_json["frames"].as_array_mut().unwrap() {
            frame.as_object_mut().unwrap().remove("source");
        }
        let legacy_store = TaskStore::open(&legacy_dir).unwrap();
        std::fs::write(
            legacy_store.manifest_path(),
            serde_json::to_vec_pretty(&legacy_json).unwrap(),
        )
        .unwrap();
        let legacy = load_and_validate_manifest(&legacy_store, &legacy_dir).unwrap();
        assert_eq!(legacy.frames.len(), frames.len());
        for (loaded, original) in legacy.frames.iter().zip(frames.iter()) {
            assert_eq!(loaded.source, None);
            assert_eq!(loaded.id, original.id);
            assert_eq!(loaded.start_ms, original.start_ms);
            assert_eq!(loaded.end_ms, original.end_ms);
            assert_eq!(loaded.image, original.image);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
