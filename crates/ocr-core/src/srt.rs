use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::EndTimeMode;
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

/// 比较用归一化：忽略空白与一般弱标点，保留引号位置与数量以区分引用语义。
/// 英文词内撇号（前后紧邻均为 ASCII 拉丁字母）继续剥离容错，
/// 使 `don't` / `don’t` / `dont` 仍可合并；仅用于比较，不改写导出文本。
fn normalize_for_compare(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut normalized = String::with_capacity(s.len());
    for (idx, &c) in chars.iter().enumerate() {
        if c.is_whitespace() {
            continue;
        }
        if is_single_quote_char(c) {
            let prev_is_ascii_alpha = idx > 0 && chars[idx - 1].is_ascii_alphabetic();
            let next_is_ascii_alpha = chars
                .get(idx + 1)
                .is_some_and(|next| next.is_ascii_alphabetic());
            let is_apostrophe_variant = matches!(c, '\'' | '’' | '＇');
            if is_apostrophe_variant && prev_is_ascii_alpha && next_is_ascii_alpha {
                continue;
            }
            normalized.push('\'');
            continue;
        }
        if is_double_quote_char(c) {
            normalized.push('"');
            continue;
        }
        if is_punctuation(c) {
            continue;
        }
        normalized.push(c);
    }
    normalized
}

fn is_single_quote_char(c: char) -> bool {
    matches!(c, '\'' | '‘' | '’' | '＇')
}

fn is_double_quote_char(c: char) -> bool {
    matches!(c, '"' | '“' | '”' | '＂')
}

/// 归一化文本中是否包含引号/角括号以外的真实正文，避免纯标点被误判为有内容。
fn has_real_text_normalized(normalized: &str) -> bool {
    normalized
        .chars()
        .any(|c| !matches!(c, '\'' | '"' | '「' | '」' | '『' | '』'))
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
    let has_text = has_real_text_normalized(&zh_a) || has_real_text_normalized(&en_a);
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
    /// 结尾向前收缩的段数（`aligned_end_ms < orig_end_ms`）。
    pub end_shrunk_count: usize,
    /// 结尾向后延长的段数（`aligned_end_ms > orig_end_ms`）。
    pub end_extended_count: usize,
    /// 所有字幕起止边界实际偏移量绝对值之和，用于计算平均偏移。
    pub total_abs_shift_ms: u64,
    pub details: Vec<SegmentVadAlignDetail>,
}

/// VAD 后置时间轴精修策略：非对称阈值 + 尾缓冲。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VadAlignPolicy {
    /// 起点最大吸附偏移。
    pub max_start_snap_ms: u64,
    /// 结尾最大向后延长偏移。
    pub max_end_extend_ms: u64,
    /// 结尾最大向前收缩偏移。
    pub max_end_shrink_ms: u64,
    /// 在 VAD 已有 `pad_ms` 之外的额外尾缓冲，默认 0（非对称策略为 200）。
    pub end_tail_pad_ms: u64,
}

impl VadAlignPolicy {
    /// 对称策略：起点吸附、尾延、尾缩共用同一阈值，无额外尾缓冲。
    pub fn symmetric(max_snap_ms: u64) -> Self {
        Self {
            max_start_snap_ms: max_snap_ms,
            max_end_extend_ms: max_snap_ms,
            max_end_shrink_ms: max_snap_ms,
            end_tail_pad_ms: 0,
        }
    }

