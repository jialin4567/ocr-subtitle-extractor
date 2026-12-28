//! VAD 语音漏帧补抽规划与时间线重排（纯逻辑，无 IO）。
//!
//! 对应字幕抽帧缺口补救流程：依据已有常规抽帧区间与 VAD 语音段，
//! 在未被现有帧覆盖的语音空档内规划补抽目标帧，并在补抽完成后按时间顺序
//! 重排帧列表、重新分配连续 ID，同时保持元数据与稀疏视觉特征对齐。

use std::collections::HashMap;

use crate::frame_features::FrameVisualFeatures;
use crate::types::FrameEntry;
use crate::vad::SpeechSegment;

/// 规划补抽时考虑的最小 VAD 语音段时长（ms）。
pub const VAD_GAP_RESCUE_MIN_SPEECH_MS: u64 = 350;
/// 补抽帧在 `FrameEntry.source` 中的来源标记。
pub const FRAME_SOURCE_VAD_GAP_RESCUE: &str = "vad_gap_rescue";

/// 单个 VAD 语音空档补抽目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VadGapRescueTarget {
    /// 建议补抽的采样时间点（ms，位于 `[start_ms, end_ms]` 内）。
    pub sample_ms: u64,
    /// 补抽可用区间起点（ms，已避开现有帧与最小间隔）。
    pub start_ms: u64,
    /// 补抽可用区间终点（ms）。
    pub end_ms: u64,
    /// 所属 VAD 语音段起点（ms）。
    pub vad_start_ms: u64,
    /// 所属 VAD 语音段终点（ms）。
    pub vad_end_ms: u64,
}

/// 规划 VAD 语音空档补抽目标。
///
/// `vad_segments` 已包含 `vad` 模块的前后留白，此处不再二次扩展；
/// 输入切片不会被修改。按时间顺序规划，先前规划出的补抽目标会约束后续目标的左边界。
pub fn plan_vad_gap_rescues(
    existing_frames: &[FrameEntry],
    vad_segments: &[SpeechSegment],
    min_vad_duration_ms: u64,
    min_gap_ms: u64,
    min_duration_ms: u64,
) -> Vec<VadGapRescueTarget> {
    let mut frames: Vec<&FrameEntry> = existing_frames.iter().collect();
    frames.sort_by_key(|frame| (frame.start_ms, frame.end_ms));

    let mut segments: Vec<&SpeechSegment> = vad_segments.iter().collect();
    segments.sort_by_key(|segment| (segment.start_ms, segment.end_ms));

    let mut planned: Vec<VadGapRescueTarget> = Vec::new();

    for vad in segments {
        if vad.end_ms <= vad.start_ms {
            continue;
        }
        let vad_dur = vad.end_ms - vad.start_ms;
        if vad_dur < min_vad_duration_ms {
            continue;
        }

        let mid_ms = vad.start_ms + vad_dur / 2;

        if frames.iter().any(|frame| {
            (frame.start_ms <= mid_ms && mid_ms < frame.end_ms)
                || (frame.start_ms == mid_ms && frame.end_ms == mid_ms)
        }) {
            continue;
        }

        let overlap_ms = merged_overlap_ms(&frames, vad.start_ms, vad.end_ms);
        if overlap_ms.saturating_mul(2) >= vad_dur {
            continue;
        }

        let prev_end = frames
            .iter()
            .filter(|frame| frame.end_ms <= mid_ms)
            .map(|frame| frame.end_ms)
            .chain(planned.iter().map(|target| target.end_ms))
            .max();

        let next_start = frames
            .iter()
            .filter(|frame| frame.start_ms > mid_ms)
            .map(|frame| frame.start_ms)
            .min();

        let carved_start = vad
            .start_ms
            .max(prev_end.map_or(0, |end| end.saturating_add(min_gap_ms)));
        let carved_end = vad
            .end_ms
            .min(next_start.map_or(u64::MAX, |start| start.saturating_sub(min_gap_ms)));

        if carved_end <= carved_start {
            continue;
        }
        let carved_dur = carved_end - carved_start;
        if carved_dur < min_duration_ms.max(1) {
            continue;
        }

        let sample_ms = carved_start + carved_dur / 2;
        planned.push(VadGapRescueTarget {
            sample_ms,
            start_ms: carved_start,
            end_ms: carved_end,
            vad_start_ms: vad.start_ms,
            vad_end_ms: vad.end_ms,
        });
    }

    planned
}

