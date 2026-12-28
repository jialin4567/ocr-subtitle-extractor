//! OCR 前静音帧 + 视觉/弱人声双向反校验过滤层（纯函数，无 IO / 无副作用）。
//!
//! 对应 `docs/plans/pre-ocr-bidirectional-filter-design.md` 第 1、2 节：
//! - 召回率绝对优先（Fail-Open），仅在 **音频静音 ∧ 视觉可信负证据** 双负确证时允许拦截；
//! - 显式三态 `Off / Observe / Enforce`（默认 `Observe`）；
//! - `PGS` 字幕模式、`Box` 区域、VAD 关闭、音频时间线不可用、全片语音覆盖率不足
//!   等全局守卫一律整区域放行；
//! - `Box` 区域默认（`box_visual_gate = Off`）裁决恒为 `Pass / BoxRegionExempt`；
//!   启用 `Conservative / Balanced / Strict` 档位后改走纯视觉空帧门控（与音频解耦）。

use serde::{Deserialize, Serialize};

use crate::config::{BoxVisualGateProfile, PreOcrFilterConfig, PreOcrFilterMode};

/// 音频证据状态（由 VAD 时间线窗口查询产出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioEvidence {
    /// 命中既有语音段或窗口内概率达到 VAD 阈值。
    Speech,
    /// 未达常规 VAD 阈值但达到弱人声阈值（保守放行短叹词/气声）。
    WeakSpeech,
    /// 窗口内无足够人声证据。
    Silent,
    /// 时间线缺失/不完整、窗口超出有效音频覆盖或样本不可用（放行）。
    #[default]
    Unknown,
}

impl AudioEvidence {
    pub fn as_str(&self) -> &'static str {
        match self {
            AudioEvidence::Speech => "speech",
            AudioEvidence::WeakSpeech => "weak_speech",
            AudioEvidence::Silent => "silent",
            AudioEvidence::Unknown => "unknown",
        }
    }
}

/// 视觉证据状态（由抽帧区间视觉特征判定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VisualEvidence {
    /// 明确文字正证据（单帧高置信、多帧检出或多框）。
    Strong,
    /// 灰区证据：既不构成明确正证据，也不满足严格独立反证条件。
    Ambiguous,
    /// 严格独立反证条件全部满足，视为可信无字误检。
    ConfidentNegative,
    /// 特征缺失或数值非有限/越界（放行）。
    #[default]
    Unknown,
}

impl VisualEvidence {
    pub fn as_str(&self) -> &'static str {
        match self {
            VisualEvidence::Strong => "strong",
            VisualEvidence::Ambiguous => "ambiguous",
            VisualEvidence::ConfidentNegative => "confident_negative",
            VisualEvidence::Unknown => "unknown",
        }
    }
}

/// 当前待判定帧所属区域类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreOcrRegionScope {
    /// 字幕行锚点区域（P1 唯一启用静音双向拦截的区域类型）。
    Anchor,
    /// 自由区域框（P1 全量豁免静音过滤，仅保留诊断）。
    Box,
}

impl PreOcrRegionScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            PreOcrRegionScope::Anchor => "anchor",
            PreOcrRegionScope::Box => "box",
        }
    }
}

/// 单帧前置过滤裁决结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreOcrVerdict {
    /// 放行进入 VLM OCR。
    Pass,
    /// `Observe` 模式下本应拦截（仅记录，不实际跳过）。
    WouldFilter,
    /// `Enforce` 模式下实际跳过 VLM OCR。
    Filter,
}

impl PreOcrVerdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            PreOcrVerdict::Pass => "pass",
            PreOcrVerdict::WouldFilter => "would_filter",
            PreOcrVerdict::Filter => "filter",
        }
    }
}

/// 裁决原因（精确到命中哪条全局守卫或哪项证据分支）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreOcrReason {
    /// 过滤模式为 `Off`，不执行过滤。
    ModeOff,
    /// PGS 字幕模式全局豁免。
    PgsExempt,
    /// 自由区域框（`Box`）全局豁免。
    BoxRegionExempt,
    /// VAD 已关闭。
    VadDisabled,
    /// 音频时间线缺失/不完整/推理失败，降级为 `Unknown`。
    AudioTimelineUnavailable,
    /// 全片有效语音覆盖率低于 `min_speech_coverage`。
    LowSpeechCoverage,
    /// 音频证据为 `Speech`，放行。
    AudioSpeech,
    /// 音频证据为 `WeakSpeech`，弱人声豁免放行。
    AudioWeakSpeech,
    /// 音频证据为 `Unknown`，不可信降级放行。
    AudioUnknown,
    /// 音频静音但视觉证据为 `Strong`，视觉正证据豁免放行。
    VisualStrong,
    /// 音频静音且视觉证据处于灰区 `Ambiguous`，保守放行。
    VisualAmbiguous,
    /// 音频静音且视觉证据 `Unknown`（缺失/非法），保守放行。
    VisualUnknown,
    /// 音频静音 ∧ 视觉 `ConfidentNegative` 双负确证（`Enforce` 跳过 / `Observe` 记为 `WouldFilter`）。
    SilentConfidentNegative,
    /// `Box` 纯视觉门控判定通过。
    BoxVisualPassed,
    /// `Box` 纯视觉特征缺失/非法/无有效检出，Fail-Open 放行。
    BoxVisualUnknown,
    /// `Box` 纯视觉门控：最高检测框置信度低于档位阈值。
    BoxLowDetConf,
    /// `Box` 纯视觉门控：最高概率图峰值低于档位阈值。
    BoxLowMaxProb,
    /// `Box` 纯视觉门控：框高占比越界且未达到高置信几何豁免。
    BoxHeightRatioOutOfRange,
    /// `Box` 纯视觉门控：横向覆盖不足且未达到高置信几何豁免。
    BoxLowHorizontalCoverage,
    /// `Strict` 档位下仅单帧检出且未达到高置信豁免。
    BoxSingleFrameLowConf,
}

impl PreOcrReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            PreOcrReason::ModeOff => "mode_off",
            PreOcrReason::PgsExempt => "pgs_exempt",
            PreOcrReason::BoxRegionExempt => "box_region_exempt",
            PreOcrReason::VadDisabled => "vad_disabled",
            PreOcrReason::AudioTimelineUnavailable => "audio_timeline_unavailable",
            PreOcrReason::LowSpeechCoverage => "low_speech_coverage",
            PreOcrReason::AudioSpeech => "audio_speech",
            PreOcrReason::AudioWeakSpeech => "audio_weak_speech",
            PreOcrReason::AudioUnknown => "audio_unknown",
            PreOcrReason::VisualStrong => "visual_strong",
            PreOcrReason::VisualAmbiguous => "visual_ambiguous",
            PreOcrReason::VisualUnknown => "visual_unknown",
            PreOcrReason::SilentConfidentNegative => "silent_confident_negative",
            PreOcrReason::BoxVisualPassed => "box_visual_passed",
            PreOcrReason::BoxVisualUnknown => "box_visual_unknown",
            PreOcrReason::BoxLowDetConf => "box_low_det_conf",
            PreOcrReason::BoxLowMaxProb => "box_low_max_prob",
            PreOcrReason::BoxHeightRatioOutOfRange => "box_height_ratio_out_of_range",
            PreOcrReason::BoxLowHorizontalCoverage => "box_low_horizontal_coverage",
            PreOcrReason::BoxSingleFrameLowConf => "box_single_frame_low_conf",
        }
    }
}

/// 单帧音频窗口观测（用于裁决与 `pre_ocr_decisions.jsonl` 诊断）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PreOcrAudioObservation {
    /// 上游窗口查询得到的音频证据。
    pub evidence: AudioEvidence,
    /// 审计窗口内最高 VAD 概率；无有效样本时为 `None`。
    pub max_prob: Option<f32>,
    /// 审计窗口内最高短时 RMS 能量（dBFS）；P1 仅作诊断。
    pub max_rms_db: Option<i8>,
    /// 窗口是否命中既有 `speech_segments`。
    pub hits_speech_segment: bool,
    /// 审计窗口起点（ms，已按时间线与视频范围裁剪）。
    pub window_start_ms: u64,
    /// 审计窗口终点（ms，已按时间线与视频范围裁剪）。
    pub window_end_ms: u64,
}

/// 单帧/去重区间聚合的视觉特征（全部浮点字段必须是 `[0, 1]` 内有限值才可信）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PreOcrVisualObservation {
    /// 区间内单帧最大有效文本框数。
    pub box_count: u32,
    /// 区间内最高检测框置信度。
    pub max_det_confidence: f32,
    /// 区间内最高概率图峰值。
    pub max_prob: f32,
    /// 最高框高占 ROI 高度比。
    pub max_box_height_ratio: f32,
    /// 单帧合并横向覆盖占比。
    pub max_horizontal_coverage: f32,
    /// 区间内真实触发 DBNet 且检出框的帧数。
    pub valid_det_frames: u32,
    /// 去重区间总帧数。
    pub frame_count: u32,
}