    /// 按帧步长推导的非对称策略：尾缩上限放宽至 `1500ms`，并附加 `200ms` 尾缓冲。
    pub fn asymmetric_for_frame_step(frame_step_ms: u64) -> Self {
        let base = frame_step_ms.clamp(1, 500);
        Self {
            max_start_snap_ms: base,
            max_end_extend_ms: base,
            max_end_shrink_ms: 1500.max(base),
            end_tail_pad_ms: 200,
        }
    }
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

/// 相邻字幕跨 VAD 静音断档时阻断合并的阈值（毫秒）。
pub const VAD_MERGE_SILENCE_GAP_MS: u64 = 300;
/// 连续长句跨越极端 VAD 静音断档时仍阻断合并的阈值（毫秒）。
pub const VAD_MERGE_LONG_SILENCE_GAP_MS: u64 = 1500;
/// 短句保护阈值：任一侧有效字符数不超过该值时，跨 VAD 静音断档阻断合并。
pub const VAD_MERGE_SHORT_TEXT_MAX_CHARS: usize = 4;

/// 计算字幕语义字符数：优先中文轨道，否则回退英文轨道，仅统计字母数字字符。
pub fn semantic_char_count(seg: &Segment) -> usize {
    if !seg.zh.trim().is_empty() {
        seg.zh.chars().filter(|c| c.is_alphanumeric()).count()
    } else {
        seg.en.chars().filter(|c| c.is_alphanumeric()).count()
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct VadOverlapSummary {
    covered: bool,
    first_overlap_start: Option<u64>,
    last_overlap_end: u64,
    safe_tail_end: u64,
    first_vad_index: Option<usize>,
    last_vad_index: Option<usize>,
}

impl VadOverlapSummary {
    fn first_attributed_vad_index(&self) -> Option<usize> {
        self.covered.then_some(self.first_vad_index).flatten()
    }

    fn last_attributed_vad_index(&self) -> Option<usize> {
        self.covered.then_some(self.last_vad_index).flatten()
    }
}

/// 计算单条字幕的有效人声归属摘要：
/// 保留 `min_overlap_ms`、`edge_overlap_cap = 200` 与后继竞争归属规则，
/// 并独立计算 `safe_tail_end` 的句内短促尾音保护。
fn summarize_vad_attribution(
    orig_start: u64,
    orig_end: u64,
    next_orig_range: Option<(u64, u64)>,
    normalized_vad: &[SpeechSegment],
    legacy_single_pass: bool,
) -> VadOverlapSummary {
    let orig_dur = orig_end.saturating_sub(orig_start);
    let min_overlap_ms = 100u64.min((orig_dur / 3).max(1));
    let edge_overlap_cap = 200u64.min(orig_dur / 2);
    let mut summary = VadOverlapSummary::default();
    for (vad_idx, vad) in normalized_vad.iter().enumerate() {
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
        if vad.start_ms < orig_start && vad.end_ms < orig_end && overlap_ms < edge_overlap_cap {
            continue;
        }
        // 纯蹭后句开头：双向擦边基准门槛。
        if vad.start_ms > orig_start && vad.end_ms > orig_end && overlap_ms < edge_overlap_cap {
            continue;
        }
        // 策略入口：跨过原终点且明显主要归属真实后继段的 VAD 属于后继段前探，
        // 不纳入当前段尾部摘要；无真实后继段或未主要归属后继段时不得仅凭未达一半过滤。
        if !legacy_single_pass
            && vad.start_ms > orig_start
            && vad.end_ms > orig_end
            && overlap_ms < orig_dur / 2
        {
            if let Some((next_start, next_end)) = next_orig_range {
                let next_ov_start = next_start.max(vad.start_ms);
                let next_ov_end = next_end.min(vad.end_ms);
                if next_ov_end > next_ov_start && next_ov_end - next_ov_start > overlap_ms {
                    continue;
                }
            }
        }
        if summary.first_overlap_start.is_none() {
            summary.first_overlap_start = Some(vad.start_ms);
            summary.first_vad_index = Some(vad_idx);
        }
        summary.last_overlap_end = summary.last_overlap_end.max(vad.end_ms);
        summary.last_vad_index = Some(vad_idx);
        summary.covered = true;
    }
    // 句内短促尾音保护：完全落在本句区间内且与区间正重叠的 VAD 段，
    // 即使未达 min_overlap_ms 被覆盖集合跳过，也不能被安全收尾误切。
    let mut safe_tail_end = summary.last_overlap_end;
    if summary.covered {
        for vad in normalized_vad {
            if vad.start_ms >= orig_start
                && vad.end_ms <= orig_end
                && vad.end_ms > orig_start
                && vad.start_ms < orig_end
                && vad.end_ms > summary.last_overlap_end
            {
                safe_tail_end = safe_tail_end.max(vad.end_ms);
            }
        }
    }
    summary.safe_tail_end = safe_tail_end;
    summary
}

struct SurvivorGuard<'a> {
    min_duration_ms: u64,
    min_gap_ms: u64,
    video_duration_limit_ms: u64,
    baseline_survivors: &'a [bool],
    has_baseline_survivors: bool,
}

impl SurvivorGuard<'_> {
    fn keeps_survivors(
        &self,
        segments: &mut [Segment],
        idx: usize,
        new_start: u64,
        new_end: u64,
    ) -> bool {
        if new_start >= new_end {
            return false;
        }
        if !self.has_baseline_survivors {
            return true;
        }
        let old_start = segments[idx].start_ms;
        let old_end = segments[idx].end_ms;
        if old_start == new_start && old_end == new_end {
            return true;
        }
        segments[idx].start_ms = new_start;
        segments[idx].end_ms = new_end;
        let survivors = timeline_survivor_mask(
            segments,
            self.min_duration_ms,
            self.min_gap_ms,
            self.video_duration_limit_ms,
        );
        segments[idx].start_ms = old_start;
        segments[idx].end_ms = old_end;
        self.baseline_survivors
            .iter()
            .zip(survivors.iter())
            .all(|(&baseline, &now)| !baseline || now)
    }
}

/// 使用 Silero VAD 人声段对视觉字幕时间轴执行带护栏的后置精修。
///
/// 仅微调 `start_ms` / `end_ms`，绝不删除或重排任何字幕段：
/// 1) 无真实重叠（`v.start_ms < e && v.end_ms > s`）的字幕完全保留原时间戳，不向邻近对白吸附；
/// 2) 旧入口保持单遍候选优先级（双边 → 仅起点 → 仅终点 → 原时间戳）与原时间戳回退基线；
///    先提交尾缩的两阶段流程仅由 [`align_segments_with_vad_policy`] 显式调用；
/// 3) 吸附必须保持 `new_start < new_end`，否则整条回退；
/// 4) 原本不交叉的相邻段吸附后绝不产生新交叉（越过相邻段边界的吸附被拒绝）；
/// 5) 擦边重叠（过短或仅从前后探入不足一半）不计入覆盖，避免把短字幕吸成瞬态闪现；
/// 6) 句内短促尾音即使未达 `min_overlap_ms` 也纳入 `safe_tail_end` 保护；
/// 7) 原本可在 `apply_timeline_rules(min_duration_ms, min_gap_ms, video_duration_ms)`
///    下存活的段，吸附后仍保持可存活（与收口共用完整基线幸存校验，含片长规则）。
pub fn align_segments_with_vad(
    segments: &mut [Segment],
    vad_segments: &[SpeechSegment],
    max_snap_ms: u64,
    min_duration_ms: u64,
    min_gap_ms: u64,
    video_duration_ms: u64,
) -> VadAlignStats {
    align_segments_with_vad_impl(
        segments,
        vad_segments,
        VadAlignPolicy::symmetric(max_snap_ms),
        min_duration_ms,
        min_gap_ms,
        Some(video_duration_ms),
        true,
    )
}

/// 按 [`VadAlignPolicy`] 执行两阶段解耦 VAD 时间轴精修。
pub fn align_segments_with_vad_policy(
    segments: &mut [Segment],
    vad_segments: &[SpeechSegment],
    policy: VadAlignPolicy,
    min_duration_ms: u64,
    min_gap_ms: u64,
    video_duration_ms: Option<u64>,
) -> VadAlignStats {
    align_segments_with_vad_impl(
        segments,
        vad_segments,
        policy,
        min_duration_ms,
        min_gap_ms,
        video_duration_ms,
        false,
    )
}

fn align_segments_with_vad_impl(
    segments: &mut [Segment],
    vad_segments: &[SpeechSegment],
    policy: VadAlignPolicy,
    min_duration_ms: u64,
    min_gap_ms: u64,
    video_duration_ms: Option<u64>,
    legacy_single_pass: bool,
) -> VadAlignStats {
    let effective_video_duration_ms = video_duration_ms.filter(|&d| d > 0);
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
    let video_duration_limit_ms = effective_video_duration_ms.unwrap_or(0);
    let baseline_survivors = timeline_survivor_mask(
        segments,
        min_duration_ms,
        min_gap_ms,
        video_duration_limit_ms,
    );
    let has_baseline_survivors = baseline_survivors.iter().any(|&survives| survives);
    let survivor_guard = SurvivorGuard {
        min_duration_ms,
        min_gap_ms,
        video_duration_limit_ms,
        baseline_survivors: &baseline_survivors,
        has_baseline_survivors,
    };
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

    let mut summaries = vec![VadOverlapSummary::default(); segments.len()];
    for (pos, &idx) in valid_order.iter().enumerate() {
        let (orig_start, orig_end) = orig_times[idx];
        let next_orig_range = valid_order
            .get(pos + 1)
            .map(|&next_idx| orig_times[next_idx]);
        summaries[idx] = summarize_vad_attribution(
            orig_start,
            orig_end,
            next_orig_range,
            &normalized_vad,
            legacy_single_pass,
        );
    }

    let mut working_start: Vec<u64> = orig_times.iter().map(|&(start, _)| start).collect();
    let mut working_end: Vec<u64> = orig_times.iter().map(|&(_, end)| end).collect();
    let mut shrunk_in_pass1 = vec![false; segments.len()];

    // Pass 1：先全量安全收尾（end_shrink）；旧入口保留单遍原始回退基线，
    // 仅在显式策略入口提交尾缩。
    if !legacy_single_pass {
        for &idx in &valid_order {
            let (orig_start, orig_end) = orig_times[idx];
            let summary = summaries[idx];
            if !summary.covered || policy.max_end_shrink_ms == 0 {
                continue;
            }
            // 先用未加尾缓冲的 safe_tail_end 判断缩尾资格，避免 pad 掩盖超限收缩。
            if orig_end.saturating_sub(summary.safe_tail_end) > policy.max_end_shrink_ms {
                continue;
            }
            let mut target_end = summary
                .safe_tail_end
                .saturating_add(policy.end_tail_pad_ms)
                .min(orig_end);
            if let Some(vd) = effective_video_duration_ms {
                target_end = target_end.min(vd);
            }
            if target_end < orig_end
                && orig_end - target_end <= policy.max_end_shrink_ms
                && target_end > orig_start
                && survivor_guard.keeps_survivors(segments, idx, working_start[idx], target_end)
            {
                working_end[idx] = target_end;
                shrunk_in_pass1[idx] = true;
                segments[idx].start_ms = working_start[idx];
                segments[idx].end_ms = target_end;
            }
        }
    }

    // Pass 2：再按时间顺序对齐起点（start_snap）与结尾微延（end_extend）。
    for (pos, &idx) in valid_order.iter().enumerate() {
        let (orig_start, orig_end) = orig_times[idx];
        let prev_orig_end = pos
            .checked_sub(1)
            .map(|prev_pos| orig_times[valid_order[prev_pos]].1);
        let next_orig_start = valid_order
            .get(pos + 1)
            .map(|&next_idx| orig_times[next_idx].0);
        let prev_aligned_end = pos
            .checked_sub(1)
            .map(|prev_pos| working_end[valid_order[prev_pos]]);
        let summary = summaries[idx];

        let mut start_candidate = None;
        if summary.covered && policy.max_start_snap_ms > 0 {
            let first_start = summary.first_overlap_start.unwrap_or(orig_start);
            if first_start != orig_start
                && first_start.abs_diff(orig_start) <= policy.max_start_snap_ms
            {
                let allowed = match prev_orig_end {
                    None => true,
                    Some(prev_orig_end) => {
                        let prev_end = prev_aligned_end.unwrap_or(prev_orig_end);
                        if legacy_single_pass {
                            if prev_orig_end <= orig_start {
                                // 旧入口保持兼容：原本不交叉时不得越过前驱对齐后的终点。
                                first_start >= prev_end
                            } else {
                                // 旧入口原本已重叠：不使重叠进一步恶化。
                                first_start >= orig_start
                            }
                        } else {
                            let required_start = prev_end.saturating_add(min_gap_ms);
                            // 原本已重叠或间距不足 min_gap_ms 时，以 orig_start 为“不恶化”下界。
                            first_start >= orig_start.min(required_start)
                        }
                    }
                };
                if allowed {
                    start_candidate = Some(first_start);
                }
            }
        }

        let mut end_candidate = None;
        let end_limit_ms = if legacy_single_pass {
            policy.max_end_shrink_ms.max(policy.max_end_extend_ms)
        } else {
            policy.max_end_extend_ms
        };
        if !shrunk_in_pass1[idx] && summary.covered && end_limit_ms > 0 {
            if legacy_single_pass {
                let mut desired_end = summary
                    .last_overlap_end
                    .saturating_add(policy.end_tail_pad_ms);
                if let Some(vd) = effective_video_duration_ms {
                    desired_end = desired_end.min(vd);
                }
                let within_threshold =
                    desired_end != orig_end && desired_end.abs_diff(orig_end) <= end_limit_ms;
                if within_threshold {
                    let allowed = match next_orig_start {
                        Some(next_start) => {
                            if orig_end <= next_start {
                                // 原本不交叉：终点候选不得越过真实后继原始起点。
                                desired_end <= next_start
                            } else {
                                // 旧入口原本已重叠时仅允许不恶化重叠的收尾方向。
                                desired_end <= orig_end
                            }
                        }
                        None => true,
                    };
                    if allowed {
                        end_candidate = Some(desired_end);
                    }
                }
            } else if summary.last_overlap_end > orig_end
                && summary.last_overlap_end.saturating_sub(orig_end) <= policy.max_end_extend_ms
            {
                // 仅真实尾音越过 orig_end 才允许延长，且不叠加尾缓冲；
                // 超限判断先于边界/片长夹紧，避免夹紧后误判为近距延长。
                let mut clamped_end = summary.last_overlap_end;
                if let Some(next_start) = next_orig_start {
                    clamped_end = clamped_end.min(next_start.saturating_sub(min_gap_ms));
                }
                if let Some(vd) = effective_video_duration_ms {
                    clamped_end = clamped_end.min(vd);
                }
                if clamped_end > working_end[idx] {
                    end_candidate = Some(clamped_end);
                }
            }
        }

        let base_start = working_start[idx];
        let base_end = working_end[idx];
        let (final_start, final_end, _, _) = resolve_snap_bounds(
            base_start,
            base_end,
            start_candidate,
            end_candidate,
            |new_start, new_end| survivor_guard.keeps_survivors(segments, idx, new_start, new_end),
        );
        working_start[idx] = final_start;
        working_end[idx] = final_end;
        segments[idx].start_ms = final_start;
        segments[idx].end_ms = final_end;

        let start_snapped = final_start != orig_start;
        let end_snapped = final_end != orig_end;
        if summary.covered {
            stats.covered_segments += 1;
        }
        if start_snapped {
            stats.start_snapped_count += 1;
        }
        if end_snapped {
            stats.end_snapped_count += 1;
            if final_end < orig_end {
                stats.end_shrunk_count += 1;
            } else {
                stats.end_extended_count += 1;
            }
        }
        stats.total_abs_shift_ms = stats
            .total_abs_shift_ms
            .saturating_add(final_start.abs_diff(orig_start))
            .saturating_add(final_end.abs_diff(orig_end));
        details[idx] = Some(SegmentVadAlignDetail {
            segment_index: idx,
            orig_start_ms: orig_start,
            orig_end_ms: orig_end,
            aligned_start_ms: final_start,
            aligned_end_ms: final_end,
            vad_covered: summary.covered,
            start_snapped,
            end_snapped,
        });
    }

    stats.details = details
        .into_iter()
        .map(|detail| detail.expect("每个下标都已生成对齐明细"))
        .collect();
    stats.uncovered_segments = stats.total_segments - stats.covered_segments;
    stats
}

/// 基于不可变原始字幕条目一次性预计算每个相邻边界是否需要阻断合并。
///
/// 返回长度固定为 `segments.len().saturating_sub(1)`，下标 `i` 对应
/// `segments[i]` 与 `segments[i + 1]` 之间的合并边界；`true` 表示禁止合并。
/// 仅当两侧均有明确有效人声归属、分别落在相邻且不同的规范化人声段、
/// 人声断档达到阈值，且断档确实位于本次字幕交界处时才阻断。
/// 任一侧无有效覆盖或归属不明确时返回 `false`，维持原有合并行为。
pub fn compute_vad_merge_block_boundaries(
    segments: &[Segment],
    vad_segments: &[SpeechSegment],
    frame_step_ms: u64,
    min_silence_gap_ms: u64,
    end_time_mode: EndTimeMode,
) -> Vec<bool> {
    compute_vad_merge_block_boundaries_with_synthetic(
        segments,
        vad_segments,
        frame_step_ms,
        min_silence_gap_ms,
        end_time_mode,
        None,
    )
}

/// 与 [`compute_vad_merge_block_boundaries`] 相同，但允许为每段标注“合成时间轴”
/// （`vad_gap_rescue` 补抽帧按 VAD 空窗切出的 `start_ms/end_ms`）。
///
/// 相邻任一侧为合成时间轴时，其由 `min_gap_ms` 裁剪形成的间隔不得当作视觉
/// 抽帧空框证据；短句保护与超长静音规则仍照常生效。
pub fn compute_vad_merge_block_boundaries_with_synthetic(
    segments: &[Segment],
    vad_segments: &[SpeechSegment],
    frame_step_ms: u64,
    min_silence_gap_ms: u64,
    end_time_mode: EndTimeMode,
    synthetic_timing: Option<&[bool]>,
) -> Vec<bool> {
    let Some(boundary_count) = segments.len().checked_sub(1) else {
        return Vec::new();
    };
    let mut blocked = vec![false; boundary_count];
    let normalized_vad = normalize_vad_segments(vad_segments);
    if normalized_vad.is_empty() {
        return blocked;
    }
    let orig_times: Vec<(u64, u64)> = segments
        .iter()
        .map(|seg| (seg.start_ms, seg.end_ms))
        .collect();
    let mut valid_order: Vec<usize> = (0..segments.len())
        .filter(|&idx| orig_times[idx].1 > orig_times[idx].0)
        .collect();
    valid_order.sort_unstable_by_key(|&idx| (orig_times[idx].0, orig_times[idx].1, idx));
    let mut summaries = vec![VadOverlapSummary::default(); segments.len()];
    for (pos, &idx) in valid_order.iter().enumerate() {
        let (orig_start, orig_end) = orig_times[idx];
        let next_orig_range = valid_order
            .get(pos + 1)
            .map(|&next_idx| orig_times[next_idx]);
        summaries[idx] = summarize_vad_attribution(
            orig_start,
            orig_end,
            next_orig_range,
            &normalized_vad,
            false,
        );
    }
    let align_tolerance_ms = frame_step_ms.max(1);
    for (idx, is_blocked) in blocked.iter_mut().enumerate() {
        let Some(prev_idx) = summaries[idx].last_attributed_vad_index() else {
            continue;
        };
        let Some(curr_idx) = summaries[idx + 1].first_attributed_vad_index() else {
            continue;
        };
        if prev_idx.checked_add(1) != Some(curr_idx) {
            continue;
        }
        let prev_vad = &normalized_vad[prev_idx];
        let curr_vad = &normalized_vad[curr_idx];
        let silence_gap = curr_vad.start_ms.saturating_sub(prev_vad.end_ms);
        if silence_gap < min_silence_gap_ms {
            continue;
        }
        let boundary_ms = segments[idx].end_ms;
        let next_start_ms = segments[idx + 1].start_ms;
        // 允许 prev 人声尾音落在正向视觉间隙 [prev.end_ms, curr.start_ms] 内，
        // 但不得越过 curr 起点，确保静音断档落在本次字幕交界而非 curr 内部。
        if prev_vad.end_ms > next_start_ms {
            continue;
        }
        // prev.end_ms 不得明显晚于 curr 人声起点（仅容忍 next_frame 下 1 个抽帧步长），
        // 防止拿 prev 内部较早停顿或与交界无关的内部静音误禁合并。
        if boundary_ms > curr_vad.start_ms.saturating_add(align_tolerance_ms) {
            continue;
        }
        let raw_gap_ms = segments[idx + 1]
            .start_ms
            .saturating_sub(segments[idx].end_ms);
        let effective_sampling_gap_ms = match end_time_mode {
            EndTimeMode::NextFrame => raw_gap_ms,
            EndTimeMode::LastFrame => raw_gap_ms.saturating_sub(frame_step_ms),
        };
        let has_sampling_gap_evidence = if frame_step_ms > 0 {
            effective_sampling_gap_ms >= frame_step_ms.saturating_sub(1).max(1)
        } else {
            effective_sampling_gap_ms > 0
        };
        let has_synthetic_timing = synthetic_timing.is_some_and(|flags| {
            flags.get(idx).copied().unwrap_or(false) || flags.get(idx + 1).copied().unwrap_or(false)
        });
        let has_sampling_gap_evidence = has_sampling_gap_evidence && !has_synthetic_timing;
        let is_short_utterance = semantic_char_count(&segments[idx])
            <= VAD_MERGE_SHORT_TEXT_MAX_CHARS
            || semantic_char_count(&segments[idx + 1]) <= VAD_MERGE_SHORT_TEXT_MAX_CHARS;
        let is_long_silence = silence_gap >= VAD_MERGE_LONG_SILENCE_GAP_MS;
        if is_short_utterance || has_sampling_gap_evidence || is_long_silence {
            *is_blocked = true;
        }
    }
    blocked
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
        !has_real_text_normalized(&self.zh) && !has_real_text_normalized(&self.en)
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

        // 空格与一般弱标点差异继续允许合并。
        assert!(can_merge_adjacent(
            &seg(0, 1000, "你好 世界"),
            &seg(1100, 1500, "你 好，世界")
        ));
        // 引号语义参与比较：无引号与带引号不得合并；引号成对归一化后可合并。
        assert!(!can_merge_adjacent(
            &seg(0, 1000, "是吗"),
            &seg(1100, 1500, "\"是吗\"")
        ));
        assert!(!can_merge_adjacent(
            &seg(0, 1000, "是吗"),
            &seg(1100, 1500, "“是吗”")
        ));
        assert!(can_merge_adjacent(
            &seg(0, 1000, "“是吗”"),
            &seg(1100, 1500, "\"是吗\"")
        ));
    }

