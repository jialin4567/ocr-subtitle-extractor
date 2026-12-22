use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{OcrError, Result};
use crate::types::{
    Encoding, ExportMode, Segment, SubtitleAlignment, SubtitleWrap, OCR_FAILED_MARKER,
};
use crate::vad::SpeechSegment;

/// 导出前合并阈值：相邻文本一致且间隔 < 300ms。
pub const MERGE_GAP_MS: u64 = 300;
/// PGS 模式导出兜底合并阈值：仅合并间隔 <= 50ms 且文本完全相同的相邻字幕。
pub const PGS_MERGE_GAP_MS: u64 = 50;

/// SRT 时间戳：`HH:MM:SS,mmm`。
pub fn format_timestamp(ms: u64) -> String {
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1000;
    let milli = ms % 1000;
    format!("{h:02}:{m:02}:{s:02},{milli:03}")
}

/// 文本归一化：去首尾空白；纯空白视为空串。
fn clean(s: &str) -> &str {
    s.trim()
}

/// 比较用归一化：忽略空白与中英文标点，兼容“完全一致或仅差极个别标点”。
fn normalize_for_compare(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && !is_punctuation(*c))
        .collect()
}

fn is_punctuation(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '！'
            | '？'
            | '、'
            | '；'
            | '：'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '（'
            | '）'
            | '《'
            | '》'
            | '…'
            | '—'
            | '·'
            | ','
            | '.'
            | '!'
            | '?'
            | ';'
            | ':'
            | '"'
            | '\''
            | '('
            | ')'
            | '-'
            | '~'
    )
}

/// 按导出模式投影：单语模式先丢弃对应侧为空的条目，再做合并。
/// `[OCR_FAILED]` 占位在任意模式下都保留。
pub fn project_for_export(segments: &[Segment], mode: ExportMode) -> Vec<Segment> {
    segments
        .iter()
        .filter_map(|seg| {
            if seg.is_failure() {
                return Some(seg.clone());
            }
            match mode {
                ExportMode::Zh => (!clean(&seg.zh).is_empty()).then(|| Segment {
                    en: String::new(),
                    ..seg.clone()
                }),
                ExportMode::En => (!clean(&seg.en).is_empty()).then(|| Segment {
                    zh: String::new(),
                    ..seg.clone()
                }),
                ExportMode::Bilingual => Some(seg.clone()),
            }
        })
        .collect()
}

fn same_text(a: &Segment, b: &Segment) -> bool {
    let zh_a = normalize_for_compare(&a.zh);
    let zh_b = normalize_for_compare(&b.zh);
    let en_a = normalize_for_compare(&a.en);
    let en_b = normalize_for_compare(&b.en);
    let has_text = !(zh_a.is_empty() && en_a.is_empty());
    zh_a == zh_b && en_a == en_b && has_text
}

fn exact_same_text(a: &Segment, b: &Segment) -> bool {
    let zh_a = clean(&a.zh);
    let zh_b = clean(&b.zh);
    let en_a = clean(&a.en);
    let en_b = clean(&b.en);
    let has_text = !(zh_a.is_empty() && en_a.is_empty());
    zh_a == zh_b && en_a == en_b && has_text
}

fn can_merge_with_policy(
    prev: &Segment,
    cur: &Segment,
    max_gap_inclusive: u64,
    exact_only: bool,
) -> bool {
    if prev.is_failure() || cur.is_failure() {
        return false;
    }
    let gap = cur.start_ms.saturating_sub(prev.end_ms);
    let is_same = if exact_only {
        exact_same_text(prev, cur)
    } else {
        same_text(prev, cur)
    };
    is_same && gap <= max_gap_inclusive
}

/// 判断相邻两条字幕是否满足普通导出合并条件：非失败占位、同文本且间隔 < 300ms。
pub fn can_merge_adjacent(prev: &Segment, cur: &Segment) -> bool {
    can_merge_with_policy(prev, cur, MERGE_GAP_MS.saturating_sub(1), false)
}

fn merge_adjacent_inner(segments: &mut Vec<Segment>, max_gap_inclusive: u64, exact_only: bool) {
    if segments.len() < 2 {
        return;
    }
    let mut merged: Vec<Segment> = Vec::with_capacity(segments.len());
    for seg in segments.drain(..) {
        if let Some(last) = merged.last_mut() {
            if can_merge_with_policy(last, &seg, max_gap_inclusive, exact_only) {
                last.end_ms = last.end_ms.max(seg.end_ms);
                continue;
            }
        }
        merged.push(seg);
    }
    *segments = merged;
}

/// 相邻同文本且间隔 < 300ms 的合并（时间轴后处理统一收口）。
pub fn merge_adjacent(segments: &mut Vec<Segment>) {
    merge_adjacent_inner(segments, MERGE_GAP_MS.saturating_sub(1), false);
}

/// PGS 模式兜底合并：仅合并间隔 <= 50ms 且文本完全相同的相邻字幕，保留真实间隔重复台词。
pub fn merge_adjacent_pgs(segments: &mut Vec<Segment>) {
    merge_adjacent_inner(segments, PGS_MERGE_GAP_MS, true);
}

/// 单条字幕经 Silero VAD 时间轴精修后的逐段明细。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentVadAlignDetail {
    pub segment_index: usize,
    pub orig_start_ms: u64,
    pub orig_end_ms: u64,
    pub aligned_start_ms: u64,
    pub aligned_end_ms: u64,
    pub vad_covered: bool,
    pub start_snapped: bool,
    pub end_snapped: bool,
}

/// VAD 后置时间轴精修的聚合统计与逐段明细。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VadAlignStats {
    pub total_segments: usize,
    pub covered_segments: usize,
    pub uncovered_segments: usize,
    pub start_snapped_count: usize,
    pub end_snapped_count: usize,
    /// 所有字幕起止边界实际偏移量绝对值之和，用于计算平均偏移。
    pub total_abs_shift_ms: u64,
    pub details: Vec<SegmentVadAlignDetail>,
}

/// 过滤无效人声段（`end_ms <= start_ms`），按起点排序并合并重叠/相接区间。
fn normalize_vad_segments(vad_segments: &[SpeechSegment]) -> Vec<SpeechSegment> {
    let mut valid: Vec<SpeechSegment> = vad_segments
        .iter()
        .filter(|v| v.end_ms > v.start_ms)
        .cloned()
        .collect();
    valid.sort_unstable_by_key(|v| (v.start_ms, v.end_ms));
    let mut merged: Vec<SpeechSegment> = Vec::with_capacity(valid.len());
    for v in valid {
        if let Some(last) = merged.last_mut() {
            if v.start_ms <= last.end_ms {
                if v.end_ms > last.end_ms {
                    last.end_ms = v.end_ms;
                }
                continue;
            }
        }
        merged.push(v);
    }
    merged
}

/// 按候选优先级依次尝试吸附结果：双边 → 仅起点 → 仅终点 → 原时间戳。
/// `is_valid` 负责校验基础约束与收口幸存不变式；返回结果保持严格正时长语义。
fn resolve_snap_bounds(
    orig_start: u64,
    orig_end: u64,
    start_candidate: Option<u64>,
    end_candidate: Option<u64>,
    mut is_valid: impl FnMut(u64, u64) -> bool,
) -> (u64, u64, bool, bool) {
    for (start, end) in [
        (start_candidate, end_candidate),
        (start_candidate, None),
        (None, end_candidate),
        (None, None),
    ] {
        let new_start = start.unwrap_or(orig_start);
        let new_end = end.unwrap_or(orig_end);
        if is_valid(new_start, new_end) {
            return (
                new_start,
                new_end,
                new_start != orig_start,
                new_end != orig_end,
            );
        }
    }
    (orig_start, orig_end, false, false)
}

