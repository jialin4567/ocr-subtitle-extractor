//! 抽帧阶段区间的视觉特征聚合与区域级版本化旁路缓存。
//!
//! 对应 `docs/plans/pre-ocr-bidirectional-filter-design.md` 第 2.3、3 节：
//! - `FrameVisualFeatures` 记录去重区间内跨帧 max 聚合的最强视觉证据；
//! - `FrameVisualAccumulator` 在 `ExtractEngine` 活跃去重段内逐帧喂入检测结果，
//!   避免段末弱检测覆盖段内强正证据，也避免切段瞬间串段污染；
//! - `frame_features.json` 为独立、可选、版本化的旁路缓存，绑定区域身份与
//!   `manifest.frames` 全量元数据；缺失/损坏/缺字段/指纹或时间戳不符时整份
//!   安全降级为 `Ok(None)`（由上层按 `Unknown` fail-open）。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::auto_roi::TextBox;
use crate::error::{OcrError, Result};
use crate::pre_ocr_filter::PreOcrVisualObservation;
use crate::types::{FrameEntry, Roi, SubtitleAnchorLine};

/// 区域目录下帧视觉特征旁路缓存固定文件名。
pub const FRAME_FEATURES_CACHE_FILE: &str = "frame_features.json";
/// 当前 `frame_features.json` 缓存结构版本号。
pub const FRAME_FEATURES_SCHEMA_VERSION: u32 = 1;

/// 进程内单调递增序号，用于生成唯一的原子写入临时文件名。
static FRAME_FEATURES_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 单个去重区间的视觉特征（跨帧 max 聚合，浮点字段必须为 `[0, 1]` 内有限值才可信）。
///
/// 注意：禁止为数值字段添加 `#[serde(default)]`，缺字段必须反序列化失败，
/// 不能静默退化为零值置信度。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameVisualFeatures {
    pub frame_id: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    /// 区间内单帧最大有效文本框数。
    pub box_count: u32,
    /// 区间内最高检测框置信度。
    pub max_det_confidence: f32,
    /// 区间内最高概率图峰值。
    pub max_prob: f32,
    /// 区间内最高框高占比。
    pub max_box_height_ratio: f32,
    /// 区间内单帧合并横向覆盖占比。
    pub max_horizontal_coverage: f32,
    /// 区间内真实触发检测且检出有效框的帧数。
    pub valid_det_frames: u32,
    /// 去重区间总帧数。
    pub frame_count: u32,
}

impl FrameVisualFeatures {
    /// 结构完整性校验：区间合法、帧计数自洽、全部浮点字段有限且位于 `[0, 1]`。
    pub fn is_valid(&self) -> bool {
        self.start_ms <= self.end_ms
            && self.frame_count >= 1
            && self.valid_det_frames <= self.frame_count
            && [
                self.max_det_confidence,
                self.max_prob,
                self.max_box_height_ratio,
                self.max_horizontal_coverage,
            ]
            .iter()
            .all(|value| value.is_finite() && (0.0..=1.0).contains(value))
    }

    /// 转为前置过滤层的视觉观测结构。
    pub fn to_visual_observation(&self) -> PreOcrVisualObservation {
        PreOcrVisualObservation {
            box_count: self.box_count,
            max_det_confidence: self.max_det_confidence,
            max_prob: self.max_prob,
            max_box_height_ratio: self.max_box_height_ratio,
            max_horizontal_coverage: self.max_horizontal_coverage,
            valid_det_frames: self.valid_det_frames,
            frame_count: self.frame_count,
        }
    }
}

/// 单帧文本框集合的合并横向覆盖占比（`0.0..=1.0`）。
///
/// 过滤非有限或非正宽高框；将每框水平投影到 `[x.clamp(0, 1), (x + w).clamp(0, 1)]`；
/// 排序合并重叠/相邻区间后求和并 clamp 到 `[0, 1]`，避免多框重叠相加超过 1。
pub fn horizontal_coverage(boxes: &[TextBox]) -> f32 {
    let mut intervals: Vec<(f32, f32)> = boxes
        .iter()
        .filter_map(|b| {
            if ![b.x, b.y, b.w, b.h].iter().all(|v| v.is_finite()) || b.w <= 0.0 || b.h <= 0.0 {
                return None;
            }
            let x0 = b.x.clamp(0.0, 1.0);
            let x1 = (b.x + b.w).clamp(0.0, 1.0);
            if x1 > x0 {
                Some((x0, x1))
            } else {
                None
            }
        })
        .collect();
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));

    let mut total = 0.0f64;
    let mut current: Option<(f64, f64)> = None;
    for (start, end) in intervals {
        let (start, end) = (f64::from(start), f64::from(end));
        match current {
            Some((lo, hi)) if start <= hi => {
                current = Some((lo, hi.max(end)));
            }
            Some((lo, hi)) => {
                total += hi - lo;
                current = Some((start, end));
            }
            None => current = Some((start, end)),
        }
    }
    if let Some((lo, hi)) = current {
        total += hi - lo;
    }
    (total as f32).clamp(0.0, 1.0)
}