/// 计算已按 `(start_ms, end_ms)` 排序的帧区间与 `[start, end]` 的合并重叠时长。
fn merged_overlap_ms(frames: &[&FrameEntry], start: u64, end: u64) -> u64 {
    let mut total = 0_u64;
    let mut current: Option<(u64, u64)> = None;

    for frame in frames {
        let overlap_start = frame.start_ms.max(start);
        let overlap_end = frame.end_ms.min(end);
        if overlap_end <= overlap_start {
            continue;
        }
        match current {
            Some((cur_start, cur_end)) if overlap_start <= cur_end => {
                current = Some((cur_start, cur_end.max(overlap_end)));
            }
            Some((cur_start, cur_end)) => {
                total = total.saturating_add(cur_end - cur_start);
                current = Some((overlap_start, overlap_end));
            }
            None => {
                current = Some((overlap_start, overlap_end));
            }
        }
    }
    if let Some((cur_start, cur_end)) = current {
        total = total.saturating_add(cur_end - cur_start);
    }
    total
}

struct MergedItem<M> {
    frame: FrameEntry,
    meta: Option<M>,
    feature: Option<FrameVisualFeatures>,
    is_rescued: bool,
}

/// 将补抽帧与常规帧按时间线合并，并重排连续 ID、元数据与视觉特征。
///
/// - `existing_features` 允许稀疏（仅覆盖部分旧 `frame_id`），按旧 ID 精确跟随原帧；
/// - `existing_meta` 正常与 `existing_frames` 一一对应，也允许为空（视为无元数据）；
/// - 补抽帧不携带视觉特征，合并后按 `(start_ms, end_ms, is_rescued)` 稳定排序并
///   重新分配从 1 开始的连续 `id`，同时更新每个 `FrameVisualFeatures.frame_id`。
pub fn merge_rescued_frames_chronologically<M>(
    existing_frames: Vec<FrameEntry>,
    existing_meta: Vec<M>,
    existing_features: Vec<FrameVisualFeatures>,
    rescued: Vec<(FrameEntry, M)>,
) -> (Vec<FrameEntry>, Vec<M>, Vec<FrameVisualFeatures>) {
    if rescued.is_empty() {
        return (existing_frames, existing_meta, existing_features);
    }

    let mut feature_map: HashMap<u32, FrameVisualFeatures> = existing_features
        .into_iter()
        .map(|feature| (feature.frame_id, feature))
        .collect();

    let existing_has_meta = !existing_meta.is_empty();
    let mut meta_iter = existing_meta.into_iter();

    let mut items: Vec<MergedItem<M>> = Vec::with_capacity(existing_frames.len() + rescued.len());

    for frame in existing_frames {
        let meta = if existing_has_meta {
            meta_iter.next()
        } else {
            None
        };
        let feature = feature_map.remove(&frame.id);
        items.push(MergedItem {
            frame,
            meta,
            feature,
            is_rescued: false,
        });
    }

    for (frame, meta) in rescued {
        items.push(MergedItem {
            frame,
            meta: Some(meta),
            feature: None,
            is_rescued: true,
        });
    }

    items.sort_by(|left, right| {
        (left.frame.start_ms, left.frame.end_ms, left.is_rescued).cmp(&(
            right.frame.start_ms,
            right.frame.end_ms,
            right.is_rescued,
        ))
    });

    let mut new_frames = Vec::with_capacity(items.len());
    let mut new_meta = Vec::with_capacity(items.len());
    let mut new_features = Vec::new();

    for (idx, mut item) in items.into_iter().enumerate() {
        let new_id = (idx + 1) as u32;
        item.frame.id = new_id;
        if let Some(mut feature) = item.feature {
            feature.frame_id = new_id;
            new_features.push(feature);
        }
        if let Some(meta) = item.meta {
            new_meta.push(meta);
        }
        new_frames.push(item.frame);
    }

    (new_frames, new_meta, new_features)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn frame(id: u32, start_ms: u64, end_ms: u64, image: &str) -> FrameEntry {
        FrameEntry {
            id,
            start_ms,
            end_ms,
            image: PathBuf::from(image),
            source: None,
        }
    }

    fn rescued_frame(id: u32, start_ms: u64, end_ms: u64, image: &str) -> FrameEntry {
        FrameEntry {
            id,
            start_ms,
            end_ms,
            image: PathBuf::from(image),
            source: Some(FRAME_SOURCE_VAD_GAP_RESCUE.to_string()),
        }
    }

    fn speech(start_ms: u64, end_ms: u64) -> SpeechSegment {
        SpeechSegment { start_ms, end_ms }
    }

    fn feature(frame_id: u32, start_ms: u64, end_ms: u64) -> FrameVisualFeatures {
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
    fn frame_entry_source_serde_backward_compatible() {
        let old_json = serde_json::json!({
            "id": 1,
            "start_ms": 0,
            "end_ms": 500,
            "image": "frames/000001.jpg"
        });
        let parsed: FrameEntry = serde_json::from_value(old_json).unwrap();
        assert_eq!(parsed.source, None);

        let serialized_none = serde_json::to_value(&parsed).unwrap();
        assert!(serialized_none.get("source").is_none());

        let mut with_source = parsed.clone();
        with_source.source = Some(FRAME_SOURCE_VAD_GAP_RESCUE.to_string());
        let serialized_some = serde_json::to_value(&with_source).unwrap();
        assert_eq!(
            serialized_some
                .get("source")
                .and_then(|value| value.as_str()),
            Some("vad_gap_rescue")
        );
        let round_trip: FrameEntry = serde_json::from_value(serialized_some).unwrap();
        assert_eq!(round_trip.source.as_deref(), Some("vad_gap_rescue"));
        assert_eq!(round_trip, with_source);
    }

    #[test]
    fn planner_rescues_all_vad_segments_without_existing_frames() {
        let targets = plan_vad_gap_rescues(
            &[],
            &[speech(1000, 1500), speech(2000, 2400)],
            VAD_GAP_RESCUE_MIN_SPEECH_MS,
            100,
            200,
        );
        assert_eq!(
            targets,
            vec![
                VadGapRescueTarget {
                    sample_ms: 1250,
                    start_ms: 1000,
                    end_ms: 1500,
                    vad_start_ms: 1000,
                    vad_end_ms: 1500,
                },
                VadGapRescueTarget {
                    sample_ms: 2200,
                    start_ms: 2000,
                    end_ms: 2400,
                    vad_start_ms: 2000,
                    vad_end_ms: 2400,
                },
            ]
        );
    }

    #[test]
    fn planner_skips_short_vad_and_degenerate_vad() {
        let targets = plan_vad_gap_rescues(
            &[],
            &[
                speech(0, 349),
                speech(500, 500),
                speech(900, 850),
                speech(1500, 1850),
            ],
            VAD_GAP_RESCUE_MIN_SPEECH_MS,
            100,
            100,
        );
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].vad_start_ms, 1500);
        assert_eq!(targets[0].vad_end_ms, 1850);
    }

    #[test]
    fn planner_handles_head_middle_tail_gaps() {
        let existing = vec![
            frame(1, 1000, 1400, "frames/1.jpg"),
            frame(2, 2600, 3000, "frames/2.jpg"),
        ];
        let targets = plan_vad_gap_rescues(
            &existing,
            &[speech(0, 600), speech(1500, 2500), speech(3200, 3800)],
            350,
            100,
            200,
        );
        assert_eq!(
            targets,
            vec![
                VadGapRescueTarget {
                    sample_ms: 300,
                    start_ms: 0,
                    end_ms: 600,
                    vad_start_ms: 0,
                    vad_end_ms: 600,
                },
                VadGapRescueTarget {
                    sample_ms: 2000,
                    start_ms: 1500,
                    end_ms: 2500,
                    vad_start_ms: 1500,
                    vad_end_ms: 2500,
                },
                VadGapRescueTarget {
                    sample_ms: 3500,
                    start_ms: 3200,
                    end_ms: 3800,
                    vad_start_ms: 3200,
                    vad_end_ms: 3800,
                },
            ]
        );
    }

    #[test]
    fn planner_consecutive_rescues_do_not_overlap() {
        let targets = plan_vad_gap_rescues(
            &[],
            &[speech(1000, 1600), speech(1600, 2200), speech(2200, 2800)],
            350,
            100,
            200,
        );
        assert_eq!(targets.len(), 3);
        assert_eq!((targets[0].start_ms, targets[0].end_ms), (1000, 1600));
        assert_eq!((targets[1].start_ms, targets[1].end_ms), (1700, 2200));
        assert_eq!((targets[2].start_ms, targets[2].end_ms), (2300, 2800));
        for pair in targets.windows(2) {
            assert!(pair[1].start_ms >= pair[0].end_ms + 100);
        }
    }

    #[test]
    fn planner_overlapping_vad_segments_do_not_produce_overlapping_rescues() {
        let targets = plan_vad_gap_rescues(
            &[],
            &[speech(1000, 2000), speech(1500, 2100)],
            350,
            100,
            200,
        );
        assert_eq!(targets.len(), 1);
        assert_eq!((targets[0].start_ms, targets[0].end_ms), (1000, 2000));

        let targets = plan_vad_gap_rescues(
            &[],
            &[speech(1000, 2000), speech(1500, 2600)],
            350,
            100,
            200,
        );
        assert_eq!(targets.len(), 2);
        assert_eq!((targets[0].start_ms, targets[0].end_ms), (1000, 2000));
        assert_eq!((targets[1].start_ms, targets[1].end_ms), (2100, 2600));
        for pair in targets.windows(2) {
            assert!(pair[0].end_ms + 100 <= pair[1].start_ms);
        }
    }

    #[test]
    fn planner_grazing_edge_still_rescues_carved_middle() {
        let existing = vec![frame(1, 900, 1050, "frames/1.jpg")];
        let targets = plan_vad_gap_rescues(&existing, &[speech(1000, 1500)], 350, 100, 200);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].start_ms, 1150);
        assert_eq!(targets[0].end_ms, 1500);
        assert_eq!(targets[0].sample_ms, 1325);

        let skipped_too_short =
            plan_vad_gap_rescues(&existing, &[speech(1000, 1500)], 350, 100, 400);
        assert!(skipped_too_short.is_empty());
    }

    #[test]
    fn planner_skips_heavy_overlap_or_covered_midpoint() {
        let existing_half = vec![frame(1, 1000, 1300, "frames/1.jpg")];
        // mid_ms = 1300 不被半开区间 [1000, 1300) 覆盖，但重叠恰为 50%。
        let half = plan_vad_gap_rescues(&existing_half, &[speech(1000, 1600)], 350, 100, 200);
        assert!(half.is_empty());

        let existing_mid = vec![frame(1, 1200, 1400, "frames/1.jpg")];
        let mid = plan_vad_gap_rescues(&existing_mid, &[speech(1000, 1600)], 350, 100, 100);
        assert!(mid.is_empty());

        let degenerate_mid = vec![frame(1, 1300, 1300, "frames/1.jpg")];
        let degenerate =
            plan_vad_gap_rescues(&degenerate_mid, &[speech(1000, 1600)], 350, 100, 100);
        assert!(degenerate.is_empty());
    }

    #[test]
    fn planner_skips_when_carved_span_below_min_duration() {
        let existing = vec![
            frame(1, 900, 1000, "frames/1.jpg"),
            frame(2, 1500, 1600, "frames/2.jpg"),
        ];
        let targets = plan_vad_gap_rescues(&existing, &[speech(1000, 1500)], 350, 100, 401);
        assert!(targets.is_empty());
    }

    #[test]
    fn planner_respects_min_gap_on_both_sides() {
        let existing = vec![
            frame(1, 940, 1040, "frames/1.jpg"),
            frame(2, 1960, 2060, "frames/2.jpg"),
        ];
        let targets = plan_vad_gap_rescues(&existing, &[speech(1000, 2000)], 350, 120, 200);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].start_ms, 1160);
        assert_eq!(targets[0].end_ms, 1840);
        assert_eq!(targets[0].sample_ms, 1500);
    }

    #[test]
    fn merger_remaps_ids_meta_and_sparse_features_in_chronological_order() {
        let existing_frames = vec![
            frame(5, 2000, 3000, "frames/old_5.jpg"),
            frame(9, 4000, 5000, "frames/old_9.jpg"),
            frame(12, 7000, 7500, "frames/old_12.jpg"),
        ];
        let existing_meta = vec!["m5", "m9", "m12"];
        let existing_features = vec![feature(5, 2000, 3000), feature(9, 4000, 5000)];
        let rescued = vec![
            (
                rescued_frame(21, 1000, 1500, "frames/rescued_head.jpg"),
                "r-head",
            ),
            (
                rescued_frame(22, 3100, 3800, "frames/rescued_mid.jpg"),
                "r-mid",
            ),
            (
                rescued_frame(23, 6000, 6500, "frames/rescued_tail.jpg"),
                "r-tail",
            ),
        ];

        let (frames, meta, features) = merge_rescued_frames_chronologically(
            existing_frames,
            existing_meta,
            existing_features,
            rescued,
        );

        let expected: Vec<(u64, u64, &str, &str, Option<&str>)> = vec![
            (
                1000,
                1500,
                "frames/rescued_head.jpg",
                "r-head",
                Some("vad_gap_rescue"),
            ),
            (2000, 3000, "frames/old_5.jpg", "m5", None),
            (
                3100,
                3800,
                "frames/rescued_mid.jpg",
                "r-mid",
                Some("vad_gap_rescue"),
            ),
            (4000, 5000, "frames/old_9.jpg", "m9", None),
            (
                6000,
                6500,
                "frames/rescued_tail.jpg",
                "r-tail",
                Some("vad_gap_rescue"),
            ),
            (7000, 7500, "frames/old_12.jpg", "m12", None),
        ];
        assert_eq!(frames.len(), expected.len());
        assert_eq!(meta.len(), expected.len());
        for (idx, ((start, end, image, expected_meta, expected_source), entry)) in
            expected.iter().zip(frames.iter()).enumerate()
        {
            assert_eq!(entry.id, (idx + 1) as u32);
            assert_eq!(entry.start_ms, *start);
            assert_eq!(entry.end_ms, *end);
            assert_eq!(entry.image, PathBuf::from(image));
            assert_eq!(entry.source.as_deref(), *expected_source);
            assert_eq!(meta[idx], *expected_meta);
        }

        assert_eq!(features.len(), 2);
        assert_eq!(features[0].frame_id, 2);
        assert_eq!((features[0].start_ms, features[0].end_ms), (2000, 3000));
        assert_eq!(features[1].frame_id, 4);
        assert_eq!((features[1].start_ms, features[1].end_ms), (4000, 5000));
    }

    #[test]
    fn merger_returns_inputs_unchanged_when_no_rescues() {
        let existing_frames = vec![frame(7, 1000, 1500, "frames/old_7.jpg")];
        let existing_meta = vec!["m7"];
        let existing_features = vec![feature(7, 1000, 1500)];

        let (frames, meta, features) = merge_rescued_frames_chronologically::<&str>(
            existing_frames.clone(),
            existing_meta.clone(),
            existing_features.clone(),
            Vec::new(),
        );
        assert_eq!(frames, existing_frames);
        assert_eq!(meta, existing_meta);
        assert_eq!(features, existing_features);
    }

    #[test]
    fn merger_handles_empty_existing_meta_without_panic() {
        let existing_frames = vec![
            frame(1, 2000, 3000, "frames/old_1.jpg"),
            frame(2, 4000, 5000, "frames/old_2.jpg"),
        ];
        let rescued = vec![(rescued_frame(3, 1000, 1500, "frames/rescued.jpg"), "r-meta")];
        let (frames, meta, features) = merge_rescued_frames_chronologically::<&str>(
            existing_frames,
            Vec::new(),
            vec![feature(2, 4000, 5000)],
            rescued,
        );
        assert_eq!(frames.len(), 3);
        assert_eq!(meta, vec!["r-meta"]);
        assert_eq!(features.len(), 1);
        assert_eq!(features[0].frame_id, 3);
        for (idx, entry) in frames.iter().enumerate() {
            assert_eq!(entry.id, (idx + 1) as u32);
        }
    }

    #[test]
    fn merger_places_existing_before_rescued_on_identical_timestamps() {
        let existing_frames = vec![frame(4, 1000, 1500, "frames/old_4.jpg")];
        let rescued = vec![(rescued_frame(9, 1000, 1500, "frames/rescued.jpg"), "r")];
        let (frames, meta, features) = merge_rescued_frames_chronologically(
            existing_frames,
            vec!["old"],
            vec![feature(4, 1000, 1500)],
            rescued,
        );
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].image, PathBuf::from("frames/old_4.jpg"));
        assert_eq!(frames[0].id, 1);
        assert_eq!(frames[1].image, PathBuf::from("frames/rescued.jpg"));
        assert_eq!(frames[1].id, 2);
        assert_eq!(meta, vec!["old", "r"]);
        assert_eq!(features.len(), 1);
        assert_eq!(features[0].frame_id, 1);
    }
}