/// 使用 Silero VAD 人声段对视觉字幕时间轴执行有护栏的后置精修。
///
/// 仅微调 `start_ms` / `end_ms`，绝不删除或重排任何字幕段：
/// 1) 无真实重叠（`v.start_ms < e && v.end_ms > s`）的字幕完全保留原时间戳，不向邻近对白吸附；
/// 2) 仅在边界距重叠集合首起点 / 末终点不超过 `max_snap_ms` 时吸附对应边界；
/// 3) 吸附必须保持 `new_start < new_end`，否则整条回退；
/// 4) 原本不交叉的相邻段吸附后绝不产生新交叉（越过相邻段边界的吸附被拒绝）；
/// 5) 擦边重叠（过短或仅从前后探入不足一半）不计入覆盖，避免把短字幕吸成瞬态闪现；
/// 6) 原本可在 `apply_timeline_rules(min_duration_ms, min_gap_ms, video_duration_ms)`
///    下存活的段，吸附后仍保持可存活（与收口共用完整基线幸存校验，含片长规则）。
pub fn align_segments_with_vad(
    segments: &mut [Segment],
    vad_segments: &[SpeechSegment],
    max_snap_ms: u64,
    min_duration_ms: u64,
    min_gap_ms: u64,
    video_duration_ms: u64,
) -> VadAlignStats {
    let normalized_vad = normalize_vad_segments(vad_segments);
    let mut stats = VadAlignStats {
        total_segments: segments.len(),
        details: Vec::with_capacity(segments.len()),
        ..VadAlignStats::default()
    };
    if segments.is_empty() {
        return stats;
    }

    let orig_times: Vec<(u64, u64)> = segments
        .iter()
        .map(|seg| (seg.start_ms, seg.end_ms))
        .collect();
    let baseline_survivors =
        timeline_survivor_mask(segments, min_duration_ms, min_gap_ms, video_duration_ms);
    let has_baseline_survivors = baseline_survivors.iter().any(|&survives| survives);
    let mut details: Vec<Option<SegmentVadAlignDetail>> = vec![None; segments.len()];
    // 仅对有效段按真实时间顺序排序；退化段保持原样，且不参与邻接护栏计算。
    let mut valid_order: Vec<usize> = Vec::with_capacity(segments.len());
    for (idx, &(orig_start, orig_end)) in orig_times.iter().enumerate() {
        if orig_end <= orig_start {
            details[idx] = Some(SegmentVadAlignDetail {
                segment_index: idx,
                orig_start_ms: orig_start,
                orig_end_ms: orig_end,
                aligned_start_ms: orig_start,
                aligned_end_ms: orig_end,
                vad_covered: false,
                start_snapped: false,
                end_snapped: false,
            });
        } else {
            valid_order.push(idx);
        }
    }
    valid_order.sort_unstable_by_key(|&idx| (orig_times[idx].0, orig_times[idx].1, idx));
    let mut prev_aligned_end: Option<u64> = None;

    for (pos, &idx) in valid_order.iter().enumerate() {
        let (orig_start, orig_end) = orig_times[idx];
        let prev_orig_end = pos
            .checked_sub(1)
            .map(|prev_pos| orig_times[valid_order[prev_pos]].1);
        let next_orig_start = valid_order
            .get(pos + 1)
            .map(|&next_idx| orig_times[next_idx].0);

        let orig_dur = orig_end.saturating_sub(orig_start);
        let min_overlap_ms = 100u64.min((orig_dur / 3).max(1));
        let mut first_overlap_start: Option<u64> = None;
        let mut last_overlap_end = 0u64;
        let mut covered = false;
        for vad in &normalized_vad {
            let ov_start = orig_start.max(vad.start_ms);
            let ov_end = orig_end.min(vad.end_ms);
            if ov_end <= ov_start {
                continue;
            }
            let overlap_ms = ov_end - ov_start;
            if overlap_ms < min_overlap_ms {
                continue;
            }
            // 纯蹭前句尾巴：从前面探入且未覆盖本段一半。
            let edge_overlap_cap = 200u64.min(orig_dur / 2);
            if vad.start_ms < orig_start && vad.end_ms < orig_end && overlap_ms < edge_overlap_cap {
                continue;
            }
            // 纯蹭后句开头：从后面探入且未覆盖本段一半。
            if vad.start_ms > orig_start && vad.end_ms > orig_end && overlap_ms < edge_overlap_cap {
                continue;
            }
            if first_overlap_start.is_none() {
                first_overlap_start = Some(vad.start_ms);
            }
            last_overlap_end = last_overlap_end.max(vad.end_ms);
            covered = true;
        }

        let mut start_candidate = None;
        let mut end_candidate = None;
        if covered && max_snap_ms > 0 {
            let first_start = first_overlap_start.unwrap_or(orig_start);

            if first_start != orig_start && first_start.abs_diff(orig_start) <= max_snap_ms {
                let allowed = match prev_orig_end {
                    None => true,
                    Some(prev_orig_end) => {
                        let prev_end = prev_aligned_end.unwrap_or(prev_orig_end);
                        if prev_orig_end <= orig_start {
                            // 原本不交叉：起点吸附不得越过真实前驱对齐后的终点。
                            first_start >= prev_end
                        } else {
                            // 原本已重叠：不使重叠进一步恶化。
                            first_start >= orig_start
                        }
                    }
                };
                if allowed {
                    start_candidate = Some(first_start);
                }
            }

            if last_overlap_end != orig_end && last_overlap_end.abs_diff(orig_end) <= max_snap_ms {
                let allowed = match next_orig_start {
                    Some(next_start) => {
                        if orig_end <= next_start {
                            // 原本不交叉：终点吸附不得越过真实后继原始起点。
                            last_overlap_end <= next_start
                        } else {
                            // 原本已重叠：不使重叠进一步恶化。
                            last_overlap_end <= orig_end
                        }
                    }
                    None => true,
                };
                if allowed {
                    end_candidate = Some(last_overlap_end);
                }
            }
        }

        let (new_start, new_end, start_snapped, end_snapped) = resolve_snap_bounds(
            orig_start,
            orig_end,
            start_candidate,
            end_candidate,
            |new_start, new_end| {
                if new_start >= new_end {
                    return false;
                }
                if new_start == orig_start && new_end == orig_end {
                    return true;
                }
                if !has_baseline_survivors {
                    return true;
                }
                let old_start = segments[idx].start_ms;
                let old_end = segments[idx].end_ms;
                segments[idx].start_ms = new_start;
                segments[idx].end_ms = new_end;
                let survivors = timeline_survivor_mask(
                    segments,
                    min_duration_ms,
                    min_gap_ms,
                    video_duration_ms,
                );
                segments[idx].start_ms = old_start;
                segments[idx].end_ms = old_end;
                baseline_survivors
                    .iter()
                    .zip(survivors.iter())
                    .all(|(&baseline, &now)| !baseline || now)
            },
        );
        let seg = &mut segments[idx];
        seg.start_ms = new_start;
        seg.end_ms = new_end;

        if covered {
            stats.covered_segments += 1;
        }
        if start_snapped {
            stats.start_snapped_count += 1;
        }
        if end_snapped {
            stats.end_snapped_count += 1;
        }
        stats.total_abs_shift_ms = stats
            .total_abs_shift_ms
            .saturating_add(new_start.abs_diff(orig_start))
            .saturating_add(new_end.abs_diff(orig_end));
        details[idx] = Some(SegmentVadAlignDetail {
            segment_index: idx,
            orig_start_ms: orig_start,
            orig_end_ms: orig_end,
            aligned_start_ms: new_start,
            aligned_end_ms: new_end,
            vad_covered: covered,
            start_snapped,
            end_snapped,
        });
        prev_aligned_end = Some(new_end);
    }

    stats.details = details
        .into_iter()
        .map(|detail| detail.expect("每个下标都已生成对齐明细"))
        .collect();
    stats.uncovered_segments = stats.total_segments - stats.covered_segments;
    stats
}

/// 对同一字幕轨道的已合并段落依次执行精细时间轴收口：
/// 1) 已知视频总时长（video_duration_ms > 0）时：丢弃 start_ms >= video_duration_ms 的片外段，
///    并将 end_ms 截断到 video_duration_ms（保证 start_ms <= end_ms <= video_duration_ms）。
/// 2) 过滤非失败占位且持续时长 end_ms - start_ms < min_duration_ms 的瞬时闪现段
///    （保留 `[OCR_FAILED]` 失败占位以便用户感知接口报错，但仍确保其 start_ms <= end_ms <= video_duration_ms）。
/// 3) 当 min_gap_ms > 0 时，按 (start_ms, end_ms) 稳定排序后从后往前扫描：
///    对当前段与已保留的下一段，若 prev.end_ms > next.start_ms.saturating_sub(min_gap_ms)，
///    将 prev.end_ms 退让至该安全结束上限，同时严防倒挂：不低于 prev.start_ms，
///    绝不产生 end_ms < start_ms。
/// 4) 按退让后的最终时长过滤普通短段；被丢弃的当前段不得参与裁剪更前一段，
///    保留 `[OCR_FAILED]` 占位的最短时长豁免。
///
/// 注意：min_gap_ms 退让仅应由调用方按单轨道执行，避免上下双语多轨道互相裁剪。
pub fn apply_timeline_rules(
    segments: Vec<Segment>,
    min_duration_ms: u64,
    min_gap_ms: u64,
    video_duration_ms: u64,
) -> Vec<Segment> {
    apply_timeline_rules_indexed(&segments, min_duration_ms, min_gap_ms, video_duration_ms)
        .into_iter()
        .map(|(_, seg)| seg)
        .collect()
}

/// 与 [`apply_timeline_rules`] 共用同一套收口逻辑，并保留每条幸存段在输入中的原始下标。
pub(crate) fn apply_timeline_rules_indexed(
    segments: &[Segment],
    min_duration_ms: u64,
    min_gap_ms: u64,
    video_duration_ms: u64,
) -> Vec<(usize, Segment)> {
    let mut candidates: Vec<(usize, Segment)> = Vec::with_capacity(segments.len());
    for (idx, seg) in segments.iter().enumerate() {
        let mut seg = seg.clone();
        if seg.start_ms > seg.end_ms {
            continue;
        }
        if video_duration_ms > 0 {
            if seg.start_ms >= video_duration_ms {
                continue;
            }
            seg.end_ms = seg.end_ms.min(video_duration_ms);
        }
        if seg.start_ms > seg.end_ms {
            continue;
        }
        candidates.push((idx, seg));
    }
    if min_gap_ms > 0 {
        candidates.sort_by_key(|(_, seg)| (seg.start_ms, seg.end_ms));
    }
    let mut kept_rev: Vec<(usize, Segment)> = Vec::with_capacity(candidates.len());
    let mut next_start_ms: Option<u64> = None;
    for (idx, mut seg) in candidates.into_iter().rev() {
        if min_gap_ms > 0 {
            if let Some(next_start) = next_start_ms {
                let max_end = next_start.saturating_sub(min_gap_ms);
                if seg.end_ms > max_end {
                    seg.end_ms = max_end.max(seg.start_ms);
                }
            }
        }
        if !seg.is_failure()
            && min_duration_ms > 0
            && seg.end_ms.saturating_sub(seg.start_ms) < min_duration_ms
        {
            continue;
        }
        next_start_ms = Some(seg.start_ms);
        kept_rev.push((idx, seg));
    }
    kept_rev.reverse();
    kept_rev
}

/// 标记每条输入段经 [`apply_timeline_rules`] 收口后是否仍存活（按原始索引返回）。
fn timeline_survivor_mask(
    segments: &[Segment],
    min_duration_ms: u64,
    min_gap_ms: u64,
    video_duration_ms: u64,
) -> Vec<bool> {
    let mut mask = vec![false; segments.len()];
    for (idx, _) in
        apply_timeline_rules_indexed(segments, min_duration_ms, min_gap_ms, video_duration_ms)
    {
        mask[idx] = true;
    }
    mask
}

/// 依据导出模式组装单条字幕正文（双语：中文在上、英文在下；空侧不留空行）。
fn compose_body(seg: &Segment, mode: ExportMode) -> Option<String> {
    // 任意导出模式下失败占位都保留时间轴与标记。
    if seg.is_failure() {
        return Some(OCR_FAILED_MARKER.to_string());
    }
    let zh = clean(&seg.zh);
    let en = clean(&seg.en);
    match mode {
        ExportMode::Zh => (!zh.is_empty()).then(|| zh.to_string()),
        ExportMode::En => (!en.is_empty()).then(|| en.to_string()),
        ExportMode::Bilingual => match (zh.is_empty(), en.is_empty()) {
            (true, true) => None,
            (false, true) => Some(zh.to_string()),
            (true, false) => Some(en.to_string()),
            (false, false) => Some(format!("{zh}\n{en}")),
        },
    }
}

/// 带位置标签的字幕条目：同一条文本在导出时使用指定九宫格位置。
#[derive(Debug, Clone, PartialEq)]
pub struct AlignedSegment {
    pub segment: Segment,
    pub alignment: SubtitleAlignment,
}

impl AlignedSegment {
    pub fn new(segment: Segment, alignment: SubtitleAlignment) -> Self {
        Self { segment, alignment }
    }
}

impl From<Segment> for AlignedSegment {
    fn from(segment: Segment) -> Self {
        Self {
            segment,
            alignment: SubtitleAlignment::default(),
        }
    }
}

/// 为一组字幕统一附加位置标签。
pub fn with_alignment(segments: Vec<Segment>, alignment: SubtitleAlignment) -> Vec<AlignedSegment> {
    segments
        .into_iter()
        .map(|segment| AlignedSegment::new(segment, alignment))
        .collect()
}

/// 按行给字幕正文套首尾包装；必须在 [`with_alignment`] 之前调用，
/// 保证最终输出形如 `{\an8}(文本)` 而不是 `({\an8}...)`。
pub fn apply_wrap(segments: Vec<Segment>, wrap: &SubtitleWrap) -> Vec<Segment> {
    if wrap.is_empty() {
        return segments;
    }
    segments
        .into_iter()
        .map(|mut segment| {
            segment.zh = wrap.apply(&segment.zh);
            segment.en = wrap.apply(&segment.en);
            segment
        })
        .collect()
}

/// 跨区域合并前的字幕条目：携带来源区域槽位、类型、位置与置信度。
#[derive(Debug, Clone, PartialEq)]
pub struct RegionSegmentEntry {
    pub aligned: AlignedSegment,
    /// `apply_wrap` 之前的原始正文；为 `None` 时回退到 `aligned.segment`。
    pub raw_segment: Option<Segment>,
    pub slot: u8,
    pub is_anchor: bool,
    pub center_x: f32,
    pub center_y: f32,
    pub confidence: f32,
    pub order_index: usize,
}

/// 按导出模式保留语言侧边界的比较文本；双语两侧绝不跨侧拼接。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default)]
struct CompareText {
    zh: String,
    en: String,
}

impl CompareText {
    fn is_empty(&self) -> bool {
        self.zh.is_empty() && self.en.is_empty()
    }

    fn norm_chars(&self) -> usize {
        self.zh.chars().count() + self.en.chars().count()
    }
}

fn comparison_segment(entry: &RegionSegmentEntry) -> &Segment {
    entry.raw_segment.as_ref().unwrap_or(&entry.aligned.segment)
}