/// 当前活跃去重段的视觉特征累加器：所有字段按跨帧 max 聚合。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FrameVisualAccumulator {
    box_count: u32,
    max_det_confidence: f32,
    max_prob: f32,
    max_box_height_ratio: f32,
    max_horizontal_coverage: f32,
    valid_det_frames: u32,
    /// 是否观测到含有效框但 `max_prob` 非有限或越界的检测帧；粘性标记，收口时整段拒绝。
    poisoned: bool,
}

impl FrameVisualAccumulator {
    /// 喂入一次真实 DBNet 非空检出结果（仅在存在至少一个有效有限框时生效）。
    pub fn observe_detection(&mut self, boxes: &[TextBox], max_prob: f32) {
        let valid: Vec<&TextBox> = boxes
            .iter()
            .filter(|b| {
                [b.x, b.y, b.w, b.h, b.confidence]
                    .iter()
                    .all(|v| v.is_finite())
                    && b.w > 0.0
                    && b.h > 0.0
            })
            .collect();
        if valid.is_empty() {
            return;
        }
        if !max_prob.is_finite() || !(0.0..=1.0).contains(&max_prob) {
            // 禁止把非有限/越界峰值补成 0.0 后继续聚合；整段视觉证据必须按 Unknown 放行。
            self.poisoned = true;
            return;
        }
        let frame_box_count = u32::try_from(valid.len()).unwrap_or(u32::MAX);
        let frame_max_conf = valid
            .iter()
            .map(|b| b.confidence.clamp(0.0, 1.0))
            .fold(0.0f32, f32::max);
        let frame_max_height = valid
            .iter()
            .map(|b| b.h.clamp(0.0, 1.0))
            .fold(0.0f32, f32::max);
        let frame_coverage = horizontal_coverage(boxes);

        self.box_count = self.box_count.max(frame_box_count);
        self.max_det_confidence = self.max_det_confidence.max(frame_max_conf);
        self.max_prob = self.max_prob.max(max_prob);
        self.max_box_height_ratio = self.max_box_height_ratio.max(frame_max_height);
        self.max_horizontal_coverage = self.max_horizontal_coverage.max(frame_coverage);
        self.valid_det_frames = self.valid_det_frames.saturating_add(1);
    }

    /// 收口为区间特征；非法计数或从未观测到有效检测时返回 `None`。
    pub fn finalize(
        self,
        frame_id: u32,
        start_ms: u64,
        end_ms: u64,
        frame_count: u32,
    ) -> Option<FrameVisualFeatures> {
        if frame_count == 0
            || start_ms > end_ms
            || self.poisoned
            || self.valid_det_frames == 0
            || self.valid_det_frames > frame_count
        {
            return None;
        }
        let features = FrameVisualFeatures {
            frame_id,
            start_ms,
            end_ms,
            box_count: self.box_count,
            max_det_confidence: self.max_det_confidence,
            max_prob: self.max_prob,
            max_box_height_ratio: self.max_box_height_ratio,
            max_horizontal_coverage: self.max_horizontal_coverage,
            valid_det_frames: self.valid_det_frames,
            frame_count,
        };
        features.is_valid().then_some(features)
    }
}

/// 版本化区域级帧视觉特征旁路缓存文件结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameFeaturesCache {
    pub schema_version: u32,
    pub fingerprint: String,
    pub features: Vec<FrameVisualFeatures>,
    /// 覆盖 `features` 全部字段（含浮点精确位模式）的确定性内容摘要，禁止缺省。
    pub content_digest: String,
}

impl FrameFeaturesCache {
    /// 用当前 schema 版本与由 `features` 重算的内容摘要构造缓存。
    pub fn new(fingerprint: impl Into<String>, features: Vec<FrameVisualFeatures>) -> Self {
        let content_digest = frame_features_content_digest(&features);
        Self {
            schema_version: FRAME_FEATURES_SCHEMA_VERSION,
            fingerprint: fingerprint.into(),
            features,
            content_digest,
        }
    }
}