/// 单帧过滤输入。
#[derive(Debug, Clone, PartialEq)]
pub struct PreOcrFrameInput {
    pub frame_id: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub region_scope: PreOcrRegionScope,
    /// 是否处于 PGS 字幕直出 OCR 模式。
    pub pgs_subtitle: bool,
    /// VAD 配置是否启用。
    pub vad_enabled: bool,
    /// 音频时间线是否完整可用（缺失/损坏/指纹不匹配/推理失败时为 `false`）。
    pub timeline_available: bool,
    /// 全片有效语音覆盖率（0..=1）。
    pub speech_coverage_ratio: f32,
    /// 音频窗口观测。
    pub audio: PreOcrAudioObservation,
    /// 视觉观测；缺失时为 `None`（判为 `VisualEvidence::Unknown` 放行）。
    pub visual: Option<PreOcrVisualObservation>,
}

/// 单帧过滤决策记录（可直接写入 `pre_ocr_decisions.jsonl`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreOcrDecisionRecord {
    pub frame_id: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub region_scope: PreOcrRegionScope,
    /// 产出该裁决的过滤模式（用于汇总时校验同模式，禁止跨模式混入统计）。
    pub mode: PreOcrFilterMode,
    pub audio_evidence: AudioEvidence,
    pub visual_evidence: VisualEvidence,
    pub verdict: PreOcrVerdict,
    pub reason: PreOcrReason,
    /// 原始音频观测字段（概率/RMS/窗口/语音段命中）便于诊断。
    pub audio_observation: PreOcrAudioObservation,
    /// 原始视觉观测字段；缺失时为 `None`。
    pub visual_observation: Option<PreOcrVisualObservation>,
}

/// 区域级过滤统计汇总。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PreOcrFilterSummary {
    pub mode: PreOcrFilterMode,
    /// 参与裁决的总帧数。
    pub evaluated: usize,
    /// `Enforce` 下实际跳过 VLM OCR 的帧数。
    pub filtered: usize,
    /// 本应拦截帧数；`Observe` 下为模拟可拦截数，`Enforce` 下等于 `filtered`。
    pub would_filter: usize,
    /// 音频静音但被视觉正证据/灰区/未知态豁免放行的帧数。
    pub visual_rescued: usize,
    /// 常规 VAD 未命中但被弱人声豁免放行的帧数。
    pub weak_speech_rescued: usize,
    /// 音频明确 `Speech` 放行帧数。
    pub audio_speech_passed: usize,
    /// 音频 `Unknown` 降级放行帧数。
    pub audio_unknown_passed: usize,
    /// `Box` 区域豁免帧数。
    pub box_exempt: usize,
    /// PGS 字幕模式豁免帧数。
    pub pgs_exempt: usize,
    /// VAD 关闭放行帧数。
    pub vad_disabled_passed: usize,
    /// 音频时间线不可用放行帧数。
    pub timeline_unavailable_passed: usize,
    /// 全片语音覆盖率不足放行帧数。
    pub low_speech_coverage_passed: usize,
    /// `Off` 模式放行帧数。
    pub mode_off_passed: usize,
    /// `Box` 纯视觉门控通过帧数（不混入锚点 `visual_rescued`）。
    pub box_visual_passed: usize,
    /// `Box` 纯视觉特征不可信 Fail-Open 放行帧数。
    pub box_visual_unknown: usize,
}

impl PreOcrFilterSummary {
    pub fn new(mode: PreOcrFilterMode) -> Self {
        Self {
            mode,
            evaluated: 0,
            filtered: 0,
            would_filter: 0,
            visual_rescued: 0,
            weak_speech_rescued: 0,
            audio_speech_passed: 0,
            audio_unknown_passed: 0,
            box_exempt: 0,
            pgs_exempt: 0,
            vad_disabled_passed: 0,
            timeline_unavailable_passed: 0,
            low_speech_coverage_passed: 0,
            mode_off_passed: 0,
            box_visual_passed: 0,
            box_visual_unknown: 0,
        }
    }

    /// 累加一条逐帧决策记录。
    ///
    /// 仅接受与汇总 `mode` 一致的记录；不匹配时拒绝累加（不改动任何计数）并返回 `false`，
    /// 匹配时完成累加并返回 `true`。
    pub fn record(&mut self, decision: &PreOcrDecisionRecord) -> bool {
        if decision.mode != self.mode {
            return false;
        }
        self.evaluated += 1;
        match decision.verdict {
            PreOcrVerdict::Pass => {}
            PreOcrVerdict::WouldFilter => self.would_filter += 1,
            PreOcrVerdict::Filter => {
                self.filtered += 1;
                // 设计 §4：Enforce 模式下 pre_ocr_would_filter 等于 pre_ocr_filtered。
                self.would_filter += 1;
            }
        }
        match decision.reason {
            PreOcrReason::ModeOff => self.mode_off_passed += 1,
            PreOcrReason::PgsExempt => self.pgs_exempt += 1,
            PreOcrReason::BoxRegionExempt => self.box_exempt += 1,
            PreOcrReason::VadDisabled => self.vad_disabled_passed += 1,
            PreOcrReason::AudioTimelineUnavailable => self.timeline_unavailable_passed += 1,
            PreOcrReason::LowSpeechCoverage => self.low_speech_coverage_passed += 1,
            PreOcrReason::AudioSpeech => self.audio_speech_passed += 1,
            PreOcrReason::AudioWeakSpeech => self.weak_speech_rescued += 1,
            PreOcrReason::AudioUnknown => self.audio_unknown_passed += 1,
            PreOcrReason::VisualStrong
            | PreOcrReason::VisualAmbiguous
            | PreOcrReason::VisualUnknown => self.visual_rescued += 1,
            // 双负确证帧已由上方 verdict 分支计入 would_filter / filtered。
            PreOcrReason::SilentConfidentNegative => {}
            PreOcrReason::BoxVisualPassed => self.box_visual_passed += 1,
            PreOcrReason::BoxVisualUnknown => self.box_visual_unknown += 1,
            // Box 纯视觉拦截/拟拦截帧已由上方 verdict 分支计入 would_filter / filtered。
            PreOcrReason::BoxLowDetConf
            | PreOcrReason::BoxLowMaxProb
            | PreOcrReason::BoxHeightRatioOutOfRange
            | PreOcrReason::BoxLowHorizontalCoverage
            | PreOcrReason::BoxSingleFrameLowConf => {}
        }
        true
    }
}

/// 运行期弱人声有效阈值：与 `vad.threshold` 取较小值，避免 `vad.threshold < 0.10`
/// 的合法旧配置被破坏（配置校验允许两字段独立合法）。
pub fn effective_weak_speech_prob_thresh(cfg: &PreOcrFilterConfig, vad_threshold: f32) -> f32 {
    cfg.weak_speech_prob_thresh.min(vad_threshold)
}

fn is_valid_ratio(value: f32) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

/// 视觉证据分类（设计 §2.3）。
///
/// - 缺失观测、任一浮点字段非有限/超出 `[0, 1]`，或帧计数不可能
///   （`frame_count == 0` 或 `valid_det_frames > frame_count`）→ `Unknown`（放行）；
/// - 明确正证据（单帧高置信、多帧检出或两框以上）→ `Strong`；
/// - 严格独立反证条件全部满足 → `ConfidentNegative`；
/// - 其余 → `Ambiguous`。
pub fn classify_visual_evidence(
    obs: Option<&PreOcrVisualObservation>,
    cfg: &PreOcrFilterConfig,
) -> VisualEvidence {
    let Some(obs) = obs else {
        return VisualEvidence::Unknown;
    };
    if !is_valid_ratio(obs.max_det_confidence)
        || !is_valid_ratio(obs.max_prob)
        || !is_valid_ratio(obs.max_box_height_ratio)
        || !is_valid_ratio(obs.max_horizontal_coverage)
    {
        return VisualEvidence::Unknown;
    }
    if obs.frame_count == 0 || obs.valid_det_frames > obs.frame_count {
        return VisualEvidence::Unknown;
    }

    let strong = obs.max_det_confidence >= cfg.strong_det_conf
        || (obs.valid_det_frames >= 2 && obs.max_det_confidence >= 0.45)
        || (obs.box_count >= 2 && obs.max_det_confidence >= 0.45);
    if strong {
        return VisualEvidence::Strong;
    }

    let confident_negative = obs.valid_det_frames <= cfg.max_neg_valid_det_frames
        && obs.max_det_confidence < cfg.neg_det_conf_max
        && obs.max_prob < cfg.neg_max_prob_max
        && obs.box_count <= 1
        && obs.max_horizontal_coverage < cfg.neg_horizontal_coverage_max;
    if confident_negative {
        VisualEvidence::ConfidentNegative
    } else {
        VisualEvidence::Ambiguous
    }
}

/// 高置信度几何豁免阈值：`max_det_confidence >= 0.95` 时忽略框高比与横向覆盖约束。
const HIGH_CONF_EXEMPT: f32 = 0.95;