fn comparison_text(segment: &Segment, mode: ExportMode) -> CompareText {
    match mode {
        ExportMode::Zh => CompareText {
            zh: normalize_for_compare(&segment.zh),
            en: String::new(),
        },
        ExportMode::En => CompareText {
            zh: String::new(),
            en: normalize_for_compare(&segment.en),
        },
        ExportMode::Bilingual => CompareText {
            zh: normalize_for_compare(&segment.zh),
            en: normalize_for_compare(&segment.en),
        },
    }
}

fn comparison_raw_chars(segment: &Segment, mode: ExportMode) -> usize {
    match mode {
        ExportMode::Zh => segment.zh.chars().count(),
        ExportMode::En => segment.en.chars().count(),
        ExportMode::Bilingual => segment.zh.chars().count() + segment.en.chars().count(),
    }
}

fn levenshtein_chars(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

fn similar_export_text(norm_a: &str, norm_b: &str) -> bool {
    if norm_a == norm_b {
        return true;
    }
    let chars_a: Vec<char> = norm_a.chars().collect();
    let chars_b: Vec<char> = norm_b.chars().collect();
    let max_len = chars_a.len().max(chars_b.len());
    if max_len == 0 {
        return false;
    }
    let min_len = chars_a.len().min(chars_b.len());
    let dist = levenshtein_chars(&chars_a, &chars_b);
    let similarity = 1.0 - (dist as f64) / (max_len as f64);
    if similarity >= 0.85 {
        return true;
    }
    if min_len >= 2 {
        let (shorter, longer) = if chars_a.len() <= chars_b.len() {
            (&chars_a, &chars_b)
        } else {
            (&chars_b, &chars_a)
        };
        if (min_len as f64) / (max_len as f64) >= 0.70 {
            let is_substring = longer
                .windows(shorter.len())
                .any(|window| window == shorter.as_slice());
            if is_substring {
                return true;
            }
        }
    }
    false
}

fn similar_compare_side(a: &str, b: &str) -> bool {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => true,
        (false, false) => similar_export_text(a, b),
        _ => false,
    }
}

fn similar_comparison_text(a: &CompareText, b: &CompareText) -> bool {
    similar_compare_side(&a.zh, &b.zh) && similar_compare_side(&a.en, &b.en)
}

fn time_windows_overlap(a: &Segment, b: &Segment) -> bool {
    if a.end_ms < a.start_ms || b.end_ms < b.start_ms {
        return false;
    }
    let dur_a = a.end_ms - a.start_ms;
    let dur_b = b.end_ms - b.start_ms;
    let min_dur = dur_a.min(dur_b);
    let overlap = a
        .end_ms
        .min(b.end_ms)
        .saturating_sub(a.start_ms.max(b.start_ms));
    let overlap_match = min_dur > 0 && (overlap as u128) * 100 >= (min_dur as u128) * 60;
    let bounds_close = a.start_ms.abs_diff(b.start_ms) <= 300 && a.end_ms.abs_diff(b.end_ms) <= 300;
    overlap_match || bounds_close
}

fn is_cross_region_duplicate(
    a: &RegionSegmentEntry,
    text_a: &CompareText,
    b: &RegionSegmentEntry,
    text_b: &CompareText,
) -> bool {
    if a.slot == b.slot {
        return false;
    }
    let seg_a = comparison_segment(a);
    let seg_b = comparison_segment(b);
    if seg_a.is_failure() || seg_b.is_failure() {
        return false;
    }
    if text_a.is_empty() || text_b.is_empty() {
        return false;
    }
    time_windows_overlap(seg_a, seg_b) && similar_comparison_text(text_a, text_b)
}

fn finite_confidence(value: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

fn y_bucket(center_y: f32) -> i32 {
    let clamped = if center_y.is_nan() {
        0.0
    } else {
        center_y.clamp(0.0, 1.0)
    };
    (clamped / 0.04).round() as i32
}

fn x_bucket(center_x: f32) -> i32 {
    let clamped = if center_x.is_nan() {
        0.0
    } else {
        center_x.clamp(0.0, 1.0)
    };
    (clamped * 1000.0).round() as i32
}

struct PreparedRegionEntry {
    entry: RegionSegmentEntry,
    compare: CompareText,
    norm_chars: usize,
    raw_chars: usize,
    confidence: f32,
}

/// 相邻跨区域冲突对的成对优先规则（仅用于直接冲突边，不用于 `sort_by`）。
fn region_entry_beats(a: &PreparedRegionEntry, b: &PreparedRegionEntry) -> bool {
    if a.entry.is_anchor != b.entry.is_anchor {
        return a.entry.is_anchor;
    }
    if (a.confidence - b.confidence).abs() > 0.05 {
        return a.confidence > b.confidence;
    }
    if a.norm_chars != b.norm_chars {
        return a.norm_chars > b.norm_chars;
    }
    if a.raw_chars != b.raw_chars {
        return a.raw_chars > b.raw_chars;
    }
    if a.entry.slot != b.entry.slot {
        return a.entry.slot < b.entry.slot;
    }
    if a.entry.order_index != b.entry.order_index {
        return a.entry.order_index < b.entry.order_index;
    }
    a.compare < b.compare
}

/// 确定性全序：用于在多个未支配候选中选唯一最优，及容差环路的兜底。
fn region_entry_full_order(a: &PreparedRegionEntry, b: &PreparedRegionEntry) -> std::cmp::Ordering {
    b.entry
        .is_anchor
        .cmp(&a.entry.is_anchor)
        .then_with(|| b.norm_chars.cmp(&a.norm_chars))
        .then_with(|| b.confidence.total_cmp(&a.confidence))
        .then_with(|| b.raw_chars.cmp(&a.raw_chars))
        .then_with(|| a.entry.slot.cmp(&b.entry.slot))
        .then_with(|| a.entry.order_index.cmp(&b.entry.order_index))
        .then_with(|| a.compare.cmp(&b.compare))
        .then_with(|| {
            a.entry
                .aligned
                .segment
                .start_ms
                .cmp(&b.entry.aligned.segment.start_ms)
        })
        .then_with(|| {
            a.entry
                .aligned
                .segment
                .end_ms
                .cmp(&b.entry.aligned.segment.end_ms)
        })
        .then_with(|| a.entry.center_y.total_cmp(&b.entry.center_y))
        .then_with(|| a.entry.center_x.total_cmp(&b.entry.center_x))
}

/// 在剩余节点的有向 `beats` 图上求源强连通分量（无来自其他 SCC 的入边）节点集合。
/// 仅用于“无未支配节点”的环路兜底，防止下游节点绕过成对规则入选。
fn source_scc_candidates(
    prepared: &[PreparedRegionEntry],
    adjacency: &[Vec<usize>],
    remaining: &[usize],
    alive: &[bool],
) -> Vec<usize> {
    let len = prepared.len();
    let mut directed = vec![Vec::new(); len];
    let mut reverse = vec![Vec::new(); len];
    for &node in remaining {
        for &neighbor in &adjacency[node] {
            if alive[neighbor] && region_entry_beats(&prepared[node], &prepared[neighbor]) {
                directed[node].push(neighbor);
                reverse[neighbor].push(node);
            }
        }
    }

    let mut visited = vec![false; len];
    let mut finish_order = Vec::with_capacity(remaining.len());
    for &start in remaining {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        let mut stack = vec![(start, 0usize)];
        while let Some(&(node, edge_index)) = stack.last() {
            if edge_index < directed[node].len() {
                let next = directed[node][edge_index];
                if let Some(top) = stack.last_mut() {
                    top.1 = edge_index + 1;
                }
                if !visited[next] {
                    visited[next] = true;
                    stack.push((next, 0));
                }
            } else {
                finish_order.push(node);
                stack.pop();
            }
        }
    }

    let mut component = vec![usize::MAX; len];
    let mut component_count = 0usize;
    for &start in finish_order.iter().rev() {
        if component[start] != usize::MAX {
            continue;
        }
        let id = component_count;
        component_count += 1;
        component[start] = id;
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            for &previous in &reverse[node] {
                if component[previous] == usize::MAX {
                    component[previous] = id;
                    stack.push(previous);
                }
            }
        }
    }

    let mut has_incoming = vec![false; component_count];
    for &node in remaining {
        for &neighbor in &directed[node] {
            let from = component[node];
            let to = component[neighbor];
            if from != to {
                has_incoming[to] = true;
            }
        }
    }
    remaining
        .iter()
        .copied()
        .filter(|&node| !has_incoming[component[node]])
        .collect()
}

/// 跨区域去重仲裁并按确定性位置顺序排序；返回最终条目与每个 slot 的幸存导出条数。
///
/// 去重仅发生在不同 slot 之间，同区域字幕绝不互相删除，失败占位也豁免。
/// 先建立跨区域冲突图，再在每个连通分量内按成对规则局部淘汰，保证无关字幕
/// 不改变冲突对结果且与输入顺序无关。
pub fn dedup_and_sort_cross_region(
    entries: Vec<RegionSegmentEntry>,
    export: ExportMode,
) -> (Vec<AlignedSegment>, BTreeMap<u8, usize>) {
    let mut counts: BTreeMap<u8, usize> = BTreeMap::new();
    for entry in &entries {
        counts.entry(entry.slot).or_insert(0);
    }
    if entries.is_empty() {
        return (Vec::new(), counts);
    }

    let prepared: Vec<PreparedRegionEntry> = entries
        .into_iter()
        .map(|entry| {
            let (compare, raw_chars) = {
                let segment = comparison_segment(&entry);
                (
                    comparison_text(segment, export),
                    comparison_raw_chars(segment, export),
                )
            };
            let norm_chars = compare.norm_chars();
            let confidence = finite_confidence(entry.confidence);
            PreparedRegionEntry {
                entry,
                compare,
                norm_chars,
                raw_chars,
                confidence,
            }
        })
        .collect();
    let len = prepared.len();

    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); len];
    for i in 0..len {
        for j in (i + 1)..len {
            if is_cross_region_duplicate(
                &prepared[i].entry,
                &prepared[i].compare,
                &prepared[j].entry,
                &prepared[j].compare,
            ) {
                adjacency[i].push(j);
                adjacency[j].push(i);
            }
        }
    }

    let mut visited = vec![false; len];
    let mut survives = vec![false; len];
    for start in 0..len {
        if visited[start] {
            continue;
        }
        let mut component = Vec::new();
        let mut stack = vec![start];
        visited[start] = true;
        while let Some(node) = stack.pop() {
            component.push(node);
            for &neighbor in &adjacency[node] {
                if !visited[neighbor] {
                    visited[neighbor] = true;
                    stack.push(neighbor);
                }
            }
        }

        let mut alive = vec![false; len];
        for &node in &component {
            alive[node] = true;
        }
        let mut remaining = component;
        while !remaining.is_empty() {
            let mut winner: Option<usize> = None;
            for &candidate in &remaining {
                let dominated = adjacency[candidate].iter().any(|&neighbor| {
                    alive[neighbor] && region_entry_beats(&prepared[neighbor], &prepared[candidate])
                });
                if dominated {
                    continue;
                }
                winner = Some(match winner {
                    None => candidate,
                    Some(current) => {
                        if region_entry_full_order(&prepared[candidate], &prepared[current])
                            == std::cmp::Ordering::Less
                        {
                            candidate
                        } else {
                            current
                        }
                    }
                });
            }
            let winner = winner.unwrap_or_else(|| {
                let sources = source_scc_candidates(&prepared, &adjacency, &remaining, &alive);
                sources
                    .into_iter()
                    .min_by(|&a, &b| region_entry_full_order(&prepared[a], &prepared[b]))
                    .expect("源强连通分量非空")
            });
            survives[winner] = true;

            for &node in &remaining {
                alive[node] = false;
            }
            let mut next = Vec::with_capacity(remaining.len().saturating_sub(1));
            for &node in &remaining {
                if node == winner || adjacency[winner].contains(&node) {
                    continue;
                }
                alive[node] = true;
                next.push(node);
            }
            remaining = next;
        }
    }

    let mut kept: Vec<PreparedRegionEntry> = prepared
        .into_iter()
        .enumerate()
        .filter_map(|(index, item)| survives[index].then_some(item))
        .collect();

    kept.sort_by(|a, b| {
        (
            a.entry.aligned.segment.start_ms,
            y_bucket(a.entry.center_y),
            x_bucket(a.entry.center_x),
            a.entry.aligned.segment.end_ms,
            a.entry.slot,
            a.entry.order_index,
        )
            .cmp(&(
                b.entry.aligned.segment.start_ms,
                y_bucket(b.entry.center_y),
                x_bucket(b.entry.center_x),
                b.entry.aligned.segment.end_ms,
                b.entry.slot,
                b.entry.order_index,
            ))
            .then_with(|| a.compare.cmp(&b.compare))
            .then_with(|| a.entry.is_anchor.cmp(&b.entry.is_anchor))
            .then_with(|| a.confidence.total_cmp(&b.confidence))
            .then_with(|| a.entry.center_y.total_cmp(&b.entry.center_y))
            .then_with(|| a.entry.center_x.total_cmp(&b.entry.center_x))
    });

    let mut aligned_entries = Vec::with_capacity(kept.len());
    for item in kept {
        if compose_body(&item.entry.aligned.segment, export).is_some() {
            *counts.entry(item.entry.slot).or_insert(0) += 1;
        }
        aligned_entries.push(item.entry.aligned);
    }
    (aligned_entries, counts)
}