/// 覆盖完整 `features` 数组全部字段与精确位模式的内容摘要。
fn frame_features_content_digest(features: &[FrameVisualFeatures]) -> String {
    let mut bytes = Vec::with_capacity(8 + features.len() * 64);
    bytes.extend_from_slice(&(features.len() as u64).to_le_bytes());
    for feature in features {
        bytes.extend_from_slice(&feature.frame_id.to_le_bytes());
        bytes.extend_from_slice(&feature.start_ms.to_le_bytes());
        bytes.extend_from_slice(&feature.end_ms.to_le_bytes());
        bytes.extend_from_slice(&feature.box_count.to_le_bytes());
        bytes.extend_from_slice(&feature.max_det_confidence.to_bits().to_le_bytes());
        bytes.extend_from_slice(&feature.max_prob.to_bits().to_le_bytes());
        bytes.extend_from_slice(&feature.max_box_height_ratio.to_bits().to_le_bytes());
        bytes.extend_from_slice(&feature.max_horizontal_coverage.to_bits().to_le_bytes());
        bytes.extend_from_slice(&feature.valid_det_frames.to_le_bytes());
        bytes.extend_from_slice(&feature.frame_count.to_le_bytes());
    }
    stable_digest_hex(&bytes)
}

/// 确定性摘要（双层 FNV-1a 64，跨平台/跨 Rust 版本稳定，不引入新依赖）。
fn stable_digest_hex(bytes: &[u8]) -> String {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut primary = FNV_OFFSET;
    let mut secondary = FNV_OFFSET ^ 0x9e37_79b9_7f4a_7c15;
    for &byte in bytes {
        primary ^= u64::from(byte);
        primary = primary.wrapping_mul(FNV_PRIME);
        secondary ^= u64::from(byte);
        secondary = secondary.wrapping_mul(FNV_PRIME);
        secondary = secondary.rotate_left(7);
    }
    secondary ^= bytes.len() as u64;
    format!("{primary:016x}{secondary:016x}")
}

