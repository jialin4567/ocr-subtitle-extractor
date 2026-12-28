use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{OcrError, Result};
use crate::types::{
    DedupMode, Encoding, ExportMode, OcrMode, Roi, SubtitleAlignment, SubtitleRegionConfig,
    SubtitleWrap, MAX_ANCHOR_EXPAND_RATIO, MAX_SUBTITLE_REGIONS,
};
use crate::vad::VadConfig;
use crate::vlm::redact_proxy_url;

/// 每个关键帧结束时间的判定模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndTimeMode {
    /// 最后一帧的下一采样帧时间戳（末段按视频总时长截断）
    #[default]
    NextFrame,
    /// 最后一帧自身时间戳
    LastFrame,
}

/// OpenAI 兼容接口配置。
///
/// 支持环境变量回退：`OCR_API_BASE` / `OCR_API_KEY` / `OCR_MODEL`，
/// 其次兼容 `OPENAI_BASE_URL` / `OPENAI_API_KEY`。
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiConfig {
    /// 形如 `https://host/v1`；结束符 `/` 会被规整。
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// 并发数，实战甜点默认 12，允许 1~32（不影响准确率，按服务商配额调节）。
    pub concurrency: u8,
    /// 单请求超时（秒）。
    pub timeout_secs: u64,
    /// 是否优先请求 `response_format: {"type":"json_object"}`（中转不支持时降级）。
    pub json_object: bool,
    /// 关闭模型思考/推理输出。默认开启，服务端拒绝相关字段时自动降级。
    pub disable_thinking: bool,
    /// 直接合并到请求体顶层的额外字段（优先级高于自动注入，且不覆盖 `messages`）。
    pub extra_body: Option<serde_json::Map<String, serde_json::Value>>,
    /// 每分钟最大请求数；`None` 或 `Some(0)` 表示不限速。
    #[serde(default)]
    pub rpm: Option<u32>,
    /// 可选 HTTP/HTTPS/SOCKS5 代理地址；`None` 或空串表示直连。
    #[serde(default)]
    pub proxy_url: Option<String>,
}

impl std::fmt::Debug for ApiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &self.masked_key())
            .field("model", &self.model)
            .field("concurrency", &self.concurrency)
            .field("timeout_secs", &self.timeout_secs)
            .field("json_object", &self.json_object)
            .field("disable_thinking", &self.disable_thinking)
            .field(
                "extra_body_keys",
                &self
                    .extra_body
                    .as_ref()
                    .map(|m| m.keys().cloned().collect::<Vec<_>>())
                    .unwrap_or_default(),
            )
            .field("rpm", &self.rpm)
            .field(
                "proxy_url",
                &self.proxy_url.as_deref().map(redact_proxy_url),
            )
            .finish()
    }
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            concurrency: 12,
            timeout_secs: 120,
            json_object: true,
            disable_thinking: true,
            extra_body: None,
            rpm: None,
            proxy_url: None,
        }
    }
}

impl ApiConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Some(v) = env_nonempty(&["OCR_API_BASE", "OPENAI_BASE_URL"]) {
            cfg.base_url = v;
        }
        if let Some(v) = env_nonempty(&["OCR_API_KEY", "OPENAI_API_KEY"]) {
            cfg.api_key = v;
        }
        if let Some(v) = env_nonempty(&["OCR_MODEL"]) {
            cfg.model = v;
        }
        cfg
    }

    /// 规整 Base URL：
    /// - 去除首尾空白与末尾 `/`；
    /// - 若以 `/chat/completions` 结尾，先去掉该尾段（调用方拼接 `/chat/completions` 后恰好还原完整地址）；
    /// - 仅当路径部分为空（如纯主机 `https://api.openai.com`）时追加 `/v1`，已有路径/版本段时原样保留。
    pub fn normalized_base(&self) -> String {
        let mut base = self.base_url.trim().trim_end_matches('/').to_string();
        if base.is_empty() {
            return base;
        }
        let stripped_completions = if let Some(prefix) = base.strip_suffix("/chat/completions") {
            base = prefix.trim_end_matches('/').to_string();
            true
        } else {
            false
        };
        let has_path = match base.split_once("://") {
            Some((_, rest)) => rest.split(['?', '#']).next().unwrap_or(rest).contains('/'),
            None => base.split(['?', '#']).next().unwrap_or(&base).contains('/'),
        };
        if !stripped_completions && !has_path {
            base.push_str("/v1");
        }
        base
    }

    pub fn chat_completions_url(&self) -> String {
        format!("{}/chat/completions", self.normalized_base())
    }

    pub fn validate(&self) -> Result<()> {
        if self.base_url.trim().is_empty() {
            return Err(OcrError::Config(
                "缺少 API Base URL（--api-base 或 OCR_API_BASE）".into(),
            ));
        }
        let base = self.base_url.trim().to_ascii_lowercase();
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(OcrError::Config(format!(
                "API Base URL 必须以 http(s):// 开头：{}",
                self.base_url
            )));
        }
        if self.api_key.trim().is_empty() {
            return Err(OcrError::Config(
                "缺少 API Key（--api-key 或 OCR_API_KEY）".into(),
            ));
        }
        if self.model.trim().is_empty() {
            return Err(OcrError::Config(
                "缺少模型名（--model 或 OCR_MODEL）".into(),
            ));
        }
        if !(1..=32).contains(&self.concurrency) {
            return Err(OcrError::Config(format!(
                "并发数应在 1~32，实际 {}",
                self.concurrency
            )));
        }
        if !(1..=3600).contains(&self.timeout_secs) {
            return Err(OcrError::Config(format!(
                "请求超时应在 1~3600 秒，实际 {}",
                self.timeout_secs
            )));
        }
        Ok(())
    }

    /// 脱敏展示，安全用于日志/`--help` 回显。
    pub fn masked_key(&self) -> String {
        let k = self.api_key.trim();
        let chars: Vec<char> = k.chars().collect();
        match chars.len() {
            0 => "<未设置>".into(),
            1..=8 => "*".repeat(chars.len()),
            n => {
                let head: String = chars[..4].iter().collect();
                let tail: String = chars[n - 4..].iter().collect();
                format!("{head}***{tail}")
            }
        }
    }
}

fn env_nonempty(keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.trim().is_empty())
}

/// OCR 前静音帧双向过滤模式（显式三态，默认 `Observe`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PreOcrFilterMode {
    /// 完全不执行前置过滤。
    Off,
    /// 默认：照常发送全部帧，仅记录 `would_filter` 诊断，绝不跳过 OCR。
    #[default]
    Observe,
    /// 对满足音频静音 ∧ 视觉可信负证据双负确证的帧实际跳过 VLM OCR。
    Enforce,
}