/// 非主字幕 `Box` 区域的纯视觉空帧门控分类（与音频 / VAD / 锚点视觉状态机完全解耦）。
///
/// Fail-Open：缺失观测、任一浮点字段非有限或超出 `[0, 1]`、`frame_count == 0`、
/// `valid_det_frames == 0`（可能代表检测器未启用或整段失败）或 `valid_det_frames > frame_count`
/// 一律返回 `BoxVisualUnknown`（放行）。
pub fn classify_box_visual_gate(
    visual: Option<&PreOcrVisualObservation>,
    profile: BoxVisualGateProfile,
) -> PreOcrReason {
    if profile == BoxVisualGateProfile::Off {
        return PreOcrReason::BoxVisualPassed;
    }
    let Some(obs) = visual else {
        return PreOcrReason::BoxVisualUnknown;
    };
    if !is_valid_ratio(obs.max_det_confidence)
        || !is_valid_ratio(obs.max_prob)
        || !is_valid_ratio(obs.max_box_height_ratio)
        || !is_valid_ratio(obs.max_horizontal_coverage)
    {
        return PreOcrReason::BoxVisualUnknown;
    }
    if obs.frame_count == 0 || obs.valid_det_frames == 0 || obs.valid_det_frames > obs.frame_count {
        return PreOcrReason::BoxVisualUnknown;
    }

    match profile {
        BoxVisualGateProfile::Off => PreOcrReason::BoxVisualPassed,
        BoxVisualGateProfile::Conservative => {
            if obs.max_det_confidence < 0.85 {
                return PreOcrReason::BoxLowDetConf;
            }
            if obs.max_prob < 0.99 {
                return PreOcrReason::BoxLowMaxProb;
            }
            if (obs.max_box_height_ratio < 0.15 || obs.max_box_height_ratio > 0.80)
                && obs.max_det_confidence < HIGH_CONF_EXEMPT
            {
                return PreOcrReason::BoxHeightRatioOutOfRange;
            }
            if obs.max_horizontal_coverage < 0.10 && obs.max_det_confidence < HIGH_CONF_EXEMPT {
                return PreOcrReason::BoxLowHorizontalCoverage;
            }
            PreOcrReason::BoxVisualPassed
        }
        BoxVisualGateProfile::Balanced => {
            if obs.max_det_confidence < 0.90 {
                return PreOcrReason::BoxLowDetConf;
            }
            if obs.max_prob < 0.995 {
                return PreOcrReason::BoxLowMaxProb;
            }
            if (obs.max_box_height_ratio < 0.20 || obs.max_box_height_ratio > 0.75)
                && obs.max_det_confidence < HIGH_CONF_EXEMPT
            {
                return PreOcrReason::BoxHeightRatioOutOfRange;
            }
            if obs.max_horizontal_coverage < 0.12 && obs.max_det_confidence < HIGH_CONF_EXEMPT {
                return PreOcrReason::BoxLowHorizontalCoverage;
            }
            PreOcrReason::BoxVisualPassed
        }
        BoxVisualGateProfile::Strict => {
            if obs.max_det_confidence < 0.90 {
                return PreOcrReason::BoxLowDetConf;
            }
            if obs.max_prob < 0.995 {
                return PreOcrReason::BoxLowMaxProb;
            }
            if (obs.max_box_height_ratio < 0.20 || obs.max_box_height_ratio > 0.75)
                && obs.max_det_confidence < HIGH_CONF_EXEMPT
            {
                return PreOcrReason::BoxHeightRatioOutOfRange;
            }
            if obs.max_horizontal_coverage < 0.12 && obs.max_det_confidence < HIGH_CONF_EXEMPT {
                return PreOcrReason::BoxLowHorizontalCoverage;
            }
            if obs.valid_det_frames == 1 && obs.max_det_confidence < HIGH_CONF_EXEMPT {
                return PreOcrReason::BoxSingleFrameLowConf;
            }
            PreOcrReason::BoxVisualPassed
        }
    }
}

/// 单帧裁决（设计 §2 裁决矩阵与 §2.1 全局 Fail-Open 守卫）。
///
/// 始终先计算 `visual_evidence` 供诊断（即使命中全局守卫），再按以下优先级裁决：
/// `ModeOff` → `Pgs` → `Box`（纯视觉门控 / 旧豁免）→ `VadDisabled` → 时间线不可用 →
/// 语音覆盖率不足 → 音频证据矩阵（仅 `Silent ∧ ConfidentNegative` 依模式给出
/// `WouldFilter`/`Filter`）。
pub fn evaluate_frame(input: &PreOcrFrameInput, cfg: &PreOcrFilterConfig) -> PreOcrDecisionRecord {
    let visual_evidence = classify_visual_evidence(input.visual.as_ref(), cfg);
    let audio_evidence = input.audio.evidence;
    let (verdict, reason) = decide(input, cfg, visual_evidence);

    PreOcrDecisionRecord {
        frame_id: input.frame_id,
        start_ms: input.start_ms,
        end_ms: input.end_ms,
        region_scope: input.region_scope,
        mode: cfg.mode,
        audio_evidence,
        visual_evidence,
        verdict,
        reason,
        audio_observation: input.audio.clone(),
        visual_observation: input.visual,
    }
}