/// 计算区域视觉特征缓存指纹：绑定区域身份（scope + ROI + 锚点）与全部
/// `frames` 的 `(id, start_ms, end_ms, file)`。
pub fn compute_frame_features_fingerprint(
    frames: &[FrameEntry],
    region_scope: &str,
    roi: Option<&Roi>,
    anchor: Option<&SubtitleAnchorLine>,
) -> String {
    let roi_payload = roi.map(|r| (r.x, r.y, r.w, r.h));
    let anchor_payload = anchor.map(|a| {
        (
            a.id,
            a.cx,
            a.cy,
            a.height,
            a.language.clone(),
            a.dedup_expand_x,
            a.dedup_expand_y,
            a.vlm_safe_roi.map(|r| (r.x, r.y, r.w, r.h)),
        )
    });
    let frames_payload: Vec<(u32, u64, u64, String)> = frames
        .iter()
        .map(|frame| {
            (
                frame.id,
                frame.start_ms,
                frame.end_ms,
                frame.image.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let payload = (region_scope, roi_payload, anchor_payload, frames_payload);
    match serde_json::to_vec(&payload) {
        Ok(bytes) => stable_digest_hex(&bytes),
        Err(_) => stable_digest_hex(region_scope.as_bytes()),
    }
}

/// 原子写入 `frame_features.json`（同目录唯一临时文件 + `sync_all` + 跨平台原子替换）。
pub fn save_cached_frame_features(task_dir: &Path, cache: &FrameFeaturesCache) -> Result<()> {
    use std::io::Write as _;

    let path = task_dir.join(FRAME_FEATURES_CACHE_FILE);
    let seq = FRAME_FEATURES_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = task_dir.join(format!(
        "{FRAME_FEATURES_CACHE_FILE}.tmp.{}.{seq}",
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
            serde_json::to_writer(&mut file, cache).map_err(std::io::Error::other)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        crate::pipeline::replace_file(&tmp, &path)
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(OcrError::Store(format!(
            "写入帧视觉特征缓存失败 {}：{err}",
            path.display()
        )));
    }
    Ok(())
}

/// 读取并校验 `frame_features.json`；任一异常均安全返回 `Ok(None)` 整份降级。
///
/// 校验项：文件缺失/读取失败、JSON 损坏、缺字段、版本不符、指纹不符、重复
/// `frame_id`、任一条 `!is_valid()`、`frame_id` 不在 `frames` 中或
/// `(start_ms, end_ms)` 与 `manifest` 不一致。
pub fn load_cached_frame_features(
    task_dir: &Path,
    expected_fingerprint: &str,
    frames: &[FrameEntry],
) -> Result<Option<BTreeMap<u32, FrameVisualFeatures>>> {
    let path = task_dir.join(FRAME_FEATURES_CACHE_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "读取帧视觉特征缓存失败，将降级为 Unknown"
            );
            return Ok(None);
        }
    };
    let cache = match serde_json::from_slice::<FrameFeaturesCache>(&bytes) {
        Ok(cache) => cache,
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "帧视觉特征缓存损坏或缺字段，将降级为 Unknown"
            );
            return Ok(None);
        }
    };
    if cache.schema_version != FRAME_FEATURES_SCHEMA_VERSION {
        tracing::warn!(
            schema_version = cache.schema_version,
            expected = FRAME_FEATURES_SCHEMA_VERSION,
            "帧视觉特征缓存版本不符，将降级为 Unknown"
        );
        return Ok(None);
    }
    if cache.fingerprint != expected_fingerprint {
        tracing::info!("帧视觉特征缓存指纹不匹配，将降级为 Unknown");
        return Ok(None);
    }
    if cache.content_digest != frame_features_content_digest(&cache.features) {
        tracing::warn!("帧视觉特征缓存内容摘要不匹配，整份将降级为 Unknown");
        return Ok(None);
    }

    let manifest_frames: BTreeMap<u32, &FrameEntry> =
        frames.iter().map(|frame| (frame.id, frame)).collect();
    let mut validated = BTreeMap::new();
    for feature in cache.features {
        if !feature.is_valid() {
            tracing::warn!(
                frame_id = feature.frame_id,
                "帧视觉特征缓存含非法字段，整份将降级为 Unknown"
            );
            return Ok(None);
        }
        let Some(entry) = manifest_frames.get(&feature.frame_id) else {
            tracing::warn!(
                frame_id = feature.frame_id,
                "帧视觉特征缓存引用了 manifest 不存在的帧 id，整份将降级为 Unknown"
            );
            return Ok(None);
        };
        if entry.start_ms != feature.start_ms || entry.end_ms != feature.end_ms {
            tracing::warn!(
                frame_id = feature.frame_id,
                cached_start_ms = feature.start_ms,
                cached_end_ms = feature.end_ms,
                manifest_start_ms = entry.start_ms,
                manifest_end_ms = entry.end_ms,
                "帧视觉特征缓存时间戳与 manifest 不一致，整份将降级为 Unknown"
            );
            return Ok(None);
        }
        if validated.contains_key(&feature.frame_id) {
            tracing::warn!(
                frame_id = feature.frame_id,
                "帧视觉特征缓存存在重复 frame_id，整份将降级为 Unknown"
            );
            return Ok(None);
        }
        validated.insert(feature.frame_id, feature);
    }
    Ok(Some(validated))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;

    use super::*;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "ocr-frame-features-{tag}-{}-{seq}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("创建临时目录");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn valid_feature(id: u32) -> FrameVisualFeatures {
        FrameVisualFeatures {
            frame_id: id,
            start_ms: id as u64 * 1000,
            end_ms: id as u64 * 1000 + 900,
            box_count: 2,
            max_det_confidence: 0.88,
            max_prob: 0.76,
            max_box_height_ratio: 0.42,
            max_horizontal_coverage: 0.55,
            valid_det_frames: 2,
            frame_count: 5,
        }
    }

    fn manifest_frames(count: u32) -> Vec<FrameEntry> {
        (1..=count)
            .map(|id| FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: id as u64 * 1000 + 900,
                image: PathBuf::from(format!("frames/{id:06}.jpg")),
                source: None,
            })
            .collect()
    }

    fn test_roi() -> Roi {
        Roi::new(0.1, 0.8, 0.8, 0.12)
    }

    fn test_anchor() -> SubtitleAnchorLine {
        SubtitleAnchorLine {
            id: 1,
            cx: 0.5,
            cy: 0.86,
            height: 0.08,
            language: Some("zh".into()),
            dedup_expand_x: 0.1,
            dedup_expand_y: 0.0,
            vlm_safe_roi: Some(Roi::new(0.05, 0.8, 0.9, 0.14)),
        }
    }

    #[test]
    fn horizontal_coverage_merges_overlaps_and_clamps_bounds() {
        let empty: &[TextBox] = &[];
        assert_eq!(horizontal_coverage(empty), 0.0);

        // 重叠框必须合并，不能相加超过 1。
        let overlapping = [
            TextBox::new(0.1, 0.1, 0.3, 0.2, 0.9),
            TextBox::new(0.3, 0.1, 0.3, 0.2, 0.9),
            TextBox::new(0.1, 0.1, 0.5, 0.2, 0.9),
        ];
        assert!((horizontal_coverage(&overlapping) - 0.5).abs() < 1e-6);

        // 不相交区间求和；刚好相邻视为连续合并但长度等价。
        let disjoint = [
            TextBox::new(0.0, 0.0, 0.2, 0.1, 0.9),
            TextBox::new(0.2, 0.0, 0.1, 0.1, 0.9),
            TextBox::new(0.6, 0.0, 0.2, 0.1, 0.9),
        ];
        assert!((horizontal_coverage(&disjoint) - 0.5).abs() < 1e-6);

        // 越界框 clamp 到 [0, 1]；完全在画面外或非法宽高被忽略。
        let clamped = [
            TextBox::new(-0.5, 0.0, 0.8, 0.2, 0.9),
            TextBox::new(0.8, 0.0, 0.9, 0.2, 0.9),
            TextBox::new(1.5, 0.0, 0.2, 0.2, 0.9),
            TextBox::new(-1.0, 0.0, 0.5, 0.2, 0.9),
        ];
        // 有效区间 [0.0, 0.3] ∪ [0.8, 1.0] = 0.5。
        assert!((horizontal_coverage(&clamped) - 0.5).abs() < 1e-6);

        // 非有限 / 非正宽高框全部过滤。
        let invalid = [
            TextBox::new(f32::NAN, 0.0, 0.2, 0.1, 0.9),
            TextBox::new(0.0, 0.0, f32::INFINITY, 0.1, 0.9),
            TextBox::new(0.0, f32::NAN, 0.2, 0.1, 0.9),
            TextBox::new(0.0, 0.0, 0.2, f32::NEG_INFINITY, 0.9),
            TextBox::new(0.2, 0.0, 0.0, 0.1, 0.9),
            TextBox::new(0.2, 0.0, 0.2, -0.1, 0.9),
            TextBox::new(0.2, 0.0, -0.2, 0.1, 0.9),
        ];
        assert_eq!(horizontal_coverage(&invalid), 0.0);
    }

    #[test]
    fn accumulator_keeps_strongest_evidence_not_overwritten_by_later_weak_frame() {
        let mut acc = FrameVisualAccumulator::default();
        let strong = [
            TextBox::new(0.1, 0.2, 0.3, 0.12, 0.9),
            TextBox::new(0.5, 0.2, 0.35, 0.10, 0.75),
        ];
        acc.observe_detection(&strong, 0.82);

        // 后续弱帧不得覆盖已有强证据（max 聚合）。
        let weak = [TextBox::new(0.3, 0.2, 0.05, 0.02, 0.22)];
        acc.observe_detection(&weak, 0.11);

        // 空框/无效框不增计数、不污染字段。
        acc.observe_detection(&[], 0.99);
        acc.observe_detection(&[TextBox::new(0.0, 0.0, f32::NAN, 0.1, 0.99)], 0.99);

        let features = acc.finalize(7, 1000, 3000, 6).expect("应产出有效特征");
        assert!(features.is_valid());
        assert_eq!(features.frame_id, 7);
        assert_eq!((features.start_ms, features.end_ms), (1000, 3000));
        assert_eq!(features.box_count, 2);
        assert!((features.max_det_confidence - 0.9).abs() < 1e-6);
        assert!((features.max_prob - 0.82).abs() < 1e-6);
        assert!((features.max_box_height_ratio - 0.12).abs() < 1e-6);
        assert!((features.max_horizontal_coverage - 0.65).abs() < 1e-6);
        assert_eq!(features.valid_det_frames, 2);
        assert_eq!(features.frame_count, 6);
    }

    #[test]
    fn accumulator_finalize_rejects_zero_or_inconsistent_counts() {
        let mut acc = FrameVisualAccumulator::default();
        let boxes = [TextBox::new(0.1, 0.1, 0.2, 0.1, 0.9)];
        // 从未观测到有效检测。
        assert!(acc.clone().finalize(1, 0, 100, 3).is_none());

        acc.observe_detection(&boxes, 0.5);
        // frame_count == 0。
        assert!(acc.clone().finalize(1, 0, 100, 0).is_none());
        // start_ms > end_ms。
        assert!(acc.clone().finalize(1, 200, 100, 3).is_none());
        // valid_det_frames > frame_count。
        assert!(acc.clone().finalize(1, 0, 100, 0).is_none());
        assert!(acc.clone().finalize(1, 0, 100, 1).is_some());

        acc.observe_detection(&boxes, 0.5);
        assert_eq!(acc.valid_det_frames, 2);
        assert!(acc.clone().finalize(1, 0, 100, 1).is_none());
        assert!(acc.clone().finalize(1, 0, 100, 2).is_some());
    }

    #[test]
    fn accumulator_finalize_returns_none_for_non_finite_or_out_of_range_max_prob() {
        let boxes = [TextBox::new(0.20, 0.20, 0.10, 0.10, 0.35)];
        // 单次真实检出，max_prob 非有限：整段必须返回 None，不得补零后产出可信负证据。
        for bad_prob in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.01, 1.01] {
            let mut poisoned = FrameVisualAccumulator::default();
            poisoned.observe_detection(&boxes, bad_prob);
            assert!(
                poisoned.clone().finalize(1, 0, 100, 1).is_none(),
                "max_prob={bad_prob} 必须使 finalize 返回 None"
            );
        }

        // 同一输入改为有限合法 max_prob 时应正常产出可校验特征。
        let mut healthy = FrameVisualAccumulator::default();
        healthy.observe_detection(&boxes, 0.40);
        let features = healthy
            .finalize(1, 0, 100, 1)
            .expect("合法 max_prob 应产出特征");
        assert!(features.is_valid());
        assert!((features.max_horizontal_coverage - 0.10).abs() < 1e-6);
        assert!((features.max_det_confidence - 0.35).abs() < 1e-6);
        assert!((features.max_prob - 0.40).abs() < 1e-6);
        assert_eq!(features.valid_det_frames, 1);
        assert_eq!(features.frame_count, 1);
    }

    #[test]
    fn frame_visual_features_is_valid_boundaries() {
        let base = valid_feature(1);
        assert!(base.is_valid());

        let mut f = base.clone();
        f.start_ms = f.end_ms + 1;
        assert!(!f.is_valid());

        f = base.clone();
        f.start_ms = f.end_ms;
        assert!(f.is_valid(), "start == end 合法");

        f = base.clone();
        f.frame_count = 0;
        assert!(!f.is_valid());

        f = base.clone();
        f.valid_det_frames = f.frame_count + 1;
        assert!(!f.is_valid());

        f = base.clone();
        f.valid_det_frames = f.frame_count;
        assert!(f.is_valid(), "valid_det_frames == frame_count 合法");

        for field in 0..4 {
            for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.01, 1.01] {
                let mut f = base.clone();
                match field {
                    0 => f.max_det_confidence = bad,
                    1 => f.max_prob = bad,
                    2 => f.max_box_height_ratio = bad,
                    _ => f.max_horizontal_coverage = bad,
                }
                assert!(!f.is_valid(), "field={field} bad={bad}");
            }
        }
    }

    #[test]
    fn to_visual_observation_maps_all_fields() {
        let f = valid_feature(3);
        let obs = f.to_visual_observation();
        assert_eq!(obs.box_count, f.box_count);
        assert_eq!(obs.max_det_confidence, f.max_det_confidence);
        assert_eq!(obs.max_prob, f.max_prob);
        assert_eq!(obs.max_box_height_ratio, f.max_box_height_ratio);
        assert_eq!(obs.max_horizontal_coverage, f.max_horizontal_coverage);
        assert_eq!(obs.valid_det_frames, f.valid_det_frames);
        assert_eq!(obs.frame_count, f.frame_count);
    }

    #[test]
    fn frame_visual_features_deserialization_rejects_missing_fields() {
        let value = serde_json::to_value(valid_feature(1)).unwrap();
        let fields = [
            "frame_id",
            "start_ms",
            "end_ms",
            "box_count",
            "max_det_confidence",
            "max_prob",
            "max_box_height_ratio",
            "max_horizontal_coverage",
            "valid_det_frames",
            "frame_count",
        ];
        for field in fields {
            let mut object = value.clone();
            object.as_object_mut().unwrap().remove(field).unwrap();
            let parsed = serde_json::from_value::<FrameVisualFeatures>(object);
            assert!(parsed.is_err(), "缺少字段 {field} 必须拒绝反序列化");
        }

        // 缓存顶层字段缺失同样必须拒绝。
        let cache = FrameFeaturesCache::new("fp", vec![valid_feature(1)]);
        let cache_value = serde_json::to_value(&cache).unwrap();
        for field in [
            "schema_version",
            "fingerprint",
            "features",
            "content_digest",
        ] {
            let mut object = cache_value.clone();
            object.as_object_mut().unwrap().remove(field).unwrap();
            assert!(
                serde_json::from_value::<FrameFeaturesCache>(object).is_err(),
                "缓存缺少字段 {field} 必须拒绝"
            );
        }
    }

    #[test]
    fn fingerprint_binds_region_identity_and_all_frames() {
        let frames = manifest_frames(2);
        let roi = test_roi();
        let anchor = test_anchor();
        let base = compute_frame_features_fingerprint(&frames, "anchor", Some(&roi), Some(&anchor));
        assert_eq!(
            base,
            compute_frame_features_fingerprint(&frames, "anchor", Some(&roi), Some(&anchor))
        );

        assert_ne!(
            base,
            compute_frame_features_fingerprint(&frames, "box", Some(&roi), Some(&anchor))
        );
        assert_ne!(
            base,
            compute_frame_features_fingerprint(&frames, "anchor", Some(&roi), None)
        );
        let mut other_roi = roi;
        other_roi.h += 0.01;
        assert_ne!(
            base,
            compute_frame_features_fingerprint(&frames, "anchor", Some(&other_roi), Some(&anchor))
        );
        let mut other_anchor = anchor.clone();
        other_anchor.cy += 0.01;
        assert_ne!(
            base,
            compute_frame_features_fingerprint(&frames, "anchor", Some(&roi), Some(&other_anchor))
        );

        // 修改任意一帧（含末帧）的 id / 时间戳 / 文件路径都必须改变指纹。
        let mut changed_id = frames.clone();
        changed_id[1].id = 9;
        assert_ne!(
            base,
            compute_frame_features_fingerprint(&changed_id, "anchor", Some(&roi), Some(&anchor))
        );
        let mut changed_start = frames.clone();
        changed_start[1].start_ms += 1;
        assert_ne!(
            base,
            compute_frame_features_fingerprint(&changed_start, "anchor", Some(&roi), Some(&anchor))
        );
        let mut changed_end = frames.clone();
        changed_end[1].end_ms += 1;
        assert_ne!(
            base,
            compute_frame_features_fingerprint(&changed_end, "anchor", Some(&roi), Some(&anchor))
        );
        let mut changed_file = frames.clone();
        changed_file[1].image = PathBuf::from("frames/999999.jpg");
        assert_ne!(
            base,
            compute_frame_features_fingerprint(&changed_file, "anchor", Some(&roi), Some(&anchor))
        );
        assert_ne!(
            base,
            compute_frame_features_fingerprint(
                &manifest_frames(1),
                "anchor",
                Some(&roi),
                Some(&anchor)
            )
        );
    }

    #[test]
    fn cache_roundtrip_atomic_save_and_load() {
        let dir = TempDir::new("roundtrip");
        let frames = manifest_frames(2);
        let roi = test_roi();
        let anchor = test_anchor();
        let fingerprint =
            compute_frame_features_fingerprint(&frames, "anchor", Some(&roi), Some(&anchor));
        let cache = FrameFeaturesCache::new(
            fingerprint.clone(),
            vec![valid_feature(1), valid_feature(2)],
        );
        save_cached_frame_features(&dir.path, &cache).expect("保存缓存");
        // 覆盖写入也必须原子成功且无残留临时文件。
        save_cached_frame_features(&dir.path, &cache).expect("覆盖缓存");

        let loaded = load_cached_frame_features(&dir.path, &fingerprint, &frames)
            .expect("读取不报错")
            .expect("应命中缓存");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get(&1), Some(&valid_feature(1)));
        assert_eq!(loaded.get(&2), Some(&valid_feature(2)));

        let leftovers: Vec<_> = std::fs::read_dir(&dir.path)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "原子写入后不应残留临时文件");
    }

    #[test]
    fn cache_load_degrades_to_none_on_missing_or_corrupt_files() {
        let dir = TempDir::new("degrade");
        let frames = manifest_frames(2);
        let roi = test_roi();
        let anchor = test_anchor();
        let fingerprint =
            compute_frame_features_fingerprint(&frames, "anchor", Some(&roi), Some(&anchor));

        // 文件缺失。
        assert_eq!(
            load_cached_frame_features(&dir.path, &fingerprint, &frames).unwrap(),
            None
        );

        // JSON 损坏。
        std::fs::write(dir.path.join(FRAME_FEATURES_CACHE_FILE), b"{ not json").unwrap();
        assert_eq!(
            load_cached_frame_features(&dir.path, &fingerprint, &frames).unwrap(),
            None
        );

        // 缺字段。
        let mut value = serde_json::to_value(FrameFeaturesCache::new(
            fingerprint.clone(),
            vec![valid_feature(1)],
        ))
        .unwrap();
        value["features"][0]
            .as_object_mut()
            .unwrap()
            .remove("max_det_confidence")
            .unwrap();
        std::fs::write(
            dir.path.join(FRAME_FEATURES_CACHE_FILE),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        assert_eq!(
            load_cached_frame_features(&dir.path, &fingerprint, &frames).unwrap(),
            None
        );
    }

    #[test]
    fn cache_load_degrades_to_none_on_version_fingerprint_or_timestamp_mismatch() {
        let dir = TempDir::new("mismatch");
        let frames = manifest_frames(3);
        let roi = test_roi();
        let anchor = test_anchor();
        let fingerprint =
            compute_frame_features_fingerprint(&frames, "anchor", Some(&roi), Some(&anchor));
        let cache = FrameFeaturesCache::new(
            fingerprint.clone(),
            vec![valid_feature(1), valid_feature(2)],
        );
        save_cached_frame_features(&dir.path, &cache).unwrap();
        assert!(load_cached_frame_features(&dir.path, &fingerprint, &frames)
            .unwrap()
            .is_some());

        // 版本不符。
        let mut bad_version = cache.clone();
        bad_version.schema_version = FRAME_FEATURES_SCHEMA_VERSION + 1;
        save_cached_frame_features(&dir.path, &bad_version).unwrap();
        assert_eq!(
            load_cached_frame_features(&dir.path, &fingerprint, &frames).unwrap(),
            None
        );

        // 指纹不符。
        save_cached_frame_features(&dir.path, &cache).unwrap();
        assert_eq!(
            load_cached_frame_features(&dir.path, "other-fingerprint", &frames).unwrap(),
            None
        );

        // 时间戳与 manifest 不一致（篡改；重算摘要以单独命中时间戳校验）。
        let mut tampered = cache.clone();
        tampered.features[1].end_ms += 1;
        let tampered = FrameFeaturesCache::new(fingerprint.clone(), tampered.features);
        save_cached_frame_features(&dir.path, &tampered).unwrap();
        assert_eq!(
            load_cached_frame_features(&dir.path, &fingerprint, &frames).unwrap(),
            None
        );

        // frame_id 不在 manifest 中。
        let mut unknown_id = cache.clone();
        unknown_id.features[1].frame_id = 99;
        let unknown_id = FrameFeaturesCache::new(fingerprint.clone(), unknown_id.features);
        save_cached_frame_features(&dir.path, &unknown_id).unwrap();
        assert_eq!(
            load_cached_frame_features(&dir.path, &fingerprint, &frames).unwrap(),
            None
        );
    }

    #[test]
    fn cache_rejects_tampered_feature_content_even_when_schema_valid() {
        let dir = TempDir::new("content-tamper");
        let frames = manifest_frames(1);
        let roi = test_roi();
        let anchor = test_anchor();
        let fingerprint =
            compute_frame_features_fingerprint(&frames, "anchor", Some(&roi), Some(&anchor));
        let baseline = FrameVisualFeatures {
            frame_id: 1,
            start_ms: 1000,
            end_ms: 1900,
            box_count: 1,
            max_det_confidence: 0.88,
            max_prob: 0.76,
            max_box_height_ratio: 0.40,
            max_horizontal_coverage: 0.10,
            valid_det_frames: 1,
            frame_count: 1,
        };
        let cache = FrameFeaturesCache::new(fingerprint.clone(), vec![baseline.clone()]);
        save_cached_frame_features(&dir.path, &cache).unwrap();
        assert_eq!(
            load_cached_frame_features(&dir.path, &fingerprint, &frames)
                .unwrap()
                .and_then(|mut map| map.remove(&1)),
            Some(baseline.clone()),
            "未修改的对照缓存必须命中"
        );

        // 只把置信度改为 0.35、峰值改为 0.40，保留其余字段及原校验元数据。
        let mut tampered = cache.clone();
        tampered.features[0].max_det_confidence = 0.35;
        tampered.features[0].max_prob = 0.40;
        save_cached_frame_features(&dir.path, &tampered).unwrap();
        assert_eq!(
            load_cached_frame_features(&dir.path, &fingerprint, &frames).unwrap(),
            None,
            "被篡改为另一组合法数值的正文不得被采信"
        );
    }

    #[test]
    fn cache_load_degrades_to_none_on_duplicate_or_invalid_feature() {
        let dir = TempDir::new("invalid");
        let frames = manifest_frames(2);
        let roi = test_roi();
        let anchor = test_anchor();
        let fingerprint =
            compute_frame_features_fingerprint(&frames, "anchor", Some(&roi), Some(&anchor));

        // 重复 frame_id。
        let duplicate = FrameFeaturesCache::new(
            fingerprint.clone(),
            vec![valid_feature(1), valid_feature(1)],
        );
        save_cached_frame_features(&dir.path, &duplicate).unwrap();
        assert_eq!(
            load_cached_frame_features(&dir.path, &fingerprint, &frames).unwrap(),
            None
        );

        // 任一条 is_valid() 为 false。
        let mut invalid = valid_feature(2);
        invalid.max_prob = 1.5;
        let invalid_cache =
            FrameFeaturesCache::new(fingerprint.clone(), vec![valid_feature(1), invalid]);
        save_cached_frame_features(&dir.path, &invalid_cache).unwrap();
        assert_eq!(
            load_cached_frame_features(&dir.path, &fingerprint, &frames).unwrap(),
            None
        );
    }
}