impl PreOcrFilterMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            PreOcrFilterMode::Off => "off",
            PreOcrFilterMode::Observe => "observe",
            PreOcrFilterMode::Enforce => "enforce",
        }
    }
}

/// 非主字幕 `Box` 区域的纯视觉空帧门控档位（默认 `Off`）。
///
/// - `Off`：完全沿用旧行为，`Box` 区域恒放行（`BoxRegionExempt`）。
/// - `Conservative` / `Balanced` / `Strict`：仅依据本地检测视觉特征裁决 `Box` 帧，
///   与音频 / VAD / 时间线完全解耦。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BoxVisualGateProfile {
    #[default]
    Off,
    Conservative,
    Balanced,
    Strict,
}

impl BoxVisualGateProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            BoxVisualGateProfile::Off => "off",
            BoxVisualGateProfile::Conservative => "conservative",
            BoxVisualGateProfile::Balanced => "balanced",
            BoxVisualGateProfile::Strict => "strict",
        }
    }
}

/// OCR 前静音帧双向过滤配置（挂载在 `RunConfig.pre_ocr_filter`，不修改 `VadConfig`）。
///
/// 旧配置缺失该字段时由 `#[serde(default)]` 回退默认值；既有 `VadConfig` 5 参数
/// 迁移指纹与 `vad_segments.json` 缓存指纹保持零变化。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PreOcrFilterConfig {
    /// 运行模式（默认 `Observe`）。
    pub mode: PreOcrFilterMode,
    /// 弱人声放行概率阈值（默认 `0.10`）。
    pub weak_speech_prob_thresh: f32,
    /// 音频审计窗口前后扩展边距（ms，默认 `150`，最大 `5000`）。
    pub audio_window_margin_ms: u64,
    /// 全片有效语音覆盖率下限（默认 `0.02`），低于该值整区域放行。
    pub min_speech_coverage: f32,
    /// 强文字视觉证据置信度阈值（默认 `0.60`）。
    pub strong_det_conf: f32,
    /// 可信视觉负证据的最高检测置信度上限（默认 `0.42`，必须 ≤ `strong_det_conf`）。
    pub neg_det_conf_max: f32,
    /// 可信视觉负证据的概率图峰值上限（默认 `0.50`）。
    pub neg_max_prob_max: f32,
    /// 可信视觉负证据允许的最大有效检出帧数（默认 `1`）。
    pub max_neg_valid_det_frames: u32,
    /// 可信视觉负证据的横向覆盖占比上限（默认 `0.15`）。
    pub neg_horizontal_coverage_max: f32,
    /// 非主字幕 `Box` 区域纯视觉空帧门控档位（默认 `Off`，保持 100% 旧行为兼容）。
    #[serde(default)]
    pub box_visual_gate: BoxVisualGateProfile,
}

impl Default for PreOcrFilterConfig {
    fn default() -> Self {
        Self {
            mode: PreOcrFilterMode::Observe,
            weak_speech_prob_thresh: 0.10,
            audio_window_margin_ms: 150,
            min_speech_coverage: 0.02,
            strong_det_conf: 0.60,
            neg_det_conf_max: 0.42,
            neg_max_prob_max: 0.50,
            max_neg_valid_det_frames: 1,
            neg_horizontal_coverage_max: 0.15,
            box_visual_gate: BoxVisualGateProfile::Off,
        }
    }
}

fn validate_unit_interval(name: &str, value: f32) -> Result<()> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(OcrError::Config(format!(
            "pre_ocr_filter.{name} 必须是 [0.0, 1.0] 内的有限值，当前为 {value}"
        )));
    }
    Ok(())
}

impl PreOcrFilterConfig {
    /// 校验所有浮点参数为 `[0, 1]` 内有限值、`neg_det_conf_max <= strong_det_conf`
    /// 且 `audio_window_margin_ms <= 5000`。
    pub fn validate(&self) -> Result<()> {
        validate_unit_interval("weak_speech_prob_thresh", self.weak_speech_prob_thresh)?;
        validate_unit_interval("min_speech_coverage", self.min_speech_coverage)?;
        validate_unit_interval("strong_det_conf", self.strong_det_conf)?;
        validate_unit_interval("neg_det_conf_max", self.neg_det_conf_max)?;
        validate_unit_interval("neg_max_prob_max", self.neg_max_prob_max)?;
        validate_unit_interval(
            "neg_horizontal_coverage_max",
            self.neg_horizontal_coverage_max,
        )?;
        if self.neg_det_conf_max > self.strong_det_conf {
            return Err(OcrError::Config(format!(
                "pre_ocr_filter.neg_det_conf_max ({}) 不得大于 strong_det_conf ({})",
                self.neg_det_conf_max, self.strong_det_conf
            )));
        }
        if self.audio_window_margin_ms > 5000 {
            return Err(OcrError::Config(format!(
                "pre_ocr_filter.audio_window_margin_ms 不能超过 5000，当前为 {}",
                self.audio_window_margin_ms
            )));
        }
        Ok(())
    }
}