/// 将多组字幕按 `(start_ms, end_ms)` 合并排序；稳定排序保证同一时间的先后顺序。
pub fn sort_aligned(entries: &mut [AlignedSegment]) {
    entries.sort_by_key(|e| (e.segment.start_ms, e.segment.end_ms));
}

/// 给正文追加位置标签；空文本不追加。
fn apply_alignment(body: &str, alignment: SubtitleAlignment) -> String {
    match alignment.as_srt_tag() {
        Some(tag) if !body.is_empty() => format!("{tag}{body}"),
        _ => body.to_string(),
    }
}

/// 渲染 SRT 文本；全空条目跳过、序号连续。
pub fn render_srt(segments: &[Segment], mode: ExportMode) -> String {
    let entries: Vec<AlignedSegment> = segments.iter().cloned().map(AlignedSegment::from).collect();
    render_srt_aligned(&entries, mode)
}

/// 统计实际会导出的 SRT 字幕段数（不依赖渲染文本中的 `" --> "` 匹配）。
pub fn count_exported_segments(entries: &[AlignedSegment], mode: ExportMode) -> usize {
    entries
        .iter()
        .filter(|entry| compose_body(&entry.segment, mode).is_some())
        .count()
}

/// 渲染带位置标签的 SRT 文本并返回 `(SRT 文本, 实际导出段数)`；正文中的合法 `\n` 换行原样保留。
pub fn render_srt_aligned_with_count(
    entries: &[AlignedSegment],
    mode: ExportMode,
) -> (String, usize) {
    let mut out = String::new();
    let mut index = 0usize;
    for entry in entries {
        let Some(body) = compose_body(&entry.segment, mode) else {
            continue;
        };
        index += 1;
        let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
        let body = collapse_blank_lines(&normalized);
        out.push_str(&format!(
            "{index}\n{} --> {}\n{}\n\n",
            format_timestamp(entry.segment.start_ms),
            format_timestamp(entry.segment.end_ms),
            apply_alignment(&body, entry.alignment)
        ));
    }
    (out, index)
}

/// 渲染带位置标签的 SRT 文本；正文中的合法 `\n` 换行原样保留。
pub fn render_srt_aligned(entries: &[AlignedSegment], mode: ExportMode) -> String {
    render_srt_aligned_with_count(entries, mode).0
}