fn decide(
    input: &PreOcrFrameInput,
    cfg: &PreOcrFilterConfig,
    visual_evidence: VisualEvidence,
) -> (PreOcrVerdict, PreOcrReason) {
    if cfg.mode == PreOcrFilterMode::Off {
        return (PreOcrVerdict::Pass, PreOcrReason::ModeOff);
    }
    if input.pgs_subtitle {
        return (PreOcrVerdict::Pass, PreOcrReason::PgsExempt);
    }
    if input.region_scope == PreOcrRegionScope::Box {
        if cfg.box_visual_gate == BoxVisualGateProfile::Off {
            return (PreOcrVerdict::Pass, PreOcrReason::BoxRegionExempt);
        }
        let reason = classify_box_visual_gate(input.visual.as_ref(), cfg.box_visual_gate);
        return match reason {
            PreOcrReason::BoxVisualPassed | PreOcrReason::BoxVisualUnknown => {
                (PreOcrVerdict::Pass, reason)
            }
            _ => match cfg.mode {
                PreOcrFilterMode::Observe => (PreOcrVerdict::WouldFilter, reason),
                PreOcrFilterMode::Enforce => (PreOcrVerdict::Filter, reason),
                PreOcrFilterMode::Off => (PreOcrVerdict::Pass, PreOcrReason::ModeOff),
            },
        };
    }
    if !input.vad_enabled {
        return (PreOcrVerdict::Pass, PreOcrReason::VadDisabled);
    }
    if !input.timeline_available {
        return (PreOcrVerdict::Pass, PreOcrReason::AudioTimelineUnavailable);
    }
    if !is_valid_ratio(input.speech_coverage_ratio)
        || input.speech_coverage_ratio < cfg.min_speech_coverage
    {
        return (PreOcrVerdict::Pass, PreOcrReason::LowSpeechCoverage);
    }

    match input.audio.evidence {
        AudioEvidence::Speech => (PreOcrVerdict::Pass, PreOcrReason::AudioSpeech),
        AudioEvidence::WeakSpeech => (PreOcrVerdict::Pass, PreOcrReason::AudioWeakSpeech),
        AudioEvidence::Unknown => (PreOcrVerdict::Pass, PreOcrReason::AudioUnknown),
        AudioEvidence::Silent => match visual_evidence {
            VisualEvidence::ConfidentNegative => match cfg.mode {
                PreOcrFilterMode::Observe => (
                    PreOcrVerdict::WouldFilter,
                    PreOcrReason::SilentConfidentNegative,
                ),
                PreOcrFilterMode::Enforce => {
                    (PreOcrVerdict::Filter, PreOcrReason::SilentConfidentNegative)
                }
                PreOcrFilterMode::Off => (PreOcrVerdict::Pass, PreOcrReason::ModeOff),
            },
            VisualEvidence::Strong => (PreOcrVerdict::Pass, PreOcrReason::VisualStrong),
            VisualEvidence::Ambiguous => (PreOcrVerdict::Pass, PreOcrReason::VisualAmbiguous),
            VisualEvidence::Unknown => (PreOcrVerdict::Pass, PreOcrReason::VisualUnknown),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn negative_visual() -> PreOcrVisualObservation {
        PreOcrVisualObservation {
            box_count: 0,
            max_det_confidence: 0.30,
            max_prob: 0.20,
            max_box_height_ratio: 0.10,
            max_horizontal_coverage: 0.05,
            valid_det_frames: 0,
            frame_count: 10,
        }
    }

    fn strong_visual() -> PreOcrVisualObservation {
        PreOcrVisualObservation {
            box_count: 3,
            max_det_confidence: 0.85,
            max_prob: 0.90,
            max_box_height_ratio: 0.30,
            max_horizontal_coverage: 0.60,
            valid_det_frames: 4,
            frame_count: 10,
        }
    }

    fn ambiguous_visual() -> PreOcrVisualObservation {
        PreOcrVisualObservation {
            box_count: 1,
            max_det_confidence: 0.50,
            max_prob: 0.40,
            max_box_height_ratio: 0.20,
            max_horizontal_coverage: 0.20,
            valid_det_frames: 1,
            frame_count: 10,
        }
    }

    fn base_input() -> PreOcrFrameInput {
        PreOcrFrameInput {
            frame_id: 7,
            start_ms: 1000,
            end_ms: 2000,
            region_scope: PreOcrRegionScope::Anchor,
            pgs_subtitle: false,
            vad_enabled: true,
            timeline_available: true,
            speech_coverage_ratio: 0.50,
            audio: PreOcrAudioObservation {
                evidence: AudioEvidence::Silent,
                max_prob: Some(0.01),
                max_rms_db: Some(-60),
                hits_speech_segment: false,
                window_start_ms: 850,
                window_end_ms: 2150,
            },
            visual: Some(negative_visual()),
        }
    }

    fn box_passing_visual() -> PreOcrVisualObservation {
        PreOcrVisualObservation {
            box_count: 1,
            max_det_confidence: 0.92,
            max_prob: 0.999,
            max_box_height_ratio: 0.50,
            max_horizontal_coverage: 0.50,
            valid_det_frames: 2,
            frame_count: 2,
        }
    }

    fn box_input(visual: Option<PreOcrVisualObservation>) -> PreOcrFrameInput {
        let mut input = base_input();
        input.region_scope = PreOcrRegionScope::Box;
        input.visual = visual;
        input
    }

    fn assert_visual(obs: PreOcrVisualObservation, expected: VisualEvidence) {
        let cfg = PreOcrFilterConfig::default();
        assert_eq!(
            classify_visual_evidence(Some(&obs), &cfg),
            expected,
            "obs={obs:?}"
        );
    }

    #[test]
    fn classify_visual_missing_and_non_finite_is_unknown() {
        let cfg = PreOcrFilterConfig::default();
        assert_eq!(
            classify_visual_evidence(None, &cfg),
            VisualEvidence::Unknown
        );

        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.01, 1.01] {
            let mut obs = negative_visual();
            obs.max_det_confidence = bad;
            assert_eq!(
                classify_visual_evidence(Some(&obs), &cfg),
                VisualEvidence::Unknown,
                "max_det_confidence={bad}"
            );

            let mut obs = negative_visual();
            obs.max_prob = bad;
            assert_eq!(
                classify_visual_evidence(Some(&obs), &cfg),
                VisualEvidence::Unknown,
                "max_prob={bad}"
            );

            let mut obs = negative_visual();
            obs.max_box_height_ratio = bad;
            assert_eq!(
                classify_visual_evidence(Some(&obs), &cfg),
                VisualEvidence::Unknown,
                "max_box_height_ratio={bad}"
            );

            let mut obs = negative_visual();
            obs.max_horizontal_coverage = bad;
            assert_eq!(
                classify_visual_evidence(Some(&obs), &cfg),
                VisualEvidence::Unknown,
                "max_horizontal_coverage={bad}"
            );
        }

        // 不可能的帧计数 → Unknown（防止无有效区间/计数损坏被当成可信负证据）。
        for (frame_count, valid_det_frames) in [(0, 0), (0, 1), (1, 2), (3, 4)] {
            let mut obs = negative_visual();
            obs.box_count = 1;
            obs.frame_count = frame_count;
            obs.valid_det_frames = valid_det_frames;
            assert_eq!(
                classify_visual_evidence(Some(&obs), &cfg),
                VisualEvidence::Unknown,
                "frame_count={frame_count} valid_det_frames={valid_det_frames}"
            );
        }

        // 合法区间内 valid_det_frames = 0 仍保留可信负证据语义。
        let mut valid_empty = negative_visual();
        valid_empty.frame_count = 1;
        valid_empty.valid_det_frames = 0;
        assert_eq!(
            classify_visual_evidence(Some(&valid_empty), &cfg),
            VisualEvidence::ConfidentNegative
        );
    }

    #[test]
    fn classify_visual_strong_rules_and_boundaries() {
        // 单帧置信度达到 strong_det_conf（含边界）。
        assert_visual(strong_visual(), VisualEvidence::Strong);
        let mut obs = negative_visual();
        obs.max_det_confidence = 0.60;
        assert_visual(obs, VisualEvidence::Strong);
        obs.max_det_confidence = 0.599;
        assert_visual(obs, VisualEvidence::Ambiguous);

        // 多帧检出 + 0.45 边界（含边界）。
        let mut obs = negative_visual();
        obs.valid_det_frames = 2;
        obs.max_det_confidence = 0.45;
        assert_visual(obs, VisualEvidence::Strong);
        obs.max_det_confidence = 0.449;
        assert_visual(obs, VisualEvidence::Ambiguous);

        // 多框 + 0.45 边界（含边界）。
        let mut obs = negative_visual();
        obs.box_count = 2;
        obs.max_det_confidence = 0.45;
        assert_visual(obs, VisualEvidence::Strong);
        obs.max_det_confidence = 0.449;
        assert_visual(obs, VisualEvidence::Ambiguous);

        // 多框但置信度不足 0.45，同时 valid_det_frames=2 也不足 0.45 → 灰区。
        let mut obs = negative_visual();
        obs.box_count = 2;
        obs.valid_det_frames = 2;
        obs.max_det_confidence = 0.44;
        assert_visual(obs, VisualEvidence::Ambiguous);
    }

    #[test]
    fn classify_visual_confident_negative_requires_all_conditions_strictly() {
        let cfg = PreOcrFilterConfig::default();
        assert_eq!(
            classify_visual_evidence(Some(&negative_visual()), &cfg),
            VisualEvidence::ConfidentNegative
        );

        // 边界内仍满足：valid_det_frames == 1、det=0.419、prob=0.499、box=1、coverage=0.149。
        let mut obs = negative_visual();
        obs.valid_det_frames = 1;
        obs.max_det_confidence = 0.419;
        obs.max_prob = 0.499;
        obs.box_count = 1;
        obs.max_horizontal_coverage = 0.149;
        assert_visual(obs, VisualEvidence::ConfidentNegative);

        // 逐项破坏任一独立反证条件都必须退化为 Ambiguous。
        let mut obs = negative_visual();
        obs.valid_det_frames = 2;
        assert_visual(obs, VisualEvidence::Ambiguous);

        let mut obs = negative_visual();
        obs.max_det_confidence = 0.42;
        assert_visual(obs, VisualEvidence::Ambiguous);

        let mut obs = negative_visual();
        obs.max_prob = 0.50;
        assert_visual(obs, VisualEvidence::Ambiguous);

        let mut obs = negative_visual();
        obs.box_count = 2;
        assert_visual(obs, VisualEvidence::Ambiguous);

        let mut obs = negative_visual();
        obs.max_horizontal_coverage = 0.15;
        assert_visual(obs, VisualEvidence::Ambiguous);

        // 自定义配置阈值同样按 <= / < 精确生效。
        let cfg_custom = PreOcrFilterConfig {
            max_neg_valid_det_frames: 3,
            neg_det_conf_max: 0.50,
            neg_max_prob_max: 0.60,
            neg_horizontal_coverage_max: 0.25,
            strong_det_conf: 0.80,
            ..PreOcrFilterConfig::default()
        };
        let mut obs = negative_visual();
        obs.valid_det_frames = 3;
        obs.max_det_confidence = 0.449;
        obs.max_prob = 0.599;
        obs.box_count = 1;
        obs.max_horizontal_coverage = 0.249;
        assert_eq!(
            classify_visual_evidence(Some(&obs), &cfg_custom),
            VisualEvidence::ConfidentNegative
        );
        // 自定义 neg_det_conf_max 边界（严格小于；单帧不触发多帧强证据规则）。
        obs.valid_det_frames = 1;
        obs.max_det_confidence = 0.50;
        assert_eq!(
            classify_visual_evidence(Some(&obs), &cfg_custom),
            VisualEvidence::Ambiguous
        );
    }

    #[test]
    fn evaluate_frame_decision_matrix_for_observe_and_enforce() {
        let visuals = [
            (Some(strong_visual()), VisualEvidence::Strong),
            (Some(ambiguous_visual()), VisualEvidence::Ambiguous),
            (Some(negative_visual()), VisualEvidence::ConfidentNegative),
            (None, VisualEvidence::Unknown),
        ];
        let audios = [
            AudioEvidence::Speech,
            AudioEvidence::WeakSpeech,
            AudioEvidence::Silent,
            AudioEvidence::Unknown,
        ];

        for mode in [PreOcrFilterMode::Observe, PreOcrFilterMode::Enforce] {
            let cfg = PreOcrFilterConfig {
                mode,
                ..PreOcrFilterConfig::default()
            };
            for audio in audios {
                for (visual, expected_visual) in &visuals {
                    let mut input = base_input();
                    input.audio.evidence = audio;
                    input.visual = *visual;
                    let record = evaluate_frame(&input, &cfg);

                    assert_eq!(record.frame_id, 7);
                    assert_eq!(record.start_ms, 1000);
                    assert_eq!(record.end_ms, 2000);
                    assert_eq!(record.region_scope, PreOcrRegionScope::Anchor);
                    assert_eq!(record.audio_evidence, audio);
                    assert_eq!(record.visual_evidence, *expected_visual);
                    assert_eq!(record.audio_observation, input.audio);
                    assert_eq!(record.visual_observation, *visual);

                    let (expected_verdict, expected_reason) = match audio {
                        AudioEvidence::Speech => (PreOcrVerdict::Pass, PreOcrReason::AudioSpeech),
                        AudioEvidence::WeakSpeech => {
                            (PreOcrVerdict::Pass, PreOcrReason::AudioWeakSpeech)
                        }
                        AudioEvidence::Unknown => (PreOcrVerdict::Pass, PreOcrReason::AudioUnknown),
                        AudioEvidence::Silent => match expected_visual {
                            VisualEvidence::Strong => {
                                (PreOcrVerdict::Pass, PreOcrReason::VisualStrong)
                            }
                            VisualEvidence::Ambiguous => {
                                (PreOcrVerdict::Pass, PreOcrReason::VisualAmbiguous)
                            }
                            VisualEvidence::Unknown => {
                                (PreOcrVerdict::Pass, PreOcrReason::VisualUnknown)
                            }
                            VisualEvidence::ConfidentNegative => match mode {
                                PreOcrFilterMode::Observe => (
                                    PreOcrVerdict::WouldFilter,
                                    PreOcrReason::SilentConfidentNegative,
                                ),
                                PreOcrFilterMode::Enforce => {
                                    (PreOcrVerdict::Filter, PreOcrReason::SilentConfidentNegative)
                                }
                                PreOcrFilterMode::Off => {
                                    (PreOcrVerdict::Pass, PreOcrReason::ModeOff)
                                }
                            },
                        },
                    };
                    assert_eq!(
                        (record.verdict, record.reason),
                        (expected_verdict, expected_reason),
                        "mode={mode:?} audio={audio:?} visual={expected_visual:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn evaluate_frame_off_mode_always_pass_but_keeps_visual_diagnostic() {
        let cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Off,
            ..PreOcrFilterConfig::default()
        };
        let mut input = base_input();
        input.audio.evidence = AudioEvidence::Silent;
        input.visual = Some(negative_visual());
        let record = evaluate_frame(&input, &cfg);
        assert_eq!(record.verdict, PreOcrVerdict::Pass);
        assert_eq!(record.reason, PreOcrReason::ModeOff);
        assert_eq!(record.visual_evidence, VisualEvidence::ConfidentNegative);

        // Off 优先级最高：即使 PGS / Box / VAD 关闭也统一为 ModeOff。
        for tweak in 0..3 {
            let mut input = base_input();
            match tweak {
                0 => input.pgs_subtitle = true,
                1 => input.region_scope = PreOcrRegionScope::Box,
                _ => input.vad_enabled = false,
            }
            let record = evaluate_frame(&input, &cfg);
            assert_eq!(record.verdict, PreOcrVerdict::Pass);
            assert_eq!(record.reason, PreOcrReason::ModeOff);
        }
    }

    #[test]
    fn evaluate_frame_global_guards_fail_open_with_exact_reasons() {
        let cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Enforce,
            ..PreOcrFilterConfig::default()
        };

        // PGS 全局豁免，视觉证据仍记录。
        let mut input = base_input();
        input.pgs_subtitle = true;
        let record = evaluate_frame(&input, &cfg);
        assert_eq!(record.verdict, PreOcrVerdict::Pass);
        assert_eq!(record.reason, PreOcrReason::PgsExempt);
        assert_eq!(record.visual_evidence, VisualEvidence::ConfidentNegative);

        // VAD 关闭。
        let mut input = base_input();
        input.vad_enabled = false;
        let record = evaluate_frame(&input, &cfg);
        assert_eq!(record.verdict, PreOcrVerdict::Pass);
        assert_eq!(record.reason, PreOcrReason::VadDisabled);

        // 时间线不可用（缺失/损坏/推理失败）。
        let mut input = base_input();
        input.timeline_available = false;
        input.audio = PreOcrAudioObservation::default();
        let record = evaluate_frame(&input, &cfg);
        assert_eq!(record.verdict, PreOcrVerdict::Pass);
        assert_eq!(record.reason, PreOcrReason::AudioTimelineUnavailable);
        assert_eq!(record.visual_evidence, VisualEvidence::ConfidentNegative);

        // 覆盖率低于 min_speech_coverage（默认 0.02）。
        let mut input = base_input();
        input.speech_coverage_ratio = 0.019;
        let record = evaluate_frame(&input, &cfg);
        assert_eq!(record.verdict, PreOcrVerdict::Pass);
        assert_eq!(record.reason, PreOcrReason::LowSpeechCoverage);

        // 覆盖率恰等于阈值 → 不触发低覆盖守卫。
        input.speech_coverage_ratio = 0.02;
        let record = evaluate_frame(&input, &cfg);
        assert_eq!(record.verdict, PreOcrVerdict::Filter);
        assert_eq!(record.reason, PreOcrReason::SilentConfidentNegative);

        // 覆盖率非有限值或越界（不在 [0, 1]）一律按 fail-open 处理。
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.1, 1.01] {
            input.speech_coverage_ratio = bad;
            let record = evaluate_frame(&input, &cfg);
            assert_eq!(record.verdict, PreOcrVerdict::Pass, "coverage={bad}");
            assert_eq!(record.reason, PreOcrReason::LowSpeechCoverage);
        }

        // 合法覆盖率上限 1.0 不触发守卫，仍进入双负确证矩阵。
        input.speech_coverage_ratio = 1.0;
        let record = evaluate_frame(&input, &cfg);
        assert_eq!(record.verdict, PreOcrVerdict::Filter);
        assert_eq!(record.reason, PreOcrReason::SilentConfidentNegative);
    }

    #[test]
    fn evaluate_frame_box_region_exempt_but_keeps_visual_diagnostics() {
        let cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Enforce,
            ..PreOcrFilterConfig::default()
        };
        let cases = [
            (
                AudioEvidence::Silent,
                Some(negative_visual()),
                VisualEvidence::ConfidentNegative,
            ),
            (
                AudioEvidence::Silent,
                Some(strong_visual()),
                VisualEvidence::Strong,
            ),
            (AudioEvidence::Silent, None, VisualEvidence::Unknown),
            (
                AudioEvidence::Speech,
                Some(negative_visual()),
                VisualEvidence::ConfidentNegative,
            ),
        ];
        for (audio, visual, expected_visual) in cases {
            let mut input = base_input();
            input.region_scope = PreOcrRegionScope::Box;
            input.audio.evidence = audio;
            input.visual = visual;
            let record = evaluate_frame(&input, &cfg);
            assert_eq!(record.verdict, PreOcrVerdict::Pass);
            assert_eq!(record.reason, PreOcrReason::BoxRegionExempt);
            assert_eq!(record.visual_evidence, expected_visual);
            assert_eq!(record.visual_observation, visual);
        }
    }

    #[test]
    fn evaluate_frame_silent_with_missing_or_invalid_visual_passes_as_unknown() {
        let cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Enforce,
            ..PreOcrFilterConfig::default()
        };
        let mut input = base_input();
        input.audio.evidence = AudioEvidence::Silent;
        input.visual = None;
        let record = evaluate_frame(&input, &cfg);
        assert_eq!(record.verdict, PreOcrVerdict::Pass);
        assert_eq!(record.reason, PreOcrReason::VisualUnknown);
        assert_eq!(record.visual_evidence, VisualEvidence::Unknown);

        for bad in [f32::NAN, f32::INFINITY, 1.5, -0.5] {
            let mut input = base_input();
            let mut obs = negative_visual();
            obs.max_prob = bad;
            input.visual = Some(obs);
            let record = evaluate_frame(&input, &cfg);
            assert_eq!(record.verdict, PreOcrVerdict::Pass, "bad={bad}");
            assert_eq!(record.reason, PreOcrReason::VisualUnknown);
            assert_eq!(record.visual_evidence, VisualEvidence::Unknown);
        }

        // 帧计数不可能（frame_count = 0 或 valid_det_frames > frame_count）→ Unknown 放行。
        for (frame_count, valid_det_frames) in [(0, 0), (0, 1), (1, 2)] {
            let mut input = base_input();
            let mut obs = negative_visual();
            obs.box_count = 1;
            obs.frame_count = frame_count;
            obs.valid_det_frames = valid_det_frames;
            input.visual = Some(obs);
            let record = evaluate_frame(&input, &cfg);
            assert_eq!(
                record.visual_evidence,
                VisualEvidence::Unknown,
                "frame_count={frame_count} valid_det_frames={valid_det_frames}"
            );
            assert_eq!(
                record.verdict,
                PreOcrVerdict::Pass,
                "frame_count={frame_count} valid_det_frames={valid_det_frames}"
            );
            assert_eq!(record.reason, PreOcrReason::VisualUnknown);
        }
    }

    #[test]
    fn summary_observe_mode_counts_rescue_and_exemptions_independently() {
        let observe_cfg = PreOcrFilterConfig::default();
        let mut summary = PreOcrFilterSummary::new(PreOcrFilterMode::Observe);
        assert_eq!(summary.evaluated, 0);

        // Silent × Strong / Ambiguous / Unknown → visual_rescued ×3。
        for visual in [Some(strong_visual()), Some(ambiguous_visual()), None] {
            let mut input = base_input();
            input.visual = visual;
            assert!(summary.record(&evaluate_frame(&input, &observe_cfg)));
        }
        // 音频 Speech / WeakSpeech / Unknown 各 1。
        for evidence in [
            AudioEvidence::Speech,
            AudioEvidence::WeakSpeech,
            AudioEvidence::Unknown,
        ] {
            let mut input = base_input();
            input.audio.evidence = evidence;
            assert!(summary.record(&evaluate_frame(&input, &observe_cfg)));
        }
        // Observe 双负确证 → would_filter=1，filtered 必须保持 0。
        assert!(summary.record(&evaluate_frame(&base_input(), &observe_cfg)));

        // Box / PGS / VAD 关闭 / 时间线不可用 / 低覆盖率各自归因。
        let mut input = base_input();
        input.region_scope = PreOcrRegionScope::Box;
        assert!(summary.record(&evaluate_frame(&input, &observe_cfg)));

        let mut input = base_input();
        input.pgs_subtitle = true;
        assert!(summary.record(&evaluate_frame(&input, &observe_cfg)));

        let mut input = base_input();
        input.vad_enabled = false;
        assert!(summary.record(&evaluate_frame(&input, &observe_cfg)));

        let mut input = base_input();
        input.timeline_available = false;
        assert!(summary.record(&evaluate_frame(&input, &observe_cfg)));

        let mut input = base_input();
        input.speech_coverage_ratio = 0.0;
        assert!(summary.record(&evaluate_frame(&input, &observe_cfg)));

        assert_eq!(summary.mode, PreOcrFilterMode::Observe);
        assert_eq!(summary.evaluated, 12);
        assert_eq!(summary.filtered, 0);
        assert_eq!(summary.would_filter, 1);
        assert_eq!(summary.visual_rescued, 3);
        assert_eq!(summary.weak_speech_rescued, 1);
        assert_eq!(summary.audio_speech_passed, 1);
        assert_eq!(summary.audio_unknown_passed, 1);
        assert_eq!(summary.box_exempt, 1);
        assert_eq!(summary.pgs_exempt, 1);
        assert_eq!(summary.vad_disabled_passed, 1);
        assert_eq!(summary.timeline_unavailable_passed, 1);
        assert_eq!(summary.low_speech_coverage_passed, 1);
        assert_eq!(summary.mode_off_passed, 0);

        // Off 模式独立汇总。
        let off_cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Off,
            ..PreOcrFilterConfig::default()
        };
        let mut off_summary = PreOcrFilterSummary::new(PreOcrFilterMode::Off);
        assert!(off_summary.record(&evaluate_frame(&base_input(), &off_cfg)));
        assert_eq!(off_summary.evaluated, 1);
        assert_eq!(off_summary.mode_off_passed, 1);
        assert_eq!(off_summary.filtered, 0);
        assert_eq!(off_summary.would_filter, 0);

        // 默认 summary 与 Observe 对齐。
        assert_eq!(
            PreOcrFilterSummary::default(),
            PreOcrFilterSummary::new(PreOcrFilterMode::Observe)
        );
    }

    #[test]
    fn summary_enforce_mode_keeps_would_filter_equal_filtered() {
        let observe_cfg = PreOcrFilterConfig::default();
        let enforce_cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Enforce,
            ..PreOcrFilterConfig::default()
        };

        // 同一双负输入分别进入各自模式汇总。
        let mut observe_summary = PreOcrFilterSummary::new(PreOcrFilterMode::Observe);
        assert!(observe_summary.record(&evaluate_frame(&base_input(), &observe_cfg)));
        assert_eq!(
            (
                observe_summary.evaluated,
                observe_summary.would_filter,
                observe_summary.filtered
            ),
            (1, 1, 0)
        );

        let mut enforce_summary = PreOcrFilterSummary::new(PreOcrFilterMode::Enforce);
        assert!(enforce_summary.record(&evaluate_frame(&base_input(), &enforce_cfg)));
        assert_eq!(
            (
                enforce_summary.evaluated,
                enforce_summary.would_filter,
                enforce_summary.filtered
            ),
            (1, 1, 1)
        );

        // Enforce 下视觉救回与 Box/PGS 豁免仍独立归因，不产生 filtered。
        let mut input = base_input();
        input.visual = Some(strong_visual());
        assert!(enforce_summary.record(&evaluate_frame(&input, &enforce_cfg)));
        let mut input = base_input();
        input.region_scope = PreOcrRegionScope::Box;
        assert!(enforce_summary.record(&evaluate_frame(&input, &enforce_cfg)));
        let mut input = base_input();
        input.pgs_subtitle = true;
        assert!(enforce_summary.record(&evaluate_frame(&input, &enforce_cfg)));

        assert_eq!(enforce_summary.evaluated, 4);
        assert_eq!(enforce_summary.filtered, 1);
        assert_eq!(enforce_summary.would_filter, enforce_summary.filtered);
        assert_eq!(enforce_summary.visual_rescued, 1);
        assert_eq!(enforce_summary.box_exempt, 1);
        assert_eq!(enforce_summary.pgs_exempt, 1);
    }

    #[test]
    fn summary_rejects_mismatched_mode_without_mutation() {
        let observe_cfg = PreOcrFilterConfig::default();
        let enforce_cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Enforce,
            ..PreOcrFilterConfig::default()
        };
        let off_cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Off,
            ..PreOcrFilterConfig::default()
        };
        let observe_record = evaluate_frame(&base_input(), &observe_cfg);
        let enforce_record = evaluate_frame(&base_input(), &enforce_cfg);
        let off_record = evaluate_frame(&base_input(), &off_cfg);

        // Enforce 裁决记入 Observe 汇总必须被拒绝且零改动。
        let mut observe_summary = PreOcrFilterSummary::new(PreOcrFilterMode::Observe);
        assert!(observe_summary.record(&observe_record));
        let before = observe_summary.clone();
        assert!(!observe_summary.record(&enforce_record));
        assert!(!observe_summary.record(&off_record));
        assert_eq!(observe_summary, before);

        // Observe 裁决记入 Enforce 汇总同样被拒绝且零改动。
        let mut enforce_summary = PreOcrFilterSummary::new(PreOcrFilterMode::Enforce);
        assert!(enforce_summary.record(&enforce_record));
        let before_enforce = enforce_summary.clone();
        assert!(!enforce_summary.record(&observe_record));
        assert!(!enforce_summary.record(&off_record));
        assert_eq!(enforce_summary, before_enforce);
    }

    #[test]
    fn evaluate_frame_mode_scope_matrix_box_gate_off_preserves_legacy() {
        for mode in [
            PreOcrFilterMode::Off,
            PreOcrFilterMode::Observe,
            PreOcrFilterMode::Enforce,
        ] {
            let cfg = PreOcrFilterConfig {
                mode,
                ..PreOcrFilterConfig::default()
            };
            for (scope, pgs) in [
                (PreOcrRegionScope::Anchor, false),
                (PreOcrRegionScope::Box, false),
                (PreOcrRegionScope::Anchor, true),
                (PreOcrRegionScope::Box, true),
            ] {
                let mut input = base_input();
                input.region_scope = scope;
                input.pgs_subtitle = pgs;
                input.audio.evidence = AudioEvidence::Silent;
                input.visual = Some(negative_visual());
                let record = evaluate_frame(&input, &cfg);
                let expected = match mode {
                    PreOcrFilterMode::Off => (PreOcrVerdict::Pass, PreOcrReason::ModeOff),
                    PreOcrFilterMode::Observe => match (scope, pgs) {
                        (_, true) => (PreOcrVerdict::Pass, PreOcrReason::PgsExempt),
                        (PreOcrRegionScope::Box, false) => {
                            (PreOcrVerdict::Pass, PreOcrReason::BoxRegionExempt)
                        }
                        (PreOcrRegionScope::Anchor, false) => (
                            PreOcrVerdict::WouldFilter,
                            PreOcrReason::SilentConfidentNegative,
                        ),
                    },
                    PreOcrFilterMode::Enforce => match (scope, pgs) {
                        (_, true) => (PreOcrVerdict::Pass, PreOcrReason::PgsExempt),
                        (PreOcrRegionScope::Box, false) => {
                            (PreOcrVerdict::Pass, PreOcrReason::BoxRegionExempt)
                        }
                        (PreOcrRegionScope::Anchor, false) => {
                            (PreOcrVerdict::Filter, PreOcrReason::SilentConfidentNegative)
                        }
                    },
                };
                assert_eq!(
                    (record.verdict, record.reason),
                    expected,
                    "mode={mode:?} scope={scope:?} pgs={pgs}"
                );
            }
        }

        // Off 模式仍拥有最高优先级，即使启用 Box 视觉门控。
        let off_cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Off,
            box_visual_gate: BoxVisualGateProfile::Strict,
            ..PreOcrFilterConfig::default()
        };
        let mut visual = box_passing_visual();
        visual.max_det_confidence = 0.10;
        let record = evaluate_frame(&box_input(Some(visual)), &off_cfg);
        assert_eq!(record.verdict, PreOcrVerdict::Pass);
        assert_eq!(record.reason, PreOcrReason::ModeOff);
    }

    #[test]
    fn evaluate_frame_box_visual_gate_is_audio_invariant() {
        let mut low_conf = box_passing_visual();
        low_conf.max_det_confidence = 0.50;
        for mode in [PreOcrFilterMode::Observe, PreOcrFilterMode::Enforce] {
            let cfg = PreOcrFilterConfig {
                mode,
                box_visual_gate: BoxVisualGateProfile::Conservative,
                ..PreOcrFilterConfig::default()
            };
            let expected_verdict = match mode {
                PreOcrFilterMode::Observe => PreOcrVerdict::WouldFilter,
                PreOcrFilterMode::Enforce => PreOcrVerdict::Filter,
                PreOcrFilterMode::Off => unreachable!(),
            };
            for variant in 0..7 {
                let mut input = box_input(Some(low_conf));
                match variant {
                    0 => input.vad_enabled = false,
                    1 => input.audio.evidence = AudioEvidence::Silent,
                    2 => input.audio.evidence = AudioEvidence::Speech,
                    3 => input.audio.evidence = AudioEvidence::WeakSpeech,
                    4 => input.audio.evidence = AudioEvidence::Unknown,
                    5 => {
                        input.timeline_available = false;
                        input.audio = PreOcrAudioObservation::default();
                    }
                    _ => input.speech_coverage_ratio = 0.0,
                }
                let record = evaluate_frame(&input, &cfg);
                assert_eq!(
                    (record.verdict, record.reason),
                    (expected_verdict, PreOcrReason::BoxLowDetConf),
                    "mode={mode:?} variant={variant}"
                );
            }
        }
    }

    #[test]
    fn box_visual_gate_fail_open_for_missing_invalid_and_zero_valid_dets() {
        let cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Enforce,
            box_visual_gate: BoxVisualGateProfile::Strict,
            ..PreOcrFilterConfig::default()
        };
        let assert_unknown = |visual: Option<PreOcrVisualObservation>, label: &str| {
            assert_eq!(
                classify_box_visual_gate(visual.as_ref(), cfg.box_visual_gate),
                PreOcrReason::BoxVisualUnknown,
                "{label}"
            );
            let record = evaluate_frame(&box_input(visual), &cfg);
            assert_eq!(record.verdict, PreOcrVerdict::Pass, "{label}");
            assert_eq!(record.reason, PreOcrReason::BoxVisualUnknown, "{label}");
        };

        assert_unknown(None, "missing visual");

        let mut obs = box_passing_visual();
        obs.valid_det_frames = 0;
        assert_unknown(Some(obs), "valid_det_frames == 0");

        let mut obs = box_passing_visual();
        obs.frame_count = 0;
        obs.valid_det_frames = 0;
        assert_unknown(Some(obs), "frame_count == 0");

        let mut obs = box_passing_visual();
        obs.valid_det_frames = 3;
        obs.frame_count = 2;
        assert_unknown(Some(obs), "valid_det_frames > frame_count");

        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.1, 1.1] {
            for field in 0..4 {
                let mut obs = box_passing_visual();
                match field {
                    0 => obs.max_det_confidence = bad,
                    1 => obs.max_prob = bad,
                    2 => obs.max_box_height_ratio = bad,
                    _ => obs.max_horizontal_coverage = bad,
                }
                assert_unknown(Some(obs), &format!("field={field} bad={bad}"));
            }
        }
    }

    #[test]
    fn box_visual_gate_high_conf_geometry_guard_applies_to_both_bounds_and_coverage() {
        // 大横框：横向覆盖极低，但高置信度豁免几何限制。
        let mut big_box = box_passing_visual();
        big_box.max_det_confidence = 0.96;
        big_box.max_prob = 0.999;
        big_box.max_horizontal_coverage = 0.05;
        // 紧凑高框：框高占比超出所有档位上限，但高置信度豁免几何限制。
        let mut tight_box = box_passing_visual();
        tight_box.max_det_confidence = 0.96;
        tight_box.max_prob = 0.999;
        tight_box.max_box_height_ratio = 0.85;

        for profile in [
            BoxVisualGateProfile::Conservative,
            BoxVisualGateProfile::Balanced,
            BoxVisualGateProfile::Strict,
        ] {
            let cfg = PreOcrFilterConfig {
                mode: PreOcrFilterMode::Enforce,
                box_visual_gate: profile,
                ..PreOcrFilterConfig::default()
            };
            for obs in [big_box, tight_box] {
                assert_eq!(
                    classify_box_visual_gate(Some(&obs), profile),
                    PreOcrReason::BoxVisualPassed,
                    "profile={profile:?} obs={obs:?}"
                );
                let record = evaluate_frame(&box_input(Some(obs)), &cfg);
                assert_eq!(record.verdict, PreOcrVerdict::Pass, "profile={profile:?}");
                assert_eq!(
                    record.reason,
                    PreOcrReason::BoxVisualPassed,
                    "profile={profile:?}"
                );
            }
        }
    }

    #[test]
    fn box_visual_gate_strict_single_frame_requires_high_conf() {
        // 单帧高置信真实字幕在 Strict 下仍放行。
        let mut caption = box_passing_visual();
        caption.valid_det_frames = 1;
        caption.frame_count = 1;
        caption.max_det_confidence = 0.96;
        caption.max_prob = 0.9999;
        for profile in [
            BoxVisualGateProfile::Conservative,
            BoxVisualGateProfile::Balanced,
            BoxVisualGateProfile::Strict,
        ] {
            assert_eq!(
                classify_box_visual_gate(Some(&caption), profile),
                PreOcrReason::BoxVisualPassed,
                "profile={profile:?}"
            );
        }

        // 单帧但未达 0.95 高置信豁免：仅 Strict 额外拦截。
        let mut single_low = box_passing_visual();
        single_low.valid_det_frames = 1;
        single_low.frame_count = 1;
        single_low.max_det_confidence = 0.94;
        single_low.max_prob = 0.9999;
        assert_eq!(
            classify_box_visual_gate(Some(&single_low), BoxVisualGateProfile::Conservative),
            PreOcrReason::BoxVisualPassed
        );
        assert_eq!(
            classify_box_visual_gate(Some(&single_low), BoxVisualGateProfile::Balanced),
            PreOcrReason::BoxVisualPassed
        );
        assert_eq!(
            classify_box_visual_gate(Some(&single_low), BoxVisualGateProfile::Strict),
            PreOcrReason::BoxSingleFrameLowConf
        );
        let strict_cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Enforce,
            box_visual_gate: BoxVisualGateProfile::Strict,
            ..PreOcrFilterConfig::default()
        };
        let record = evaluate_frame(&box_input(Some(single_low)), &strict_cfg);
        assert_eq!(record.verdict, PreOcrVerdict::Filter);
        assert_eq!(record.reason, PreOcrReason::BoxSingleFrameLowConf);
    }

    #[test]
    fn box_visual_gate_exact_reason_triggers_across_profiles() {
        use BoxVisualGateProfile::{Balanced, Conservative, Strict};

        // Conservative：低检测置信度边界（< 0.85）。
        let mut obs = box_passing_visual();
        obs.max_det_confidence = 0.85;
        obs.max_prob = 0.989;
        assert_eq!(
            classify_box_visual_gate(Some(&obs), Conservative),
            PreOcrReason::BoxLowMaxProb
        );
        obs.max_prob = 0.99;
        assert_eq!(
            classify_box_visual_gate(Some(&obs), Conservative),
            PreOcrReason::BoxVisualPassed
        );
        obs.max_det_confidence = 0.849;
        obs.max_prob = 0.9999;
        assert_eq!(
            classify_box_visual_gate(Some(&obs), Conservative),
            PreOcrReason::BoxLowDetConf
        );

        // Conservative：低概率图峰值边界（< 0.99）。
        let mut obs = box_passing_visual();
        obs.max_det_confidence = 0.90;
        obs.max_prob = 0.989;
        assert_eq!(
            classify_box_visual_gate(Some(&obs), Conservative),
            PreOcrReason::BoxLowMaxProb
        );
        obs.max_prob = 0.99;
        assert_eq!(
            classify_box_visual_gate(Some(&obs), Conservative),
            PreOcrReason::BoxVisualPassed
        );

        // Conservative：框高占比越界（< 0.15 或 > 0.80）且未达高置信豁免。
        for ratio in [0.149, 0.801] {
            let mut obs = box_passing_visual();
            obs.max_det_confidence = 0.94;
            obs.max_prob = 0.999;
            obs.max_box_height_ratio = ratio;
            assert_eq!(
                classify_box_visual_gate(Some(&obs), Conservative),
                PreOcrReason::BoxHeightRatioOutOfRange,
                "ratio={ratio}"
            );
        }
        for ratio in [0.15, 0.80] {
            let mut obs = box_passing_visual();
            obs.max_det_confidence = 0.94;
            obs.max_prob = 0.999;
            obs.max_box_height_ratio = ratio;
            assert_eq!(
                classify_box_visual_gate(Some(&obs), Conservative),
                PreOcrReason::BoxVisualPassed,
                "ratio={ratio}"
            );
        }

        // Conservative：横向覆盖不足（< 0.10）且未达高置信豁免。
        let mut obs = box_passing_visual();
        obs.max_det_confidence = 0.94;
        obs.max_box_height_ratio = 0.50;
        obs.max_horizontal_coverage = 0.099;
        assert_eq!(
            classify_box_visual_gate(Some(&obs), Conservative),
            PreOcrReason::BoxLowHorizontalCoverage
        );
        obs.max_horizontal_coverage = 0.10;
        assert_eq!(
            classify_box_visual_gate(Some(&obs), Conservative),
            PreOcrReason::BoxVisualPassed
        );

        // Balanced / Strict：低检测置信度（< 0.90）。
        for profile in [Balanced, Strict] {
            let mut obs = box_passing_visual();
            obs.max_det_confidence = 0.899;
            obs.max_prob = 0.9999;
            assert_eq!(
                classify_box_visual_gate(Some(&obs), profile),
                PreOcrReason::BoxLowDetConf,
                "profile={profile:?}"
            );
            obs.max_det_confidence = 0.90;
            obs.max_prob = 0.994;
            assert_eq!(
                classify_box_visual_gate(Some(&obs), profile),
                PreOcrReason::BoxLowMaxProb,
                "profile={profile:?}"
            );
            obs.max_prob = 0.995;
            assert_eq!(
                classify_box_visual_gate(Some(&obs), profile),
                PreOcrReason::BoxVisualPassed,
                "profile={profile:?}"
            );

            // 框高占比越界（< 0.20 或 > 0.75）。
            for ratio in [0.199, 0.751] {
                let mut obs = box_passing_visual();
                obs.max_det_confidence = 0.94;
                obs.max_prob = 0.999;
                obs.max_box_height_ratio = ratio;
                assert_eq!(
                    classify_box_visual_gate(Some(&obs), profile),
                    PreOcrReason::BoxHeightRatioOutOfRange,
                    "profile={profile:?} ratio={ratio}"
                );
            }
            for ratio in [0.20, 0.75] {
                let mut obs = box_passing_visual();
                obs.max_det_confidence = 0.94;
                obs.max_prob = 0.999;
                obs.max_box_height_ratio = ratio;
                assert_eq!(
                    classify_box_visual_gate(Some(&obs), profile),
                    PreOcrReason::BoxVisualPassed,
                    "profile={profile:?} ratio={ratio}"
                );
            }

            // 横向覆盖不足（< 0.12）。
            let mut obs = box_passing_visual();
            obs.max_det_confidence = 0.94;
            obs.max_prob = 0.999;
            obs.max_box_height_ratio = 0.50;
            obs.max_horizontal_coverage = 0.119;
            assert_eq!(
                classify_box_visual_gate(Some(&obs), profile),
                PreOcrReason::BoxLowHorizontalCoverage,
                "profile={profile:?}"
            );
            obs.max_horizontal_coverage = 0.12;
            assert_eq!(
                classify_box_visual_gate(Some(&obs), profile),
                PreOcrReason::BoxVisualPassed,
                "profile={profile:?}"
            );

            // Balanced 对单帧低置信不额外拦截；Strict 才触发 BoxSingleFrameLowConf。
            let mut obs = box_passing_visual();
            obs.valid_det_frames = 1;
            obs.frame_count = 1;
            obs.max_det_confidence = 0.94;
            obs.max_prob = 0.9999;
            let expected = if profile == Strict {
                PreOcrReason::BoxSingleFrameLowConf
            } else {
                PreOcrReason::BoxVisualPassed
            };
            assert_eq!(
                classify_box_visual_gate(Some(&obs), profile),
                expected,
                "profile={profile:?}"
            );
            obs.max_det_confidence = 0.95;
            assert_eq!(
                classify_box_visual_gate(Some(&obs), profile),
                PreOcrReason::BoxVisualPassed,
                "profile={profile:?} high-conf single frame"
            );
        }
    }

    #[test]
    fn summary_tracks_box_visual_counts_without_touching_visual_rescued() {
        let enforce_cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Enforce,
            box_visual_gate: BoxVisualGateProfile::Conservative,
            ..PreOcrFilterConfig::default()
        };
        let mut summary = PreOcrFilterSummary::new(PreOcrFilterMode::Enforce);

        // BoxVisualPassed 只计入 box_visual_passed，不得污染 visual_rescued。
        assert!(summary.record(&evaluate_frame(
            &box_input(Some(box_passing_visual())),
            &enforce_cfg
        )));
        assert_eq!(summary.box_visual_passed, 1);
        assert_eq!(summary.box_visual_unknown, 0);
        assert_eq!(summary.visual_rescued, 0);
        assert_eq!(summary.filtered, 0);
        assert_eq!(summary.would_filter, 0);

        // BoxVisualUnknown 只计入 box_visual_unknown。
        assert!(summary.record(&evaluate_frame(&box_input(None), &enforce_cfg)));
        assert_eq!(summary.box_visual_unknown, 1);
        assert_eq!(summary.visual_rescued, 0);
        assert_eq!(summary.filtered, 0);

        // Box 纯视觉拦截计入 filtered / would_filter。
        let mut low_conf = box_passing_visual();
        low_conf.max_det_confidence = 0.50;
        assert!(summary.record(&evaluate_frame(&box_input(Some(low_conf)), &enforce_cfg)));
        assert_eq!(summary.filtered, 1);
        assert_eq!(summary.would_filter, 1);
        assert_eq!(summary.box_visual_passed, 1);
        assert_eq!(summary.box_visual_unknown, 1);
        assert_eq!(summary.visual_rescued, 0);

        // Observe 下 Box 视觉拟拦截只计入 would_filter。
        let observe_cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Observe,
            box_visual_gate: BoxVisualGateProfile::Conservative,
            ..PreOcrFilterConfig::default()
        };
        let mut observe_summary = PreOcrFilterSummary::new(PreOcrFilterMode::Observe);
        assert!(observe_summary.record(&evaluate_frame(&box_input(Some(low_conf)), &observe_cfg)));
        assert_eq!(observe_summary.filtered, 0);
        assert_eq!(observe_summary.would_filter, 1);
        assert_eq!(observe_summary.visual_rescued, 0);
    }

    #[test]
    fn decision_record_serde_roundtrip_and_mode_strings() {
        let cfg = PreOcrFilterConfig {
            mode: PreOcrFilterMode::Enforce,
            ..PreOcrFilterConfig::default()
        };
        let record = evaluate_frame(&base_input(), &cfg);
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains("\"verdict\":\"filter\""), "{json}");
        assert!(
            json.contains("\"reason\":\"silent_confident_negative\""),
            "{json}"
        );
        assert!(json.contains("\"audio_evidence\":\"silent\""), "{json}");
        assert!(
            json.contains("\"visual_evidence\":\"confident_negative\""),
            "{json}"
        );
        assert!(json.contains("\"region_scope\":\"anchor\""), "{json}");
        assert!(json.contains("\"mode\":\"enforce\""), "{json}");
        let restored: PreOcrDecisionRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, record);

        assert_eq!(AudioEvidence::Speech.as_str(), "speech");
        assert_eq!(AudioEvidence::WeakSpeech.as_str(), "weak_speech");
        assert_eq!(AudioEvidence::Silent.as_str(), "silent");
        assert_eq!(AudioEvidence::Unknown.as_str(), "unknown");
        assert_eq!(VisualEvidence::Strong.as_str(), "strong");
        assert_eq!(VisualEvidence::Ambiguous.as_str(), "ambiguous");
        assert_eq!(
            VisualEvidence::ConfidentNegative.as_str(),
            "confident_negative"
        );
        assert_eq!(VisualEvidence::Unknown.as_str(), "unknown");
        assert_eq!(PreOcrRegionScope::Anchor.as_str(), "anchor");
        assert_eq!(PreOcrRegionScope::Box.as_str(), "box");
        assert_eq!(PreOcrVerdict::Pass.as_str(), "pass");
        assert_eq!(PreOcrVerdict::WouldFilter.as_str(), "would_filter");
        assert_eq!(PreOcrVerdict::Filter.as_str(), "filter");
        assert_eq!(PreOcrReason::ModeOff.as_str(), "mode_off");
        assert_eq!(PreOcrReason::PgsExempt.as_str(), "pgs_exempt");
        assert_eq!(PreOcrReason::BoxRegionExempt.as_str(), "box_region_exempt");
        assert_eq!(PreOcrReason::VadDisabled.as_str(), "vad_disabled");
        assert_eq!(
            PreOcrReason::AudioTimelineUnavailable.as_str(),
            "audio_timeline_unavailable"
        );
        assert_eq!(
            PreOcrReason::LowSpeechCoverage.as_str(),
            "low_speech_coverage"
        );
        assert_eq!(PreOcrReason::AudioSpeech.as_str(), "audio_speech");
        assert_eq!(PreOcrReason::AudioWeakSpeech.as_str(), "audio_weak_speech");
        assert_eq!(PreOcrReason::AudioUnknown.as_str(), "audio_unknown");
        assert_eq!(PreOcrReason::VisualStrong.as_str(), "visual_strong");
        assert_eq!(PreOcrReason::VisualAmbiguous.as_str(), "visual_ambiguous");
        assert_eq!(PreOcrReason::VisualUnknown.as_str(), "visual_unknown");
        assert_eq!(
            PreOcrReason::SilentConfidentNegative.as_str(),
            "silent_confident_negative"
        );
        assert_eq!(PreOcrReason::BoxVisualPassed.as_str(), "box_visual_passed");
        assert_eq!(
            PreOcrReason::BoxVisualUnknown.as_str(),
            "box_visual_unknown"
        );
        assert_eq!(PreOcrReason::BoxLowDetConf.as_str(), "box_low_det_conf");
        assert_eq!(PreOcrReason::BoxLowMaxProb.as_str(), "box_low_max_prob");
        assert_eq!(
            PreOcrReason::BoxHeightRatioOutOfRange.as_str(),
            "box_height_ratio_out_of_range"
        );
        assert_eq!(
            PreOcrReason::BoxLowHorizontalCoverage.as_str(),
            "box_low_horizontal_coverage"
        );
        assert_eq!(
            PreOcrReason::BoxSingleFrameLowConf.as_str(),
            "box_single_frame_low_conf"
        );
    }

    #[test]
    fn effective_weak_speech_threshold_takes_min_of_config_and_vad() {
        let cfg = PreOcrFilterConfig::default();
        assert_eq!(effective_weak_speech_prob_thresh(&cfg, 0.35), 0.10);
        assert_eq!(effective_weak_speech_prob_thresh(&cfg, 0.05), 0.05);
        assert_eq!(effective_weak_speech_prob_thresh(&cfg, 0.0), 0.0);
        let cfg_high = PreOcrFilterConfig {
            weak_speech_prob_thresh: 0.60,
            ..PreOcrFilterConfig::default()
        };
        assert_eq!(effective_weak_speech_prob_thresh(&cfg_high, 0.35), 0.35);
    }
}