/// 一次任务的全部解析后配置（CLI 最终产物；阶段 2 由 Tauri command 构造同结构）。
#[derive(Clone, Serialize, Deserialize)]
pub struct RunConfig {
    pub input: Option<PathBuf>,
    pub roi: Option<Roi>,
    /// 主框区字幕位置标签（默认 `An2`，导出时不追加标签）。
    #[serde(default)]
    pub primary_alignment: SubtitleAlignment,
    /// 副框区（双层字幕场景）；`Some` 时在 `task_dir/secondary` 独立跑一套识别。
    #[serde(default)]
    pub secondary_roi: Option<Roi>,
    /// 副框区字幕位置标签（默认 `An8`，位于画面上方）。
    #[serde(default = "default_secondary_alignment")]
    pub secondary_alignment: SubtitleAlignment,
    /// 主框区字幕首尾包装（在 `{\anN}` 注入之前按行套壳）。
    #[serde(default)]
    pub primary_wrap: SubtitleWrap,
    /// 副框区字幕首尾包装。
    #[serde(default)]
    pub secondary_wrap: SubtitleWrap,
    /// 多字幕框（最多 6 个）；为空时自动回退到 `roi` + `secondary_roi`。
    #[serde(default)]
    pub regions: Vec<SubtitleRegionConfig>,
    pub mode: OcrMode,
    /// 仅 `en` 单语模式生效的目标语言（如 `"韩语"` / `"日语"` / `"英语"`）。
    /// `None` 或空串表示“仅外文（自动）”。
    #[serde(default)]
    pub target_language: Option<String>,
    pub fps: f32,
    /// 是否使用文本检测器驱动抽帧去重（默认开启）。
    #[serde(default = "default_true")]
    pub text_det_dedup: bool,
    /// 一级像素差预筛阈值（0 表示关闭预筛，每帧进入二级检测）。
    #[serde(default = "default_pixel_diff_thresh")]
    pub pixel_diff_thresh: u8,
    /// 最短字幕时长（毫秒）。
    #[serde(default = "default_min_duration_ms")]
    pub min_duration_ms: u64,
    /// 关键帧结束时间判定模式。
    #[serde(default)]
    pub end_time_mode: EndTimeMode,
    /// 相邻字幕最小间隔（毫秒）。
    #[serde(default = "default_min_gap_ms")]
    pub min_gap_ms: u64,
    /// 去重检测框横向拓展系数（相对字幕行高）。
    #[serde(default = "default_anchor_expand_x")]
    pub anchor_expand_x: f32,
    /// 去重检测框纵向拓展系数（相对字幕行高）。
    #[serde(default = "default_anchor_expand_y")]
    pub anchor_expand_y: f32,
    pub dedup_mode: DedupMode,
    /// 覆盖去重阈值（None 使用引擎默认：IoU 0.80 / MAD 0.02）。
    pub dedup_iou_threshold: Option<f32>,
    pub dedup_mad_threshold: Option<f32>,
    pub stitch_width: u32,
    pub batch_size: u32,
    pub export: ExportMode,
    pub encoding: Encoding,
    pub output: Option<PathBuf>,
    pub resume_dir: Option<PathBuf>,
    /// 显式任务目录（新跑时使用；默认 `./tasks/<视频名>-<时间戳>`）。
    pub task_dir: Option<PathBuf>,
    pub api: ApiConfig,
    /// 可选 HTTP/HTTPS/SOCKS5 代理地址；`None` 或空串表示直连。
    #[serde(default)]
    pub proxy_url: Option<String>,
    /// 显式指定的 ffmpeg / ffprobe（None 时自动探测）。
    pub ffmpeg_path: Option<PathBuf>,
    pub ffprobe_path: Option<PathBuf>,
    /// 使用内封 PGS 字幕轨直出 OCR（0-based `0:s:<index>`）；设置后跳过视频抽帧与去重。
    pub pgs_subtitle_index: Option<usize>,
    /// 只做参数校验与计划展示，不触碰媒体与网络。
    pub dry_run: bool,
    /// 人声检测（VAD）配置；旧配置缺失该字段时回退默认值（默认开启）。
    #[serde(default)]
    pub vad: VadConfig,
    /// OCR 前静音帧双向过滤配置；旧配置缺失该字段时回退默认值（`Observe`）。
    #[serde(default)]
    pub pre_ocr_filter: PreOcrFilterConfig,
}

impl std::fmt::Debug for RunConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunConfig")
            .field("input", &self.input)
            .field("roi", &self.roi)
            .field("primary_alignment", &self.primary_alignment)
            .field("secondary_roi", &self.secondary_roi)
            .field("secondary_alignment", &self.secondary_alignment)
            .field("primary_wrap", &self.primary_wrap)
            .field("secondary_wrap", &self.secondary_wrap)
            .field("regions", &self.regions)
            .field("mode", &self.mode)
            .field("target_language", &self.target_language)
            .field("fps", &self.fps)
            .field("text_det_dedup", &self.text_det_dedup)
            .field("pixel_diff_thresh", &self.pixel_diff_thresh)
            .field("min_duration_ms", &self.min_duration_ms)
            .field("end_time_mode", &self.end_time_mode)
            .field("min_gap_ms", &self.min_gap_ms)
            .field("anchor_expand_x", &self.anchor_expand_x)
            .field("anchor_expand_y", &self.anchor_expand_y)
            .field("dedup_mode", &self.dedup_mode)
            .field("dedup_iou_threshold", &self.dedup_iou_threshold)
            .field("dedup_mad_threshold", &self.dedup_mad_threshold)
            .field("stitch_width", &self.stitch_width)
            .field("batch_size", &self.batch_size)
            .field("export", &self.export)
            .field("encoding", &self.encoding)
            .field("output", &self.output)
            .field("resume_dir", &self.resume_dir)
            .field("task_dir", &self.task_dir)
            .field("api", &self.api)
            .field(
                "proxy_url",
                &self.proxy_url.as_deref().map(redact_proxy_url),
            )
            .field("ffmpeg_path", &self.ffmpeg_path)
            .field("ffprobe_path", &self.ffprobe_path)
            .field("pgs_subtitle_index", &self.pgs_subtitle_index)
            .field("dry_run", &self.dry_run)
            .field("vad", &self.vad)
            .field("pre_ocr_filter", &self.pre_ocr_filter)
            .finish()
    }
}

fn default_secondary_alignment() -> SubtitleAlignment {
    SubtitleAlignment::An8
}

fn default_true() -> bool {
    true
}

fn default_pixel_diff_thresh() -> u8 {
    25
}

fn default_min_duration_ms() -> u64 {
    100
}

fn default_min_gap_ms() -> u64 {
    1
}

fn default_anchor_expand_x() -> f32 {
    crate::types::DEFAULT_ANCHOR_EXPAND_X as f32
}

fn default_anchor_expand_y() -> f32 {
    crate::types::DEFAULT_ANCHOR_EXPAND_Y as f32
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            input: None,
            roi: None,
            primary_alignment: SubtitleAlignment::An2,
            secondary_roi: None,
            secondary_alignment: SubtitleAlignment::An8,
            primary_wrap: SubtitleWrap::default(),
            secondary_wrap: SubtitleWrap::default(),
            regions: Vec::new(),
            mode: OcrMode::Bilingual,
            target_language: None,
            fps: 2.0,
            text_det_dedup: true,
            pixel_diff_thresh: 25,
            min_duration_ms: 100,
            end_time_mode: EndTimeMode::NextFrame,
            min_gap_ms: 1,
            anchor_expand_x: crate::types::DEFAULT_ANCHOR_EXPAND_X as f32,
            anchor_expand_y: crate::types::DEFAULT_ANCHOR_EXPAND_Y as f32,
            dedup_mode: DedupMode::Iou,
            dedup_iou_threshold: None,
            dedup_mad_threshold: None,
            stitch_width: 1024,
            batch_size: 8,
            export: ExportMode::Bilingual,
            encoding: Encoding::Utf8,
            output: None,
            resume_dir: None,
            task_dir: None,
            api: ApiConfig::default(),
            proxy_url: None,
            ffmpeg_path: None,
            ffprobe_path: None,
            pgs_subtitle_index: None,
            dry_run: false,
            vad: VadConfig::default(),
            pre_ocr_filter: PreOcrFilterConfig::default(),
        }
    }
}