    #[test]
    fn comparison_normalizes_quotes_without_rewriting_export_text() {
        assert_eq!(normalize_for_compare("“是吗”"), "\"是吗\"");
        assert_eq!(normalize_for_compare("＂是吗＂"), "\"是吗\"");
        assert_eq!(normalize_for_compare("‘Hello’"), "'Hello'");
        assert_eq!(normalize_for_compare("＇Hello＇"), "'Hello'");
        assert_eq!(normalize_for_compare("「是吗」"), "「是吗」");
        assert_eq!(normalize_for_compare("『是吗』"), "『是吗』");

        // 成对双引号归一化可合并，合并后导出文本保持首条原文。
        let mut segs = vec![seg(0, 1000, "“是吗”"), seg(1100, 1500, "\"是吗\"")];
        merge_adjacent(&mut segs);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].zh, "“是吗”");

        // 英文字词内部撇号继续剥离容错：don't / don’t / dont 互相可合并。
        assert_eq!(normalize_for_compare("don't"), "dont");
        assert_eq!(normalize_for_compare("don’t"), "dont");
        assert_eq!(normalize_for_compare("don＇t"), "dont");
        assert_eq!(normalize_for_compare("dont"), "dont");
        // 左单引号不是撇号变体，即使夹在英文字母间也按引用标点保留。
        assert_eq!(normalize_for_compare("don‘t"), "don't");
        for a in ["don't", "don’t", "dont"] {
            for b in ["don't", "don’t", "dont"] {
                assert!(
                    can_merge_adjacent(&seg(0, 1000, a), &seg(1100, 1500, b)),
                    "{a:?} vs {b:?}"
                );
            }
        }

        // 非词内单引号保留引号语义：'Hello' 与 Hello 不得合并。
        assert!(!can_merge_adjacent(
            &seg(0, 1000, "'Hello'"),
            &seg(1100, 1500, "Hello")
        ));
        assert!(!can_merge_adjacent(
            &seg(0, 1000, "‘Hello’"),
            &seg(1100, 1500, "Hello")
        ));
        // 非 ASCII 拉丁邻接的撇号不得剥离，保留为普通单引号语义。
        assert_eq!(normalize_for_compare("你’好"), "你'好");
        assert!(!can_merge_adjacent(
            &seg(0, 1000, "「是吗」"),
            &seg(1100, 1500, "是吗")
        ));
        assert!(can_merge_adjacent(
            &seg(0, 1000, "「是吗」"),
            &seg(1100, 1500, "「 是吗 」")
        ));
    }

    #[test]
    fn pure_quotes_do_not_count_as_real_text() {
        assert!(!same_text(&seg(0, 1000, "\"\""), &seg(1100, 1500, "\"\"")));
        assert!(!same_text(&seg(0, 1000, "''"), &seg(1100, 1500, "‘’")));
        assert!(!same_text(&seg(0, 1000, "“”"), &seg(1100, 1500, "\"\"")));
        assert!(same_text(
            &seg(0, 1000, "\"是吗\""),
            &seg(1100, 1500, "“是吗”")
        ));
        let pure_quote_compare = comparison_text(&seg(0, 1000, "\"''\""), ExportMode::Zh);
        assert!(pure_quote_compare.is_empty());
        // 跨区域去重同样不得把纯引号误当真实正文合并。
        let entries = vec![
            region_entry(1, false, 1000, 2000, "\"\"", 0.8, 0.5, 0.5, 0),
            region_entry(2, false, 1000, 2000, "\"\"", 0.8, 0.5, 0.5, 0),
        ];
        let (out, _) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn pure_corner_brackets_do_not_count_as_real_text() {
        for text in ["「 」", "『』", "「」"] {
            let segment = seg(0, 1000, text);
            assert!(
                comparison_text(&segment, ExportMode::Zh).is_empty(),
                "{text:?} 应视为空文本"
            );
            assert!(
                !same_text(&segment, &seg(1100, 1500, text)),
                "{text:?} 不得被当作真实正文合并"
            );
        }
        // 含真实正文时角括号保留引号语义：不得与无括号文本合并。
        assert!(!same_text(
            &seg(0, 1000, "「是吗」"),
            &seg(1100, 1500, "是吗")
        ));
        // 仅空白差异时角括号文本仍可合并。
        assert!(same_text(
            &seg(0, 1000, "「是吗」"),
            &seg(1100, 1500, "「 是吗 」")
        ));
        // 跨区域去重同样不得把纯角括号误当真实正文。
        let entries = vec![
            region_entry(1, false, 1000, 2000, "「 」", 0.8, 0.5, 0.5, 0),
            region_entry(2, false, 1000, 2000, "『』", 0.8, 0.5, 0.5, 0),
        ];
        let (out, _) = dedup_and_sort_cross_region(entries, ExportMode::Zh);
        assert_eq!(out.len(), 2);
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

    #[test]
    fn vad_align_asymmetric_two_phase_real_seven_segments() {
        // 合成基准时间线与取证对齐点：
        // - BASE=45_152ms 为合成基准偏移；#1494 绝对区间对齐 51_500..57_000，
        //   VAD 51_644..56_456（缩尾 544ms，与 bugs.md:44 一致）；
        // - #1491..~#1493/#1495 的起点与区间为合成值，但缩尾量与取证表一致
        //   (#1491 740ms / #1492 676ms / #1493 1440ms)；
        // - #1496/#1497 保留取证紧贴边界：原尾 18_500 = 后段原起点 18_500，
        //   #1496 缩尾 576ms 至 17_924，#1497 起点前吸至 18_172。
        const BASE: u64 = 45_152;
        let labels = [
            "#1491", "#1492", "#1493", "#1494", "#1495", "#1496", "#1497",
        ];
        let seg_ranges = [
            (300, 2000),
            (2100, 3800),
            (3900, 6150),
            (6348, 11_848),
            (12_100, 15_000),
            (15_300, 18_500),
            (18_500, 19_900),
        ];
        let vad_ranges = [
            (400, 1260),
            (2200, 3124),
            (4000, 4710),
            (6492, 11_304),
            (12_200, 14_700),
            (15_400, 17_924),
            (18_172, 19_300),
        ];
        assert_eq!(
            (BASE + seg_ranges[3].0, BASE + seg_ranges[3].1),
            (51_500, 57_000)
        );
        assert_eq!(
            (BASE + vad_ranges[3].0, BASE + vad_ranges[3].1),
            (51_644, 56_456)
        );
        let mut segs: Vec<Segment> = seg_ranges
            .iter()
            .enumerate()
            .map(|(i, &(start, end))| seg(BASE + start, BASE + end, labels[i]))
            .collect();
        let vads: Vec<SpeechSegment> = vad_ranges
            .iter()
            .map(|&(start, end)| vad_seg(BASE + start, BASE + end))
            .collect();

        let stats = align_segments_with_vad_policy(
            &mut segs,
            &vads,
            VadAlignPolicy::asymmetric_for_frame_step(500),
            0,
            0,
            None,
        );

        // #1494 开头前吸至 51644（相对基准 6492），结尾缩至 56656（缩尾 344ms，含 200ms 尾缓冲）。
        assert_eq!(
            (segs[3].start_ms, segs[3].end_ms),
            (BASE + 6492, BASE + 11_504)
        );
        // #1497 开头前吸至 63324（相对基准 18172），不再被 #1496 旧对齐终点挡住。
        assert_eq!(
            (segs[6].start_ms, segs[6].end_ms),
            (BASE + 18_172, BASE + 19_500)
        );
        // #1496 缩尾 376ms 至 18_124，低于非对称上限 1500ms，释放 #1497 零间隙前吸。
        assert_eq!(
            (segs[5].start_ms, segs[5].end_ms),
            (BASE + 15_400, BASE + 18_124)
        );
        for i in 0..7 {
            let orig_start = BASE + seg_ranges[i].0;
            let orig_end = BASE + seg_ranges[i].1;
            assert_eq!(segs[i].start_ms, BASE + vad_ranges[i].0, "index {i}");
            assert_eq!(segs[i].end_ms, BASE + vad_ranges[i].1 + 200, "index {i}");
            assert!(segs[i].start_ms < segs[i].end_ms, "index {i}");
            assert!(segs[i].start_ms.abs_diff(orig_start) <= 500, "index {i}");
            assert!(segs[i].end_ms.abs_diff(orig_end) <= 1500, "index {i}");
            assert!(stats.details[i].vad_covered, "index {i}");
            assert!(stats.details[i].start_snapped, "index {i}");
            assert!(stats.details[i].end_snapped, "index {i}");
        }
        assert_eq!(stats.covered_segments, 7);
        assert_eq!(stats.start_snapped_count, 7);
        assert_eq!(stats.end_snapped_count, 7);
        assert_eq!(stats.end_shrunk_count, 7);
        assert_eq!(stats.end_extended_count, 0);
        assert_eq!(
            stats.end_snapped_count,
            stats.end_shrunk_count + stats.end_extended_count
        );
        assert_eq!(stats.total_abs_shift_ms, 4448);

        // #1496/#1497 零间隙紧贴边界：原时间戳相等不得误判为重叠而拒绝后段前吸。
        let boundary_segs = [seg(15_300, 18_500, "#1496"), seg(18_500, 19_900, "#1497")];
        let boundary_vads = [vad_seg(15_400, 17_924), vad_seg(18_172, 19_300)];
        let mut segs = boundary_segs.to_vec();
        let stats = align_segments_with_vad_policy(
            &mut segs,
            &boundary_vads,
            VadAlignPolicy::asymmetric_for_frame_step(500),
            100,
            1,
            None,
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (15_400, 18_124));
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (18_172, 19_500));
        assert!(stats.details[1].start_snapped);
        let out = apply_timeline_rules(segs, 100, 1, 0);
        assert_eq!(out.len(), 2, "收口后两段均须存活：{out:?}");
        assert_eq!(out[0].zh, "#1496");
        assert_eq!(out[1].zh, "#1497");

        // 仅关闭 Pass 1 尾缩：零间隙边界保持相等，后段前吸被护栏拒绝。
        let mut segs = boundary_segs.to_vec();
        let no_shrink_policy = VadAlignPolicy {
            max_end_shrink_ms: 0,
            ..VadAlignPolicy::asymmetric_for_frame_step(500)
        };
        let stats = align_segments_with_vad_policy(
            &mut segs,
            &boundary_vads,
            no_shrink_policy,
            100,
            1,
            None,
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (15_400, 18_500));
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (18_500, 19_900));
        assert!(!stats.details[1].start_snapped);
        let out = apply_timeline_rules(segs, 100, 1, 0);
        assert_eq!(out.len(), 2, "收口后两段均须存活：{out:?}");
    }

    #[test]
    fn vad_align_legacy_start_snap_ignores_new_min_gap_guard() {
        // 旧对称入口不得套用非 legacy 的 min_gap_ms 起点下界：
        // 原本不交叉时只要求 candidate start >= prev_aligned_end（2000），2050 合法。
        let mut segs = vec![seg(1000, 2000, "前句"), seg(2300, 3000, "后句")];
        let vads = [vad_seg(1000, 2000), vad_seg(2050, 3000)];
        let stats = align_segments_with_vad(&mut segs, &vads, 500, 0, 100, 10_000);
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (2050, 3000));
        assert!(stats.details[1].start_snapped);
    }

    #[test]
    fn vad_align_legacy_overlap_start_snap_keeps_orig_start_floor() {
        // 旧对称入口原本已重叠（2400 < 2500）时仍以 orig_start 2400 为下界，
        // 不得因前句缩尾释放空间而把后段起点前吸到 2350。
        let mut segs = vec![seg(1000, 2500, "前句"), seg(2400, 3500, "后句")];
        let vads = [vad_seg(1000, 2100), vad_seg(2350, 3500)];
        let stats = align_segments_with_vad(&mut segs, &vads, 500, 0, 0, 10_000);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 2100));
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (2400, 3500));
        assert!(!stats.details[1].start_snapped);
    }

    #[test]
    fn vad_align_legacy_keeps_back_head_overlap_above_edge_cap() {
        let mut segs = vec![seg(1000, 1500, "旧入口后向擦边")];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(1280, 1600)], 500, 100, 0, 0);
        assert!(stats.details[0].vad_covered);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1280, 1600));
        assert_eq!(stats.covered_segments, 1);
        assert_eq!(stats.start_snapped_count, 1);
        assert_eq!(stats.end_snapped_count, 1);
    }

    #[test]
    fn vad_align_policy_keeps_tail_vad_without_successor() {
        let mut segs = vec![seg(1000, 3000, "策略入口保留尾部 VAD")];
        let stats = align_segments_with_vad_policy(
            &mut segs,
            &[vad_seg(1000, 2250), vad_seg(2750, 3100)],
            VadAlignPolicy::asymmetric_for_frame_step(500),
            100,
            0,
            None,
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3100));
        assert_eq!(stats.end_shrunk_count, 0);
        assert_eq!(stats.end_extended_count, 1);
        assert!(stats.details[0].vad_covered);
    }

    #[test]
    fn vad_align_legacy_prefers_start_when_joint_snap_fails() {
        // 旧入口保持原候选优先级：双边吸附仅 100ms < min_duration_ms 150ms 非法时，
        // 应先回退到仅起点吸附 (1200, 1500)，而不是保留 Pass 1 预提交的尾缩 (1000, 1300)。
        let mut segs = vec![seg(1000, 1500, "A")];
        let stats = align_segments_with_vad(&mut segs, &[vad_seg(1200, 1300)], 500, 150, 0, 0);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1200, 1500));
        assert_eq!(stats.start_snapped_count, 1);
        assert_eq!(stats.end_snapped_count, 0);
        assert_eq!(stats.end_shrunk_count, 0);
        assert_eq!(stats.end_extended_count, 0);
        assert!(stats.details[0].start_snapped);
        assert!(!stats.details[0].end_snapped);
    }

    #[test]
    fn vad_align_asymmetric_threshold_boundaries() {
        let policy = VadAlignPolicy::asymmetric_for_frame_step(500);
        assert_eq!(policy.max_start_snap_ms, 500);
        assert_eq!(policy.max_end_extend_ms, 500);
        assert_eq!(policy.max_end_shrink_ms, 1500);
        assert_eq!(policy.end_tail_pad_ms, 200);
        assert_eq!(
            VadAlignPolicy::asymmetric_for_frame_step(0).max_start_snap_ms,
            1
        );
        assert_eq!(
            VadAlignPolicy::asymmetric_for_frame_step(0).max_end_shrink_ms,
            1500
        );
        assert_eq!(
            VadAlignPolicy::asymmetric_for_frame_step(10_000).max_start_snap_ms,
            500
        );

        // 尾缩 1440ms <= 1500ms 允许，加 200ms 尾缓冲后收至 3760。
        let mut segs = vec![seg(1000, 5000, "尾缩允许")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 3560)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3760));
        assert_eq!(stats.end_shrunk_count, 1);
        assert_eq!(stats.end_snapped_count, 1);

        // 尾缩恰好 1500ms 允许，加 200ms 尾缓冲后收至 3700。
        let mut segs = vec![seg(1000, 5000, "尾缩上界允许")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 3500)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3700));
        assert_eq!(stats.end_shrunk_count, 1);
        assert_eq!(stats.end_snapped_count, 1);

        // 尾缩 1501ms > 1500ms 拒绝。
        let mut segs = vec![seg(1000, 5000, "尾缩上界拒绝")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 3499)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 5000));
        assert_eq!(stats.end_shrunk_count, 0);
        assert_eq!(stats.end_extended_count, 0);
        assert_eq!(stats.end_snapped_count, 0);

        // 尾缩 1600ms > 1500ms 拒绝。
        let mut segs = vec![seg(1000, 5000, "尾缩拒绝")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 3400)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 5000));
        assert_eq!(stats.end_shrunk_count, 0);
        assert_eq!(stats.end_extended_count, 0);
        assert_eq!(stats.end_snapped_count, 0);

        // 尾延 500ms 允许、600ms 拒绝。
        let mut segs = vec![seg(1000, 3000, "尾延允许")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 3500)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3500));
        assert_eq!(stats.end_extended_count, 1);
        assert_eq!(stats.end_shrunk_count, 0);
        let mut segs = vec![seg(1000, 3000, "尾延拒绝")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 3600)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3000));
        assert_eq!(stats.end_extended_count, 0);
        assert_eq!(stats.end_snapped_count, 0);

        // 起点前吸 600ms > 500ms 拒绝，500ms 边界允许。
        let mut segs = vec![seg(1000, 3000, "前吸拒绝")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(400, 3000)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3000));
        assert_eq!(stats.start_snapped_count, 0);
        let mut segs = vec![seg(1000, 3000, "前吸允许")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(500, 3000)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (500, 3000));
        assert_eq!(stats.start_snapped_count, 1);
    }

    #[test]
    fn vad_align_merged_vad_spanning_two_segments_respects_guards() {
        let policy = VadAlignPolicy::asymmetric_for_frame_step(500);
        let mut segs = vec![seg(1000, 3000, "前句"), seg(3200, 5000, "后句")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 3500)], policy, 0, 0, None);
        // 合并 VAD 横跨两句：前句延长被夹紧到后句原始起点（min_gap=0 允许贴合），不得侵占后句。
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3200));
        assert!(segs[0].end_ms <= segs[1].start_ms);
        // 后句尾部按合并 VAD 终点 + 200ms 尾缓冲缩回至 3700。
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (3200, 3700));
        assert_eq!(stats.end_shrunk_count, 1);
        assert_eq!(stats.end_extended_count, 1);
        assert_eq!(stats.start_snapped_count, 0);
    }

    #[test]
    fn vad_align_protects_contained_short_tail_but_not_cross_boundary_edge() {
        let policy = VadAlignPolicy {
            end_tail_pad_ms: 0,
            ..VadAlignPolicy::asymmetric_for_frame_step(500)
        };

        // 句尾短促包含型 VAD 80ms < min_overlap_ms 100ms，不得被误切。
        let mut segs = vec![seg(1000, 5000, "短尾保护")];
        let vads = [vad_seg(1000, 2000), vad_seg(4800, 4880)];
        let stats = align_segments_with_vad_policy(&mut segs, &vads, policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 4880));
        assert_eq!(stats.end_shrunk_count, 1);

        // 跨过 orig_end 的下句擦边 VAD 被擦边规则过滤，不得抬高 safe_tail_end 或阻碍收尾。
        let mut segs = vec![seg(1000, 5000, "跨句擦边")];
        let vads = [vad_seg(1000, 4000), vad_seg(4900, 6000)];
        let stats = align_segments_with_vad_policy(&mut segs, &vads, policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 4000));
        assert_eq!(stats.end_shrunk_count, 1);
        assert_eq!(stats.end_extended_count, 0);
    }

    #[test]
    fn vad_align_policy_end_tail_pad_and_video_duration_caps() {
        let base_policy = VadAlignPolicy {
            max_start_snap_ms: 500,
            max_end_extend_ms: 0,
            max_end_shrink_ms: 1500,
            end_tail_pad_ms: 120,
        };

        // 显式非零尾缓冲生效：VAD 终点 4000 + 120 = 4120。
        let mut segs = vec![seg(1000, 5000, "尾缓冲")];
        let stats = align_segments_with_vad_policy(
            &mut segs,
            &[vad_seg(1000, 4000)],
            base_policy,
            0,
            0,
            None,
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 4120));
        assert_eq!(stats.end_shrunk_count, 1);

        // 尾缓冲不得超过 orig_end：4000 + 120 被 orig_end 4050 截断，不缩不延。
        let mut segs = vec![seg(1000, 4050, "不超过原终点")];
        let stats = align_segments_with_vad_policy(
            &mut segs,
            &[vad_seg(1000, 4000)],
            base_policy,
            0,
            0,
            None,
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 4050));
        assert_eq!(stats.end_shrunk_count, 0);
        assert_eq!(stats.end_extended_count, 0);

        // 受 video_duration_ms 限制：4000 + 500 被片长 4300 截断。
        let pad_500 = VadAlignPolicy {
            end_tail_pad_ms: 500,
            ..base_policy
        };
        let mut segs = vec![seg(1000, 5000, "片长截断")];
        let stats = align_segments_with_vad_policy(
            &mut segs,
            &[vad_seg(1000, 4000)],
            pad_500,
            0,
            0,
            Some(4300),
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 4300));
        assert_eq!(stats.end_shrunk_count, 1);

        // 片长导致的收缩量超过 max_end_shrink_ms 时拒绝强行裁切。
        let mut segs = vec![seg(1000, 5000, "超限不裁")];
        let stats = align_segments_with_vad_policy(
            &mut segs,
            &[vad_seg(1000, 4000)],
            pad_500,
            0,
            0,
            Some(3000),
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 5000));
        assert_eq!(stats.end_shrunk_count, 0);
        assert_eq!(stats.end_extended_count, 0);

        // ① 原终点已超片长且缩尾量 1600ms 超限被拒后，Pass 2 不得继续向片外外推终点。
        let asymmetric = VadAlignPolicy::asymmetric_for_frame_step(500);
        let mut segs = vec![seg(1000, 3500, "片外终点不外推")];
        let stats = align_segments_with_vad_policy(
            &mut segs,
            &[vad_seg(1000, 3600)],
            asymmetric,
            100,
            0,
            Some(1900),
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3500));
        assert_eq!(stats.end_extended_count, 0);
        assert_eq!(stats.end_shrunk_count, 0);
        assert_eq!(stats.end_snapped_count, 0);

        // ② Some(0) 按未知片长处理，与 None 等价并正常尾延至 3200。
        for video_duration_ms in [None, Some(0)] {
            let mut segs = vec![seg(1000, 3000, "零片长等价未知")];
            let stats = align_segments_with_vad_policy(
                &mut segs,
                &[vad_seg(1000, 3200)],
                asymmetric,
                100,
                0,
                video_duration_ms,
            );
            assert_eq!(
                (segs[0].start_ms, segs[0].end_ms),
                (1000, 3200),
                "video_duration_ms={video_duration_ms:?}"
            );
            assert_eq!(
                stats.end_extended_count, 1,
                "video_duration_ms={video_duration_ms:?}"
            );
            assert_eq!(
                stats.end_shrunk_count, 0,
                "video_duration_ms={video_duration_ms:?}"
            );
        }
    }

    #[test]
    fn vad_align_min_duration_blocks_over_shrink() {
        let policy = VadAlignPolicy {
            end_tail_pad_ms: 0,
            ..VadAlignPolicy::asymmetric_for_frame_step(500)
        };

        // 缩尾后时长 120ms 跌破 min_duration_ms 150ms，必须拒绝并保留原终点。
        let mut segs = vec![seg(1000, 1200, "最短时长保护")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 1120)], policy, 150, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 1200));
        assert_eq!(stats.end_shrunk_count, 0);
        assert_eq!(stats.end_extended_count, 0);
        assert_eq!(stats.end_snapped_count, 0);

        // 对照：无最短时长限制时同一缩尾正常生效。
        let mut segs = vec![seg(1000, 1200, "无限制对照")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 1120)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 1120));
        assert_eq!(stats.end_shrunk_count, 1);
    }

    #[test]
    fn vad_align_tail_pad_does_not_activate_pass2_without_trailing_speech() {
        let policy = VadAlignPolicy::asymmetric_for_frame_step(500);
        assert_eq!(policy.end_tail_pad_ms, 200);

        // orig_end=2000、last_overlap_end=1900、pad=200、max_end_extend_ms=500：
        // 1900 + 200 不得把结尾推到 2100，必须保持 2000。
        let mut segs = vec![seg(1000, 2000, "尾缓冲不外推")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 1900)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 2000));
        assert!(!stats.details[0].end_snapped);
        assert_eq!(stats.end_shrunk_count, 0);
        assert_eq!(stats.end_extended_count, 0);
    }

    #[test]
    fn vad_align_shrink_eligibility_uses_unpadded_safe_tail_end() {
        let policy = VadAlignPolicy::asymmetric_for_frame_step(500);
        // (safe_tail_end, expected_end, expected_shrunk_count)
        let cases = [
            (3501, 3701, 1), // 未加 pad 缩尾 1499ms <= 1500ms，加 200ms 尾缓冲。
            (3500, 3700, 1), // 未加 pad 缩尾 1500ms 恰好允许。
            (3499, 5000, 0), // 未加 pad 缩尾 1501ms 拒绝，pad 不得放宽资格。
            (3400, 5000, 0), // 未加 pad 缩尾 1600ms 拒绝。
        ];
        for (safe_tail_end, expected_end, expected_shrunk) in cases {
            let mut segs = vec![seg(1000, 5000, "尾缩资格")];
            let stats = align_segments_with_vad_policy(
                &mut segs,
                &[vad_seg(1000, safe_tail_end)],
                policy,
                0,
                0,
                None,
            );
            assert_eq!(
                (segs[0].start_ms, segs[0].end_ms),
                (1000, expected_end),
                "safe_tail_end={safe_tail_end}"
            );
            assert_eq!(
                stats.end_shrunk_count, expected_shrunk,
                "safe_tail_end={safe_tail_end}"
            );
            assert_eq!(stats.end_extended_count, 0, "safe_tail_end={safe_tail_end}");
        }
    }

    #[test]
    fn vad_align_policy_explicit_zero_tail_pad_shrinks_to_safe_tail() {
        let zero_pad = VadAlignPolicy {
            end_tail_pad_ms: 0,
            ..VadAlignPolicy::asymmetric_for_frame_step(500)
        };
        assert_eq!(zero_pad.end_tail_pad_ms, 0);
        let mut segs = vec![seg(1000, 5000, "显式零尾缓冲")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 4000)], zero_pad, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 4000));
        assert_eq!(stats.end_shrunk_count, 1);
        assert_eq!(stats.end_extended_count, 0);
    }

    #[test]
    fn vad_align_pass2_requires_trailing_speech_within_extend_limit() {
        let policy = VadAlignPolicy::asymmetric_for_frame_step(500);

        // last_overlap_end < orig_end：不得延长。
        let mut segs = vec![seg(1000, 3000, "尾音不足")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 2900)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3000));
        assert_eq!(stats.end_extended_count, 0);

        // last_overlap_end == orig_end：不得延长。
        let mut segs = vec![seg(1000, 3000, "尾音相等")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 3000)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3000));
        assert_eq!(stats.end_extended_count, 0);

        // last_overlap_end > orig_end 且在 max_end_extend_ms 内：允许延长。
        let mut segs = vec![seg(1000, 3000, "尾音超出")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 3200)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3200));
        assert_eq!(stats.end_extended_count, 1);

        // 超出 max_end_extend_ms：即使后继原始起点很近，也不得先夹紧再判为合格。
        let mut segs = vec![seg(1000, 3000, "远尾音"), seg(3100, 4000, "后句")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1000, 3600)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3000));
        assert!(!stats.details[0].end_snapped);
        assert_eq!(stats.end_extended_count, 0);
    }

    #[test]
    fn vad_align_pass2_clamps_to_next_start_minus_min_gap() {
        let policy = VadAlignPolicy::asymmetric_for_frame_step(500);
        for (min_gap_ms, expected_end) in [(0u64, 3200u64), (1, 3199), (100, 3100)] {
            let mut segs = vec![seg(1000, 3000, "前句"), seg(3200, 4000, "后句")];
            let stats = align_segments_with_vad_policy(
                &mut segs,
                &[vad_seg(1000, 3400)],
                policy,
                0,
                min_gap_ms,
                None,
            );
            assert_eq!(
                (segs[0].start_ms, segs[0].end_ms),
                (1000, expected_end),
                "min_gap_ms={min_gap_ms}"
            );
            assert!(stats.details[0].end_snapped, "min_gap_ms={min_gap_ms}");
            assert!(
                segs[0].end_ms <= segs[1].start_ms.saturating_sub(min_gap_ms),
                "min_gap_ms={min_gap_ms}"
            );
        }
    }

    #[test]
    fn vad_align_pass2_clamps_to_video_duration() {
        let policy = VadAlignPolicy::asymmetric_for_frame_step(500);

        let mut segs = vec![seg(1000, 3000, "片长夹紧")];
        let stats = align_segments_with_vad_policy(
            &mut segs,
            &[vad_seg(1000, 3400)],
            policy,
            0,
            0,
            Some(3200),
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3200));
        assert_eq!(stats.end_extended_count, 1);

        // 夹紧后未超过当前工作终点时不得改写。
        let mut segs = vec![seg(1000, 3000, "片长不后退")];
        let stats = align_segments_with_vad_policy(
            &mut segs,
            &[vad_seg(1000, 3400)],
            policy,
            0,
            0,
            Some(3000),
        );
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 3000));
        assert_eq!(stats.end_extended_count, 0);
    }

    #[test]
    fn vad_align_pass2_skips_degenerate_segment() {
        let policy = VadAlignPolicy::asymmetric_for_frame_step(500);
        let mut segs = vec![seg(2000, 2000, "退化段")];
        let stats =
            align_segments_with_vad_policy(&mut segs, &[vad_seg(1900, 2200)], policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (2000, 2000));
        assert!(!stats.details[0].vad_covered);
        assert!(!stats.details[0].start_snapped);
        assert!(!stats.details[0].end_snapped);
        assert_eq!(stats.total_abs_shift_ms, 0);
    }

    #[test]
    fn vad_align_tail_pad_keeps_contained_short_tail_protection() {
        let policy = VadAlignPolicy::asymmetric_for_frame_step(500);

        // 句尾短促包含型 VAD 80ms < min_overlap_ms，仍须纳入 safe_tail_end：
        // 保护后 4880 + 200 = 5080；若无保护，safe_tail_end=2000 会因 3600ms > 1500ms 被拒。
        let mut segs = vec![seg(1000, 5600, "短尾保护")];
        let vads = [vad_seg(1000, 2000), vad_seg(4800, 4880)];
        let stats = align_segments_with_vad_policy(&mut segs, &vads, policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 5080));
        assert_eq!(stats.end_shrunk_count, 1);
        assert_eq!(stats.end_extended_count, 0);

        // 短尾保护 + 200ms 缓冲达到/超过 orig_end 时按原终点截断，不计为收缩。
        let mut segs = vec![seg(1000, 5000, "短尾贴边")];
        let stats = align_segments_with_vad_policy(&mut segs, &vads, policy, 0, 0, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 5000));
        assert_eq!(stats.end_shrunk_count, 0);
        assert_eq!(stats.end_extended_count, 0);
    }

    #[test]
    fn vad_align_start_snap_respects_min_gap_and_not_worsen_floor() {
        let policy = VadAlignPolicy::asymmetric_for_frame_step(500);

        // 原始间距 >= min_gap：允许前吸到 prev_aligned_end + min_gap 之后（2150 >= 2000 + 100）。
        let mut segs = vec![seg(1000, 2000, "前句"), seg(2300, 3000, "后句")];
        let vads = [vad_seg(1000, 2000), vad_seg(2150, 3000)];
        let stats = align_segments_with_vad_policy(&mut segs, &vads, policy, 0, 100, None);
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (2150, 3000));
        assert!(stats.details[1].start_snapped);

        // 前吸会侵入 prev_aligned_end + min_gap（2050 < 2000 + 100）：拒绝。
        let mut segs = vec![seg(1000, 2000, "前句"), seg(2300, 3000, "后句")];
        let vads = [vad_seg(1000, 2000), vad_seg(2050, 3000)];
        let stats = align_segments_with_vad_policy(&mut segs, &vads, policy, 0, 100, None);
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (2300, 3000));
        assert!(!stats.details[1].start_snapped);

        // 原本间距已小于 min_gap（2050 - 2000 = 50 < 100）：不得继续前吸恶化到 2000。
        let mut segs = vec![seg(1000, 2000, "前句"), seg(2050, 3000, "后句")];
        let vads = [vad_seg(1000, 2000), vad_seg(2000, 3000)];
        let stats = align_segments_with_vad_policy(&mut segs, &vads, policy, 0, 100, None);
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (2050, 3000));
        assert!(!stats.details[1].start_snapped);

        // 原本已重叠（1950 < 2000）：不得前吸加重重叠。
        let mut segs = vec![seg(1000, 2000, "前句"), seg(1950, 3000, "后句")];
        let vads = [vad_seg(1000, 2000), vad_seg(1900, 3000)];
        let stats = align_segments_with_vad_policy(&mut segs, &vads, policy, 0, 20, None);
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (1950, 3000));
        assert!(!stats.details[1].start_snapped);

        // 前句缩尾后释放空间：使用对齐后的 prev_aligned_end=2700 + min_gap=100 判定 2850 合法。
        let mut segs = vec![seg(1000, 3000, "前句"), seg(3000, 4000, "后句")];
        let vads = [vad_seg(1000, 2500), vad_seg(2850, 4000)];
        let stats = align_segments_with_vad_policy(&mut segs, &vads, policy, 0, 100, None);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (1000, 2700));
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (2850, 4000));
        assert!(stats.details[1].start_snapped);
    }

    #[test]
    fn vad_merge_block_boundaries_blocks_identical_text_across_real_gap() {
        // 实机 3358/3359 同场景：209ms 跨界 VAD 因后继竞争从当前段剔除，
        // 前后分别归属 v0 / v1，568ms 静音断档必须阻断合并。
        let vads = [vad_seg(26_876, 27_556), vad_seg(28_124, 29_156)];
        let segments = [seg(27_000, 28_333, "是吗"), seg(28_333, 30_667, "是吗")];
        assert_eq!(
            compute_vad_merge_block_boundaries(
                &segments,
                &vads,
                500,
                VAD_MERGE_SILENCE_GAP_MS,
                EndTimeMode::NextFrame
            ),
            vec![true]
        );
        // 两条完全同文仍保有各自归属：prev_idx = 0，curr_idx = 1。
        assert!(can_merge_adjacent(&segments[0], &segments[1]));
        // 3359 带引号时引号语义差异也会阻止合并。
        let quoted = [seg(27_000, 28_333, "是吗"), seg(28_333, 30_667, "\"是吗\"")];
        assert_eq!(
            compute_vad_merge_block_boundaries(
                &quoted,
                &vads,
                500,
                VAD_MERGE_SILENCE_GAP_MS,
                EndTimeMode::NextFrame
            ),
            vec![true]
        );
        assert!(!can_merge_adjacent(&quoted[0], &quoted[1]));
    }

    #[test]
    fn vad_merge_block_boundaries_allows_same_voice_and_space_only_difference() {
        let vads = [vad_seg(900, 3_100)];
        // 228 + 229：仅空格差异且同属同一人声段，不得阻断。
        let space_pair = [
            seg(1_000, 2_000, "你好 世界"),
            seg(2_100, 3_000, "你好世界"),
        ];
        assert_eq!(
            compute_vad_merge_block_boundaries(
                &space_pair,
                &vads,
                500,
                VAD_MERGE_SILENCE_GAP_MS,
                EndTimeMode::NextFrame
            ),
            vec![false]
        );
        assert!(can_merge_adjacent(&space_pair[0], &space_pair[1]));
        // 3360 + 3361：同文同人声段，不得阻断。
        let same_pair = [seg(1_000, 2_000, "是吗"), seg(2_100, 3_000, "是吗")];
        assert_eq!(
            compute_vad_merge_block_boundaries(
                &same_pair,
                &vads,
                500,
                VAD_MERGE_SILENCE_GAP_MS,
                EndTimeMode::NextFrame
            ),
            vec![false]
        );
        assert!(can_merge_adjacent(&same_pair[0], &same_pair[1]));
    }

    /// 测试用合并辅助：与 pipeline 相同，按预计算 `blocked[i]` 禁止跨越对应边界。
    fn merge_with_blocked(segments: &mut Vec<Segment>, blocked: &[bool]) {
        let mut merged: Vec<Segment> = Vec::with_capacity(segments.len());
        for (idx, seg) in segments.drain(..).enumerate() {
            let boundary_blocked = idx > 0 && blocked.get(idx - 1).copied().unwrap_or(false);
            if let Some(last) = merged.last_mut() {
                if !boundary_blocked && can_merge_adjacent(last, &seg) {
                    last.end_ms = last.end_ms.max(seg.end_ms);
                    continue;
                }
            }
            merged.push(seg);
        }
        *segments = merged;
    }

    #[test]
    fn vad_merge_block_boundaries_blocks_tail_inside_positive_visual_gap() {
        // 前段 VAD 尾音 2100 落在正向视觉间隙 [2000, 2200] 内，
        // 与后段 VAD 起点 2400 仍有 300ms 静音断档，必须阻断合并。
        let vads = [vad_seg(1_000, 2_100), vad_seg(2_400, 3_400)];
        let segments = [seg(1_000, 2_000, "你好"), seg(2_200, 3_400, "你好")];
        let blocked = compute_vad_merge_block_boundaries(
            &segments,
            &vads,
            500,
            VAD_MERGE_SILENCE_GAP_MS,
            EndTimeMode::NextFrame,
        );
        assert_eq!(blocked, vec![true]);
        let mut merged = segments.to_vec();
        merge_with_blocked(&mut merged, &blocked);
        assert_eq!(merged.len(), 2);
        assert_eq!(
            (merged[0].start_ms, merged[0].end_ms, merged[1].start_ms),
            (1_000, 2_000, 2_200)
        );

        // 第二条 VAD 起点改到 2399（gap 299ms < 300ms），不应阻断，同文合并为一条。
        let short_vads = [vad_seg(1_000, 2_100), vad_seg(2_399, 3_400)];
        let blocked = compute_vad_merge_block_boundaries(
            &segments,
            &short_vads,
            500,
            VAD_MERGE_SILENCE_GAP_MS,
            EndTimeMode::NextFrame,
        );
        assert_eq!(blocked, vec![false]);
        let mut merged = segments.to_vec();
        merge_with_blocked(&mut merged, &blocked);
        assert_eq!(merged.len(), 1);
        assert_eq!((merged[0].start_ms, merged[0].end_ms), (1_000, 3_400));
    }

    #[test]
    fn vad_merge_block_boundaries_exact_silence_threshold_299_vs_300() {
        for (gap, expected) in [(299u64, false), (300u64, true)] {
            let vads = [vad_seg(1_000, 2_000), vad_seg(2_000 + gap, 3_500)];
            let items = [seg(1_000, 2_400, "你好"), seg(2_500, 3_500, "你好")];
            assert_eq!(
                compute_vad_merge_block_boundaries(
                    &items,
                    &vads,
                    500,
                    VAD_MERGE_SILENCE_GAP_MS,
                    EndTimeMode::NextFrame
                ),
                vec![expected],
                "gap={gap}"
            );
            assert!(can_merge_adjacent(&items[0], &items[1]));
        }
        // 任一侧无有效人声归属时维持原合并判断。
        let unowned = [seg(0, 100, "A"), seg(200, 300, "A")];
        assert_eq!(
            compute_vad_merge_block_boundaries(
                &unowned,
                &[vad_seg(500, 600)],
                500,
                VAD_MERGE_SILENCE_GAP_MS,
                EndTimeMode::NextFrame
            ),
            vec![false]
        );
    }

    #[test]
    fn vad_merge_block_boundaries_precomputed_before_chain_merge() {
        let vads = [
            vad_seg(500, 900),
            vad_seg(1_000, 1_060),
            vad_seg(1_420, 2_000),
        ];
        let items = [
            seg(500, 900, "嗯"),
            seg(1_000, 1_120, "嗯"),
            seg(1_300, 2_000, "嗯"),
        ];
        let blocked = compute_vad_merge_block_boundaries(
            &items,
            &vads,
            500,
            VAD_MERGE_SILENCE_GAP_MS,
            EndTimeMode::NextFrame,
        );
        assert_eq!(blocked, vec![false, true]);

        // 若错误地在 A+B 合并扩长为 500..1120 后重算，B 原本 60ms 的 v0 归属
        // 会因 min_overlap_ms 从 40 提高到 100 被剔除，边界不再相邻而漏阻断。
        let merged_ab = seg(500, 1_120, "嗯");
        assert_eq!(
            compute_vad_merge_block_boundaries(
                &[merged_ab, items[2].clone()],
                &vads,
                500,
                VAD_MERGE_SILENCE_GAP_MS,
                EndTimeMode::NextFrame
            ),
            vec![false]
        );
        assert!(can_merge_adjacent(&items[0], &items[1]));
        assert!(can_merge_adjacent(&items[1], &items[2]));
    }

    fn en_seg(start_ms: u64, end_ms: u64, en: &str) -> Segment {
        Segment {
            start_ms,
            end_ms,
            zh: String::new(),
            en: en.into(),
        }
    }

    #[test]
    fn vad_merge_short_text_threshold_char_counting() {
        assert_eq!(semantic_char_count(&seg(0, 1, "是吗")), 2);
        assert_eq!(semantic_char_count(&seg(0, 1, "「好。」")), 1);
        assert_eq!(semantic_char_count(&seg(0, 1, "你刚才说的")), 5);
        assert_eq!(semantic_char_count(&en_seg(0, 1, "Okay")), 4);
        assert_eq!(semantic_char_count(&en_seg(0, 1, "Hello")), 5);
    }

    #[test]
    fn vad_merge_continuous_long_sentence_not_split_across_mid_pause() {
        let text = "你刚才说的";
        for frame_step_ms in [500u64, 250, 167] {
            for silence_gap_ms in [300u64, 700, 1_499] {
                let vads = [
                    vad_seg(1_000, 2_000),
                    vad_seg(2_000 + silence_gap_ms, 4_000),
                ];
                // NextFrame：连续句 raw gap = 0，即使 VAD 静音断档 300~1499ms 也不得误拆。
                let next_items = [seg(1_000, 2_000, text), seg(2_000, 4_000, text)];
                assert_eq!(
                    compute_vad_merge_block_boundaries(
                        &next_items,
                        &vads,
                        frame_step_ms,
                        VAD_MERGE_SILENCE_GAP_MS,
                        EndTimeMode::NextFrame,
                    ),
                    vec![false],
                    "NextFrame frame_step={frame_step_ms} gap={silence_gap_ms}"
                );

                // LastFrame：连续句 raw gap = 1 个采样步长，扣除步长后有效间隔为 0。
                let last_items = [
                    seg(1_000, 2_000, text),
                    seg(2_000 + frame_step_ms, 4_000, text),
                ];
                assert_eq!(
                    compute_vad_merge_block_boundaries(
                        &last_items,
                        &vads,
                        frame_step_ms,
                        VAD_MERGE_SILENCE_GAP_MS,
                        EndTimeMode::LastFrame,
                    ),
                    vec![false],
                    "LastFrame frame_step={frame_step_ms} gap={silence_gap_ms}"
                );
            }
        }
    }

    #[test]
    fn vad_merge_three_segment_long_chain_merges_in_next_frame() {
        let text = "你刚才说的";
        let vads = [
            vad_seg(1_000, 1_500),
            vad_seg(1_800, 2_500),
            vad_seg(2_800, 3_500),
        ];
        let segments = [
            seg(1_000, 1_500, text),
            seg(1_500, 2_500, text),
            seg(2_500, 3_500, text),
        ];
        let blocked = compute_vad_merge_block_boundaries(
            &segments,
            &vads,
            500,
            VAD_MERGE_SILENCE_GAP_MS,
            EndTimeMode::NextFrame,
        );
        assert_eq!(blocked, vec![false, false]);
        let mut merged = segments.to_vec();
        merge_with_blocked(&mut merged, &blocked);
        assert_eq!(merged.len(), 1);
        assert_eq!((merged[0].start_ms, merged[0].end_ms), (1_000, 3_500));
    }

    #[test]
    fn vad_merge_long_sentence_with_one_empty_frame_is_blocked() {
        let text = "你刚才说的";
        for frame_step_ms in [500u64, 250, 167] {
            let vads = [vad_seg(1_000, 2_000), vad_seg(2_300, 4_000)];

            // NextFrame：中间空 1 帧，raw gap 为 T 或 T-1（含 6fps 的 166ms）。
            for raw_gap_ms in [frame_step_ms, frame_step_ms.saturating_sub(1)] {
                let items = [
                    seg(1_000, 2_000, text),
                    seg(2_000 + raw_gap_ms, 4_000, text),
                ];
                assert_eq!(
                    compute_vad_merge_block_boundaries(
                        &items,
                        &vads,
                        frame_step_ms,
                        VAD_MERGE_SILENCE_GAP_MS,
                        EndTimeMode::NextFrame,
                    ),
                    vec![true],
                    "NextFrame frame_step={frame_step_ms} raw_gap={raw_gap_ms}"
                );
            }

            // LastFrame：连续句基准 raw gap 已含 1 个步长，空 1 帧后为 2T 或 2T-1。
            for raw_gap_ms in [frame_step_ms * 2, frame_step_ms * 2 - 1] {
                let items = [
                    seg(1_000, 2_000, text),
                    seg(2_000 + raw_gap_ms, 4_000, text),
                ];
                assert_eq!(
                    compute_vad_merge_block_boundaries(
                        &items,
                        &vads,
                        frame_step_ms,
                        VAD_MERGE_SILENCE_GAP_MS,
                        EndTimeMode::LastFrame,
                    ),
                    vec![true],
                    "LastFrame frame_step={frame_step_ms} raw_gap={raw_gap_ms}"
                );
            }
        }
    }

    #[test]
    fn vad_merge_length_boundary_blocks_at_most_four_chars() {
        let vads = [vad_seg(1_000, 2_000), vad_seg(2_300, 3_500)];
        for text in ["好的啊呢", "是吗"] {
            let items = [seg(1_000, 2_000, text), seg(2_000, 3_500, text)];
            assert_eq!(
                compute_vad_merge_block_boundaries(
                    &items,
                    &vads,
                    500,
                    VAD_MERGE_SILENCE_GAP_MS,
                    EndTimeMode::NextFrame,
                ),
                vec![true],
                "4-chars zh text={text}"
            );
        }
        let en_items = [en_seg(1_000, 2_000, "Okay"), en_seg(2_000, 3_500, "Okay")];
        assert_eq!(
            compute_vad_merge_block_boundaries(
                &en_items,
                &vads,
                500,
                VAD_MERGE_SILENCE_GAP_MS,
                EndTimeMode::NextFrame,
            ),
            vec![true]
        );

        // 非对称 (4, 5) 组合：任一侧 <= 4 即触发短句保护，顺序无关。
        for (first, second) in [("好的啊呢", "你刚才说的"), ("你刚才说的", "好的啊呢")]
        {
            let asymmetric = [seg(1_000, 2_000, first), seg(2_000, 3_500, second)];
            assert_eq!(
                compute_vad_merge_block_boundaries(
                    &asymmetric,
                    &vads,
                    500,
                    VAD_MERGE_SILENCE_GAP_MS,
                    EndTimeMode::NextFrame,
                ),
                vec![true],
                "asymmetric ({first}, {second})"
            );
        }

        for frame_step_ms in [500u64, 250, 167] {
            for silence_gap_ms in [300u64, 700, 1_499] {
                let vads = [
                    vad_seg(1_000, 2_000),
                    vad_seg(2_000 + silence_gap_ms, 4_000),
                ];
                for text in ["你刚才说话", "Hello"] {
                    let items = if text == "Hello" {
                        vec![en_seg(1_000, 2_000, text), en_seg(2_000, 4_000, text)]
                    } else {
                        vec![seg(1_000, 2_000, text), seg(2_000, 4_000, text)]
                    };
                    assert_eq!(
                        compute_vad_merge_block_boundaries(
                            &items,
                            &vads,
                            frame_step_ms,
                            VAD_MERGE_SILENCE_GAP_MS,
                            EndTimeMode::NextFrame,
                        ),
                        vec![false],
                        "5-chars text={text} frame_step={frame_step_ms} gap={silence_gap_ms}"
                    );
                }
            }
        }
    }

    #[test]
    fn vad_merge_zero_frame_step() {
        let text = "你刚才说的";
        let vads = [vad_seg(1_000, 2_000), vad_seg(2_300, 3_500)];

        for mode in [EndTimeMode::NextFrame, EndTimeMode::LastFrame] {
            let gapped = [seg(1_000, 2_000, text), seg(2_001, 3_500, text)];
            assert_eq!(
                compute_vad_merge_block_boundaries(
                    &gapped,
                    &vads,
                    0,
                    VAD_MERGE_SILENCE_GAP_MS,
                    mode,
                ),
                vec![true],
                "1ms gap should block mode={mode:?}"
            );

            let contiguous = [seg(1_000, 2_000, text), seg(2_000, 3_500, text)];
            assert_eq!(
                compute_vad_merge_block_boundaries(
                    &contiguous,
                    &vads,
                    0,
                    VAD_MERGE_SILENCE_GAP_MS,
                    mode,
                ),
                vec![false],
                "0ms gap should not block mode={mode:?}"
            );
        }
    }

    #[test]
    fn vad_merge_silence_boundaries_299_300_1499_1500() {
        let short_text = "是吗";
        for (gap, expected) in [(299u64, false), (300u64, true)] {
            let vads = [vad_seg(1_000, 2_000), vad_seg(2_000 + gap, 3_500)];
            let items = [seg(1_000, 2_000, short_text), seg(2_000, 3_500, short_text)];
            assert_eq!(
                compute_vad_merge_block_boundaries(
                    &items,
                    &vads,
                    500,
                    VAD_MERGE_SILENCE_GAP_MS,
                    EndTimeMode::NextFrame,
                ),
                vec![expected],
                "short gap={gap}"
            );
        }

        let long_text = "你刚才说话";
        for (gap, expected) in [(1_499u64, false), (1_500u64, true)] {
            let vads = [vad_seg(1_000, 2_000), vad_seg(2_000 + gap, 4_500)];
            let items = [seg(1_000, 2_000, long_text), seg(2_000, 4_500, long_text)];
            assert_eq!(
                compute_vad_merge_block_boundaries(
                    &items,
                    &vads,
                    500,
                    VAD_MERGE_SILENCE_GAP_MS,
                    EndTimeMode::NextFrame,
                ),
                vec![expected],
                "long gap={gap}"
            );
        }
    }

    #[test]
    fn vad_merge_quote_variants_remain_split_even_without_vad_block() {
        let vads = [vad_seg(900, 3_100)];
        let variants = ["是吗", "\"是吗\"", "「是吗」"];
        for left in variants {
            for right in variants {
                if left == right {
                    continue;
                }
                let items = [seg(1_000, 2_000, left), seg(2_100, 3_000, right)];
                let blocked = compute_vad_merge_block_boundaries(
                    &items,
                    &vads,
                    500,
                    VAD_MERGE_SILENCE_GAP_MS,
                    EndTimeMode::NextFrame,
                );
                assert_eq!(blocked, vec![false], "{left} vs {right}");
                assert!(
                    !can_merge_adjacent(&items[0], &items[1]),
                    "{left} vs {right}"
                );
                let mut merged = items.to_vec();
                merge_with_blocked(&mut merged, &blocked);
                assert_eq!(merged.len(), 2, "{left} vs {right}");
            }
        }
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

    #[test]
    fn vad_merge_synthetic_timing_is_not_sampling_gap_evidence() {
        let text = "你刚才说的";
        let vads = [vad_seg(1_000, 2_000), vad_seg(2_300, 3_500)];
        // 合成时间轴由 min_gap_ms 裁剪形成 500ms 视觉空档；真实视觉间隙无合成标记时仍阻断。
        let items = [seg(1_000, 2_000, text), seg(2_500, 3_500, text)];
        assert_eq!(
            compute_vad_merge_block_boundaries(
                &items,
                &vads,
                500,
                VAD_MERGE_SILENCE_GAP_MS,
                EndTimeMode::NextFrame,
            ),
            vec![true]
        );
        for flags in [vec![true, false], vec![false, true], vec![true, true]] {
            assert_eq!(
                compute_vad_merge_block_boundaries_with_synthetic(
                    &items,
                    &vads,
                    500,
                    VAD_MERGE_SILENCE_GAP_MS,
                    EndTimeMode::NextFrame,
                    Some(&flags),
                ),
                vec![false],
                "flags={flags:?}"
            );
        }

        // 短句保护仍然阻断（<= 4 字）。
        let short_items = [seg(1_000, 2_000, "是吗"), seg(2_500, 3_500, "是吗")];
        assert_eq!(
            compute_vad_merge_block_boundaries_with_synthetic(
                &short_items,
                &vads,
                500,
                VAD_MERGE_SILENCE_GAP_MS,
                EndTimeMode::NextFrame,
                Some(&[true, false]),
            ),
            vec![true]
        );

        // 超长静音仍然阻断（>= 1500ms）。
        let long_vads = [vad_seg(1_000, 2_000), vad_seg(3_500, 4_500)];
        let long_items = [seg(1_000, 2_000, text), seg(3_500, 4_500, text)];
        assert_eq!(
            compute_vad_merge_block_boundaries_with_synthetic(
                &long_items,
                &long_vads,
                500,
                VAD_MERGE_SILENCE_GAP_MS,
                EndTimeMode::NextFrame,
                Some(&[true, true]),
            ),
            vec![true]
        );
    }
}