/// 移除正文内的空行，避免提前终止 SRT 块（块间空行仍由渲染统一添加）。
fn collapse_blank_lines(text: &str) -> String {
    text.split('\n')
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 编码落盘字节：UTF-8 或 UTF-8 with BOM。
pub fn encode_text(text: &str, encoding: Encoding) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() + 3);
    if encoding == Encoding::Utf8Bom {
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

/// 写入 SRT 文件（原子替换）。
pub fn write_srt(
    path: &std::path::Path,
    segments: &[Segment],
    mode: ExportMode,
    encoding: Encoding,
) -> Result<()> {
    let entries: Vec<AlignedSegment> = segments.iter().cloned().map(AlignedSegment::from).collect();
    write_srt_aligned(path, &entries, mode, encoding)
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 基于完整原文件名生成同目录唯一临时路径（`<orig_name>.tmp.<pid>.<seq>`），避免不同扩展名碰撞。
fn temp_path_for(path: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut tmp_name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| OsString::from("output.srt"));
    tmp_name.push(format!(".tmp.{pid}.{seq}"));
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// 写入带位置标签的 SRT 文件（原子替换）。
pub fn write_srt_aligned(
    path: &std::path::Path,
    entries: &[AlignedSegment],
    mode: ExportMode,
    encoding: Encoding,
) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(OcrError::Config("输出路径为空".into()));
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let text = render_srt_aligned(entries, mode);
    let bytes = encode_text(&text, encoding);
    let tmp = temp_path_for(path);
    let write_res: std::io::Result<()> = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_srt_formatted() {
        assert_eq!(format_timestamp(0), "00:00:00,000");
        assert_eq!(format_timestamp(3_723_456), "01:02:03,456");
    }

    #[test]
    fn bilingual_body_puts_zh_first() {
        let seg = Segment {
            start_ms: 1000,
            end_ms: 2000,
            zh: "你好".into(),
            en: "Hello".into(),
        };
        assert_eq!(
            compose_body(&seg, ExportMode::Bilingual).unwrap(),
            "你好\nHello"
        );
        assert_eq!(
            compose_body(
                &Segment {
                    start_ms: 0,
                    end_ms: 1,
                    zh: String::new(),
                    en: "Hi".into()
                },
                ExportMode::Zh
            ),
            None
        );
    }

    #[test]
    fn merge_closes_small_gaps_only() {
        let mut segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 1000,
                zh: "你好".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1200,
                end_ms: 1500,
                zh: "你好".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 5000,
                end_ms: 6000,
                zh: "再见".into(),
                en: String::new(),
            },
        ];
        merge_adjacent(&mut segs);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].end_ms, 1500);
    }

    #[test]
    fn punctuation_only_difference_merges_but_boundary_does_not() {
        let mut segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 1000,
                zh: "你好，世界".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1299,
                end_ms: 1500,
                zh: "你好世界".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1800,
                end_ms: 1900,
                zh: "你好世界！".into(),
                en: String::new(),
            },
        ];
        merge_adjacent(&mut segs);
        // 第一条与第二条（间隔 299ms、仅标点差异）合并；第三条间隔 300ms 不合并
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].end_ms, 1500);
        assert_eq!(segs[1].start_ms, 1800);
    }

    #[test]
    fn bilingual_drops_missing_side_without_blank_line() {
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "中文".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 600,
                end_ms: 900,
                zh: String::new(),
                en: "English".into(),
            },
        ];
        let text = render_srt(&segs, ExportMode::Bilingual);
        assert!(
            text.contains("1\n00:00:00,000 --> 00:00:00,500\n中文\n\n"),
            "{text}"
        );
        assert!(
            text.contains("2\n00:00:00,600 --> 00:00:00,900\nEnglish\n\n"),
            "{text}"
        );
        assert!(!text.contains("中文\n\nEnglish"));
    }

    #[test]
    fn bilingual_mode_exports_auto_results_from_either_slot() {
        // auto 模式单语结果可能落在 zh 或 en；Bilingual（全部/原样）必须都完整输出。
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "中文字幕".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 600,
                end_ms: 900,
                zh: String::new(),
                en: "안녕하세요".into(),
            },
        ];
        let text = render_srt(&segs, ExportMode::Bilingual);
        assert!(text.contains("中文字幕"), "{text}");
        assert!(text.contains("안녕하세요"), "{text}");
        assert_eq!(text.matches(" --> ").count(), 2, "{text}");
    }

    #[test]
    fn failure_marker_survives_every_export_mode() {
        let segs = vec![Segment {
            start_ms: 100,
            end_ms: 400,
            zh: OCR_FAILED_MARKER.into(),
            en: String::new(),
        }];
        for mode in [ExportMode::Zh, ExportMode::En, ExportMode::Bilingual] {
            let text = render_srt(&segs, mode);
            assert!(
                text.contains(OCR_FAILED_MARKER),
                "模式 {mode:?} 丢失失败占位：{text}"
            );
            assert_eq!(text.matches(" --> ").count(), 1);
        }
    }

    #[test]
    fn single_language_projection_happens_before_merge() {
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 1000,
                zh: "中文".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1100,
                end_ms: 1500,
                zh: "中文".into(),
                en: String::new(),
            },
        ];
        // 英文模式先投影为空，不得导出任何字幕。
        let projected = project_for_export(&segs, ExportMode::En);
        assert!(projected.is_empty());
        // 中文模式投影后再合并。
        let mut projected = project_for_export(&segs, ExportMode::Zh);
        merge_adjacent(&mut projected);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].end_ms, 1500);
    }

    #[test]
    fn body_blank_lines_are_collapsed() {
        let segs = vec![Segment {
            start_ms: 0,
            end_ms: 500,
            zh: "第一行\n\n\n第二行".into(),
            en: String::new(),
        }];
        let text = render_srt(&segs, ExportMode::Zh);
        assert!(text.contains("第一行\n第二行"), "{text}");
        assert!(!text.contains("第一行\n\n第二行"), "{text}");
    }

    #[test]
    fn encoding_serde_roundtrip_and_aliases() {
        let s = serde_json::to_string(&Encoding::Utf8Bom).unwrap();
        assert_eq!(s, "\"utf8bom\"");
        assert_eq!(
            serde_json::from_str::<Encoding>("\"utf8_bom\"").unwrap(),
            Encoding::Utf8Bom
        );
        assert_eq!(
            serde_json::from_str::<Encoding>("\"utf-8-bom\"").unwrap(),
            Encoding::Utf8Bom
        );
        assert_eq!(
            serde_json::from_str::<Encoding>("\"utf8\"").unwrap(),
            Encoding::Utf8
        );
        assert_eq!("utf8bom".parse::<Encoding>().unwrap(), Encoding::Utf8Bom);
        assert_eq!("utf-8-bom".parse::<Encoding>().unwrap(), Encoding::Utf8Bom);
    }

    #[test]
    fn multiline_text_keeps_newlines_in_srt() {
        let segs = vec![Segment {
            start_ms: 0,
            end_ms: 900,
            zh: "第一行\n第二行".into(),
            en: "Line one\nLine two".into(),
        }];
        let text = render_srt(&segs, ExportMode::Bilingual);
        // 同一语言的多行必须保留换行，不能被压成一行。
        assert!(
            text.contains("第一行\n第二行\nLine one\nLine two"),
            "多行换行丢失：{text}"
        );
        assert!(!text.contains("第一行 第二行"), "{text}");
    }

    #[test]
    fn wrap_is_applied_before_alignment_tag() {
        let segs = vec![Segment {
            start_ms: 0,
            end_ms: 500,
            zh: "20代女性，被发现死在方背洞自宅".into(),
            en: String::new(),
        }];
        let wrapped = apply_wrap(segs, &SubtitleWrap::new("(", ")"));
        let entries = with_alignment(wrapped, SubtitleAlignment::An8);
        let text = render_srt_aligned(&entries, ExportMode::Zh);
        // 铁律：位置标签在最前，包装紧随其后。
        assert!(
            text.contains("\n{\\an8}(20代女性，被发现死在方背洞自宅)\n"),
            "{text}"
        );
        assert!(!text.contains("({\\an8}"), "{text}");
    }

    #[test]
    fn wrap_handles_bilingual_multiline_without_double_wrapping() {
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "第一行\n第二行".into(),
                en: "Line one".into(),
            },
            Segment {
                start_ms: 600,
                end_ms: 900,
                zh: "(已有括号)".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1000,
                end_ms: 1200,
                zh: OCR_FAILED_MARKER.into(),
                en: String::new(),
            },
        ];
        let wrapped = apply_wrap(segs, &SubtitleWrap::new("(", ")"));
        let text = render_srt_aligned(
            &with_alignment(wrapped, SubtitleAlignment::An2),
            ExportMode::Bilingual,
        );
        assert!(text.contains("(第一行)\n(第二行)\n(Line one)"), "{text}");
        assert!(text.contains("\n(已有括号)\n"), "{text}");
        assert!(!text.contains("((已有括号))"), "{text}");
        assert!(text.contains(OCR_FAILED_MARKER), "{text}");
        assert!(!text.contains("([OCR_FAILED])"), "{text}");
    }

    #[test]
    fn wrapping_does_not_change_merge_decisions() {
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 1000,
                zh: "你好".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 1100,
                end_ms: 1500,
                zh: "你好".into(),
                en: String::new(),
            },
        ];
        let mut projected = project_for_export(&segs, ExportMode::Zh);
        merge_adjacent(&mut projected);
        assert_eq!(projected.len(), 1);
        let wrapped = apply_wrap(projected, &SubtitleWrap::new("【", "】"));
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].zh, "【你好】");
    }

    #[test]
    fn alignment_tag_is_applied_only_when_non_default() {
        let body = AlignedSegment::new(
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "副框字幕".into(),
                en: String::new(),
            },
            SubtitleAlignment::An8,
        );
        let text = render_srt_aligned(&[body], ExportMode::Zh);
        assert!(text.contains("\n{\\an8}副框字幕\n"), "{text}");

        let clean = AlignedSegment::new(
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "主框字幕".into(),
                en: String::new(),
            },
            SubtitleAlignment::An2,
        );
        let text = render_srt_aligned(&[clean], ExportMode::Zh);
        assert!(text.contains("\n主框字幕\n"), "{text}");
        assert!(!text.contains("{\\an"), "An2 不应输出位置标签：{text}");
    }

    #[test]
    fn multiple_groups_merge_sort_and_renumber() {
        let mut entries = vec![
            AlignedSegment::new(
                Segment {
                    start_ms: 3000,
                    end_ms: 4000,
                    zh: "主框后".into(),
                    en: String::new(),
                },
                SubtitleAlignment::An2,
            ),
            AlignedSegment::new(
                Segment {
                    start_ms: 1000,
                    end_ms: 2000,
                    zh: "副框前".into(),
                    en: String::new(),
                },
                SubtitleAlignment::An8,
            ),
            AlignedSegment::new(
                Segment {
                    start_ms: 1000,
                    end_ms: 1500,
                    zh: "主框前".into(),
                    en: String::new(),
                },
                SubtitleAlignment::An2,
            ),
        ];
        sort_aligned(&mut entries);
        assert_eq!(entries[0].segment.start_ms, 1000);
        assert_eq!(entries[0].segment.end_ms, 1500);
        assert_eq!(entries[2].segment.start_ms, 3000);

        let text = render_srt_aligned(&entries, ExportMode::Zh);
        let indices: Vec<&str> = text
            .lines()
            .filter(|l| l.chars().all(|c| c.is_ascii_digit()) && !l.is_empty())
            .collect();
        assert_eq!(indices, vec!["1", "2", "3"], "{text}");
        assert!(
            text.contains("1\n00:00:01,000 --> 00:00:01,500\n主框前"),
            "{text}"
        );
        assert!(
            text.contains("2\n00:00:01,000 --> 00:00:02,000\n{\\an8}副框前"),
            "{text}"
        );
        assert!(
            text.contains("3\n00:00:03,000 --> 00:00:04,000\n主框后"),
            "{text}"
        );
    }

    #[test]
    fn bom_and_index_are_correct() {
        let segs = vec![
            Segment {
                start_ms: 0,
                end_ms: 500,
                zh: "a".into(),
                en: String::new(),
            },
            Segment {
                start_ms: 600,
                end_ms: 900,
                zh: String::new(),
                en: String::new(),
            },
        ];
        let text = render_srt(&segs, ExportMode::Zh);
        assert!(text.starts_with("1\n00:00:00,000 --> 00:00:00,500\na\n"));
        assert_eq!(
            &encode_text("x", Encoding::Utf8Bom)[..3],
            &[0xEF, 0xBB, 0xBF]
        );
    }

    #[test]
    fn pgs_merge_only_closes_small_gaps_with_exact_text() {
        let mut segs = vec![
            // gap = 50ms 且文本完全相同 -> 合并。
            Segment {
                start_ms: 0,
                end_ms: 1000,
                zh: "同一句".into(),
                en: "Same line".into(),
            },
            Segment {
                start_ms: 1050,
                end_ms: 2000,
                zh: "同一句".into(),
                en: "Same line".into(),
            },
            // gap = 51ms -> 超过 PGS_MERGE_GAP_MS(50)，保留。
            Segment {
                start_ms: 2051,
                end_ms: 3000,
                zh: "同一句".into(),
                en: "Same line".into(),
            },
            // gap = 1460ms -> 真实间隔重复台词，保留。
            Segment {
                start_ms: 4460,
                end_ms: 5200,
                zh: "同一句".into(),
                en: "Same line".into(),
            },
            // gap = 10ms 但仅差标点 -> 严格要求文本完全相同，不合并。
            Segment {
                start_ms: 5210,
                end_ms: 6000,
                zh: "同一句！".into(),
                en: "Same line".into(),
            },
            // 失败占位即使 gap=0ms 也不合并。
            Segment {
                start_ms: 6000,
                end_ms: 6500,
                zh: OCR_FAILED_MARKER.into(),
                en: String::new(),
            },
            Segment {
                start_ms: 6500,
                end_ms: 7000,
                zh: OCR_FAILED_MARKER.into(),
                en: String::new(),
            },
        ];
        merge_adjacent_pgs(&mut segs);
        assert_eq!(segs.len(), 6);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (0, 2000));
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (2051, 3000));
        assert_eq!((segs[2].start_ms, segs[2].end_ms), (4460, 5200));
        assert_eq!((segs[3].start_ms, segs[3].end_ms), (5210, 6000));
        assert_eq!((segs[4].start_ms, segs[4].end_ms), (6000, 6500));
        assert_eq!((segs[5].start_ms, segs[5].end_ms), (6500, 7000));
    }

    #[test]
    fn lone_cr_is_normalized_to_lf_and_blank_lines_collapsed() {
        let segs = vec![Segment {
            start_ms: 0,
            end_ms: 1000,
            zh: "第一行\r\r\n第二行\r第三行".into(),
            en: String::new(),
        }];
        let text = render_srt(&segs, ExportMode::Zh);
        assert!(
            text.contains("1\n00:00:00,000 --> 00:00:01,000\n第一行\n第二行\n第三行\n\n"),
            "{text:?}"
        );
        assert!(!text.contains('\r'), "{text:?}");
    }

    #[test]
    fn temp_path_uses_full_filename_and_unique_sequence() {
        let dir = std::path::Path::new("/tmp/srt-test-dir");
        let a_txt = dir.join("a.txt");
        let a_srt = dir.join("a.srt");
        let tmp1 = temp_path_for(&a_txt);
        let tmp2 = temp_path_for(&a_srt);
        let tmp3 = temp_path_for(&a_srt);
        assert_ne!(tmp1, tmp2);
        assert_ne!(tmp2, tmp3);
        let n1 = tmp1.file_name().unwrap().to_string_lossy();
        let n2 = tmp2.file_name().unwrap().to_string_lossy();
        assert!(n1.starts_with("a.txt.tmp."), "{n1}");
        assert!(n2.starts_with("a.srt.tmp."), "{n2}");
    }

    #[test]
    fn write_srt_aligned_writes_distinct_extensions_without_temp_residue() {
        let dir = std::env::temp_dir().join(format!("ocr-srt-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let entries = vec![AlignedSegment::from(Segment {
            start_ms: 0,
            end_ms: 500,
            zh: "文本 --> 箭头".into(),
            en: String::new(),
        })];
        let p1 = dir.join("a.txt");
        let p2 = dir.join("a.srt");
        write_srt_aligned(&p1, &entries, ExportMode::Zh, Encoding::Utf8).unwrap();
        write_srt_aligned(&p2, &entries, ExportMode::Zh, Encoding::Utf8).unwrap();
        assert_eq!(count_exported_segments(&entries, ExportMode::Zh), 1);
        let files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files.len(), 2, "不应残留临时文件：{files:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn seg(start_ms: u64, end_ms: u64, zh: &str) -> Segment {
        Segment {
            start_ms,
            end_ms,
            zh: zh.into(),
            en: String::new(),
        }
    }

    #[test]
    fn timeline_rules_trim_adjacent_same_track_gap() {
        let out = apply_timeline_rules(vec![seg(1000, 2000, "A"), seg(2000, 3000, "B")], 0, 1, 0);
        assert_eq!(out, vec![seg(1000, 1999, "A"), seg(2000, 3000, "B")]);
    }

    #[test]
    fn timeline_rules_overlap_never_inverts_times() {
        let out = apply_timeline_rules(vec![seg(1000, 1500, "A"), seg(1000, 2000, "B")], 0, 1, 0);
        assert_eq!(out, vec![seg(1000, 1000, "A"), seg(1000, 2000, "B")]);
        assert!(out.iter().all(|s| s.start_ms <= s.end_ms));

        // 输入乱序时先按 (start_ms, end_ms) 稳定排序再执行退让。
        let out = apply_timeline_rules(vec![seg(2000, 3000, "B"), seg(1000, 2000, "A")], 0, 1, 0);
        assert_eq!(out, vec![seg(1000, 1999, "A"), seg(2000, 3000, "B")]);
    }

    #[test]
    fn timeline_rules_drop_shrunk_segments_below_min_duration() {
        // A 原本恰好 100ms，退让 1ms 后仅 99ms，应整体丢弃，只保留 B。
        let out = apply_timeline_rules(vec![seg(1000, 1100, "A"), seg(1100, 1300, "B")], 100, 1, 0);
        assert_eq!(out, vec![seg(1100, 1300, "B")]);
    }

    #[test]
    fn timeline_rules_discarded_next_does_not_trim_previous() {
        // B 与 C 退让后仅剩 99ms 应被丢弃，A 只能按 C 的起点退让到 1199，不得被 B 裁到 1099。
        let out = apply_timeline_rules(
            vec![
                seg(1200, 1500, "C"),
                seg(1000, 1230, "A"),
                seg(1100, 1350, "B"),
            ],
            100,
            1,
            0,
        );
        assert_eq!(out, vec![seg(1000, 1199, "A"), seg(1200, 1500, "C")]);
    }

    #[test]
    fn timeline_rules_filter_short_segments_but_keep_failure_marker() {
        let out = apply_timeline_rules(
            vec![
                seg(0, 80, "闪现"),
                seg(100, 200, "边界"),
                seg(300, 340, OCR_FAILED_MARKER),
            ],
            100,
            0,
            0,
        );
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].start_ms, out[0].end_ms), (100, 200));
        assert_eq!(out[1].zh, OCR_FAILED_MARKER);
        assert_eq!((out[1].start_ms, out[1].end_ms), (300, 340));
    }

    #[test]
    fn timeline_rules_clip_to_video_duration_and_guard_overflow() {
        let out = apply_timeline_rules(
            vec![
                seg(100, 200, "保留"),
                seg(2500, 3000, "截断"),
                seg(5000, 5500, "片外"),
            ],
            0,
            0,
            2600,
        );
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].start_ms, out[0].end_ms), (100, 200));
        assert_eq!((out[1].start_ms, out[1].end_ms), (2500, 2600));

        // 片外失败占位同样丢弃；片内失败占位保留并截断到视频总时长。
        let out = apply_timeline_rules(
            vec![
                seg(2600, 2700, OCR_FAILED_MARKER),
                seg(2500, 2900, OCR_FAILED_MARKER),
            ],
            100,
            0,
            2600,
        );
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].start_ms, out[0].end_ms), (2500, 2600));

        // u64::MAX 饱和运算不溢出。
        let out = apply_timeline_rules(
            vec![
                seg(0, u64::MAX, "极大"),
                seg(u64::MAX - 5, u64::MAX, "尾段"),
            ],
            0,
            10,
            0,
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].end_ms, u64::MAX - 15);
        assert!(out.iter().all(|s| s.start_ms <= s.end_ms));

        // 下一段起点为 u64::MAX 时，饱和加法不得漏判间隔不足。
        let out = apply_timeline_rules(
            vec![
                seg(u64::MAX - 10, u64::MAX - 1, "A"),
                seg(u64::MAX, u64::MAX, "B"),
            ],
            0,
            2,
            0,
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].end_ms, u64::MAX - 2);
        assert_eq!((out[1].start_ms, out[1].end_ms), (u64::MAX, u64::MAX));

        // min_gap_ms == 0 时完全不退让。
        let input = vec![seg(1000, 2000, "A"), seg(2000, 3000, "B")];
        let out = apply_timeline_rules(input.clone(), 0, 0, 0);
        assert_eq!(out, input);
    }

    fn vad_seg(start_ms: u64, end_ms: u64) -> SpeechSegment {
        SpeechSegment { start_ms, end_ms }
    }

    #[test]
    fn vad_align_snaps_single_segment_both_edges() {
        let mut segs = vec![seg(500, 2500, "对白")];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(433, 2600)], 500, 0, 0, 0);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (433, 2600));
        assert_eq!(stats.total_segments, 1);
        assert_eq!(stats.covered_segments, 1);
        assert_eq!(stats.uncovered_segments, 0);
        assert_eq!(stats.start_snapped_count, 1);
        assert_eq!(stats.end_snapped_count, 1);
        assert_eq!(stats.total_abs_shift_ms, 67 + 100);
        let detail = &stats.details[0];
        assert_eq!(detail.segment_index, 0);
        assert_eq!((detail.orig_start_ms, detail.orig_end_ms), (500, 2500));
        assert_eq!(
            (detail.aligned_start_ms, detail.aligned_end_ms),
            (433, 2600)
        );
        assert!(detail.vad_covered);
        assert!(detail.start_snapped);
        assert!(detail.end_snapped);
    }

    #[test]
    fn vad_align_rejects_snap_beyond_max_snap_guard() {
        let mut segs = vec![seg(1000, 2500, "对白")];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(300, 2600)], 500, 0, 0, 0);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 2600));
        assert_eq!(stats.start_snapped_count, 0);
        assert_eq!(stats.end_snapped_count, 1);
        assert_eq!(stats.total_abs_shift_ms, 100);
        assert!(stats.details[0].vad_covered);
        assert!(!stats.details[0].start_snapped);
        assert!(stats.details[0].end_snapped);
    }

    #[test]
    fn vad_align_keeps_uncovered_interjection_untouched() {
        let mut segs = vec![seg(9500, 10000, "哎")];
        let vad = [vad_seg(4000, 6000), vad_seg(18800, 19900)];
        let stats = align_segments_with_vad(&mut segs, &vad, 500, 0, 0, 0);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (9500, 10000));
        assert!(!stats.details[0].vad_covered);
        assert!(!stats.details[0].start_snapped);
        assert!(!stats.details[0].end_snapped);
        assert_eq!(stats.covered_segments, 0);
        assert_eq!(stats.uncovered_segments, 1);
        assert_eq!(stats.start_snapped_count, 0);
        assert_eq!(stats.end_snapped_count, 0);
        assert_eq!(stats.total_abs_shift_ms, 0);
    }

    #[test]
    fn vad_align_never_crosses_close_adjacent_segments() {
        let mut segs = vec![seg(1000, 2000, "第一句"), seg(2100, 2400, "第二句")];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(900, 2450)], 500, 0, 0, 0);
        // #1 终点候选 2450 越过 #2 原始起点 2100，必须拒绝终点吸附。
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (900, 2000));
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (2100, 2450));
        assert!(segs[0].end_ms <= segs[1].start_ms);
        assert!(stats.details[0].start_snapped);
        assert!(!stats.details[0].end_snapped);
        assert!(!stats.details[1].start_snapped);
        assert!(stats.details[1].end_snapped);
        assert_eq!(stats.start_snapped_count, 1);
        assert_eq!(stats.end_snapped_count, 1);

        // 无误触发的连续两句：中间边界保持贴合，仅首尾分别向外吸附。
        let mut touching = vec![seg(1000, 2000, "A"), seg(2000, 3000, "B")];
        let stats = align_segments_with_vad(&mut touching, &[vad_seg(900, 3100)], 500, 0, 0, 0);
        assert_eq!((touching[0].start_ms, touching[0].end_ms), (900, 2000));
        assert_eq!((touching[1].start_ms, touching[1].end_ms), (2000, 3100));
        assert_eq!(stats.start_snapped_count, 1);
        assert_eq!(stats.end_snapped_count, 1);
    }

    #[test]
    fn vad_align_normalizes_unsorted_unmerged_vad() {
        let mut segs = vec![seg(1000, 2000, "对白")];
        let vad = [
            vad_seg(1500, 1900),
            vad_seg(900, 1300),
            vad_seg(1400, 1600),
            vad_seg(800, 800),
        ];
        let stats = align_segments_with_vad(&mut segs, &vad, 500, 0, 0, 0);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (900, 1900));
        assert!(stats.details[0].vad_covered);
        assert!(stats.details[0].start_snapped);
        assert!(stats.details[0].end_snapped);
        assert_eq!(stats.total_abs_shift_ms, 100 + 100);
    }

    #[test]
    fn vad_align_passthrough_for_empty_vad_and_zero_max_snap() {
        let orig = vec![seg(1000, 2000, "A"), seg(4000, 5000, "B")];

        let mut segs = orig.clone();
        let stats = align_segments_with_vad(&mut segs, &[], 500, 0, 0, 0);
        assert_eq!(segs, orig);
        assert_eq!(stats.total_segments, 2);
        assert_eq!(stats.covered_segments, 0);
        assert_eq!(stats.uncovered_segments, 2);
        assert!(stats.details.iter().all(|d| !d.vad_covered));
        assert_eq!(stats.total_abs_shift_ms, 0);

        let mut segs = orig.clone();
        let vad = [vad_seg(900, 2100), vad_seg(3900, 5100)];
        let stats = align_segments_with_vad(&mut segs, &vad, 0, 0, 0, 0);
        assert_eq!(segs, orig);
        assert_eq!(stats.covered_segments, 2);
        assert_eq!(stats.uncovered_segments, 0);
        assert_eq!(stats.start_snapped_count, 0);
        assert_eq!(stats.end_snapped_count, 0);
        assert!(stats.details.iter().all(|d| d.vad_covered));
        assert_eq!(stats.total_abs_shift_ms, 0);
    }

    #[test]
    fn vad_align_reverts_when_snapped_bounds_not_strictly_positive() {
        // 双边候选中单侧也均非法时，整条回退原始时间戳。
        let (start, end, start_snapped, end_snapped) =
            resolve_snap_bounds(1000, 2000, Some(2500), Some(500), |start, end| start < end);
        assert_eq!((start, end), (1000, 2000));
        assert!(!start_snapped);
        assert!(!end_snapped);

        // 双边候选交叉但单侧终点仍合法时，降级为仅保留终点吸附。
        let (start, end, start_snapped, end_snapped) =
            resolve_snap_bounds(1000, 2000, Some(2100), Some(2100), |start, end| start < end);
        assert_eq!((start, end), (1000, 2100));
        assert!(!start_snapped);
        assert!(end_snapped);

        // 公开入口下退化段 e <= s 直接跳过不改，并标记未覆盖。
        let mut degenerate = vec![seg(3000, 3000, "零时长")];
        let stats = align_segments_with_vad(&mut degenerate, &[vad_seg(2900, 3100)], 500, 0, 0, 0);
        assert_eq!((degenerate[0].start_ms, degenerate[0].end_ms), (3000, 3000));
        assert!(!stats.details[0].vad_covered);
        assert_eq!(stats.total_abs_shift_ms, 0);

        // 极短有效重叠（40ms >= 最小门槛 33ms）吸附后仍保持严格正时长。
        let mut short = vec![seg(1000, 1100, "短句")];
        let stats = align_segments_with_vad(&mut short, &[vad_seg(1050, 1090)], 500, 0, 0, 0);
        assert_eq!((short[0].start_ms, short[0].end_ms), (1050, 1090));
        assert!(stats.details[0].start_snapped);
        assert!(stats.details[0].end_snapped);

        // 10ms 擦边重叠不足最小门槛，被护栏 1 过滤并保持原时间戳。
        let mut edge = vec![seg(1000, 1100, "短句")];
        let stats = align_segments_with_vad(&mut edge, &[vad_seg(1050, 1060)], 500, 0, 0, 0);
        assert_eq!((edge[0].start_ms, edge[0].end_ms), (1000, 1100));
        assert_eq!(stats.covered_segments, 0);
        assert!(!stats.details[0].vad_covered);
    }

    #[test]
    fn vad_align_unordered_segments_respect_time_order_guard() {
        let mut segs = vec![seg(2100, 2400, "A"), seg(1000, 2000, "B")];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(900, 2450)], 500, 0, 0, 0);
        assert!(
            segs[1].end_ms <= segs[0].start_ms,
            "乱序段吸附后不得产生新重叠：{segs:?}"
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (2100, 2450));
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (900, 2000));
        assert_eq!(segs[0].zh, "A");
        assert_eq!(segs[1].zh, "B");
        assert_eq!(stats.details[0].segment_index, 0);
        assert_eq!(stats.details[1].segment_index, 1);
    }

    #[test]
    fn vad_align_degenerate_neighbor_does_not_mask_previous_valid_guard() {
        let mut segs = vec![
            seg(1000, 2000, "A"),
            seg(2100, 900, "D"),
            seg(2200, 2400, "B"),
        ];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(1900, 2500)], 500, 0, 0, 0);
        assert!(
            segs[0].end_ms <= segs[2].start_ms,
            "退化段不得掩盖有效字幕之间的防交叉护栏：{segs:?}"
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 2000));
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (2100, 900));
        assert_eq!((segs[2].start_ms, segs[2].end_ms), (2200, 2500));
        assert_eq!(stats.details[1].segment_index, 1);
        assert!(!stats.details[1].vad_covered);
    }

    #[test]
    fn vad_align_prev_tail_invasion_keeps_interjection_through_timeline_rules() {
        // 实机第002集 id=86「嗯」：前句 VAD 尾巴仅探入 33ms 不得把本段终点击穿。
        let mut segs = vec![
            seg(83_500, 85_000, "遇到危险就扔出去"),
            seg(85_000, 85_500, "嗯"),
            seg(85_500, 88_000, "后续对白"),
        ];
        let vad = [vad_seg(83_548, 85_033), vad_seg(85_756, 88_000)];
        let stats = align_segments_with_vad(&mut segs, &vad, 500, 100, 1, 0);
        let out = apply_timeline_rules(segs, 100, 1, 0);
        assert_eq!(out.len(), 3, "三条字幕均须保留：{out:?}");
        assert_eq!(out[0].start_ms, 83_548);
        assert_eq!((out[1].start_ms, out[1].end_ms), (85_000, 85_500));
        assert_eq!(out[1].zh, "嗯");
        assert_eq!(out[2].start_ms, 85_756);
        assert!(!stats.details[1].vad_covered);
    }

    #[test]
    fn vad_align_larger_prev_tail_invasion_keeps_segment() {
        // 前句 VAD 探入 150ms（>=最小重叠门槛但仍不足一半）同样视为擦边。
        let mut segs = vec![seg(85_000, 85_500, "嗯")];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(83_500, 85_150)], 500, 100, 1, 0);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (85_000, 85_500));
        assert!(!stats.details[0].vad_covered);
    }

    #[test]
    fn vad_align_next_head_invasion_keeps_segment() {
        // 对称反例：后句 VAD 从后面探入 33ms / 150ms 均不得改写本段。
        for vad_start in [85_467, 85_350] {
            let mut segs = vec![seg(85_000, 85_500, "嗯")];
            let stats =
                align_segments_with_vad(&mut segs, &[vad_seg(vad_start, 88_000)], 500, 100, 1, 0);
            assert_eq!(
                (segs[0].start_ms, segs[0].end_ms),
                (85_000, 85_500),
                "vad_start={vad_start}"
            );
            assert!(!stats.details[0].vad_covered, "vad_start={vad_start}");
        }
    }

    #[test]
    fn vad_align_real_short_speech_still_snaps_start() {
        let mut segs = vec![seg(85_000, 85_500, "嗯")];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(85_133, 85_633)], 500, 100, 1, 0);
        assert_eq!(segs[0].start_ms, 85_133);
        assert!(stats.details[0].vad_covered);
        assert!(stats.details[0].start_snapped);
    }

    #[test]
    fn vad_align_min_duration_and_gap_invariants_survive_timeline_rules() {
        // 场景 A1：自身短 VAD 80ms < min_duration_ms/门槛，不参与吸附，串联后保留。
        let mut segs = vec![seg(1000, 1500, "A")];
        align_segments_with_vad(&mut segs, &[vad_seg(1420, 1500)], 500, 100, 1, 0);
        let out = apply_timeline_rules(segs, 100, 1, 0);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!((out[0].start_ms, out[0].end_ms), (1000, 1500));

        // 场景 A2：VAD 起点吸附后叠加后继 min_gap_ms 扣减会跌破最低时长，必须拒绝吸附。
        let mut segs = vec![seg(1000, 1500, "A"), seg(1500, 2000, "B")];
        let vad = [vad_seg(1400, 1500), vad_seg(1500, 2000)];
        align_segments_with_vad(&mut segs, &vad, 500, 100, 10, 0);
        let out = apply_timeline_rules(segs, 100, 10, 0);
        assert_eq!(out.len(), 2, "两段均须保留：{out:?}");
        assert_eq!(out[0].zh, "A");
        assert_eq!(out[0].end_ms, 1490);

        // 场景 A3：单段吸附后自身时长跌破 min_duration_ms，必须回退原时间戳。
        let mut segs = vec![seg(1000, 1150, "A")];
        align_segments_with_vad(&mut segs, &[vad_seg(1080, 1150)], 500, 100, 10, 0);
        let out = apply_timeline_rules(segs, 100, 10, 0);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!((out[0].start_ms, out[0].end_ms), (1000, 1150));

        // 场景 B：后段起点前吸会经 min_gap_ms 把前段挤到 95ms < 100ms，必须拒绝。
        let mut segs = vec![seg(1000, 1105, "前段"), seg(1200, 2000, "后段")];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(1105, 2000)], 500, 100, 10, 0);
        let out = apply_timeline_rules(segs, 100, 10, 0);
        assert_eq!(out.len(), 2, "前段不得被挤死：{out:?}");
        assert_eq!(out[0].zh, "前段");
        assert_eq!((out[0].start_ms, out[0].end_ms), (1000, 1105));
        assert_eq!(out[1].zh, "后段");
        assert_eq!((out[1].start_ms, out[1].end_ms), (1200, 2000));
        assert!(!stats.details[1].start_snapped);
    }

    #[test]
    fn vad_align_preserves_baseline_survivors_out_of_order() {
        let mut segs = vec![
            seg(1200, 1400, "C"),
            seg(1000, 1130, "A"),
            seg(1090, 1250, "B"),
        ];
        align_segments_with_vad(&mut segs, &[vad_seg(1220, 1400)], 500, 100, 20, 0);
        let out = apply_timeline_rules(segs, 100, 20, 0);
        let texts: Vec<&str> = out.iter().map(|s| s.zh.as_str()).collect();
        assert!(texts.contains(&"A"), "A 必须保留：{out:?}");
        assert!(texts.contains(&"C"), "C 必须保留：{out:?}");
    }

    #[test]
    fn vad_align_preserves_baseline_survivors_failure_marker() {
        let mut segs = vec![seg(1000, 1250, "A"), seg(1150, 1150, OCR_FAILED_MARKER)];
        align_segments_with_vad(&mut segs, &[vad_seg(1070, 1250)], 500, 100, 20, 0);
        let out = apply_timeline_rules(segs, 100, 20, 0);
        let a = out.iter().find(|s| s.zh == "A").expect("A 必须保留");
        assert!(
            a.end_ms.saturating_sub(a.start_ms) >= 100,
            "A 最终时长不得跌破 100ms：{a:?}"
        );
        assert!(
            out.iter().any(|s| s.zh == OCR_FAILED_MARKER),
            "失败占位必须保留：{out:?}"
        );
    }

    #[test]
    fn vad_align_preserves_survivor_at_video_end() {
        let mut segs = vec![seg(1000, 1200, "A")];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(1020, 1100)], 500, 100, 0, 1100);
        let out = apply_timeline_rules(segs, 100, 0, 1100);
        assert_eq!(out.len(), 1, "片尾段不得被删除：{out:?}");
        assert_eq!((out[0].start_ms, out[0].end_ms), (1000, 1100));
        assert!(!stats.details[0].start_snapped);
    }

    #[test]
    fn vad_align_zero_gap_does_not_simulate_trimming() {
        let mut segs = vec![seg(1000, 1200, "A"), seg(1100, 1300, "B")];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(1050, 1200)], 500, 100, 0, 0);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1050, 1200));
        assert!(stats.details[0].start_snapped);
        let out = apply_timeline_rules(segs, 100, 0, 0);
        assert!(out.iter().any(|s| s.zh == "A"), "{out:?}");
        assert!(out.iter().any(|s| s.zh == "B"), "{out:?}");
    }

    #[allow(clippy::too_many_arguments)]
    fn region_entry(
        slot: u8,
        is_anchor: bool,
        start_ms: u64,
        end_ms: u64,
        text: &str,
        confidence: f32,
        center_x: f32,
        center_y: f32,
        order_index: usize,
    ) -> RegionSegmentEntry {
        RegionSegmentEntry {
            aligned: AlignedSegment::from(seg(start_ms, end_ms, text)),
            raw_segment: None,
            slot,
            is_anchor,
            center_x,
            center_y,
            confidence,
            order_index,
        }
    }

    #[test]
    fn cross_region_dedup_prefers_anchor_and_time_overlap() {
        let mut anchor_entry = region_entry(2, true, 1200, 2800, "同一句字幕", 0.40, 0.5, 0.8, 0);
        anchor_entry.aligned.alignment = SubtitleAlignment::An8;
        let entries = vec![
            region_entry(1, false, 1000, 3000, "同一句字幕", 0.99, 0.5, 0.8, 0),
            anchor_entry,
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].alignment, SubtitleAlignment::An8, "anchor 必须胜出");
        assert_eq!(counts.get(&1), Some(&0));
        assert_eq!(counts.get(&2), Some(&1));

        // 起止差均 <= 300ms 直接命中时间窗口。
        let entries = vec![
            region_entry(1, false, 0, 100, "极短字幕", 0.9, 0.5, 0.5, 0),
            region_entry(2, false, 300, 400, "极短字幕", 0.5, 0.5, 0.5, 0),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 1);
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&0));

        // 文本重叠 >= 60% 命中时间窗口（即使起止差超过 300ms）。
        let entries = vec![
            region_entry(1, false, 1000, 2000, "重叠比例字幕", 0.9, 0.5, 0.5, 0),
            region_entry(2, false, 1300, 3000, "重叠比例字幕", 0.5, 0.5, 0.5, 0),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 1);
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&0));
    }

    #[test]
    fn cross_region_dedup_arbitrates_confidence_completeness_and_ties() {
        // 置信度差 > 0.05：高置信度胜出。
        let entries = vec![
            region_entry(1, false, 0, 1000, "同文本", 0.90, 0.5, 0.5, 0),
            region_entry(2, false, 0, 1000, "同文本", 0.70, 0.5, 0.5, 0),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 1);
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&0));

        // 置信度差 <= 0.05：保留归一化文本更完整（字符数更长）者。
        let entries = vec![
            region_entry(1, false, 0, 1000, "abcdefg", 0.80, 0.5, 0.5, 0),
            region_entry(2, false, 0, 1000, "abcdefghij", 0.78, 0.5, 0.5, 0),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].segment.zh, "abcdefghij");
        assert_eq!(counts.get(&1), Some(&0));
        assert_eq!(counts.get(&2), Some(&1));

        // 完全平手时按 slot 更小确定性决胜。
        let mut slot2 = region_entry(2, false, 0, 1000, "平手字幕", 0.80, 0.5, 0.5, 0);
        slot2.aligned.alignment = SubtitleAlignment::An8;
        let entries = vec![
            region_entry(1, false, 0, 1000, "平手字幕", 0.80, 0.5, 0.5, 9),
            slot2,
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].alignment, SubtitleAlignment::default());
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&0));

        // 输入顺序反转不得改变仲裁结果。
        let entries = vec![
            region_entry(1, false, 0, 1000, "abcdefg", 0.80, 0.5, 0.5, 0),
            region_entry(2, false, 0, 1000, "abcdefghij", 0.78, 0.5, 0.5, 0),
        ];
        let mut reversed = entries.clone();
        reversed.reverse();
        let (out_a, _) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        let (out_b, _) = dedup_and_sort_cross_region(reversed, ExportMode::Zh);
        let texts_a: Vec<_> = out_a.iter().map(|e| e.segment.zh.as_str()).collect();
        let texts_b: Vec<_> = out_b.iter().map(|e| e.segment.zh.as_str()).collect();
        assert_eq!(texts_a, texts_b);
        assert_eq!(texts_a, vec!["abcdefghij"]);
    }

    #[test]
    fn cross_region_dedup_handles_similar_text_same_region_and_failures() {
        // 字符级编辑距离相似度 >= 0.85。
        let entries = vec![
            region_entry(1, false, 0, 1000, "abcdefghij", 0.80, 0.5, 0.5, 0),
            region_entry(2, false, 0, 1000, "abcdefghix", 0.80, 0.5, 0.5, 0),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 1);
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&0));

        // 子串且较短串 >= 2 字符、长度比 >= 0.70。
        let entries = vec![
            region_entry(1, false, 0, 1000, "这是一个字幕", 0.80, 0.5, 0.5, 0),
            region_entry(2, false, 0, 1000, "这是一个字幕节目", 0.80, 0.5, 0.5, 0),
        ];
        let (out, _) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 1);

        // 同时间不同文本必须都保留。
        let entries = vec![
            region_entry(1, false, 0, 1000, "甲", 0.80, 0.5, 0.5, 0),
            region_entry(2, false, 0, 1000, "乙", 0.80, 0.5, 0.5, 0),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 2);
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&1));

        // 同一区域内的重复字幕绝不互相删除。
        let entries = vec![
            region_entry(1, false, 0, 1000, "同区重复", 0.80, 0.5, 0.5, 0),
            region_entry(1, false, 0, 1000, "同区重复", 0.80, 0.5, 0.5, 1),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 2);
        assert_eq!(counts.get(&1), Some(&2));

        // OCR_FAILED 失败占位不参与去重，跨区域也不得被吞。
        let entries = vec![
            region_entry(1, false, 0, 1000, OCR_FAILED_MARKER, 0.0, 0.5, 0.5, 0),
            region_entry(2, false, 0, 1000, OCR_FAILED_MARKER, 0.0, 0.5, 0.5, 0),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 2);
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&1));
    }

    #[test]
    fn cross_region_dedup_sorts_same_time_by_y_then_x_deterministically() {
        let entries = vec![
            region_entry(3, false, 1000, 2000, "底部主字幕", 0.9, 0.5, 0.90, 0),
            region_entry(1, false, 1000, 2000, "左上角短信", 0.9, 0.15, 0.10, 0),
            region_entry(2, false, 1000, 2000, "右上角信息", 0.9, 0.85, 0.10, 0),
        ];
        let mut reversed = entries.clone();
        reversed.reverse();
        let (out_a, counts_a) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        let (out_b, counts_b) = dedup_and_sort_cross_region(reversed, ExportMode::Zh);
        let texts_a: Vec<_> = out_a.iter().map(|e| e.segment.zh.as_str()).collect();
        let texts_b: Vec<_> = out_b.iter().map(|e| e.segment.zh.as_str()).collect();
        assert_eq!(texts_a, vec!["左上角短信", "右上角信息", "底部主字幕"]);
        assert_eq!(texts_a, texts_b);
        assert_eq!(counts_a, counts_b);
        assert_eq!(counts_a.get(&1), Some(&1));
        assert_eq!(counts_a.get(&2), Some(&1));
        assert_eq!(counts_a.get(&3), Some(&1));

        // 同一纵带内左右两框按横向从左到右排列。
        let entries = vec![
            region_entry(1, false, 0, 500, "右侧", 0.8, 0.85, 0.50, 0),
            region_entry(2, false, 0, 500, "左侧", 0.8, 0.15, 0.50, 0),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        let texts: Vec<_> = out.iter().map(|e| e.segment.zh.as_str()).collect();
        assert_eq!(texts, vec!["左侧", "右侧"]);
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&1));
    }

    #[test]
    fn cross_region_dedup_reports_exact_export_counts_and_skips_empty_projection() {
        let entries = vec![
            region_entry(1, false, 0, 1000, "重复文本", 0.9, 0.5, 0.5, 0),
            region_entry(1, false, 2000, 3000, "独立文本", 0.9, 0.5, 0.5, 1),
            region_entry(2, false, 0, 1000, "重复文本", 0.5, 0.5, 0.5, 0),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 2);
        assert_eq!(counts.get(&1), Some(&2));
        assert_eq!(counts.get(&2), Some(&0));

        // 导出投影为空（En 模式仅中文）不计入导出条数。
        let entries = vec![region_entry(
            1,
            false,
            0,
            1000,
            "只有中文",
            0.9,
            0.5,
            0.5,
            0,
        )];
        let (_out, counts) = dedup_and_sort_cross_region(entries, ExportMode::En);
        assert_eq!(counts.get(&1), Some(&0));

        let (out, counts) = dedup_and_sort_cross_region(Vec::new(), ExportMode::Zh);
        assert!(out.is_empty());
        assert!(counts.is_empty());
    }

    #[test]
    fn cross_region_dedup_arbitrates_isolated_high_confidence_without_changing_pair() {
        let entries = vec![
            region_entry(1, false, 0, 1000, "abcdefg", 0.89, 0.5, 0.5, 0),
            region_entry(2, false, 0, 1000, "abcdefghij", 0.85, 0.5, 0.5, 0),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].segment.zh, "abcdefghij");
        assert_eq!(counts.get(&1), Some(&0));
        assert_eq!(counts.get(&2), Some(&1));

        let entries = vec![
            region_entry(1, false, 0, 1000, "abcdefg", 0.89, 0.5, 0.5, 0),
            region_entry(2, false, 0, 1000, "abcdefghij", 0.85, 0.5, 0.5, 0),
            region_entry(3, false, 10000, 11000, "unrelated", 0.93, 0.5, 0.5, 0),
        ];
        let mut reversed = entries.clone();
        reversed.reverse();
        let (out_a, counts_a) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        let (out_b, counts_b) = dedup_and_sort_cross_region(reversed, ExportMode::Zh);
        let survivors: Vec<u8> = counts_a
            .iter()
            .filter_map(|(&slot, &count)| (count > 0).then_some(slot))
            .collect();
        assert_eq!(survivors, vec![2, 3]);
        assert_eq!(counts_a.get(&1), Some(&0));
        assert_eq!(counts_a, counts_b);
        let texts_a: Vec<_> = out_a.iter().map(|e| e.segment.zh.as_str()).collect();
        let texts_b: Vec<_> = out_b.iter().map(|e| e.segment.zh.as_str()).collect();
        assert_eq!(texts_a, vec!["abcdefghij", "unrelated"]);
        assert_eq!(texts_a, texts_b);
    }

    #[test]
    fn cross_region_dedup_preserves_text_identity() {
        let raw = seg(0, 1000, "你好");
        let mut anchor = region_entry(2, true, 0, 1000, "场景注释：你好", 0.40, 0.5, 0.8, 0);
        anchor.aligned.alignment = SubtitleAlignment::An8;
        anchor.raw_segment = Some(raw.clone());
        let mut box_entry = region_entry(1, false, 0, 1000, "你好", 0.99, 0.5, 0.2, 0);
        box_entry.raw_segment = Some(raw);
        let (out, counts) = dedup_and_sort_cross_region(vec![box_entry, anchor], ExportMode::Zh);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].alignment, SubtitleAlignment::An8);
        assert_eq!(counts.get(&1), Some(&0));
        assert_eq!(counts.get(&2), Some(&1));
        let rendered = render_srt_aligned(&out, ExportMode::Zh);
        assert!(rendered.contains("场景注释：你好"), "{rendered}");

        let mut first = region_entry(1, false, 0, 1000, "", 0.80, 0.5, 0.5, 0);
        first.aligned.segment.zh = "甲乙".into();
        first.aligned.segment.en = "丙".into();
        let mut second = region_entry(2, false, 0, 1000, "", 0.80, 0.5, 0.5, 0);
        second.aligned.segment.zh = "甲".into();
        second.aligned.segment.en = "乙丙".into();
        let (out, counts) = dedup_and_sort_cross_region(vec![first, second], ExportMode::Bilingual);
        assert_eq!(out.len(), 2);
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&1));
        assert_eq!(counts.values().sum::<usize>(), 2);
    }

    #[test]
    fn cross_region_dedup_time_boundaries() {
        let mut anchor = region_entry(2, true, 1100, 1050, "倒挂同文", 0.99, 0.5, 0.8, 0);
        anchor.aligned.alignment = SubtitleAlignment::An8;
        let box_entry = region_entry(1, false, 1000, 1250, "倒挂同文", 0.10, 0.5, 0.2, 0);
        let (out, counts) = dedup_and_sort_cross_region(vec![anchor, box_entry], ExportMode::Zh);
        assert_eq!(out.len(), 2);
        assert!(out.iter().any(|entry| {
            entry.segment.zh == "倒挂同文" && entry.alignment == SubtitleAlignment::default()
        }));
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&1));

        let entries = vec![
            region_entry(
                1,
                false,
                0,
                10_000_000_000_000_000_000,
                "极值同文",
                0.80,
                0.5,
                0.5,
                0,
            ),
            region_entry(
                2,
                false,
                4_000_000_000_000_000_001,
                14_000_000_000_000_000_001,
                "极值同文",
                0.80,
                0.5,
                0.5,
                0,
            ),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 2);
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&1));

        let entries = vec![
            region_entry(
                1,
                false,
                0,
                10_000_000_000_000_000_000,
                "极值同文",
                0.80,
                0.5,
                0.5,
                0,
            ),
            region_entry(
                2,
                false,
                4_000_000_000_000_000_000,
                14_000_000_000_000_000_000,
                "极值同文",
                0.80,
                0.5,
                0.5,
                0,
            ),
        ];
        let (out, counts) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 1);
        assert_eq!(counts.get(&1), Some(&1));
        assert_eq!(counts.get(&2), Some(&0));
    }

    #[test]
    fn cross_region_dedup_arbitrates_cycle_fallback_within_source_scc_only() {
        let entries = vec![
            region_entry(1, false, 0, 1000, "abcdefghij", 0.80, 0.5, 0.5, 0),
            region_entry(2, false, 0, 1000, "abcdefghij", 0.84, 0.5, 0.5, 0),
            region_entry(3, false, 300, 1300, "abcdefghij", 0.88, 0.5, 0.5, 0),
            region_entry(4, false, 650, 1650, "abcdefghijk", 0.70, 0.5, 0.5, 0),
        ];
        let mut reversed = entries.clone();
        reversed.reverse();
        let (out_a, counts_a) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        let (out_b, counts_b) = dedup_and_sort_cross_region(reversed, ExportMode::Zh);
        assert_eq!(out_a.len(), 1);
        assert_eq!(counts_a.get(&1), Some(&0));
        assert_eq!(counts_a.get(&2), Some(&0));
        assert_eq!(counts_a.get(&3), Some(&1));
        assert_eq!(counts_a.get(&4), Some(&0));
        assert_eq!(counts_a, counts_b);
        let texts_a: Vec<_> = out_a.iter().map(|e| e.segment.zh.as_str()).collect();
        let texts_b: Vec<_> = out_b.iter().map(|e| e.segment.zh.as_str()).collect();
        assert_eq!(texts_a, vec!["abcdefghij"]);
        assert_eq!(texts_a, texts_b);
    }
}