impl RunConfig {
    /// 文档 §5 的取值范围约束。
    pub fn validate(&self) -> Result<()> {
        if let Some(dir) = &self.resume_dir {
            if !dir.is_dir() {
                return Err(OcrError::Config(format!(
                    "断点续跑目录不存在：{}",
                    dir.display()
                )));
            }
        } else {
            match &self.input {
                Some(p) if p.is_file() => {}
                Some(p) => {
                    return Err(OcrError::Config(format!(
                        "输入视频不存在或不是文件：{}",
                        p.display()
                    )))
                }
                None => {
                    return Err(OcrError::Config(
                        "缺少输入视频路径（--resume 时可省略）".into(),
                    ))
                }
            }
            match &self.roi {
                Some(roi) => roi.validate()?,
                // 多区域配置时 ROI 由 regions 提供。
                None if !self.regions.is_empty() => {}
                // PGS 图形字幕直出 OCR 不使用 ROI；其余场景仍强制要求。
                None if self.pgs_subtitle_index.is_some() => {}
                None => {
                    return Err(OcrError::Config(
                        "缺少字幕区域 --roi x,y,w,h（--resume / PGS 直出时可省略）".into(),
                    ))
                }
            }
        }
        if let Some(roi2) = &self.secondary_roi {
            roi2.validate()?;
        }
        if self.regions.len() > MAX_SUBTITLE_REGIONS {
            return Err(OcrError::Config(format!(
                "字幕区域最多 {MAX_SUBTITLE_REGIONS} 个，实际 {} 个",
                self.regions.len()
            )));
        }
        let mut seen_slots = std::collections::HashSet::with_capacity(self.regions.len());
        for (index, region) in self.regions.iter().enumerate() {
            region.roi.validate()?;
            region.validate()?;
            if !(1..=MAX_SUBTITLE_REGIONS).contains(&(region.slot as usize)) {
                return Err(OcrError::Config(format!(
                    "第 {} 个字幕区域 slot 应在 1~{MAX_SUBTITLE_REGIONS}，实际 {}",
                    index + 1,
                    region.slot
                )));
            }
            if !seen_slots.insert(region.slot) {
                return Err(OcrError::Config(format!(
                    "第 {} 个字幕区域 slot={} 重复（每个字幕区域 slot 必须唯一）",
                    index + 1,
                    region.slot
                )));
            }
        }

        if !(1.0..=10.0).contains(&self.fps) {
            return Err(OcrError::Config(format!(
                "--fps 应在 1~10，实际 {}",
                self.fps
            )));
        }
        if self.min_duration_ms > 10_000 {
            return Err(OcrError::Config(format!(
                "最短字幕时长应在 0~10000 ms，实际 {}",
                self.min_duration_ms
            )));
        }
        if self.min_gap_ms > 5_000 {
            return Err(OcrError::Config(format!(
                "相邻字幕最小间隔应在 0~5000 ms，实际 {}",
                self.min_gap_ms
            )));
        }
        let max_expand = MAX_ANCHOR_EXPAND_RATIO as f32;
        if !self.anchor_expand_x.is_finite()
            || !(0.0..=max_expand).contains(&self.anchor_expand_x)
            || !self.anchor_expand_y.is_finite()
            || !(0.0..=max_expand).contains(&self.anchor_expand_y)
        {
            return Err(OcrError::Config(format!(
                "锚点拓展系数应为 [0.0, {max_expand}] 内有限值，实际 x={}, y={}",
                self.anchor_expand_x, self.anchor_expand_y
            )));
        }
        if !(4..=30).contains(&self.batch_size) {
            return Err(OcrError::Config(format!(
                "--batch-size 应在 4~30，实际 {}",
                self.batch_size
            )));
        }
        if let Some(v) = self.dedup_iou_threshold {
            if !(0.5..=0.99).contains(&v) {
                return Err(OcrError::Config(format!(
                    "IoU 阈值应在 0.50~0.99，实际 {v}"
                )));
            }
        }
        if let Some(v) = self.dedup_mad_threshold {
            if !(0.0..=0.1).contains(&v) {
                return Err(OcrError::Config(format!(
                    "MAD 阈值应在 0.000~0.100，实际 {v}"
                )));
            }
        }
        if self.stitch_width < 512 || self.stitch_width > 4096 {
            return Err(OcrError::Config(format!(
                "--stitch-width 应在 512~4096，实际 {}",
                self.stitch_width
            )));
        }
        if !(1..=32).contains(&self.api.concurrency) {
            return Err(OcrError::Config(format!(
                "--concurrency 应在 1~32，实际 {}",
                self.api.concurrency
            )));
        }
        if !self.dry_run {
            // 真正执行时（含续跑）必须校验 API 配置；dry-run / 计划展示不强制。
            self.api.validate()?;
        }
        self.vad.validate()?;
        // 注意：`pre_ocr_filter.weak_speech_prob_thresh` 允许独立于 `vad.threshold` 保持合法，
        // 不在此强制 `weak_speech_prob_thresh <= vad.threshold`。若用户把 `vad.threshold`
        // 调低到 0.05 而未改默认 0.10，直接报错会破坏旧配置；运行期取
        // `effective_weak = weak_speech_prob_thresh.min(vad.threshold)` 兜底。
        self.pre_ocr_filter.validate()?;
        Ok(())
    }

    pub fn output_path(&self) -> Option<PathBuf> {
        if let Some(p) = &self.output {
            return Some(p.clone());
        }
        self.input.as_ref().map(|p| p.with_extension("srt"))
    }

    /// 实际生效的区域列表：
    /// - `regions` 非空时直接使用（最多 6 个）；
    /// - 为空时由旧字段 `roi` + `secondary_roi` 构造 1~2 个，保证既有 CLI / 配置兼容。
    pub fn effective_regions(&self) -> Vec<SubtitleRegionConfig> {
        if !self.regions.is_empty() {
            return self
                .regions
                .iter()
                .take(MAX_SUBTITLE_REGIONS)
                .cloned()
                .collect();
        }
        let mut out = Vec::with_capacity(2);
        if let Some(roi) = self.roi {
            out.push(SubtitleRegionConfig {
                slot: 1,
                roi,
                mode: Some(self.mode),
                alignment: self.primary_alignment,
                wrap: self.primary_wrap.clone(),
                anchor: None,
                style_rule: None,
                role: crate::types::RegionRole::General,
                name: None,
            });
        }
        if let Some(roi) = self.secondary_roi {
            out.push(SubtitleRegionConfig {
                slot: (out.len() + 1) as u8,
                roi,
                mode: Some(self.mode),
                alignment: self.secondary_alignment,
                wrap: self.secondary_wrap.clone(),
                anchor: None,
                style_rule: None,
                role: crate::types::RegionRole::General,
                name: None,
            });
        }
        out
    }

    /// 供 `run --dry-run` 与日志展示的确定性计划文本。
    pub fn plan_text(&self) -> String {
        let input = self
            .input
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<续跑>".into());
        let roi = self
            .roi
            .map(|r| r.to_string())
            .unwrap_or_else(|| "<续跑>".into());
        let output = self
            .output_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<未定>".into());
        let mut s = String::new();
        s.push_str(&format!("输入        : {input}\n"));
        match self.pgs_subtitle_index {
            Some(index) => s.push_str(&format!(
                "字幕来源    : 内封 PGS 字幕轨 #{index}（直出 OCR，免视频抽帧）\n"
            )),
            None => s.push_str(&format!(
                "ROI         : {roi}（位置 {}）\n",
                self.primary_alignment
            )),
        }
        if let Some(roi2) = &self.secondary_roi {
            s.push_str(&format!(
                "副 ROI      : {roi2}（位置 {}，独立子目录 secondary）\n",
                self.secondary_alignment
            ));
        }
        let regions = self.effective_regions();
        if regions.len() > 2 {
            for region in regions.iter().skip(2) {
                s.push_str(&format!(
                    "区域 {}      : {}（位置 {}，独立子目录 region_{}）\n",
                    region.slot, region.roi, region.alignment, region.slot
                ));
            }
        }
        if !self.primary_wrap.is_empty() {
            s.push_str(&format!(
                "主框包装    : {:?} … {:?}\n",
                self.primary_wrap.prefix, self.primary_wrap.suffix
            ));
        }
        if !self.secondary_wrap.is_empty() {
            s.push_str(&format!(
                "副框包装    : {:?} … {:?}\n",
                self.secondary_wrap.prefix, self.secondary_wrap.suffix
            ));
        }
        s.push_str(&format!(
            "识别/导出   : {} / {} / {}\n",
            self.mode, self.export, self.encoding
        ));
        if let Some(lang) = self
            .target_language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && self.mode == OcrMode::En)
        {
            s.push_str(&format!("目标语言    : {lang}（仅 en 单语模式）\n"));
        }
        s.push_str(&format!(
            "抽帧/去重   : fps={} mode={}\n",
            self.fps, self.dedup_mode
        ));
        s.push_str(&format!(
            "拼图/批次   : width={}px batch={} 行\n",
            self.stitch_width, self.batch_size
        ));
        s.push_str(&format!(
            "API         : {} model={} concurrency={} json_object={} rpm={}\n",
            self.api.normalized_base(),
            if self.api.model.is_empty() {
                "<未设置>"
            } else {
                &self.api.model
            },
            self.api.concurrency,
            self.api.json_object,
            self.api
                .rpm
                .filter(|n| *n > 0)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "不限".into())
        ));
        s.push_str(&format!("输出        : {output}\n"));
        let task = self
            .resume_dir
            .clone()
            .or_else(|| self.task_dir.clone())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<自动>".into());
        s.push_str(&format!("任务目录    : {task}"));
        s
    }
}

/// 若 `--resume` 目录里已有 `manifest.json`，沿用其关键参数（CLI 显式值优先由调用方处理）。
pub fn manifest_exists(dir: &Path) -> bool {
    dir.join(crate::MANIFEST_FILE).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masked_key_is_char_safe() {
        let mut api = ApiConfig {
            api_key: "密钥密钥密钥密钥密钥密钥".into(),
            ..Default::default()
        };
        let masked = api.masked_key();
        assert_eq!(masked, "密钥密钥***密钥密钥");
        // Debug 不得泄漏原文
        let dbg = format!("{api:?}");
        assert!(!dbg.contains("密钥密钥密钥密钥密钥密钥"), "{dbg}");
        assert!(dbg.contains("***"), "{dbg}");

        api.api_key = "short".into();
        assert_eq!(api.masked_key(), "*****");
        api.api_key = String::new();
        assert_eq!(api.masked_key(), "<未设置>");
    }

    #[test]
    fn validate_requires_real_http_scheme() {
        let api = ApiConfig {
            base_url: "httpfoo.example.com".into(),
            api_key: "k".into(),
            model: "m".into(),
            ..Default::default()
        };
        assert!(api.validate().is_err());
        let api = ApiConfig {
            base_url: "ftp://example.com".into(),
            ..api
        };
        assert!(api.validate().is_err());
        let api = ApiConfig {
            base_url: "https://example.com/v1".into(),
            ..api
        };
        assert!(api.validate().is_ok());
    }

    #[test]
    fn validate_accepts_widened_concurrency_bounds() {
        let api = ApiConfig {
            base_url: "https://example.com/v1".into(),
            api_key: "k".into(),
            model: "m".into(),
            concurrency: 1,
            ..Default::default()
        };
        assert!(api.validate().is_ok());
        let api = ApiConfig {
            concurrency: 32,
            ..api
        };
        assert!(api.validate().is_ok());
        let api = ApiConfig {
            concurrency: 0,
            ..api
        };
        assert!(api.validate().is_err());
        let api = ApiConfig {
            concurrency: 33,
            ..api
        };
        assert!(api.validate().is_err());
    }

    #[test]
    fn defaults_match_practical_sweet_spot() {
        let cfg = RunConfig::default();
        assert_eq!(cfg.api.concurrency, 12);
        assert_eq!(cfg.batch_size, 8);
        assert_eq!(cfg.stitch_width, 1024);
        // 新默认值仍在文档约束内。
        let mut cfg = cfg;
        cfg.api.base_url = "https://example.com/v1".into();
        cfg.api.api_key = "k".into();
        cfg.api.model = "m".into();
        cfg.input = Some(PathBuf::from("/tmp/nonexistent.mp4"));
        // 校验会检查输入文件是否存在，这里只校验参数区间本身。
        assert!((1..=32).contains(&cfg.api.concurrency));
        assert!((4..=30).contains(&cfg.batch_size));
        assert!((512..=4096).contains(&cfg.stitch_width));
    }

    #[test]
    fn target_language_is_optional_for_legacy_config_json() {
        let cfg = RunConfig::default();
        assert!(cfg.target_language.is_none());

        let mut value = serde_json::to_value(&cfg).unwrap();
        let object = value.as_object_mut().unwrap();
        // 模拟升级前写下的 RunConfig：没有 target_language 字段。
        object.remove("target_language");
        let restored: RunConfig = serde_json::from_value(value).unwrap();
        assert!(restored.target_language.is_none());

        let cfg = RunConfig {
            target_language: Some("韩语".into()),
            ..RunConfig::default()
        };
        let roundtrip: RunConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(roundtrip.target_language.as_deref(), Some("韩语"));
    }

    #[test]
    fn debug_redacts_proxy_credentials() {
        for proxy in [
            "http://alice:supersecret@127.0.0.1:7890",
            "socks4://alice:supersecret@127.0.0.1:1080",
            "http://alice:supersecret@127.0.0.1:badport",
        ] {
            let api = ApiConfig {
                proxy_url: Some(proxy.into()),
                ..Default::default()
            };
            let api_debug = format!("{api:?}");
            assert!(!api_debug.contains("alice"), "{api_debug}");
            assert!(!api_debug.contains("supersecret"), "{api_debug}");
            assert!(api_debug.contains("***@127.0.0.1"), "{api_debug}");

            let run = RunConfig {
                api: ApiConfig::default(),
                proxy_url: Some(proxy.into()),
                ..Default::default()
            };
            let run_debug = format!("{run:?}");
            assert!(!run_debug.contains("alice"), "{run_debug}");
            assert!(!run_debug.contains("supersecret"), "{run_debug}");
            assert!(run_debug.contains("***@127.0.0.1"), "{run_debug}");
        }
    }

    #[test]
    fn wrap_defaults_for_legacy_config_json() {
        let cfg = RunConfig::default();
        assert!(cfg.primary_wrap.is_empty());
        assert!(cfg.secondary_wrap.is_empty());

        // 模拟升级前写下的 RunConfig：没有 primary_wrap / secondary_wrap。
        let mut value = serde_json::to_value(&cfg).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("primary_wrap");
        object.remove("secondary_wrap");
        let restored: RunConfig = serde_json::from_value(value).unwrap();
        assert!(restored.primary_wrap.is_empty());
        assert!(restored.secondary_wrap.is_empty());
    }

    #[test]
    fn normalized_base_preserves_non_v1_paths_and_strips_chat_completions() {
        let cases = [
            ("", "", "/chat/completions"),
            (
                "https://api.openai.com",
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/chat/completions",
            ),
            (
                "https://api.openai.com/",
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/chat/completions",
            ),
            (
                "http://127.0.0.1:8080",
                "http://127.0.0.1:8080/v1",
                "http://127.0.0.1:8080/v1/chat/completions",
            ),
            (
                "https://api.openai.com/v1/",
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/chat/completions",
            ),
            (
                "https://open.bigmodel.cn/api/paas/v4",
                "https://open.bigmodel.cn/api/paas/v4",
                "https://open.bigmodel.cn/api/paas/v4/chat/completions",
            ),
            (
                "https://ark.cn-beijing.volces.com/api/v3/",
                "https://ark.cn-beijing.volces.com/api/v3",
                "https://ark.cn-beijing.volces.com/api/v3/chat/completions",
            ),
            (
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
            ),
            (
                "https://api.openai.com/v1/chat/completions",
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/chat/completions",
            ),
            (
                "https://open.bigmodel.cn/api/paas/v4/chat/completions/",
                "https://open.bigmodel.cn/api/paas/v4",
                "https://open.bigmodel.cn/api/paas/v4/chat/completions",
            ),
            (
                "https://custom.example.com/chat/completions",
                "https://custom.example.com",
                "https://custom.example.com/chat/completions",
            ),
        ];
        for (raw, expected_base, expected_url) in cases {
            let api = ApiConfig {
                base_url: raw.into(),
                ..Default::default()
            };
            assert_eq!(api.normalized_base(), expected_base, "raw={raw}");
            assert_eq!(api.chat_completions_url(), expected_url, "raw={raw}");
        }
    }

    #[test]
    fn validate_checks_timeout_secs_bounds() {
        let mut api = ApiConfig {
            base_url: "https://example.com/v1".into(),
            api_key: "k".into(),
            model: "m".into(),
            ..Default::default()
        };
        for valid in [1, 5, 120, 3600] {
            api.timeout_secs = valid;
            assert!(api.validate().is_ok(), "timeout_secs={valid}");
        }
        for invalid in [0, 3601] {
            api.timeout_secs = invalid;
            assert!(api.validate().is_err(), "timeout_secs={invalid}");
        }
    }

    #[test]
    fn validate_rejects_zero_and_duplicate_region_slots() {
        let dir = std::env::temp_dir();
        let roi = Roi::new(0.1, 0.8, 0.8, 0.1);
        let base_cfg = || RunConfig {
            resume_dir: Some(dir.clone()),
            api: ApiConfig {
                base_url: "https://example.com/v1".into(),
                api_key: "k".into(),
                model: "m".into(),
                ..Default::default()
            },
            ..Default::default()
        };

        let mut zero_slot = base_cfg();
        zero_slot.regions = vec![SubtitleRegionConfig::new(0, roi, SubtitleAlignment::An2)];
        let err = zero_slot.validate().unwrap_err().to_string();
        assert!(err.contains("slot"), "{err}");

        let mut dup_slot = base_cfg();
        dup_slot.regions = vec![
            SubtitleRegionConfig::new(1, roi, SubtitleAlignment::An2),
            SubtitleRegionConfig::new(1, roi, SubtitleAlignment::An8),
        ];
        let err = dup_slot.validate().unwrap_err().to_string();
        assert!(err.contains("重复"), "{err}");

        let mut valid_slots = base_cfg();
        valid_slots.regions = vec![
            SubtitleRegionConfig::new(1, roi, SubtitleAlignment::An2),
            SubtitleRegionConfig::new(2, roi, SubtitleAlignment::An8),
        ];
        assert!(valid_slots.validate().is_ok());
    }

    #[test]
    fn validate_requires_api_when_resuming_unless_dry_run() {
        let dir = std::env::temp_dir();
        let mut cfg = RunConfig {
            resume_dir: Some(dir),
            ..Default::default()
        };
        assert!(
            cfg.validate().is_err(),
            "续跑非 dry-run 时必须校验 API 配置"
        );
        cfg.dry_run = true;
        assert!(
            cfg.validate().is_ok(),
            "dry-run 计划展示不应强制要求 API 配置"
        );
    }

    #[test]
    fn legacy_config_json_defaults_vad_and_validate_rejects_invalid_vad() {
        let cfg = RunConfig::default();
        assert_eq!(cfg.vad, VadConfig::default());
        assert!(cfg.vad.enabled);
        assert_eq!(cfg.vad.threshold, 0.35);
        assert_eq!(cfg.vad.hysteresis, 0.12);
        assert_eq!(cfg.vad.min_speech_ms, 64);
        assert_eq!(cfg.vad.min_silence_ms, 100);
        assert_eq!(cfg.vad.pad_ms, 100);

        let mut value = serde_json::to_value(&cfg).unwrap();
        value.as_object_mut().unwrap().remove("vad");
        let restored: RunConfig = serde_json::from_value(value).unwrap();
        assert_eq!(restored.vad, VadConfig::default());
        assert!(restored.vad.enabled);

        // 显式关闭 VAD 的旧配置必须继续尊重 enabled=false，其余字段回退调优默认值。
        let mut value = serde_json::to_value(&cfg).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("vad".into(), serde_json::json!({ "enabled": false }));
        let restored: RunConfig = serde_json::from_value(value).unwrap();
        assert!(!restored.vad.enabled);
        assert_eq!(
            restored.vad,
            VadConfig {
                enabled: false,
                ..VadConfig::default()
            }
        );

        let mut cfg = RunConfig {
            resume_dir: Some(std::env::temp_dir()),
            api: ApiConfig {
                base_url: "https://example.com/v1".into(),
                api_key: "k".into(),
                model: "m".into(),
                ..Default::default()
            },
            vad: VadConfig {
                enabled: true,
                threshold: 0.01,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            cfg.validate().is_err(),
            "非法 vad.threshold=0.01 必须被 Config::validate 拦截"
        );
        cfg.vad.threshold = 0.5;
        assert!(cfg.validate().is_ok());

        // 即使 vad.enabled=false，显式非法 vad 参数仍必须被 validate 拦截。
        cfg.vad.enabled = false;
        cfg.vad.threshold = 0.01;
        assert!(
            cfg.validate().is_err(),
            "vad.enabled=false 时显式非法 vad.threshold=0.01 仍应返回 Err"
        );
    }

    fn valid_resume_cfg() -> RunConfig {
        RunConfig {
            resume_dir: Some(std::env::temp_dir()),
            api: ApiConfig {
                base_url: "https://example.com/v1".into(),
                api_key: "k".into(),
                model: "m".into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn phase3_defaults_and_legacy_json_compat() {
        let cfg = RunConfig::default();
        assert_eq!(cfg.pixel_diff_thresh, 25);
        assert_eq!(cfg.min_duration_ms, 100);
        assert_eq!(cfg.end_time_mode, EndTimeMode::NextFrame);
        assert_eq!(cfg.min_gap_ms, 1);
        assert_eq!(cfg.anchor_expand_x, 0.10_f32);
        assert_eq!(cfg.anchor_expand_y, 0.0_f32);

        let mut value = serde_json::to_value(&cfg).unwrap();
        let object = value.as_object_mut().unwrap();
        for key in [
            "pixel_diff_thresh",
            "min_duration_ms",
            "end_time_mode",
            "min_gap_ms",
            "anchor_expand_x",
            "anchor_expand_y",
        ] {
            object.remove(key);
        }
        let restored: RunConfig = serde_json::from_value(value).unwrap();
        assert_eq!(restored.pixel_diff_thresh, 25);
        assert_eq!(restored.min_duration_ms, 100);
        assert_eq!(restored.end_time_mode, EndTimeMode::NextFrame);
        assert_eq!(restored.min_gap_ms, 1);
        assert_eq!(restored.anchor_expand_x, 0.10_f32);
        assert_eq!(restored.anchor_expand_y, 0.0_f32);
    }

    #[test]
    fn end_time_mode_serde_roundtrip() {
        assert_eq!(
            serde_json::to_string(&EndTimeMode::NextFrame).unwrap(),
            "\"next_frame\""
        );
        assert_eq!(
            serde_json::to_string(&EndTimeMode::LastFrame).unwrap(),
            "\"last_frame\""
        );
        assert_eq!(
            serde_json::from_str::<EndTimeMode>("\"next_frame\"").unwrap(),
            EndTimeMode::NextFrame
        );
        assert_eq!(
            serde_json::from_str::<EndTimeMode>("\"last_frame\"").unwrap(),
            EndTimeMode::LastFrame
        );
        assert_eq!(EndTimeMode::default(), EndTimeMode::NextFrame);
    }

    #[test]
    fn validate_accepts_extended_fps_range() {
        let mut cfg = valid_resume_cfg();
        for valid in [1.0_f32, 2.0, 5.0, 6.0, 10.0] {
            cfg.fps = valid;
            assert!(cfg.validate().is_ok(), "fps={valid} 应合法");
        }
        for invalid in [0.99_f32, 10.5, f32::NAN] {
            cfg.fps = invalid;
            assert!(cfg.validate().is_err(), "fps={invalid} 应非法");
        }
    }

    #[test]
    fn validate_checks_phase3_timeline_and_expand_bounds() {
        let mut cfg = valid_resume_cfg();
        cfg.min_duration_ms = 10_000;
        cfg.min_gap_ms = 5_000;
        cfg.anchor_expand_x = MAX_ANCHOR_EXPAND_RATIO as f32;
        cfg.anchor_expand_y = 0.0;
        assert!(cfg.validate().is_ok());

        cfg.min_duration_ms = 10_001;
        assert!(cfg.validate().is_err());
        cfg.min_duration_ms = 100;
        cfg.min_gap_ms = 5_001;
        assert!(cfg.validate().is_err());
        cfg.min_gap_ms = 1;

        for bad in [-0.01_f32, 5.01, f32::INFINITY, f32::NAN] {
            cfg.anchor_expand_x = bad;
            cfg.anchor_expand_y = 0.0;
            assert!(cfg.validate().is_err(), "anchor_expand_x={bad} 应非法");
            cfg.anchor_expand_x = 0.0;
            cfg.anchor_expand_y = bad;
            assert!(cfg.validate().is_err(), "anchor_expand_y={bad} 应非法");
        }
    }

    #[test]
    fn validate_checks_region_anchor_config() {
        let mut cfg = valid_resume_cfg();
        let roi = Roi::new(0.1, 0.8, 0.8, 0.1);
        let mut region = SubtitleRegionConfig::new(1, roi, SubtitleAlignment::An2);
        region.anchor = Some(crate::types::SubtitleAnchorLine::default());
        cfg.regions = vec![region];
        assert!(cfg.validate().is_ok());

        let bad_anchor = crate::types::SubtitleAnchorLine {
            id: 0,
            ..Default::default()
        };
        cfg.regions[0].anchor = Some(bad_anchor);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn pre_ocr_filter_defaults_serde_and_legacy_json_compat() {
        let cfg = RunConfig::default();
        let filter = &cfg.pre_ocr_filter;
        assert_eq!(filter.mode, PreOcrFilterMode::Observe);
        assert_eq!(filter.weak_speech_prob_thresh, 0.10);
        assert_eq!(filter.audio_window_margin_ms, 150);
        assert_eq!(filter.min_speech_coverage, 0.02);
        assert_eq!(filter.strong_det_conf, 0.60);
        assert_eq!(filter.neg_det_conf_max, 0.42);
        assert_eq!(filter.neg_max_prob_max, 0.50);
        assert_eq!(filter.max_neg_valid_det_frames, 1);
        assert_eq!(filter.neg_horizontal_coverage_max, 0.15);
        assert_eq!(filter.box_visual_gate, BoxVisualGateProfile::Off);

        assert_eq!(PreOcrFilterMode::Off.as_str(), "off");
        assert_eq!(PreOcrFilterMode::Observe.as_str(), "observe");
        assert_eq!(PreOcrFilterMode::Enforce.as_str(), "enforce");
        assert_eq!(PreOcrFilterMode::default(), PreOcrFilterMode::Observe);
        for (mode, json) in [
            (PreOcrFilterMode::Off, "\"off\""),
            (PreOcrFilterMode::Observe, "\"observe\""),
            (PreOcrFilterMode::Enforce, "\"enforce\""),
        ] {
            assert_eq!(serde_json::to_string(&mode).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<PreOcrFilterMode>(json).unwrap(),
                mode
            );
        }

        // 模拟升级前写下的 RunConfig：没有 pre_ocr_filter 字段。
        let mut value = serde_json::to_value(&cfg).unwrap();
        value.as_object_mut().unwrap().remove("pre_ocr_filter");
        let restored: RunConfig = serde_json::from_value(value).unwrap();
        assert_eq!(restored.pre_ocr_filter, PreOcrFilterConfig::default());

        // 部分字段缺失时其余字段仍回退默认值。
        let mut value = serde_json::to_value(&cfg).unwrap();
        value.as_object_mut().unwrap().insert(
            "pre_ocr_filter".into(),
            serde_json::json!({ "mode": "enforce" }),
        );
        let restored: RunConfig = serde_json::from_value(value).unwrap();
        assert_eq!(restored.pre_ocr_filter.mode, PreOcrFilterMode::Enforce);
        assert_eq!(restored.pre_ocr_filter.strong_det_conf, 0.60);

        let debug = format!("{:?}", cfg);
        assert!(debug.contains("pre_ocr_filter"), "{debug}");
    }

    #[test]
    fn box_visual_gate_serde_roundtrip_and_missing_defaults_off() {
        assert_eq!(BoxVisualGateProfile::default(), BoxVisualGateProfile::Off);
        assert_eq!(BoxVisualGateProfile::Off.as_str(), "off");
        assert_eq!(BoxVisualGateProfile::Conservative.as_str(), "conservative");
        assert_eq!(BoxVisualGateProfile::Balanced.as_str(), "balanced");
        assert_eq!(BoxVisualGateProfile::Strict.as_str(), "strict");
        for (profile, json) in [
            (BoxVisualGateProfile::Off, "\"off\""),
            (BoxVisualGateProfile::Conservative, "\"conservative\""),
            (BoxVisualGateProfile::Balanced, "\"balanced\""),
            (BoxVisualGateProfile::Strict, "\"strict\""),
        ] {
            assert_eq!(serde_json::to_string(&profile).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<BoxVisualGateProfile>(json).unwrap(),
                profile
            );
        }

        let mut filter = PreOcrFilterConfig {
            box_visual_gate: BoxVisualGateProfile::Balanced,
            ..PreOcrFilterConfig::default()
        };
        let json = serde_json::to_string(&filter).unwrap();
        let restored: PreOcrFilterConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, filter);

        // 旧配置缺少 `box_visual_gate` 字段时必须回退为 Off。
        filter = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(filter.box_visual_gate, BoxVisualGateProfile::Off);
        let legacy = serde_json::json!({ "mode": "enforce", "strong_det_conf": 0.6 });
        let restored: PreOcrFilterConfig = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.box_visual_gate, BoxVisualGateProfile::Off);
        assert_eq!(restored.mode, PreOcrFilterMode::Enforce);
    }

    #[test]
    fn validate_pre_ocr_filter_bounds_and_legacy_vad_compat() {
        let mut cfg = valid_resume_cfg();
        assert!(cfg.validate().is_ok());

        // 边界值合法：0、1、margin=5000、neg_det_conf_max == strong_det_conf。
        cfg.pre_ocr_filter = PreOcrFilterConfig {
            weak_speech_prob_thresh: 0.0,
            audio_window_margin_ms: 5000,
            min_speech_coverage: 0.0,
            strong_det_conf: 0.0,
            neg_det_conf_max: 0.0,
            neg_max_prob_max: 1.0,
            max_neg_valid_det_frames: 0,
            neg_horizontal_coverage_max: 1.0,
            ..PreOcrFilterConfig::default()
        };
        assert!(cfg.validate().is_ok());

        cfg.pre_ocr_filter = PreOcrFilterConfig {
            weak_speech_prob_thresh: 1.0,
            min_speech_coverage: 1.0,
            strong_det_conf: 1.0,
            neg_det_conf_max: 1.0,
            ..PreOcrFilterConfig::default()
        };
        assert!(cfg.validate().is_ok());

        // 每个浮点字段越界或非有限都必须被拦截。
        type FieldSetter = (&'static str, fn(&mut PreOcrFilterConfig, f32));
        let float_fields: [FieldSetter; 6] = [
            ("weak", |c, v| c.weak_speech_prob_thresh = v),
            ("coverage", |c, v| c.min_speech_coverage = v),
            ("strong", |c, v| c.strong_det_conf = v),
            ("neg_det", |c, v| c.neg_det_conf_max = v),
            ("neg_prob", |c, v| c.neg_max_prob_max = v),
            ("horiz", |c, v| c.neg_horizontal_coverage_max = v),
        ];
        for (name, set) in float_fields {
            for bad in [-0.01_f32, 1.01, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut filter = PreOcrFilterConfig::default();
                set(&mut filter, bad);
                cfg.pre_ocr_filter = filter;
                assert!(cfg.validate().is_err(), "{name}={bad} 应非法");
            }
        }

        // neg_det_conf_max > strong_det_conf 非法。
        cfg.pre_ocr_filter = PreOcrFilterConfig {
            strong_det_conf: 0.40,
            neg_det_conf_max: 0.41,
            ..PreOcrFilterConfig::default()
        };
        assert!(cfg.validate().is_err());
        cfg.pre_ocr_filter = PreOcrFilterConfig {
            strong_det_conf: 0.40,
            neg_det_conf_max: 0.40,
            ..PreOcrFilterConfig::default()
        };
        assert!(cfg.validate().is_ok());

        // audio_window_margin_ms > 5000 非法。
        cfg.pre_ocr_filter = PreOcrFilterConfig {
            audio_window_margin_ms: 5001,
            ..PreOcrFilterConfig::default()
        };
        assert!(cfg.validate().is_err());

        // 旧配置兼容：vad.threshold=0.05 而 weak_speech_prob_thresh 保持默认 0.10 必须合法，
        // 运行期通过 effective_weak = min(0.10, 0.05) 兜底。
        cfg.pre_ocr_filter = PreOcrFilterConfig::default();
        cfg.vad.threshold = 0.05;
        assert!(cfg.validate().is_ok());
    }
}
