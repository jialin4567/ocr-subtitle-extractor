//! IPC 数据契约。所有结构体字段与前端 `src/ipc/types.ts` 一一对应。
//!
//! 错误与日志中不得出现 `api_key` 明文：`ApiSettings` 手写 `Debug` 做脱敏。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use ocr_core::config::{ApiConfig, EndTimeMode, PreOcrFilterConfig};
use ocr_core::error::OcrError;
use ocr_core::ffmpeg::SubtitleStreamInfo;
use ocr_core::types::{
    normalize_region_name, normalize_style_rule, DedupMode, Encoding, ExportMode, OcrMode,
    RegionRole, Roi, StyleRuleIntent, SubtitleAlignment, SubtitleAnchorLine, SubtitleRegionConfig,
    SubtitleWrap, VideoMeta, DEFAULT_ANCHOR_EXPAND_X, DEFAULT_ANCHOR_EXPAND_Y,
    MAX_ANCHOR_EXPAND_RATIO, MAX_REGION_NAME_CHARS, MAX_SUBTITLE_REGIONS,
};
use ocr_core::vad::VadConfig;
use serde::{Deserialize, Serialize};

use crate::mcp::McpAccessMode;

pub const BUILTIN_SAMPLE_JPEG: &[u8] = include_bytes!("../../assets/sample.jpg");

// ---------------------------------------------------------------------------
// 错误
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl IpcError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn not_tauri() -> Self {
        Self::new("not_tauri", "当前不在 Tauri 运行时中")
            .with_hint("请通过 `npm run tauri dev` 启动桌面端")
    }
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for IpcError {}

impl From<OcrError> for IpcError {
    fn from(err: OcrError) -> Self {
        let code = match &err {
            OcrError::Config(_) => "config",
            OcrError::MissingDependency(msg)
                if msg.to_ascii_lowercase().contains("ffmpeg")
                    || msg.to_ascii_lowercase().contains("ffprobe") =>
            {
                "ffmpeg_missing"
            }
            OcrError::MissingDependency(_) => "dependency_missing",
            OcrError::Media(_) => "media",
            OcrError::Api(_) => "api",
            OcrError::Parse(_) => "parse",
            OcrError::Store(_) => "store",
            OcrError::Io(_) => "io",
            OcrError::NotImplemented(_) => "not_implemented",
            OcrError::Cancelled => "cancelled",
        };
        let hint = match &err {
            OcrError::MissingDependency(_) => {
                Some("请安装 ffmpeg/ffprobe，或在设置中手动指定可执行文件路径".into())
            }
            OcrError::Api(_) => Some("检查 Base URL、API Key、模型名与网络连通性".into()),
            OcrError::Store(_) => Some("可在任务列表中移除该任务后重新开始".into()),
            _ => None,
        };
        Self {
            code: code.into(),
            message: err.to_string(),
            hint,
        }
    }
}

impl From<std::io::Error> for IpcError {
    fn from(err: std::io::Error) -> Self {
        Self::new("io", err.to_string())
    }
}

pub type IpcResult<T> = Result<T, IpcError>;

// ---------------------------------------------------------------------------
// 媒体 / 预览
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoMetaDto {
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    pub fps: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pix_fmt: Option<String>,
    /// 容器格式（ffprobe `format.format_name`）；旧后端缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// 主音轨编码（ffprobe 默认音轨优先）；旧后端缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    /// 内封字幕流列表（含文本软字幕与 PGS 图形字幕）。
    #[serde(default)]
    pub subtitle_streams: Vec<SubtitleStreamInfo>,
}

impl From<VideoMeta> for VideoMetaDto {
    fn from(meta: VideoMeta) -> Self {
        Self {
            path: meta.path.display().to_string(),
            width: meta.width,
            height: meta.height,
            duration_ms: meta.duration_ms,
            fps: meta.fps,
            bit_depth: meta.bit_depth,
            codec: meta.codec,
            pix_fmt: meta.pix_fmt,
            container: meta.container,
            audio_codec: meta.audio_codec,
            subtitle_streams: meta.subtitle_streams,
        }
    }
}

impl VideoMetaDto {
    pub fn to_meta(&self) -> VideoMeta {
        VideoMeta {
            path: PathBuf::from(&self.path),
            width: self.width,
            height: self.height,
            duration_ms: self.duration_ms,
            fps: self.fps,
            bit_depth: self.bit_depth,
            codec: self.codec.clone(),
            pix_fmt: self.pix_fmt.clone(),
            container: self.container.clone(),
            audio_codec: self.audio_codec.clone(),
            subtitle_streams: self.subtitle_streams.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoiDto {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl From<Roi> for RoiDto {
    fn from(r: Roi) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}

impl RoiDto {
    pub fn to_roi(&self) -> Roi {
        Roi::new(self.x, self.y, self.w, self.h)
    }

    /// 校验 ROI 相对比例合法性（0~1、非零面积且不越界）。
    pub fn validate(&self) -> IpcResult<()> {
        self.to_roi().validate().map_err(IpcError::from)
    }
}

fn validate_optional_roi(roi: Option<&RoiDto>, label: &str) -> IpcResult<()> {
    if let Some(roi) = roi {
        roi.validate().map_err(|err| IpcError {
            message: format!("{label}：{}", err.message),
            ..err
        })?;
    }
    Ok(())
}

fn default_region_slot() -> u8 {
    1
}

fn default_region_language() -> String {
    "auto".into()
}

/// 多字幕框配置（与前端 `SubtitleRegion` 字段保持 camelCase 一致）。
///
/// 旧前端不传 `regions` 时缺省为空，core 会回退到 `roi` / `secondary_roi`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleRegionDto {
    /// 前端 React key / 选中标识；旧请求缺省为空串。
    #[serde(default)]
    pub id: String,
    /// 1-based 槽位序号（1~6），决定颜色与「框N」名称。
    #[serde(default = "default_region_slot")]
    pub slot: u8,
    pub roi: RoiDto,
    /// 框体语言：`auto` / `zh` / `zh-tw` / `en` / `ja` / `ko`。
    #[serde(default = "default_region_language")]
    pub language: String,
    /// 自动框选检测到的语言；仅作展示记录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_language: Option<String>,
    #[serde(default)]
    pub alignment: SubtitleAlignment,
    #[serde(default)]
    pub wrap: SubtitleWrap,
    /// 来源：`manual` / `auto` / `preset` / `legacy`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// 可选工字字幕锚点行；旧请求缺省为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<RegionAnchorLineDto>,
    /// 区域级视觉样式筛选规则；旧请求缺省为空（不做样式筛选）。
    #[serde(default, alias = "style_rule", skip_serializing_if = "Option::is_none")]
    pub style_rule: Option<String>,
    /// 区域语义角色；旧请求缺省为 `General`。
    #[serde(default, skip_serializing_if = "RegionRole::is_general")]
    pub role: RegionRole,
    /// 区域自定义显示名称；旧请求缺省为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl SubtitleRegionDto {
    /// 转为 core 区域配置（使用 core 默认锚点拓展系数）；字幕语言由任务级
    /// `mode` 承担，区域不覆写 `mode`。非法锚点返回配置错误。
    pub fn to_config(&self) -> IpcResult<SubtitleRegionConfig> {
        self.to_config_with_expand(DEFAULT_ANCHOR_EXPAND_X, DEFAULT_ANCHOR_EXPAND_Y)
            .map_err(IpcError::from)
    }

    /// 转为 core 区域配置，按全局拓展系数填充锚点缺省轴；
    /// 锚点显式配置的拓展系数（含显式默认值）保持不变，且始终做合法性校验。
    pub fn to_config_with_expand(
        &self,
        default_expand_x: f64,
        default_expand_y: f64,
    ) -> Result<SubtitleRegionConfig, OcrError> {
        let anchor = match &self.anchor {
            Some(dto) => Some(dto.to_anchor_line_with_expand(default_expand_x, default_expand_y)?),
            None => None,
        };
        let style_rule =
            normalize_style_rule(self.style_rule.as_deref()).map_err(OcrError::Config)?;
        let name = normalize_region_name(self.name.as_deref());
        if let Some(name) = name.as_deref() {
            let count = name.chars().count();
            if count > MAX_REGION_NAME_CHARS {
                return Err(OcrError::Config(format!(
                    "区域名称过长：{count} 个 Unicode 字符，上限为 {MAX_REGION_NAME_CHARS}"
                )));
            }
        }
        Ok(SubtitleRegionConfig {
            slot: self.slot,
            roi: self.roi.to_roi(),
            mode: None,
            alignment: self.alignment,
            wrap: self.wrap.clone(),
            anchor,
            style_rule,
            role: self.role,
            name,
        })
    }

    /// 校验区域 ROI、槽位、可选锚点与样式规则。
    pub fn validate(&self) -> IpcResult<()> {
        self.roi.validate()?;
        if !(1..=MAX_SUBTITLE_REGIONS as u8).contains(&self.slot) {
            return Err(IpcError::new(
                "config",
                format!(
                    "字幕区域 slot 应在 1~{MAX_SUBTITLE_REGIONS}，实际 {}",
                    self.slot
                ),
            ));
        }
        normalize_style_rule(self.style_rule.as_deref())
            .map_err(|err| IpcError::new("config", format!("字幕区域 styleRule 不合法：{err}")))?;
        self.to_config()?;
        Ok(())
    }

    pub fn from_config(config: &SubtitleRegionConfig) -> Self {
        // 旧清单可能持久化了未经 `normalize_style_rule` 的规则文本（尾随空白/CRLF）；
        // 读取时统一归一化。非法规则保留原值，交由后续 validate/to_config 显式拒绝，
        // 避免在清单读取阶段把非法值静默降级为“无规则”。
        let style_rule = match normalize_style_rule(config.style_rule.as_deref()) {
            Ok(normalized) => normalized,
            Err(_) => config.style_rule.clone(),
        };
        Self {
            id: format!("region-{}", config.slot),
            slot: config.slot,
            roi: RoiDto::from(config.roi),
            language: default_region_language(),
            detected_language: None,
            alignment: config.alignment,
            wrap: config.wrap.clone(),
            origin: None,
            anchor: config.anchor.clone().map(RegionAnchorLineDto::from),
            style_rule,
            role: config.role,
            name: normalize_region_name(config.name.as_deref()),
        }
    }
}

/// 校验顶层旧单框 `style_rule` 与显式 `regions` 的互斥关系、可应用的主 ROI，
/// 以及 PGS 任务不支持视觉样式筛选规则的统一约束，返回归一化结果。
fn validate_top_level_style_rule(
    style_rule: Option<&str>,
    roi: Option<&RoiDto>,
    regions: &[SubtitleRegionDto],
    pgs_subtitle_index: Option<usize>,
) -> IpcResult<Option<String>> {
    let normalized = normalize_style_rule(style_rule)
        .map_err(|err| IpcError::new("config", format!("顶层 style_rule 不合法：{err}")))?;
    if !regions.is_empty() && normalized.is_some() {
        return Err(IpcError::new(
            "config",
            "已提供 regions 时不得同时设置顶层 style_rule（请写入对应字幕区域）",
        ));
    }
    if normalized.is_some() && roi.is_none() {
        return Err(IpcError::new(
            "config",
            "顶层 style_rule 需要配合 roi（主字幕区域）使用，缺少可应用的旧主 ROI",
        ));
    }
    if normalized.is_some() && pgs_subtitle_index.is_some() {
        return Err(IpcError::new(
            "config",
            "PGS 任务不支持顶层 style_rule 视觉样式筛选规则",
        ));
    }
    Ok(normalized)
}

fn validate_subtitle_regions(regions: &[SubtitleRegionDto]) -> IpcResult<()> {
    if regions.len() > MAX_SUBTITLE_REGIONS {
        return Err(IpcError::new(
            "config",
            format!(
                "字幕区域最多 {MAX_SUBTITLE_REGIONS} 个，实际 {} 个",
                regions.len()
            ),
        ));
    }
    let mut seen_slots = std::collections::HashSet::with_capacity(regions.len());
    for (index, region) in regions.iter().enumerate() {
        region.validate().map_err(|err| IpcError {
            message: format!("第 {} 个字幕区域：{}", index + 1, err.message),
            ..err
        })?;
        if !seen_slots.insert(region.slot) {
            return Err(IpcError::new(
                "config",
                format!(
                    "第 {} 个字幕区域 slot={} 重复（每个字幕区域 slot 必须唯一）",
                    index + 1,
                    region.slot
                ),
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewFrameDto {
    pub jpeg_base64: String,
    pub width: u32,
    pub height: u32,
    pub time_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AspectWarningDto {
    pub path: String,
    pub deviation_percent: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectFfmpegResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ffmpeg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ffprobe: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// `path` / `manual` / `missing`
    pub source: String,
}

// ---------------------------------------------------------------------------
// 本地视频播放（媒体服务桥接）
// ---------------------------------------------------------------------------

/// 准备视频播放请求（注册本地媒体服务并决定直出/换壳/转码模式）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareVideoPlaybackRequest {
    pub path: String,
    #[serde(default)]
    pub force_transcode: bool,
    #[serde(default)]
    pub start_ms: Option<u64>,
}

/// 准备视频播放响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareVideoPlaybackResponse {
    pub media_id: String,
    pub url: String,
    /// `"direct"` | `"remux"` | `"transcode"`（与 `PlaybackMode` snake_case 一致）。
    pub mode: String,
    /// `Direct` 可 Range 拖动为 `true`；`Remux` / `Transcode` 为 `false`。
    pub seekable: bool,
    /// `Direct` 固定 `0`；其余模式为实际生效的流起始毫秒。
    pub stream_start_ms: u64,
    pub duration_ms: u64,
}

/// 停止视频播放请求；缺省 `media_id` 时停止全部活跃流。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopVideoPlaybackRequest {
    #[serde(default)]
    pub media_id: Option<String>,
}

// ---------------------------------------------------------------------------
// 设置
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize)]
pub struct ApiSettings {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub concurrency: u8,
    pub timeout_secs: u64,
    pub json_object: bool,
    /// 关闭模型思考/推理输出；旧 settings.json 缺省为 true。
    pub disable_thinking: bool,
    /// 合并到请求体顶层的额外字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<serde_json::Map<String, serde_json::Value>>,
    /// 每分钟最大请求数；缺省/`Some(0)` 表示不限速。
    pub rpm: Option<u32>,
    /// 可选 HTTP/HTTPS/SOCKS5 代理地址；空串表示直连（旧 settings.json 兼容）。
    pub proxy_url: String,
    /// 代理开关；关闭时忽略已填写的 `proxy_url` 直连。
    /// 旧 settings.json 缺失该字段时由自定义反序列化按 `proxy_url` 是否非空迁移。
    pub proxy_enabled: bool,
}

/// 反序列化中转结构：把缺省的 `proxy_enabled` 保留为 `Option` 以便按旧配置迁移。
#[derive(Deserialize)]
struct ApiSettingsRaw {
    base_url: String,
    api_key: String,
    model: String,
    concurrency: u8,
    timeout_secs: u64,
    json_object: bool,
    #[serde(default = "default_true")]
    disable_thinking: bool,
    #[serde(default)]
    extra_body: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    rpm: Option<u32>,
    #[serde(default)]
    proxy_url: String,
    #[serde(default)]
    proxy_enabled: Option<bool>,
}

impl<'de> Deserialize<'de> for ApiSettings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = ApiSettingsRaw::deserialize(deserializer)?;
        let proxy_enabled = raw
            .proxy_enabled
            .unwrap_or_else(|| !raw.proxy_url.trim().is_empty());
        Ok(Self {
            base_url: raw.base_url,
            api_key: raw.api_key,
            model: raw.model,
            concurrency: raw.concurrency,
            timeout_secs: raw.timeout_secs,
            json_object: raw.json_object,
            disable_thinking: raw.disable_thinking,
            extra_body: raw.extra_body,
            rpm: raw.rpm,
            proxy_url: raw.proxy_url,
            proxy_enabled,
        })
    }
}

fn default_true() -> bool {
    true
}

/// 供应商配置档计价币种：默认人民币，兼容美元。
pub fn default_currency() -> String {
    "CNY".into()
}

/// 副框区默认对齐标签：画面上方居中（`an8`）。
pub fn default_secondary_alignment() -> SubtitleAlignment {
    SubtitleAlignment::An8
}

impl std::fmt::Debug for ApiSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiSettings")
            .field("base_url", &self.base_url)
            .field("api_key", &masked_key(&self.api_key))
            .field("model", &self.model)
            .field("concurrency", &self.concurrency)
            .field("timeout_secs", &self.timeout_secs)
            .field("json_object", &self.json_object)
            .field("disable_thinking", &self.disable_thinking)
            .field("rpm", &self.rpm)
            .field("proxy_enabled", &self.proxy_enabled)
            .field(
                "proxy_url",
                &ocr_core::vlm::redact_proxy_url(&self.proxy_url),
            )
            .field(
                "extra_body_keys",
                &self
                    .extra_body
                    .as_ref()
                    .map(|m| m.keys().cloned().collect::<Vec<_>>())
                    .unwrap_or_default(),
            )
            .finish()
    }
}

impl Default for ApiSettings {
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
            proxy_url: String::new(),
            proxy_enabled: false,
        }
    }
}

impl ApiSettings {
    /// 规整后的代理地址；开关关闭或空串/纯空白返回 `None` 表示直连。
    pub fn proxy_url_opt(&self) -> Option<String> {
        if !self.proxy_enabled {
            return None;
        }
        let trimmed = self.proxy_url.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    pub fn to_api_config(&self) -> ApiConfig {
        ApiConfig {
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model.clone(),
            concurrency: self.concurrency,
            timeout_secs: self.timeout_secs,
            json_object: self.json_object,
            disable_thinking: self.disable_thinking,
            extra_body: self.extra_body.clone(),
            rpm: self.rpm,
            proxy_url: self.proxy_url_opt(),
        }
    }

    pub fn validate(&self) -> IpcResult<()> {
        if self.base_url.trim().is_empty() {
            return Err(IpcError::new("config", "缺少 API Base URL"));
        }
        if !(1..=32).contains(&self.concurrency) {
            return Err(IpcError::new("config", "并发数应在 1~32"));
        }
        if self.timeout_secs == 0 || self.timeout_secs > 3600 {
            return Err(IpcError::new("config", "请求超时应在 1~3600 秒"));
        }
        if self.model.trim().is_empty() {
            return Err(IpcError::new("config", "缺少模型名"));
        }
        // 代理开关关闭时跳过代理 URL 校验，保留已填地址不报错。
        if let Some(proxy) = self.proxy_url_opt() {
            ocr_core::vlm::build_http_client(self.timeout_secs, Some(&proxy))
                .map_err(IpcError::from)?;
        }
        self.to_api_config().validate().map_err(IpcError::from)
    }

    pub fn masked_key(&self) -> String {
        masked_key(&self.api_key)
    }
}

/// 一个可复用的供应商配置档：API 参数 + 独立的输入/输出计价与币种。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderProfileDto {
    pub id: String,
    pub name: String,
    pub api: ApiSettings,
    #[serde(default)]
    pub input_cost_per_million: Option<f64>,
    #[serde(default)]
    pub output_cost_per_million: Option<f64>,
    /// 计价币种，默认 "CNY"；支持 "CNY" / "USD"。
    #[serde(default = "default_currency")]
    pub currency: String,
}

impl ProviderProfileDto {
    pub fn validate(&self) -> IpcResult<()> {
        validate_cost(self.input_cost_per_million, "输入")?;
        validate_cost(self.output_cost_per_million, "输出")?;
        validate_currency(&self.currency)
    }
}

/// 单价必须为非负有限数；`None` 表示未配置。
pub fn validate_cost(value: Option<f64>, label: &str) -> IpcResult<()> {
    if let Some(cost) = value {
        if !cost.is_finite() || cost < 0.0 {
            return Err(IpcError::new(
                "config",
                format!("{label}单价（每百万 token）应为非负有限数值"),
            ));
        }
    }
    Ok(())
}

/// 币种仅接受 CNY / USD（大小写不敏感）。
pub fn validate_currency(currency: &str) -> IpcResult<()> {
    match currency.trim().to_ascii_uppercase().as_str() {
        "CNY" | "USD" => Ok(()),
        other => Err(IpcError::new(
            "config",
            format!("不支持的币种 {other:?}，可选：CNY / USD"),
        )),
    }
}

pub fn masked_key(key: &str) -> String {
    let chars: Vec<char> = key.trim().chars().collect();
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

/// 把文本中出现的明文密钥替换为脱敏值，供日志/错误体出口统一使用。
pub fn redact_secret(text: &str, key: &str) -> String {
    let key = key.trim();
    if key.is_empty() || !text.contains(key) {
        return text.to_string();
    }
    let replacement = if key.chars().count() < 6 {
        "***".to_string()
    } else {
        masked_key(key)
    };
    text.replace(key, &replacement)
}

/// 对 IPC 错误的消息与提示做脱敏，避免第三方 401 响应体回显密钥。
pub fn redact_ipc_error(mut err: IpcError, key: &str) -> IpcError {
    err.message = redact_secret(&err.message, key);
    if let Some(hint) = err.hint.as_mut() {
        *hint = redact_secret(hint, key);
    }
    err
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSettings {
    pub fps: f32,
    pub dedup_mode: DedupMode,
    /// 相似度阈值：IoU 越大越严格，MAD 均值差上限越大越宽松。
    pub iou_threshold: f32,
    pub mad_threshold: f32,
    pub stitch_width: u32,
    pub batch_size: u32,
    pub mode: OcrMode,
    /// 仅 `en` 单语模式生效的目标语言（如“韩语”）；缺省为空表示“仅外文（自动）”。
    #[serde(default)]
    pub target_language: Option<String>,
    /// 启用文字检测去重；旧 settings.json 缺省为 true。
    #[serde(default = "default_true")]
    pub text_det_dedup: bool,
    /// 一级像素差预筛阈值（0 表示关闭预筛）。
    #[serde(default = "default_pixel_diff_thresh")]
    pub pixel_diff_thresh: u8,
    /// 最短字幕时长（毫秒）。
    #[serde(default = "default_min_duration_ms")]
    pub min_duration_ms: u64,
    /// 关键帧结束时间判定模式。
    #[serde(default = "default_end_time_mode")]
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
    /// 人声检测（VAD）配置；旧 settings.json 缺省采用 core 默认（开启 + 调优参数）。
    #[serde(default = "default_run_vad")]
    pub vad: VadConfig,
    /// OCR 前静音帧双向过滤配置；旧 settings.json 缺省默认 `Observe`。
    #[serde(default = "default_run_pre_ocr_filter")]
    pub pre_ocr_filter: PreOcrFilterConfig,
}

fn default_pixel_diff_thresh() -> u8 {
    25
}

fn default_min_duration_ms() -> u64 {
    100
}

fn default_end_time_mode() -> EndTimeMode {
    EndTimeMode::NextFrame
}

fn default_min_gap_ms() -> u64 {
    1
}

fn default_anchor_expand_x() -> f32 {
    DEFAULT_ANCHOR_EXPAND_X as f32
}

fn default_anchor_expand_y() -> f32 {
    DEFAULT_ANCHOR_EXPAND_Y as f32
}

fn default_run_vad() -> VadConfig {
    VadConfig::default()
}

fn default_run_pre_ocr_filter() -> PreOcrFilterConfig {
    PreOcrFilterConfig::default()
}

impl Default for RunSettings {
    fn default() -> Self {
        Self {
            fps: 2.0,
            dedup_mode: DedupMode::Iou,
            iou_threshold: 0.80,
            mad_threshold: 0.02,
            stitch_width: 1024,
            batch_size: 8,
            mode: OcrMode::Auto,
            target_language: None,
            text_det_dedup: true,
            pixel_diff_thresh: 25,
            min_duration_ms: 100,
            end_time_mode: EndTimeMode::NextFrame,
            min_gap_ms: 1,
            anchor_expand_x: DEFAULT_ANCHOR_EXPAND_X as f32,
            anchor_expand_y: DEFAULT_ANCHOR_EXPAND_Y as f32,
            vad: VadConfig::default(),
            pre_ocr_filter: PreOcrFilterConfig::default(),
        }
    }
}

impl RunSettings {
    pub fn validate(&self) -> IpcResult<()> {
        if !(1.0..=10.0).contains(&self.fps) || !self.fps.is_finite() {
            return Err(IpcError::new("config", "fps 应在 1~10"));
        }
        if !(4..=30).contains(&self.batch_size) {
            return Err(IpcError::new("config", "每批行数应在 4~30"));
        }
        if !(0.5..=0.99).contains(&self.iou_threshold) || !self.iou_threshold.is_finite() {
            return Err(IpcError::new("config", "IoU 阈值应在 0.50~0.99"));
        }
        if !(0.0..=0.1).contains(&self.mad_threshold) || !self.mad_threshold.is_finite() {
            return Err(IpcError::new("config", "MAD 阈值应在 0.000~0.100"));
        }
        if !(512..=4096).contains(&self.stitch_width) {
            return Err(IpcError::new("config", "拼图宽度应在 512~4096"));
        }
        if self.min_duration_ms > 10_000 {
            return Err(IpcError::new("config", "最短字幕时长应在 0~10000 ms"));
        }
        if self.min_gap_ms > 5_000 {
            return Err(IpcError::new("config", "相邻字幕最小间隔应在 0~5000 ms"));
        }
        let max_expand = MAX_ANCHOR_EXPAND_RATIO as f32;
        if !self.anchor_expand_x.is_finite()
            || !(0.0..=max_expand).contains(&self.anchor_expand_x)
            || !self.anchor_expand_y.is_finite()
            || !(0.0..=max_expand).contains(&self.anchor_expand_y)
        {
            return Err(IpcError::new(
                "config",
                format!(
                    "锚点拓展系数应为 [0.0, {max_expand}] 内有限值，实际 x={}, y={}",
                    self.anchor_expand_x, self.anchor_expand_y
                ),
            ));
        }
        self.vad.validate().map_err(IpcError::from)?;
        self.pre_ocr_filter.validate().map_err(IpcError::from)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportSettings {
    pub mode: ExportMode,
    pub encoding: Encoding,
}

impl Default for ExportSettings {
    fn default() -> Self {
        Self {
            mode: ExportMode::Bilingual,
            encoding: Encoding::Utf8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputPolicy {
    /// 与视频同目录的同名 `.srt`（core 默认）。
    #[default]
    VideoDir,
    /// 写入任务目录 `output.srt`。
    TaskDir,
}

/// 当前 VAD 默认值/迁移版本号；旧配置缺失该字段时反序列化为 0，触发一次性迁移。
pub const VAD_DEFAULTS_VERSION: u32 = 1;

/// MCP 默认监听端口。
pub const DEFAULT_MCP_PORT: u16 = 37421;
/// MCP 监听端口下限（避开特权端口段）。
pub const MCP_PORT_MIN: u16 = 1024;

/// MCP 服务监听绑定模式。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum McpBindMode {
    /// 仅监听本机回环 `127.0.0.1`。
    #[default]
    LocalOnly,
    /// 绑定到指定网卡的精确 IP。
    InterfaceIp {
        #[serde(default)]
        ip: String,
    },
}

impl McpBindMode {
    /// 解析实际绑定 IP；拒绝空值、非法地址与通配地址（`0.0.0.0` / `::`）。
    pub fn resolve_ip(&self) -> IpcResult<IpAddr> {
        match self {
            Self::LocalOnly => Ok(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            Self::InterfaceIp { ip } => {
                let trimmed = ip.trim();
                if trimmed.is_empty() {
                    return Err(IpcError::new("config", "MCP 绑定 IP 不能为空"));
                }
                let parsed: IpAddr = trimmed
                    .parse()
                    .map_err(|_| IpcError::new("config", format!("MCP 绑定 IP 非法：{trimmed}")))?;
                if is_unspecified_ip(parsed) {
                    return Err(IpcError::new(
                        "config",
                        "MCP 绑定 IP 不允许为通配地址（0.0.0.0 / ::）",
                    ));
                }
                Ok(parsed)
            }
        }
    }
}

fn is_unspecified_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6.is_unspecified() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_unspecified())
        }
    }
}

/// MCP 服务持久化配置（不含 Token 明文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpSettings {
    pub enabled: bool,
    pub bind_mode: McpBindMode,
    pub port: u16,
    pub access_mode: McpAccessMode,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_mode: McpBindMode::LocalOnly,
            port: DEFAULT_MCP_PORT,
            access_mode: McpAccessMode::ReadOnly,
        }
    }
}

impl McpSettings {
    /// 校验端口范围与绑定模式。
    pub fn validate(&self) -> IpcResult<()> {
        if self.port < MCP_PORT_MIN {
            return Err(IpcError::new(
                "config",
                format!("MCP 端口应在 {MCP_PORT_MIN}~65535"),
            ));
        }
        self.bind_mode.resolve_ip()?;
        Ok(())
    }

    /// 解析实际监听套接字地址。
    pub fn bind_socket_addr(&self) -> IpcResult<SocketAddr> {
        self.validate()?;
        Ok(SocketAddr::new(self.bind_mode.resolve_ip()?, self.port))
    }
}

/// MCP 服务生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum McpServerState {
    #[default]
    Disabled,
    Starting,
    Running,
    Stopping,
    Failed,
}

/// MCP 服务运行状态 DTO（绝不包含 Token 明文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct McpStatusDto {
    pub state: McpServerState,
    pub desired_config: McpSettings,
    pub effective_config: Option<McpSettings>,
    pub effective_listen_addr: Option<String>,
    pub access_mode: McpAccessMode,
    pub last_error: Option<String>,
    pub token_configured: bool,
}

/// 专用 IPC 返回的 MCP Token DTO；`Debug` 始终脱敏。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpTokenDto {
    pub token: String,
}

impl std::fmt::Debug for McpTokenDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpTokenDto")
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// 网络接口分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkInterfaceKind {
    Loopback,
    Tailscale,
    Lan,
    Other,
}

/// 可绑定网络接口条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkInterfaceDto {
    pub name: String,
    pub ip: String,
    pub kind: NetworkInterfaceKind,
    pub recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// 已完成 VAD 默认值迁移的版本号；0/缺失表示旧配置。
    #[serde(default)]
    pub vad_defaults_version: u32,
    #[serde(default)]
    pub api: ApiSettings,
    #[serde(default)]
    pub run: RunSettings,
    #[serde(default)]
    pub export: ExportSettings,
    #[serde(default)]
    pub appearance: Appearance,
    #[serde(default)]
    pub output_policy: OutputPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffprobe_path: Option<String>,
    /// 自定义任务缓存根目录；空/None 时走便携模式或系统应用数据目录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_cache_dir: Option<String>,
    /// 任务完全成功后自动删除 `frames/`（保留 manifest/results）。
    #[serde(default)]
    pub auto_clean_frames: bool,
    /// 每百万 token 的价格（元），供前端预估费用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_million_tokens: Option<f64>,
    /// 多供应商配置档；为空时沿用 `api`（旧 settings.json 兼容）。
    #[serde(default)]
    pub profiles: Vec<ProviderProfileDto>,
    /// 当前 OCR 使用的配置档 id；命中 `profiles` 时以该档 API 为准。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_ocr_profile_id: Option<String>,
    /// AI 审阅使用的独立配置档 id；未设置时回退 OCR 档，再回退旧 `api`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_review_profile_id: Option<String>,
    /// 当前 OCR 档位的输入 token 单价（每百万 token）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_cost_per_million: Option<f64>,
    /// 当前 OCR 档位的输出 token 单价（每百万 token）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_cost_per_million: Option<f64>,
    /// 当前 OCR 档位的计价币种，默认 "CNY"。
    #[serde(default = "default_currency")]
    pub currency: String,
    /// AI 审阅独立并发请求数；旧 settings.json 缺省为 6。
    #[serde(default = "default_review_concurrency")]
    pub review_concurrency: usize,
    /// AI 审阅默认每批条数；旧 settings.json 缺省为 20。
    #[serde(default = "default_review_batch_size")]
    pub review_batch_size: usize,
    /// 预览画面「字幕对照」叠加字号（px）；旧 settings.json 缺省为 20。
    #[serde(default = "default_preview_comparison_font_size")]
    pub preview_comparison_font_size: u32,
    /// MCP 服务配置；旧配置缺省全部走默认值。
    #[serde(default)]
    pub mcp: McpSettings,
}

/// AI 审阅默认并发请求数。
pub fn default_review_concurrency() -> usize {
    6
}

/// AI 审阅默认每批条数。
pub fn default_review_batch_size() -> usize {
    20
}

/// 预览字幕对照字号下限（px）。
pub const PREVIEW_COMPARISON_FONT_SIZE_MIN: u32 = 12;
/// 预览字幕对照字号上限（px）。
pub const PREVIEW_COMPARISON_FONT_SIZE_MAX: u32 = 40;

/// 预览字幕对照默认字号（px）。
pub fn default_preview_comparison_font_size() -> u32 {
    20
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            vad_defaults_version: VAD_DEFAULTS_VERSION,
            api: ApiSettings::default(),
            run: RunSettings::default(),
            export: ExportSettings::default(),
            appearance: Appearance::default(),
            output_policy: OutputPolicy::default(),
            ffmpeg_path: None,
            ffprobe_path: None,
            custom_cache_dir: None,
            auto_clean_frames: false,
            cost_per_million_tokens: None,
            profiles: Vec::new(),
            active_ocr_profile_id: None,
            active_review_profile_id: None,
            input_cost_per_million: None,
            output_cost_per_million: None,
            currency: default_currency(),
            review_concurrency: default_review_concurrency(),
            review_batch_size: default_review_batch_size(),
            preview_comparison_font_size: default_preview_comparison_font_size(),
            mcp: McpSettings::default(),
        }
    }
}

impl Settings {
    pub fn validate(&self) -> IpcResult<()> {
        self.run.validate()?;
        if let Some(p) = &self.ffmpeg_path {
            if p.trim().is_empty() {
                return Err(IpcError::new("config", "ffmpeg 路径为空"));
            }
        }
        if let Some(p) = &self.ffprobe_path {
            if p.trim().is_empty() {
                return Err(IpcError::new("config", "ffprobe 路径为空"));
            }
        }
        // 空字符串按“未设置”处理，解析缓存根目录时自动回退便携/默认目录。
        validate_cost(self.cost_per_million_tokens, "每百万 token")?;
        validate_cost(self.input_cost_per_million, "输入")?;
        validate_cost(self.output_cost_per_million, "输出")?;
        validate_currency(&self.currency)?;
        if !(1..=32).contains(&self.review_concurrency) {
            return Err(IpcError::new("config", "AI 审阅并发请求数应在 1~32"));
        }
        if !(5..=200).contains(&self.review_batch_size) {
            return Err(IpcError::new("config", "AI 审阅每批条数应在 5~200"));
        }
        for profile in &self.profiles {
            profile.validate()?;
        }
        self.mcp.validate()?;
        Ok(())
    }

    /// 将预览字幕对照字号钳制到可读范围（12~40），兼容手改或旧版越界配置。
    pub fn clamp_preview_comparison_font_size(&mut self) {
        self.preview_comparison_font_size = self.preview_comparison_font_size.clamp(
            PREVIEW_COMPARISON_FONT_SIZE_MIN,
            PREVIEW_COMPARISON_FONT_SIZE_MAX,
        );
    }

    /// 当前活跃 OCR 配置档；未命中时返回 `None`（继续使用旧 `api` 字段）。
    pub fn active_ocr_profile(&self) -> Option<&ProviderProfileDto> {
        let id = self.active_ocr_profile_id.as_deref()?;
        self.profiles.iter().find(|p| p.id == id)
    }

    /// 运行时实际生效的 OCR API 配置：活跃档优先，否则回退旧 `api`。
    pub fn effective_api(&self) -> ApiSettings {
        self.active_ocr_profile()
            .map(|p| p.api.clone())
            .unwrap_or_else(|| self.api.clone())
    }

    /// 将活跃 OCR 档同步回旧 `api` / 顶层单价字段，保证旧前端与测试读取不断层。
    pub fn sync_active_ocr_profile(&mut self) {
        let Some(profile) = self.active_ocr_profile() else {
            return;
        };
        let api = profile.api.clone();
        let input = profile.input_cost_per_million;
        let output = profile.output_cost_per_million;
        let currency = profile.currency.clone();
        self.api = api;
        self.input_cost_per_million = input;
        self.output_cost_per_million = output;
        self.currency = currency;
    }

    pub fn ffmpeg_pathbuf(&self) -> Option<PathBuf> {
        self.ffmpeg_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    }

    pub fn ffprobe_pathbuf(&self) -> Option<PathBuf> {
        self.ffprobe_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    }
}

// ---------------------------------------------------------------------------
// 任务 / 进度
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Waiting,
    Probing,
    Extracting,
    Recognizing,
    Paused,
    Partial,
    Done,
    Error,
    /// 用户主动取消的终态；保留任务记录与磁盘产物供诊断追溯，不参与自动恢复。
    Cancelled,
}

impl TaskStatus {
    pub fn is_running(self) -> bool {
        matches!(
            self,
            TaskStatus::Probing | TaskStatus::Extracting | TaskStatus::Recognizing
        )
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskProgress {
    pub frames_extracted: u64,
    pub frames_kept: u64,
    pub batches_done: usize,
    pub batches_total: usize,
    pub tokens: u64,
    /// 本次运行累计输入 token（分项计费）。
    #[serde(default)]
    pub prompt_tokens: u64,
    /// 本次运行累计输出 token（分项计费）。
    #[serde(default)]
    pub completion_tokens: u64,
    /// 续跑首事件携带：已完成批次数，前端用于「已从第 N 批续接」提示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<usize>,
    /// 整批失败数与失败批次 0-based 索引（前端进度条标橙）。
    #[serde(default)]
    pub failed_batches: usize,
    #[serde(default)]
    pub failed_batch_indices: Vec<usize>,
    /// 当前使用模型与实际生效解码器，供状态卡展示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoder: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskDto {
    pub task_id: String,
    pub path: String,
    pub name: String,
    pub status: TaskStatus,
    pub task_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roi: Option<RoiDto>,
    /// 主框区字幕位置标签（默认 `an2`）。
    #[serde(default)]
    pub primary_alignment: SubtitleAlignment,
    /// 副框区（双层字幕场景）；`Some` 时独立跑一套识别。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_roi: Option<RoiDto>,
    /// 副框区字幕位置标签（默认 `an8`）。
    #[serde(default = "default_secondary_alignment")]
    pub secondary_alignment: SubtitleAlignment,
    /// 主框区字幕首尾包装；旧 JSON 缺省为空包装。
    #[serde(default)]
    pub primary_wrap: SubtitleWrap,
    /// 副框区字幕首尾包装。
    #[serde(default)]
    pub secondary_wrap: SubtitleWrap,
    /// 多字幕框配置；为空时前端按旧 `roi` / `secondary_roi` 回退。
    #[serde(default)]
    pub regions: Vec<SubtitleRegionDto>,
    /// 旧单框 `roi` 路径的视觉样式筛选规则；`regions` 非空时不得设置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_rule: Option<String>,
    /// 内封 PGS 字幕轨序号（0-based）；`Some` 表示直出 OCR、不抽帧。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pgs_subtitle_index: Option<usize>,
    pub run: RunSettings,
    pub export: ExportSettings,
    pub progress: TaskProgress,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aspect_deviation_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub srt_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_rows: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_errors: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<IpcError>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resumable: bool,
    /// 后台执行者仍在退出中（已请求暂停/取消，等待其释放 `active` 槽位）；旧 JSON 缺省为 false。
    #[serde(default)]
    pub cancelling: bool,
    /// 单调递增的状态/意图变更序号（旧 JSON 缺省为 0）。
    #[serde(default)]
    pub state_seq: u64,
}

impl TaskDto {
    /// 校验任务区域配置（含旧式主/副 ROI 与可选工字锚点）。
    pub fn validate_regions(&self) -> IpcResult<()> {
        validate_optional_roi(self.roi.as_ref(), "主字幕区域")?;
        validate_optional_roi(self.secondary_roi.as_ref(), "副字幕区域")?;
        validate_subtitle_regions(&self.regions)?;
        validate_top_level_style_rule(
            self.style_rule.as_deref(),
            self.roi.as_ref(),
            &self.regions,
            self.pgs_subtitle_index,
        )?;
        Ok(())
    }
}

/// 单个字幕区域的导出期诊断统计（与 `ocr-core::pipeline::RegionPipelineReport` 对应）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionPipelineReportDto {
    #[serde(default)]
    pub slot: u8,
    /// 区域类型：`"anchor"`（字幕行）或 `"box"`（区域框）。
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub det_frames: u64,
    #[serde(default)]
    pub blank_frames_filtered: u64,
    #[serde(default)]
    pub cloud_keyframes: usize,
    #[serde(default)]
    pub cloud_batches: usize,
    #[serde(default)]
    pub segments_exported: usize,
    /// OCR 前过滤模式：`off` / `observe` / `enforce`；旧 JSON 缺省为空串。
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
    #[serde(default)]
    pub role: RegionRole,
    /// 区域自定义显示名称；旧报告缺省为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PipelineReportDto {
    pub total_ms: u64,
    pub probe_ms: u64,
    pub extract_ms: u64,
    pub recognize_ms: u64,
    pub export_ms: u64,
    pub frames_extracted: u64,
    pub frames_kept: u64,
    pub batches_total: usize,
    pub batches_skipped: usize,
    pub batches_run: usize,
    pub requests: u32,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub failed_rows: usize,
    pub items_parsed: usize,
    pub segments_exported: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    pub task_dir: String,
    pub cancelled: bool,
    pub batch_errors: usize,
    #[serde(default)]
    pub failed_batch_indices: Vec<usize>,
    /// 按区域拆分的诊断统计（旧版 JSON 缺省为空）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<RegionPipelineReportDto>,
}

impl PipelineReportDto {
    /// 已完成批次 = 本次开始前已完成 + 本次新完成，且不超过总批次数。
    pub fn batches_done(&self) -> usize {
        self.batches_skipped
            .saturating_add(self.batches_run)
            .min(self.batches_total)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressPayload {
    pub task_id: String,
    pub stage: String,
    /// 与 stage 同步的状态，前端可据此即时更新任务状态卡。
    #[serde(default)]
    pub status: TaskStatus,
    pub frames_extracted: u64,
    pub frames_kept: u64,
    pub batches_done: usize,
    pub batches_total: usize,
    pub tokens: u64,
    /// 本次运行累计输入 token（分项计费）。
    #[serde(default)]
    pub prompt_tokens: u64,
    /// 本次运行累计输出 token（分项计费）。
    #[serde(default)]
    pub completion_tokens: u64,
    /// 续跑首事件携带：本次开始前已完成的批次数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub failed_batches: usize,
    #[serde(default)]
    pub failed_batch_indices: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoder: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogPayload {
    #[serde(default)]
    pub id: u64,
    pub ts: u64,
    pub level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    pub text: String,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStatePayload {
    pub task_id: String,
    pub status: TaskStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<PipelineReportDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<IpcError>,
    /// 当前进度快照，状态切换时前端可一次性对齐，避免只更新状态导致数字滞后。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<TaskProgress>,
    /// 后台执行者仍在停止/完成收尾；旧 JSON 缺省为 false。
    #[serde(default)]
    pub cancelling: bool,
    /// 单调递增的状态/意图变更序号（旧 JSON 缺省为 0）。
    #[serde(default)]
    pub state_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmokeResultDto {
    pub ok: bool,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parsed_n: Option<usize>,
    pub tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
    pub content_excerpt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumableTaskDto {
    pub task_id: String,
    pub task_dir: String,
    pub video_path: String,
    pub name: String,
    pub mode: OcrMode,
    /// 仅 `en` 单语模式生效的目标语言；旧任务缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_language: Option<String>,
    /// 主框区字幕位置标签（默认 `an2`）。
    #[serde(default)]
    pub primary_alignment: SubtitleAlignment,
    /// 副框区；重启续跑时若 manifest 未持久化该信息则回退 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_roi: Option<RoiDto>,
    /// 副框区字幕位置标签（默认 `an8`）。
    #[serde(default = "default_secondary_alignment")]
    pub secondary_alignment: SubtitleAlignment,
    /// 主框区字幕首尾包装；旧清单缺省为空包装。
    #[serde(default)]
    pub primary_wrap: SubtitleWrap,
    /// 副框区字幕首尾包装。
    #[serde(default)]
    pub secondary_wrap: SubtitleWrap,
    /// 多字幕框配置；旧清单缺省为空，回退主/副框。
    #[serde(default)]
    pub regions: Vec<SubtitleRegionDto>,
    /// 若来自内封 PGS 直出任务，续跑时恢复到 `TaskDto`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pgs_subtitle_index: Option<usize>,
    /// 任务创建/启动时固化的运行参数快照；旧 JSON 缺省回退默认值。
    #[serde(default)]
    pub run: RunSettings,
    pub batches_done: usize,
    pub batches_total: usize,
    pub frames_kept: usize,
    /// 固定为 `paused`（未完成即可续跑）。
    pub status: TaskStatus,
}

// ---------------------------------------------------------------------------
// 命令入参
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DetectFfmpegRequest {
    #[serde(default)]
    pub ffmpeg_path: Option<PathBuf>,
    #[serde(default)]
    pub ffprobe_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProbeVideoRequest {
    pub path: PathBuf,
    #[serde(default)]
    pub ffmpeg_path: Option<PathBuf>,
    #[serde(default)]
    pub ffprobe_path: Option<PathBuf>,
}

/// 内封文本软字幕导出为 SRT（不经过 OCR）。
#[derive(Debug, Clone, Deserialize)]
pub struct ExportTextSubtitleRequest {
    pub video_path: String,
    /// 0-based 字幕轨序号（对应 `ffmpeg -map 0:s:<index>`）。
    pub subtitle_index: usize,
    /// 未传时默认写入视频同目录的 `<视频名>.track<index>.srt`，并自动避让同名文件。
    #[serde(default)]
    pub output_path: Option<String>,
    #[serde(default)]
    pub ffmpeg_path: Option<String>,
    #[serde(default)]
    pub ffprobe_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportTextSubtitleResult {
    pub output_path: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PreviewFrameRequest {
    pub path: PathBuf,
    pub time_ms: u64,
    #[serde(default)]
    pub max_width: Option<u32>,
    #[serde(default)]
    pub ffmpeg_path: Option<PathBuf>,
    #[serde(default)]
    pub ffprobe_path: Option<PathBuf>,
}

/// 单帧试识别：按时间点抽帧 + ROI 裁剪，复用当前 VLM 配置发 1 行拼图请求。
#[derive(Debug, Clone, Deserialize)]
pub struct PreviewOcrFrameRequest {
    pub path: PathBuf,
    pub timestamp_sec: f64,
    pub roi: RoiDto,
    /// 语言模式，缺省使用当前设置。
    #[serde(default)]
    pub mode: Option<OcrMode>,
    /// 仅 `en` 单语模式生效的目标语言；缺省回退当前设置。
    #[serde(default)]
    pub target_language: Option<String>,
    /// 覆盖当前 API 设置；缺省读取全局设置。
    #[serde(default)]
    pub api: Option<ApiSettings>,
    /// 覆盖拼图宽度；缺省读取当前设置。
    #[serde(default)]
    pub stitch_width: Option<u32>,
    /// 试识别正文的首尾包装；兼容前端直接传 `wrap`。
    #[serde(default, alias = "wrap")]
    pub primary_wrap: SubtitleWrap,
    /// 多字幕框配置；非空时逐框裁剪识别并返回 `region_results`，为空时兼容旧单 `roi`。
    #[serde(default)]
    pub regions: Vec<SubtitleRegionDto>,
    /// 旧单框 `roi` 路径的视觉样式筛选规则；`regions` 非空时不得设置。
    #[serde(default, alias = "styleRule", skip_serializing_if = "Option::is_none")]
    pub style_rule: Option<String>,
    #[serde(default)]
    pub ffmpeg_path: Option<PathBuf>,
    #[serde(default)]
    pub ffprobe_path: Option<PathBuf>,
}

/// 单帧试识别中单个字幕框的结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewOcrRegionResult {
    pub id: String,
    pub slot: u8,
    pub text: String,
    pub secondary_text: String,
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewOcrResultDto {
    pub text: String,
    pub secondary_text: String,
    pub elapsed_ms: u64,
    pub total_tokens: u64,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
    /// 多框试识别各框结果（按 `slot` 排序）；旧单框调用为空。
    #[serde(default)]
    pub region_results: Vec<PreviewOcrRegionResult>,
}

/// 兼容旧/外部命名：单帧试识别响应即 `PreviewOcrResultDto`。
pub type PreviewOcrFrameResponse = PreviewOcrResultDto;

/// 一次性样本视觉样式分析请求：1~3 张主样本 + 0~2 张可选对比图。
///
/// `capture_current_frame` 为 true 时额外从视频当前时间点按 `roi` 裁剪一张
/// 主样本（计入 1~3 张主样本上限），因此 `path` / `timestamp_sec` / `roi`
/// 必须完整且合法。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeRegionStyleRuleRequest {
    pub intent: StyleRuleIntent,
    #[serde(default, alias = "sample_images")]
    pub sample_images: Vec<String>,
    #[serde(default, alias = "contrast_images")]
    pub contrast_images: Vec<String>,
    #[serde(default, alias = "video_path", alias = "videoPath")]
    pub path: Option<PathBuf>,
    #[serde(default, alias = "timestamp_sec")]
    pub timestamp_sec: Option<f64>,
    #[serde(default)]
    pub roi: Option<RoiDto>,
    #[serde(default, alias = "capture_current_frame")]
    pub capture_current_frame: bool,
    #[serde(default)]
    pub api: Option<ApiSettings>,
    #[serde(default, alias = "ffmpeg_path")]
    pub ffmpeg_path: Option<PathBuf>,
    #[serde(default, alias = "ffprobe_path")]
    pub ffprobe_path: Option<PathBuf>,
}

/// 一次性样本视觉样式分析结果（camelCase 直接映射 core `StyleRuleAnalyzeResult`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalyzeRegionStyleRuleResult {
    pub usable: bool,
    #[serde(default)]
    pub visual_traits: String,
    #[serde(default)]
    pub contrast_traits: String,
    #[serde(default)]
    pub warning: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_style_rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_style_rule: Option<String>,
    #[serde(default)]
    pub auto_apply: bool,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub elapsed_ms: u64,
}

/// 自动框选请求：视频路径与可选探测参数。
#[derive(Debug, Clone, Deserialize)]
pub struct AutoDetectRoiRequest {
    /// 目标视频路径；兼容 `video_path` 别名。
    #[serde(alias = "video_path")]
    pub path: PathBuf,
    /// 最多保留字幕带数量，缺省/越界由 core 钳制到 1~6（默认 4）。
    #[serde(default)]
    pub max_regions: Option<usize>,
    /// 第一阶段抽样帧数；缺省使用 core 默认 16。
    #[serde(default)]
    pub initial_samples: Option<usize>,
    /// 两阶段抽样总上限；缺省使用 core 默认 36。
    #[serde(default)]
    pub max_samples: Option<usize>,
    /// 避开片头片尾的比例；缺省使用 core 默认 0.08。
    #[serde(default)]
    pub trim_edge_ratio: Option<f32>,
    /// 识别模式；缺省时回退全局设置 `settings.run.mode`。
    #[serde(default)]
    pub mode: Option<OcrMode>,
    /// 覆盖全局设置中的 ffmpeg 路径。
    #[serde(default)]
    pub ffmpeg_path: Option<PathBuf>,
    /// 覆盖全局设置中的 ffprobe 路径。
    #[serde(default)]
    pub ffprobe_path: Option<PathBuf>,
}

/// 单帧快速框选请求：抽取指定时间点的单帧并检测字幕带。
#[derive(Debug, Clone, Deserialize)]
pub struct DetectFrameRoisRequest {
    pub path: String,
    pub time_ms: u64,
    /// 识别模式；缺省时回退全局设置 `settings.run.mode`。
    #[serde(default)]
    pub mode: Option<OcrMode>,
    #[serde(default)]
    pub ffmpeg_path: Option<String>,
    #[serde(default)]
    pub ffprobe_path: Option<String>,
}

/// 自动框选检测框（归一化坐标 `0..1`，左上原点）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoRoiBoxDto {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub confidence: f32,
    /// 所属字幕带下标；`None` 表示未命中任何字幕带（台标/杂字）。
    #[serde(default)]
    pub band_index: Option<usize>,
}

/// 单个抽样时间点及该帧全部检测框。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoRoiSampleDto {
    pub time_ms: u64,
    #[serde(default)]
    pub boxes: Vec<AutoRoiBoxDto>,
}

/// 聚类后的字幕带（含 P2 双语合并字段占位）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoRoiBandDto {
    pub roi: RoiDto,
    pub score: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_language: Option<String>,
    #[serde(default)]
    pub alignment_hint: SubtitleAlignment,
    /// 目前为 `single`；`bilingual_merged` 与 `sub_rois` 为 P2 预留。
    #[serde(default = "default_roi_band_kind")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sub_rois: Vec<RoiDto>,
    #[serde(default)]
    pub sample_count: usize,
}

fn default_roi_band_kind() -> String {
    "single".into()
}

/// 自动框选结构化结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoDetectRoiResult {
    /// 可直接回填前端 `SubtitleRegion[]` 的预填框；无结果时为空。
    pub regions: Vec<SubtitleRegionDto>,
    /// 字幕带明细（含分数、对齐提示与检测语言）。
    pub bands: Vec<AutoRoiBandDto>,
    /// 抽样帧与检测框叠加层数据。
    pub samples: Vec<AutoRoiSampleDto>,
    /// 实际抽样帧数。
    pub sampled_frames: usize,
    /// 命中字幕带的帧数。
    pub hit_frames: usize,
    /// 结果为空或存在低置信字幕带时为 `true`。
    pub low_confidence: bool,
    /// 推理后端名称。
    pub backend: String,
    /// 总耗时（毫秒）。
    pub elapsed_ms: u64,
    /// 空结果/低置信时给前端的回退提示文案。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_hint: Option<String>,
    /// 命中主字幕带的代表性抽样帧时间戳（毫秒）；空结果时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub representative_time_ms: Option<u64>,
    /// 单帧紧贴文字的行框列表；多帧自动框选结果默认为空。
    #[serde(default)]
    pub line_boxes: Vec<RoiDto>,
}

// ---------------------------------------------------------------------------
// 工字字幕锚点行 / VAD 引导分析 / 当前帧多锚点实时探测
// ---------------------------------------------------------------------------

/// 工字字幕锚点行 DTO（对应 `ocr_core::types::SubtitleAnchorLine`）。
///
/// 两轴拓展系数保持 `f64`，显式 `null` 天然反序列化失败，保留前端契约。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleAnchorLineDto {
    /// 1-based 锚点序号。
    pub id: u32,
    /// 归一化水平中心点 `[0.0, 1.0]`。
    pub cx: f64,
    /// 归一化行中心纵坐标 `[0.0, 1.0]`。
    pub cy: f64,
    /// 归一化字幕行高 `(0.0, 1.0]`。
    pub height: f64,
    /// 可选语种标签（如 `"zh"` / `"en"` / `"ja"` / `"ko"`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// 去重紧贴横向拓展系数（相对行高）。
    pub dedup_expand_x: f64,
    /// 去重纵向拓展系数（相对行高）。
    pub dedup_expand_y: f64,
    /// 可选整行安全宽带（全片多帧并集产出）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vlm_safe_roi: Option<RoiDto>,
}

impl Default for SubtitleAnchorLineDto {
    fn default() -> Self {
        SubtitleAnchorLine::default().into()
    }
}

impl From<SubtitleAnchorLine> for SubtitleAnchorLineDto {
    fn from(line: SubtitleAnchorLine) -> Self {
        Self {
            id: line.id,
            cx: line.cx,
            cy: line.cy,
            height: line.height,
            language: line.language,
            dedup_expand_x: line.dedup_expand_x,
            dedup_expand_y: line.dedup_expand_y,
            vlm_safe_roi: line.vlm_safe_roi.map(RoiDto::from),
        }
    }
}

impl TryFrom<SubtitleAnchorLineDto> for SubtitleAnchorLine {
    type Error = OcrError;

    fn try_from(dto: SubtitleAnchorLineDto) -> Result<Self, Self::Error> {
        let line = Self {
            id: dto.id,
            cx: dto.cx,
            cy: dto.cy,
            height: dto.height,
            language: dto.language,
            dedup_expand_x: dto.dedup_expand_x,
            dedup_expand_y: dto.dedup_expand_y,
            vlm_safe_roi: dto.vlm_safe_roi.map(|roi| roi.to_roi()),
        };
        line.validate()?;
        Ok(line)
    }
}

/// 区域锚点边界专用 DTO：逐轴用 `Option<f64>` 区分「键缺省」与「显式数值」。
///
/// - 键缺省：由 `#[serde(default)]` 得 `None`，生成配置时回退全局拓展系数；
/// - 键存在但值为 `null`：`deserialize_present_f64` 直接反序列化失败。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RegionAnchorLineDto {
    pub id: u32,
    pub cx: f64,
    pub cy: f64,
    pub height: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// 缺省（`None`）回退全局横向拓展系数；显式数值保持原值。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_f64"
    )]
    pub dedup_expand_x: Option<f64>,
    /// 缺省（`None`）回退全局纵向拓展系数；显式数值保持原值。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_f64"
    )]
    pub dedup_expand_y: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vlm_safe_roi: Option<RoiDto>,
}

fn deserialize_present_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    f64::deserialize(deserializer).map(Some)
}

impl Default for RegionAnchorLineDto {
    fn default() -> Self {
        let base = SubtitleAnchorLine::default();
        Self {
            id: base.id,
            cx: base.cx,
            cy: base.cy,
            height: base.height,
            language: base.language,
            dedup_expand_x: None,
            dedup_expand_y: None,
            vlm_safe_roi: base.vlm_safe_roi.map(RoiDto::from),
        }
    }
}

impl From<SubtitleAnchorLine> for RegionAnchorLineDto {
    fn from(line: SubtitleAnchorLine) -> Self {
        Self {
            id: line.id,
            cx: line.cx,
            cy: line.cy,
            height: line.height,
            language: line.language,
            dedup_expand_x: Some(line.dedup_expand_x),
            dedup_expand_y: Some(line.dedup_expand_y),
            vlm_safe_roi: line.vlm_safe_roi.map(RoiDto::from),
        }
    }
}

impl RegionAnchorLineDto {
    /// 按全局拓展系数填充缺省轴并校验锚点合法性。
    pub fn to_anchor_line_with_expand(
        &self,
        default_expand_x: f64,
        default_expand_y: f64,
    ) -> Result<SubtitleAnchorLine, OcrError> {
        let line = SubtitleAnchorLine {
            id: self.id,
            cx: self.cx,
            cy: self.cy,
            height: self.height,
            language: self.language.clone(),
            dedup_expand_x: self.dedup_expand_x.unwrap_or(default_expand_x),
            dedup_expand_y: self.dedup_expand_y.unwrap_or(default_expand_y),
            vlm_safe_roi: self.vlm_safe_roi.as_ref().map(|roi| roi.to_roi()),
        };
        line.validate()?;
        Ok(line)
    }
}

impl TryFrom<RegionAnchorLineDto> for SubtitleAnchorLine {
    type Error = OcrError;

    fn try_from(dto: RegionAnchorLineDto) -> Result<Self, Self::Error> {
        dto.to_anchor_line_with_expand(DEFAULT_ANCHOR_EXPAND_X, DEFAULT_ANCHOR_EXPAND_Y)
    }
}

/// VAD 配置 DTO（对应 `ocr_core::vad::VadConfig`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VadConfigDto {
    /// 显式开关；`None` 表示请求未指定，由上层优先级决定是否启用。
    #[serde(default)]
    pub enabled: Option<bool>,
    pub threshold: f32,
    pub hysteresis: f32,
    pub min_speech_ms: u64,
    pub min_silence_ms: u64,
    pub pad_ms: u64,
}

impl Default for VadConfigDto {
    fn default() -> Self {
        let cfg = VadConfig::default();
        Self {
            enabled: None,
            threshold: cfg.threshold,
            hysteresis: cfg.hysteresis,
            min_speech_ms: cfg.min_speech_ms,
            min_silence_ms: cfg.min_silence_ms,
            pad_ms: cfg.pad_ms,
        }
    }
}

impl From<VadConfig> for VadConfigDto {
    fn from(cfg: VadConfig) -> Self {
        Self {
            enabled: Some(cfg.enabled),
            threshold: cfg.threshold,
            hysteresis: cfg.hysteresis,
            min_speech_ms: cfg.min_speech_ms,
            min_silence_ms: cfg.min_silence_ms,
            pad_ms: cfg.pad_ms,
        }
    }
}

impl TryFrom<VadConfigDto> for VadConfig {
    type Error = OcrError;

    fn try_from(dto: VadConfigDto) -> Result<Self, Self::Error> {
        let cfg = Self {
            // 与共享 core 默认值一致：DTO 未显式指定开关时回退默认开启；显式 Some(false) 保留关闭。
            enabled: dto.enabled.unwrap_or(VadConfig::default().enabled),
            threshold: dto.threshold,
            hysteresis: dto.hysteresis,
            min_speech_ms: dto.min_speech_ms,
            min_silence_ms: dto.min_silence_ms,
            pad_ms: dto.pad_ms,
        };
        cfg.validate()?;
        Ok(cfg)
    }
}

/// VAD 引导一键分析字幕行锚点请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzeSubtitleAnchorsRequest {
    /// 目标视频路径；兼容 `video_path` 别名。
    #[serde(alias = "video_path")]
    pub path: String,
    /// 识别模式；缺省时回退全局设置 `settings.run.mode`。
    #[serde(default)]
    pub mode: Option<OcrMode>,
    /// 是否尝试使用 VAD 引导抽样；缺省回退到 `vad.enabled`，再缺省为 `true`。
    #[serde(default)]
    pub use_vad: Option<bool>,
    /// VAD 参数；缺省使用默认 `VadConfig`，其中 `enabled` 可显式覆盖 VAD 开关。
    #[serde(default)]
    pub vad: Option<VadConfigDto>,
    /// 第一阶段抽样帧数；缺省使用 core 默认值。
    #[serde(default)]
    pub initial_samples: Option<usize>,
    /// 两阶段抽样总上限；缺省使用 core 默认值。
    #[serde(default)]
    pub max_samples: Option<usize>,
    /// 避开片头片尾的比例；缺省使用 core 默认值。
    #[serde(default)]
    pub trim_edge_ratio: Option<f64>,
    #[serde(default)]
    pub ffmpeg_path: Option<String>,
    #[serde(default)]
    pub ffprobe_path: Option<String>,
}

impl AnalyzeSubtitleAnchorsRequest {
    /// 有效 VAD 开关优先级：顶层 `use_vad` 显式值 > 嵌套 `vad.enabled` 显式值 > 默认 `true`。
    pub fn vad_enabled(&self) -> bool {
        self.use_vad
            .or_else(|| self.vad.as_ref().and_then(|cfg| cfg.enabled))
            .unwrap_or(true)
    }
}

/// VAD 引导一键分析字幕行锚点结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalyzeSubtitleAnchorsResult {
    #[serde(default)]
    pub lines: Vec<SubtitleAnchorLineDto>,
    /// 按 `lines` 同步映射出的兼容区域列表（可直接回填前端 `SubtitleRegion[]`）。
    #[serde(default)]
    pub regions: Vec<SubtitleRegionDto>,
    /// 超过 `MAX_SUBTITLE_REGIONS` 被截断的锚点行数量（与 `low_confidence` 独立）。
    #[serde(default)]
    pub truncated_line_count: usize,
    #[serde(default)]
    pub sampled_frames: usize,
    #[serde(default)]
    pub used_vad_guidance: bool,
    #[serde(default)]
    pub used_high_recall_fallback: bool,
    #[serde(default)]
    pub low_confidence: bool,
    #[serde(default)]
    pub elapsed_ms: u64,
    /// 低置信时给前端的回退提示文案。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_hint: Option<String>,
    /// 命中保留锚点行最具代表性抽样帧时间戳（毫秒）；无命中时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub representative_time_ms: Option<u64>,
}

/// 当前帧多锚点实时探测请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeFrameAnchorsRequest {
    /// 目标视频路径；兼容 `video_path` 别名。
    #[serde(alias = "video_path")]
    pub path: String,
    pub time_ms: u64,
    #[serde(default)]
    pub anchors: Vec<SubtitleAnchorLineDto>,
    #[serde(default)]
    pub ffmpeg_path: Option<String>,
    #[serde(default)]
    pub ffprobe_path: Option<String>,
}

/// 单个锚点在当前帧的探测结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameAnchorProbeItemDto {
    pub anchor_id: u32,
    #[serde(default)]
    pub matched: bool,
    /// 当前帧紧贴文字的去重框。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_roi: Option<RoiDto>,
    /// 当前帧送 VLM 的安全保宽框。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_roi: Option<RoiDto>,
    #[serde(default)]
    pub matched_boxes: Vec<AutoRoiBoxDto>,
}

/// 当前帧多锚点实时探测结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeFrameAnchorsResult {
    pub time_ms: u64,
    #[serde(default)]
    pub items: Vec<FrameAnchorProbeItemDto>,
    #[serde(default)]
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheDirInfoDto {
    pub path: String,
    pub is_portable: bool,
    pub is_custom: bool,
    pub size_bytes: u64,
    pub task_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClearCacheResultDto {
    pub freed_bytes: u64,
    pub removed_count: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AspectRequest {
    pub reference: VideoMetaDto,
    #[serde(default)]
    pub batch: Vec<VideoMetaDto>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SmokeRequest {
    pub api: ApiSettings,
    pub mode: OcrMode,
    #[serde(default)]
    pub preview_jpeg_base64: Option<String>,
    /// 测试连接覆盖的代理地址；显式空串表示直连，缺省时使用 `api.proxy_url`。
    #[serde(default)]
    pub proxy_url: Option<String>,
    /// 测试连接代理开关覆盖；显式 `false` 时强制直连。
    #[serde(default)]
    pub proxy_enabled: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EnqueueTasksRequest {
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    #[serde(default)]
    pub roi: Option<RoiDto>,
    /// 主框区字幕位置标签（默认 `an2`）。
    #[serde(default)]
    pub primary_alignment: SubtitleAlignment,
    /// 副框区（双层字幕场景）。
    #[serde(default)]
    pub secondary_roi: Option<RoiDto>,
    /// 副框区字幕位置标签（默认 `an8`）。
    #[serde(default = "default_secondary_alignment")]
    pub secondary_alignment: SubtitleAlignment,
    /// 主框区字幕首尾包装；旧前端缺省为空包装。
    #[serde(default)]
    pub primary_wrap: SubtitleWrap,
    /// 副框区字幕首尾包装。
    #[serde(default)]
    pub secondary_wrap: SubtitleWrap,
    /// 多字幕框配置（最多 6 个，camelCase 字段）；为空时回退 `roi` / `secondary_roi`。
    #[serde(default)]
    pub regions: Vec<SubtitleRegionDto>,
    /// 旧单框 `roi` 路径的视觉样式筛选规则；`regions` 非空时不得设置。
    #[serde(default, alias = "styleRule", skip_serializing_if = "Option::is_none")]
    pub style_rule: Option<String>,
    /// 传入后对该批视频使用内封 PGS 字幕轨直出 OCR（0-based）。
    #[serde(default)]
    pub pgs_subtitle_index: Option<usize>,
    #[serde(default)]
    pub run: RunSettings,
    #[serde(default)]
    pub export: ExportSettings,
}

impl EnqueueTasksRequest {
    /// 校验多字幕框配置及旧式主/副 ROI（含可选工字锚点），非法配置在入队前拒绝。
    pub fn validate_regions(&self) -> IpcResult<()> {
        validate_optional_roi(self.roi.as_ref(), "主字幕区域")?;
        validate_optional_roi(self.secondary_roi.as_ref(), "副字幕区域")?;
        validate_subtitle_regions(&self.regions)?;
        validate_top_level_style_rule(
            self.style_rule.as_deref(),
            self.roi.as_ref(),
            &self.regions,
            self.pgs_subtitle_index,
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TaskIdRequest {
    pub task_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RemoveTaskRequest {
    pub task_id: String,
    #[serde(default)]
    pub delete_dir: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct LogsRequest {
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub level: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExportLogsRequest {
    pub path: PathBuf,
}

pub fn path_to_string(path: &Path) -> String {
    path.display().to_string()
}

// ---------------------------------------------------------------------------
// 字幕校对工作台（Milestone 3B-1）
// ---------------------------------------------------------------------------

/// 一条带时间的字幕；`text` 保留 `\n` 与 `{\anN}` 位置标签。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitleCueDto {
    /// 1-based 序号。
    pub index: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleFormat {
    Srt,
    Ass,
    Vtt,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SaveSubtitleRequest {
    pub path: String,
    pub format: SubtitleFormat,
    #[serde(default)]
    pub cues: Vec<SubtitleCueDto>,
    /// 是否写入 UTF-8 BOM（默认否）。
    #[serde(default)]
    pub bom: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LoadSubtitleResult {
    pub path: String,
    pub cues: Vec<SubtitleCueDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SaveSubtitleResult {
    pub path: String,
    pub cue_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct DictionaryInfoDto {
    pub code: String,
    pub name: String,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub word_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DictionaryListDto {
    pub install_dir: String,
    pub dictionaries: Vec<DictionaryInfoDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadDictionaryResult {
    pub code: String,
    pub path: String,
    pub word_count: usize,
    pub file_size_bytes: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SpellcheckRequest {
    pub lang_code: String,
    #[serde(default)]
    pub cues: Vec<SubtitleCueDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpellcheckIssueDto {
    pub cue_index: usize,
    pub word: String,
    /// 词在 `text` 中的起始字符下标（Unicode 标量，含 0）。
    pub start_char: usize,
    /// 结束字符下标（不含）。
    pub end_char: usize,
    pub suggestions: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SpellcheckResult {
    pub issues: Vec<SpellcheckIssueDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewCategory {
    Spelling,
    Grammar,
    Punctuation,
    Casing,
    Other,
}

impl ReviewCategory {
    /// 宽松解析模型输出；未知类别归入 `other`。
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "spelling" | "spell" | "typo" => Self::Spelling,
            "grammar" => Self::Grammar,
            "punctuation" | "punct" => Self::Punctuation,
            "casing" | "case" | "capitalization" => Self::Casing,
            _ => Self::Other,
        }
    }
}

impl<'de> Deserialize<'de> for ReviewCategory {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::parse(&raw))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSuggestionDto {
    pub id: String,
    pub cue_index: usize,
    pub category: ReviewCategory,
    pub before: String,
    pub after: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StartAiReviewRequest {
    #[serde(default)]
    pub cues: Vec<SubtitleCueDto>,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub model_override: Option<String>,
    #[serde(default)]
    pub batch_size: Option<usize>,
    /// 本次审阅并发请求数；缺省使用 `settings.review_concurrency`，钳制到 1~32。
    #[serde(default)]
    pub concurrency: Option<usize>,
    #[serde(default)]
    pub language: Option<String>,
    /// 仅重试指定批次（0-based `batch_index`）；缺省审阅全部批次。
    #[serde(default)]
    pub batch_indices: Option<Vec<usize>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StartAiReviewResult {
    pub review_id: String,
    pub total_batches: usize,
}

/// `proof://review_progress` 事件负载；token 计数为本次审阅累计值。
#[derive(Debug, Clone, Serialize)]
pub struct ReviewProgressPayload {
    pub review_id: String,
    pub batch_index: usize,
    pub total_batches: usize,
    pub suggestions: Vec<ReviewSuggestionDto>,
    pub tokens: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub done: bool,
    pub cancelled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_settings_debug_masks_key() {
        let api = ApiSettings {
            api_key: "sk-1234567890abcdef".into(),
            ..Default::default()
        };
        let dbg = format!("{api:?}");
        assert!(!dbg.contains("sk-1234567890abcdef"), "{dbg}");
        assert!(dbg.contains("sk-1***cdef"), "{dbg}");
    }

    #[test]
    fn error_codes_map_from_core() {
        let err = IpcError::from(OcrError::MissingDependency("未找到 ffmpeg".into()));
        assert_eq!(err.code, "ffmpeg_missing");
        let err = IpcError::from(OcrError::Api("boom".into()));
        assert_eq!(err.code, "api");
        assert!(err.hint.is_some());
    }

    #[test]
    fn run_settings_defaults_are_practical_sweet_spot() {
        let run = RunSettings::default();
        assert_eq!(run.batch_size, 8);
        assert_eq!(run.stitch_width, 1024);
        assert!(run.target_language.is_none());
        assert_eq!(ApiSettings::default().concurrency, 12);
        assert_eq!(run.mode, OcrMode::Auto);
    }

    #[test]
    fn legacy_run_settings_missing_target_language_deserialize() {
        let legacy = serde_json::json!({
            "fps": 2.0,
            "dedup_mode": "iou",
            "iou_threshold": 0.8,
            "mad_threshold": 0.02,
            "stitch_width": 1280,
            "batch_size": 18,
            "mode": "foreign"
        });
        let run: RunSettings = serde_json::from_value(legacy).unwrap();
        assert_eq!(run.mode, OcrMode::En);
        assert!(run.target_language.is_none());

        // 新字段序列化后可选读取。
        let run = RunSettings {
            target_language: Some("韩语".into()),
            ..RunSettings::default()
        };
        let back: RunSettings =
            serde_json::from_str(&serde_json::to_string(&run).unwrap()).unwrap();
        assert_eq!(back.target_language.as_deref(), Some("韩语"));
    }

    #[test]
    fn legacy_run_settings_missing_text_det_dedup_defaults_true() {
        let legacy = serde_json::json!({
            "fps": 2.0,
            "dedup_mode": "iou",
            "iou_threshold": 0.8,
            "mad_threshold": 0.02,
            "stitch_width": 1280,
            "batch_size": 18,
            "mode": "auto"
        });
        let run: RunSettings = serde_json::from_value(legacy).unwrap();
        assert!(run.text_det_dedup);

        let explicit: RunSettings = serde_json::from_value(serde_json::json!({
            "fps": 2.0,
            "dedup_mode": "iou",
            "iou_threshold": 0.8,
            "mad_threshold": 0.02,
            "stitch_width": 1280,
            "batch_size": 18,
            "mode": "auto",
            "text_det_dedup": false
        }))
        .unwrap();
        assert!(!explicit.text_det_dedup);
    }

    #[test]
    fn preview_request_accepts_auto_mode_and_target_language() {
        let req: PreviewOcrFrameRequest = serde_json::from_value(serde_json::json!({
            "path": "/v/a.mp4",
            "timestamp_sec": 1.5,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "mode": "auto",
            "target_language": "日语"
        }))
        .unwrap();
        assert_eq!(req.mode, Some(OcrMode::Auto));
        assert_eq!(req.target_language.as_deref(), Some("日语"));

        // 旧前端缺少新字段时安全回退。
        let legacy: PreviewOcrFrameRequest = serde_json::from_value(serde_json::json!({
            "path": "/v/a.mp4",
            "timestamp_sec": 1.5,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1}
        }))
        .unwrap();
        assert!(legacy.mode.is_none());
        assert!(legacy.target_language.is_none());
    }

    #[test]
    fn run_settings_ranges_are_checked() {
        let mut run = RunSettings::default();
        assert!(run.validate().is_ok());
        run.fps = 10.0;
        assert!(run.validate().is_ok());
        run.fps = 10.5;
        assert!(run.validate().is_err());
        run = RunSettings::default();
        run.batch_size = 3;
        assert!(run.validate().is_err());
        run.batch_size = 4;
        assert!(run.validate().is_ok());
        run.batch_size = 30;
        assert!(run.validate().is_ok());
        run.batch_size = 31;
        assert!(run.validate().is_err());
        // 与 ocr-core 的 512..=4096 对齐。
        run = RunSettings::default();
        run.stitch_width = 256;
        assert!(run.validate().is_err());
        run.stitch_width = 512;
        assert!(run.validate().is_ok());
        run.stitch_width = 4097;
        assert!(run.validate().is_err());
    }

    #[test]
    fn run_settings_phase3_defaults_backfill_and_vad_partial_json() {
        let legacy = serde_json::json!({
            "fps": 2.0,
            "dedup_mode": "iou",
            "iou_threshold": 0.8,
            "mad_threshold": 0.02,
            "stitch_width": 1280,
            "batch_size": 18,
            "mode": "auto"
        });
        let run: RunSettings = serde_json::from_value(legacy).unwrap();
        assert_eq!(run.min_duration_ms, 100);
        assert_eq!(run.end_time_mode, EndTimeMode::NextFrame);
        assert_eq!(run.min_gap_ms, 1);
        assert_eq!(run.pixel_diff_thresh, 25);
        assert_eq!(run.anchor_expand_x, DEFAULT_ANCHOR_EXPAND_X as f32);
        assert_eq!(run.anchor_expand_y, DEFAULT_ANCHOR_EXPAND_Y as f32);
        assert_eq!(run.vad, VadConfig::default());
        run.validate().expect("旧配置补齐默认值后应通过校验");

        let value = serde_json::to_value(&run).unwrap();
        assert_eq!(value["end_time_mode"], "next_frame");
        let vad = value["vad"].as_object().expect("vad 应序列化为对象");
        for key in [
            "enabled",
            "threshold",
            "hysteresis",
            "min_speech_ms",
            "min_silence_ms",
            "pad_ms",
        ] {
            assert!(vad.contains_key(key), "vad 缺少字段 {key}: {value}");
        }
        assert_eq!(vad["enabled"], true);

        // 局部 vad JSON 只写 enabled，其余 5 项回退 core 默认。
        let partial: RunSettings = serde_json::from_value(serde_json::json!({
            "fps": 2.0,
            "dedup_mode": "iou",
            "iou_threshold": 0.8,
            "mad_threshold": 0.02,
            "stitch_width": 1280,
            "batch_size": 18,
            "mode": "auto",
            "end_time_mode": "last_frame",
            "vad": { "enabled": true }
        }))
        .unwrap();
        assert_eq!(partial.end_time_mode, EndTimeMode::LastFrame);
        assert!(partial.vad.enabled);
        let defaults = VadConfig::default();
        assert_eq!(partial.vad.threshold, defaults.threshold);
        assert_eq!(partial.vad.hysteresis, defaults.hysteresis);
        assert_eq!(partial.vad.min_speech_ms, defaults.min_speech_ms);
        assert_eq!(partial.vad.min_silence_ms, defaults.min_silence_ms);
        assert_eq!(partial.vad.pad_ms, defaults.pad_ms);
        partial.validate().expect("局部 vad JSON 补齐后应通过校验");
    }

    #[test]
    fn run_settings_phase3_rejects_invalid_ranges_and_vad() {
        let mut run = RunSettings {
            fps: 10.5,
            ..RunSettings::default()
        };
        assert!(run.validate().is_err());
        run.fps = f32::NAN;
        assert!(run.validate().is_err());
        run.fps = 10.0;
        assert!(run.validate().is_ok());
        run.fps = 1.0;
        assert!(run.validate().is_ok());

        let mut run = RunSettings {
            min_duration_ms: 10_001,
            ..RunSettings::default()
        };
        assert!(run.validate().is_err());
        run.min_duration_ms = 10_000;
        assert!(run.validate().is_ok());

        let mut run = RunSettings {
            min_gap_ms: 5_001,
            ..RunSettings::default()
        };
        assert!(run.validate().is_err());
        run.min_gap_ms = 5_000;
        assert!(run.validate().is_ok());

        let mut run = RunSettings {
            anchor_expand_x: f32::NAN,
            ..RunSettings::default()
        };
        assert!(run.validate().is_err());
        run.anchor_expand_x = -0.01;
        assert!(run.validate().is_err());
        run.anchor_expand_x = MAX_ANCHOR_EXPAND_RATIO as f32 + 0.01;
        assert!(run.validate().is_err());
        run = RunSettings::default();
        run.anchor_expand_y = f32::INFINITY;
        assert!(run.validate().is_err());
        run.anchor_expand_y = MAX_ANCHOR_EXPAND_RATIO as f32;
        assert!(run.validate().is_ok());

        // 即使 VAD 关闭，非法参数仍须被拒绝。
        let mut run = RunSettings::default();
        run.vad.enabled = false;
        run.vad.threshold = 0.01;
        assert!(run.validate().is_err());
    }

    #[test]
    fn run_settings_pre_ocr_filter_legacy_default_roundtrip_and_validation() {
        use ocr_core::config::{PreOcrFilterConfig, PreOcrFilterMode};

        // 旧 settings.json 不含 pre_ocr_filter：反序列化回退默认 Observe。
        let legacy = serde_json::json!({
            "fps": 2.0,
            "dedup_mode": "iou",
            "iou_threshold": 0.8,
            "mad_threshold": 0.02,
            "stitch_width": 1280,
            "batch_size": 18,
            "mode": "auto"
        });
        let run: RunSettings = serde_json::from_value(legacy).unwrap();
        assert_eq!(run.pre_ocr_filter, PreOcrFilterConfig::default());
        assert_eq!(run.pre_ocr_filter.mode, PreOcrFilterMode::Observe);
        run.validate().expect("旧配置补齐默认过滤参数后应通过校验");

        // 序列化包含完整 pre_ocr_filter 配置。
        let value = serde_json::to_value(&run).unwrap();
        let filter = value["pre_ocr_filter"]
            .as_object()
            .expect("pre_ocr_filter 应序列化为对象");
        for key in [
            "mode",
            "box_visual_gate",
            "weak_speech_prob_thresh",
            "audio_window_margin_ms",
            "min_speech_coverage",
            "strong_det_conf",
            "neg_det_conf_max",
            "neg_max_prob_max",
            "max_neg_valid_det_frames",
            "neg_horizontal_coverage_max",
        ] {
            assert!(filter.contains_key(key), "缺少字段 {key}: {value}");
        }
        assert_eq!(filter["mode"], "observe");
        assert_eq!(filter["box_visual_gate"], "off");

        // Enforce / Off 往返保持。
        for (mode, raw) in [
            (PreOcrFilterMode::Enforce, "enforce"),
            (PreOcrFilterMode::Off, "off"),
        ] {
            let run = RunSettings {
                pre_ocr_filter: PreOcrFilterConfig {
                    mode,
                    ..PreOcrFilterConfig::default()
                },
                ..RunSettings::default()
            };
            let json = serde_json::to_value(&run).unwrap();
            assert_eq!(json["pre_ocr_filter"]["mode"], raw);
            let back: RunSettings = serde_json::from_value(json).unwrap();
            assert_eq!(back.pre_ocr_filter.mode, mode);
            assert!(back.validate().is_ok());
        }

        // 非法配置必须由 RunSettings.validate 拒绝。
        let mut run = RunSettings::default();
        run.pre_ocr_filter.weak_speech_prob_thresh = 1.5;
        assert!(run.validate().is_err());

        let mut run = RunSettings::default();
        run.pre_ocr_filter.neg_det_conf_max = 0.70;
        run.pre_ocr_filter.strong_det_conf = 0.60;
        assert!(run.validate().is_err());

        let mut run = RunSettings::default();
        run.pre_ocr_filter.audio_window_margin_ms = 5_001;
        assert!(run.validate().is_err());
    }

    #[test]
    fn run_settings_box_visual_gate_legacy_default_and_roundtrip() {
        use ocr_core::config::{BoxVisualGateProfile, PreOcrFilterConfig};

        // 旧 settings.json 完全不含 pre_ocr_filter/box_visual_gate：回退 Off。
        let legacy = serde_json::json!({
            "fps": 2.0,
            "dedup_mode": "iou",
            "iou_threshold": 0.8,
            "mad_threshold": 0.02,
            "stitch_width": 1280,
            "batch_size": 18,
            "mode": "auto"
        });
        let run: RunSettings = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            run.pre_ocr_filter.box_visual_gate,
            BoxVisualGateProfile::Off
        );
        run.validate()
            .expect("旧配置补齐默认 box_visual_gate 后应通过校验");

        // 已存在 pre_ocr_filter 但缺少 box_visual_gate 的旧配置也应回退 Off。
        let legacy_filter = serde_json::json!({
            "fps": 2.0,
            "dedup_mode": "iou",
            "iou_threshold": 0.8,
            "mad_threshold": 0.02,
            "stitch_width": 1280,
            "batch_size": 18,
            "mode": "auto",
            "pre_ocr_filter": { "mode": "enforce" }
        });
        let run: RunSettings = serde_json::from_value(legacy_filter).unwrap();
        assert_eq!(
            run.pre_ocr_filter.box_visual_gate,
            BoxVisualGateProfile::Off
        );
        run.validate()
            .expect("缺少 box_visual_gate 的旧 pre_ocr_filter 应通过校验");

        // 显式档位序列化/反序列化往返保持，并通过校验。
        for (profile, raw) in [
            (BoxVisualGateProfile::Off, "off"),
            (BoxVisualGateProfile::Conservative, "conservative"),
            (BoxVisualGateProfile::Balanced, "balanced"),
            (BoxVisualGateProfile::Strict, "strict"),
        ] {
            let run = RunSettings {
                pre_ocr_filter: PreOcrFilterConfig {
                    box_visual_gate: profile,
                    ..PreOcrFilterConfig::default()
                },
                ..RunSettings::default()
            };
            let json = serde_json::to_value(&run).unwrap();
            assert_eq!(json["pre_ocr_filter"]["box_visual_gate"], raw);
            let back: RunSettings = serde_json::from_value(json).unwrap();
            assert_eq!(back.pre_ocr_filter.box_visual_gate, profile);
            assert!(back.validate().is_ok(), "box_visual_gate={raw} 应通过校验");
        }
    }

    #[test]
    fn api_settings_concurrency_accepts_widened_bounds() {
        let mut api = ApiSettings {
            base_url: "https://example.com/v1".into(),
            api_key: "k".into(),
            model: "m".into(),
            ..Default::default()
        };
        api.concurrency = 1;
        assert!(api.validate().is_ok());
        api.concurrency = 32;
        assert!(api.validate().is_ok());
        api.concurrency = 0;
        assert!(api.validate().is_err());
        api.concurrency = 33;
        assert!(api.validate().is_err());
    }

    #[test]
    fn report_batches_done_uses_skipped_plus_run() {
        let cases = [
            (0, 2, 10, 2),  // 新跑中途暂停
            (6, 4, 10, 10), // 续跑完成
            (0, 8, 10, 8),  // 部分失败
            (8, 5, 10, 10), // 上限保护
        ];
        for (skipped, run, total, expected) in cases {
            let report = PipelineReportDto {
                batches_total: total,
                batches_skipped: skipped,
                batches_run: run,
                ..Default::default()
            };
            assert_eq!(report.batches_done(), expected, "{skipped}+{run}/{total}");
        }
    }

    #[test]
    fn pipeline_report_regions_roundtrip_and_legacy_default() {
        let dto = PipelineReportDto {
            regions: vec![
                RegionPipelineReportDto {
                    slot: 1,
                    kind: "anchor".into(),
                    det_frames: 120,
                    blank_frames_filtered: 30,
                    cloud_keyframes: 90,
                    cloud_batches: 5,
                    segments_exported: 17,
                    pre_ocr_mode: "observe".into(),
                    pre_ocr_filtered: 0,
                    pre_ocr_would_filter: 3,
                    pre_ocr_visual_rescued: 2,
                    pre_ocr_weak_speech_rescued: 1,
                    ..Default::default()
                },
                RegionPipelineReportDto {
                    slot: 2,
                    kind: "box".into(),
                    det_frames: 80,
                    blank_frames_filtered: 10,
                    cloud_keyframes: 60,
                    cloud_batches: 4,
                    segments_exported: 9,
                    pre_ocr_mode: "enforce".into(),
                    pre_ocr_filtered: 4,
                    pre_ocr_would_filter: 4,
                    pre_ocr_visual_rescued: 1,
                    pre_ocr_weak_speech_rescued: 2,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(value["regions"][0]["slot"], 1);
        assert_eq!(value["regions"][0]["kind"], "anchor");
        assert_eq!(value["regions"][0]["det_frames"], 120);
        assert_eq!(value["regions"][0]["pre_ocr_mode"], "observe");
        assert_eq!(value["regions"][0]["pre_ocr_filtered"], 0);
        assert_eq!(value["regions"][0]["pre_ocr_would_filter"], 3);
        assert_eq!(value["regions"][0]["pre_ocr_visual_rescued"], 2);
        assert_eq!(value["regions"][0]["pre_ocr_weak_speech_rescued"], 1);
        assert_eq!(value["regions"][1]["kind"], "box");
        assert_eq!(value["regions"][1]["pre_ocr_mode"], "enforce");
        assert_eq!(value["regions"][1]["pre_ocr_filtered"], 4);
        assert_eq!(value["regions"][1]["pre_ocr_would_filter"], 4);
        assert_eq!(value["regions"][1]["pre_ocr_visual_rescued"], 1);
        assert_eq!(value["regions"][1]["pre_ocr_weak_speech_rescued"], 2);
        let back: PipelineReportDto = serde_json::from_value(value).unwrap();
        assert_eq!(back.regions, dto.regions);

        // 旧版 JSON 不含 regions 字段：序列化应省略空列表，反序列化缺省为空。
        let legacy = serde_json::to_value(PipelineReportDto::default()).unwrap();
        assert!(legacy.get("regions").is_none());
        let back: PipelineReportDto = serde_json::from_value(legacy).unwrap();
        assert!(back.regions.is_empty());

        // 旧版区域诊断 JSON 不含 pre_ocr_* 字段：逐项回退空串/0。
        let legacy_region: RegionPipelineReportDto = serde_json::from_value(serde_json::json!({
            "slot": 1,
            "kind": "anchor",
            "det_frames": 10,
            "blank_frames_filtered": 2,
            "cloud_keyframes": 8,
            "cloud_batches": 1,
            "segments_exported": 3
        }))
        .unwrap();
        assert_eq!(legacy_region.pre_ocr_mode, "");
        assert_eq!(legacy_region.pre_ocr_filtered, 0);
        assert_eq!(legacy_region.pre_ocr_would_filter, 0);
        assert_eq!(legacy_region.pre_ocr_visual_rescued, 0);
        assert_eq!(legacy_region.pre_ocr_weak_speech_rescued, 0);
    }

    #[test]
    fn secrets_are_redacted_from_logs_and_errors() {
        let key = "sk-1234567890abcdef";
        let text = format!("HTTP 401：{{\"error\":\"invalid key {key}\"}}");
        let redacted = redact_secret(&text, key);
        assert!(!redacted.contains(key), "{redacted}");
        assert!(redacted.contains("sk-1***cdef"), "{redacted}");

        let err = redact_ipc_error(IpcError::new("api", text.clone()), key);
        assert!(!err.message.contains(key), "{err:?}");
        // 空串 / 纯空白密钥不参与替换；1~5 位非空短密钥统一脱敏为 "***"。
        assert_eq!(redact_secret("abc", ""), "abc");
        assert_eq!(redact_secret("abc", "   "), "abc");
        for short_key in ["k", "ab", "abc", "abcd", "12345"] {
            let msg = format!("Authorization: Bearer {short_key} failed");
            let masked = redact_secret(&msg, short_key);
            assert!(!masked.contains(short_key), "{short_key} -> {masked}");
            assert_eq!(masked, "Authorization: Bearer *** failed");
        }
        assert_eq!(redact_secret("key=123456", "123456"), "key=******");
    }

    #[test]
    fn builtin_sample_is_jpeg() {
        assert!(BUILTIN_SAMPLE_JPEG.starts_with(&[0xFF, 0xD8]));
        // 测试连接样图必须满足 VLM 最小宽高（千问/豆包要求 > 10px）。
        let img = image::load_from_memory(BUILTIN_SAMPLE_JPEG).expect("内置样图应可解码");
        assert!(
            img.width() >= 32 && img.height() >= 32,
            "内置样图尺寸过小：{}x{}",
            img.width(),
            img.height()
        );
    }

    #[test]
    fn legacy_settings_json_keeps_defaults_for_new_fields() {
        // 模拟升级前写下的 settings.json：只含旧字段。
        let legacy = serde_json::json!({
            "api": {
                "base_url": "https://example.com/v1",
                "api_key": "sk-legacy-123456",
                "model": "old-model",
                "concurrency": 4,
                "timeout_secs": 120,
                "json_object": true
            }
        });
        let settings: Settings = serde_json::from_value(legacy).unwrap();
        assert!(settings.api.disable_thinking, "旧配置应默认关闭思考");
        assert!(settings.api.extra_body.is_none());
        assert!(settings.custom_cache_dir.is_none());
        assert!(!settings.auto_clean_frames);
        assert!(settings.cost_per_million_tokens.is_none());
        // 多供应商 / 分离单价字段在旧配置下必须安全回退。
        assert!(settings.profiles.is_empty());
        assert!(settings.active_ocr_profile_id.is_none());
        assert!(settings.active_review_profile_id.is_none());
        assert!(settings.input_cost_per_million.is_none());
        assert!(settings.output_cost_per_million.is_none());
        assert_eq!(settings.currency, "CNY");
        assert!(settings.api.rpm.is_none());
        // AI 审阅并发/批量设置在旧配置下回退新默认值。
        assert_eq!(settings.review_concurrency, 6);
        assert_eq!(settings.review_batch_size, 20);
        // 预览字幕对照字号在旧配置下回退默认 20。
        assert_eq!(settings.preview_comparison_font_size, 20);

        // 旧版进度事件缺少新字段时也必须能反序列化。
        let payload: ProgressPayload = serde_json::from_value(serde_json::json!({
            "task_id": "t1",
            "stage": "recognize",
            "frames_extracted": 10,
            "frames_kept": 8,
            "batches_done": 2,
            "batches_total": 4,
            "tokens": 100
        }))
        .unwrap();
        assert_eq!(payload.status, TaskStatus::Waiting);
        assert_eq!(payload.failed_batches, 0);
        assert!(payload.failed_batch_indices.is_empty());
        assert_eq!(payload.prompt_tokens, 0);
        assert_eq!(payload.completion_tokens, 0);
    }

    #[test]
    fn proxy_debug_and_validation_never_leak_credentials() {
        for proxy in [
            "http://alice:supersecret@127.0.0.1:7890",
            "socks4://alice:supersecret@127.0.0.1:1080",
            "http://alice:supersecret@127.0.0.1:badport",
        ] {
            let api = ApiSettings {
                base_url: "https://example.com/v1".into(),
                api_key: "k".into(),
                model: "m".into(),
                proxy_url: proxy.into(),
                proxy_enabled: true,
                ..Default::default()
            };
            let dbg = format!("{api:?}");
            assert!(!dbg.contains("alice"), "{dbg}");
            assert!(!dbg.contains("supersecret"), "{dbg}");
            assert!(dbg.contains("***@127.0.0.1"), "{dbg}");

            if let Err(err) = api.validate() {
                let msg = err.to_string();
                assert!(!msg.contains("alice"), "{msg}");
                assert!(!msg.contains("supersecret"), "{msg}");
            }
        }

        // 非法代理协议必须校验失败且错误不含原始凭据。
        let bad = ApiSettings {
            base_url: "https://example.com/v1".into(),
            api_key: "k".into(),
            model: "m".into(),
            proxy_url: "socks4://alice:supersecret@127.0.0.1:1080".into(),
            proxy_enabled: true,
            ..Default::default()
        };
        let err = bad.validate().unwrap_err().to_string();
        assert!(!err.contains("alice"), "{err}");
        assert!(!err.contains("supersecret"), "{err}");
    }

    #[test]
    fn legacy_settings_missing_proxy_url_defaults_empty() {
        // 旧 settings.json 没有 proxy_url 字段：应默认空串直连，不报反序列化错误。
        let legacy = serde_json::json!({
            "api": {
                "base_url": "https://example.com/v1",
                "api_key": "sk-legacy-123456",
                "model": "old-model",
                "concurrency": 4,
                "timeout_secs": 120,
                "json_object": true
            }
        });
        let settings: Settings = serde_json::from_value(legacy).unwrap();
        assert_eq!(settings.api.proxy_url, "");
        assert!(settings.api.proxy_url_opt().is_none());
        assert!(settings.api.to_api_config().proxy_url.is_none());

        // 显式配置代理时透传到 core ApiConfig。
        let explicit: ApiSettings = serde_json::from_value(serde_json::json!({
            "base_url": "https://example.com/v1",
            "api_key": "sk-legacy-123456",
            "model": "old-model",
            "concurrency": 4,
            "timeout_secs": 120,
            "json_object": true,
            "proxy_url": "  http://127.0.0.1:7890  "
        }))
        .unwrap();
        assert_eq!(
            explicit.to_api_config().proxy_url.as_deref(),
            Some("http://127.0.0.1:7890")
        );
    }

    #[test]
    fn api_settings_proxy_enabled_migrates_from_legacy_json_and_gates_proxy() {
        // 旧 JSON 有 proxy_url 但缺 proxy_enabled：自动视为开启。
        let with_url: ApiSettings = serde_json::from_value(serde_json::json!({
            "base_url": "https://example.com/v1",
            "api_key": "sk-legacy-123456",
            "model": "m",
            "concurrency": 4,
            "timeout_secs": 120,
            "json_object": true,
            "proxy_url": "  http://127.0.0.1:7890  "
        }))
        .unwrap();
        assert!(with_url.proxy_enabled);
        assert_eq!(
            with_url.proxy_url_opt().as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            with_url.to_api_config().proxy_url.as_deref(),
            Some("http://127.0.0.1:7890")
        );

        // 旧 JSON 空/缺失 proxy_url：视为关闭。
        let empty_url: ApiSettings = serde_json::from_value(serde_json::json!({
            "base_url": "https://example.com/v1",
            "api_key": "sk-legacy-123456",
            "model": "m",
            "concurrency": 4,
            "timeout_secs": 120,
            "json_object": true
        }))
        .unwrap();
        assert!(!empty_url.proxy_enabled);
        assert!(empty_url.proxy_url_opt().is_none());

        // 新建设置默认关闭代理。
        assert!(!ApiSettings::default().proxy_enabled);
        assert!(ApiSettings::default().proxy_url_opt().is_none());

        // 显式 proxy_enabled=false：保留地址但不生效、不校验非法协议。
        let explicit_off: ApiSettings = serde_json::from_value(serde_json::json!({
            "base_url": "https://example.com/v1",
            "api_key": "sk-legacy-123456",
            "model": "m",
            "concurrency": 4,
            "timeout_secs": 120,
            "json_object": true,
            "proxy_url": "socks4://alice:supersecret@127.0.0.1:1080",
            "proxy_enabled": false
        }))
        .unwrap();
        assert!(!explicit_off.proxy_enabled);
        assert_eq!(
            explicit_off.proxy_url,
            "socks4://alice:supersecret@127.0.0.1:1080"
        );
        assert!(explicit_off.proxy_url_opt().is_none());
        assert!(explicit_off.to_api_config().proxy_url.is_none());
        assert!(explicit_off.validate().is_ok());
    }

    #[test]
    fn review_settings_defaults_and_ranges_are_checked() {
        let settings = Settings::default();
        assert_eq!(settings.review_concurrency, 6);
        assert_eq!(settings.review_batch_size, 20);
        assert!(settings.validate().is_ok());

        let mut settings = Settings::default();
        for value in [1, 6, 32] {
            settings.review_concurrency = value;
            assert!(settings.validate().is_ok());
        }
        for value in [0, 33] {
            settings.review_concurrency = value;
            assert!(settings.validate().is_err());
        }
        settings.review_concurrency = 6;
        for value in [5, 20, 200] {
            settings.review_batch_size = value;
            assert!(settings.validate().is_ok());
        }
        for value in [4, 201] {
            settings.review_batch_size = value;
            assert!(settings.validate().is_err());
        }
    }

    #[test]
    fn preview_comparison_font_size_defaults_and_clamps() {
        assert_eq!(
            Settings::default().preview_comparison_font_size,
            default_preview_comparison_font_size()
        );
        assert_eq!(default_preview_comparison_font_size(), 20);

        let mut settings = Settings::default();
        for value in [0, 1, 11] {
            settings.preview_comparison_font_size = value;
            settings.clamp_preview_comparison_font_size();
            assert_eq!(settings.preview_comparison_font_size, 12);
        }
        for value in [41, 99, u32::MAX] {
            settings.preview_comparison_font_size = value;
            settings.clamp_preview_comparison_font_size();
            assert_eq!(settings.preview_comparison_font_size, 40);
        }
        for value in [12, 20, 28, 40] {
            settings.preview_comparison_font_size = value;
            settings.clamp_preview_comparison_font_size();
            assert_eq!(settings.preview_comparison_font_size, value);
        }
    }

    #[test]
    fn start_ai_review_request_concurrency_is_optional() {
        let legacy: StartAiReviewRequest = serde_json::from_value(serde_json::json!({
            "cues": [],
            "batch_size": 20
        }))
        .unwrap();
        assert!(legacy.concurrency.is_none());

        let explicit: StartAiReviewRequest = serde_json::from_value(serde_json::json!({
            "cues": [],
            "concurrency": 8
        }))
        .unwrap();
        assert_eq!(explicit.concurrency, Some(8));
    }

    #[test]
    fn provider_profiles_roundtrip_and_sync_active_ocr() {
        let json = serde_json::json!({
            "api": {
                "base_url": "https://legacy.example.com/v1",
                "api_key": "sk-legacy-123456",
                "model": "legacy-model",
                "concurrency": 4,
                "timeout_secs": 120,
                "json_object": true
            },
            "profiles": [
                {
                    "id": "p1",
                    "name": "供应商 A",
                    "api": {
                        "base_url": "https://a.example.com/v1",
                        "api_key": "sk-a-123456",
                        "model": "model-a",
                        "concurrency": 4,
                        "timeout_secs": 120,
                        "json_object": true,
                        "rpm": 120
                    },
                    "input_cost_per_million": 2.5,
                    "output_cost_per_million": 10.0
                }
            ],
            "active_ocr_profile_id": "p1"
        });
        let mut settings: Settings = serde_json::from_value(json).unwrap();
        // 未显式给出时使用默认币种。
        assert_eq!(settings.profiles[0].currency, "CNY");
        settings.sync_active_ocr_profile();
        assert_eq!(settings.api.model, "model-a");
        assert_eq!(settings.api.rpm, Some(120));
        assert_eq!(settings.input_cost_per_million, Some(2.5));
        assert_eq!(settings.output_cost_per_million, Some(10.0));
        assert_eq!(settings.currency, "CNY");
        assert_eq!(settings.effective_api().model, "model-a");
        assert!(settings.validate().is_ok());

        // 序列化后再反序列化，配置档与顶层单价都保持稳定。
        let text = serde_json::to_string(&settings).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(back.profiles.len(), 1);
        assert_eq!(back.active_ocr_profile_id.as_deref(), Some("p1"));
        assert_eq!(back.api.model, "model-a");
    }

    #[test]
    fn active_profile_miss_falls_back_to_legacy_api() {
        let mut settings = Settings::default();
        settings.api.model = "legacy".into();
        settings.active_ocr_profile_id = Some("missing".into());
        settings.profiles.push(ProviderProfileDto {
            id: "other".into(),
            name: "other".into(),
            api: ApiSettings::default(),
            input_cost_per_million: None,
            output_cost_per_million: None,
            currency: "USD".into(),
        });
        settings.sync_active_ocr_profile();
        assert_eq!(settings.api.model, "legacy");
        assert_eq!(settings.effective_api().model, "legacy");
    }

    #[test]
    fn profile_costs_and_currency_are_validated() {
        let mut settings = Settings::default();
        let mut profile = ProviderProfileDto {
            id: "p".into(),
            name: "p".into(),
            api: ApiSettings::default(),
            input_cost_per_million: Some(1.0),
            output_cost_per_million: Some(2.0),
            currency: "USD".into(),
        };
        settings.profiles.push(profile.clone());
        assert!(settings.validate().is_ok());

        profile.input_cost_per_million = Some(-0.1);
        settings.profiles[0] = profile.clone();
        assert!(settings.validate().is_err());

        profile.input_cost_per_million = Some(f64::INFINITY);
        settings.profiles[0] = profile;
        assert!(settings.validate().is_err());

        settings.profiles[0].input_cost_per_million = Some(1.0);
        settings.profiles[0].currency = "EUR".into();
        assert!(settings.validate().is_err());

        settings.profiles[0].currency = "usd".into();
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn api_settings_passes_rpm_to_core_config() {
        let api = ApiSettings {
            rpm: Some(60),
            ..Default::default()
        };
        assert_eq!(api.to_api_config().rpm, Some(60));
    }

    #[test]
    fn task_dto_dual_roi_defaults_to_an2_and_an8() {
        // 旧前端/旧 IPC 缺少新字段时，主框 an2、无副框、副框 an8。
        let task: TaskDto = serde_json::from_value(serde_json::json!({
            "task_id": "t1",
            "path": "/v/a.mp4",
            "name": "a.mp4",
            "status": "waiting",
            "task_dir": "/tmp/t1",
            "run": {
                "fps": 2.0,
                "dedup_mode": "iou",
                "iou_threshold": 0.8,
                "mad_threshold": 0.02,
                "stitch_width": 1280,
                "batch_size": 18,
                "mode": "bilingual"
            },
            "export": { "mode": "bilingual", "encoding": "utf8" },
            "progress": {
                "frames_extracted": 0,
                "frames_kept": 0,
                "batches_done": 0,
                "batches_total": 0,
                "tokens": 0
            },
            "resumable": false
        }))
        .unwrap();
        assert_eq!(task.primary_alignment, SubtitleAlignment::An2);
        assert!(task.secondary_roi.is_none());
        assert_eq!(task.secondary_alignment, SubtitleAlignment::An8);
        assert!(task.primary_wrap.is_empty());
        assert!(task.secondary_wrap.is_empty());
        assert_eq!(task.progress.prompt_tokens, 0);
        assert_eq!(task.progress.completion_tokens, 0);
        assert!(task.regions.is_empty());
    }

    #[test]
    fn enqueue_request_regions_accept_camel_case_and_default_empty() {
        let legacy: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"]
        }))
        .unwrap();
        assert!(legacy.regions.is_empty());

        let req: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"],
            "regions": [{
                "id": "r1",
                "slot": 2,
                "roi": {"x": 0.1, "y": 0.2, "w": 0.8, "h": 0.1},
                "language": "zh",
                "detectedLanguage": "zh",
                "alignment": "an8",
                "wrap": {"prefix": "<i>", "suffix": "</i>"},
                "origin": "auto"
            }]
        }))
        .unwrap();
        assert_eq!(req.regions.len(), 1);
        let region = &req.regions[0];
        assert_eq!(region.id, "r1");
        assert_eq!(region.slot, 2);
        assert_eq!(region.language, "zh");
        assert_eq!(region.detected_language.as_deref(), Some("zh"));
        assert_eq!(region.alignment, SubtitleAlignment::An8);
        assert_eq!(region.origin.as_deref(), Some("auto"));
        let cfg = region.to_config().unwrap();
        assert_eq!(cfg.slot, 2);
        assert_eq!(cfg.alignment, SubtitleAlignment::An8);
        assert_eq!(cfg.wrap.prefix, "<i>");
        assert_eq!(cfg.wrap.suffix, "</i>");
    }

    fn anchor_region_with(anchor: Option<serde_json::Value>) -> SubtitleRegionDto {
        let mut value = serde_json::json!({
            "id": "r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "language": "auto",
            "alignment": "an2",
            "wrap": {"prefix": "", "suffix": ""}
        });
        if let Some(anchor) = anchor {
            value["anchor"] = anchor;
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn region_anchor_preserves_explicit_expand_and_falls_back_to_global() {
        let legacy = anchor_region_with(None);
        assert!(legacy.anchor.is_none());
        assert!(legacy.to_config().unwrap().anchor.is_none());

        // 未指定 dedup_expand_x/y：使用全局拓展系数。
        let region = anchor_region_with(Some(serde_json::json!({
            "id": 2,
            "cx": 0.5,
            "cy": 0.88,
            "height": 0.06,
            "language": "zh"
        })));
        assert!(region.validate().is_ok());
        let cfg = region.to_config_with_expand(0.35, 0.2).unwrap();
        let anchor = cfg.anchor.expect("锚点应透传");
        assert_eq!(anchor.id, 2);
        assert_eq!(anchor.language.as_deref(), Some("zh"));
        assert!((anchor.dedup_expand_x - 0.35).abs() < 1e-12);
        assert!((anchor.dedup_expand_y - 0.2).abs() < 1e-12);

        // 显式自定义拓展系数：保留锚点自身设置。
        let custom = anchor_region_with(Some(serde_json::json!({
            "id": 3,
            "cx": 0.4,
            "cy": 0.85,
            "height": 0.07,
            "dedup_expand_x": 0.4,
            "dedup_expand_y": 0.15
        })));
        let cfg = custom.to_config_with_expand(0.35, 0.2).unwrap();
        let anchor = cfg.anchor.expect("锚点应透传");
        assert!((anchor.dedup_expand_x - 0.4).abs() < 1e-12);
        assert!((anchor.dedup_expand_y - 0.15).abs() < 1e-12);

        // 显式写出默认值也视为用户已指定，不再被全局值覆盖。
        let explicit_default = anchor_region_with(Some(serde_json::json!({
            "id": 4,
            "cx": 0.5,
            "cy": 0.9,
            "height": 0.06,
            "dedup_expand_x": 0.1,
            "dedup_expand_y": 0.0
        })));
        let cfg = explicit_default.to_config_with_expand(0.35, 0.2).unwrap();
        let anchor = cfg.anchor.expect("锚点应透传");
        assert!((anchor.dedup_expand_x - 0.1).abs() < 1e-12);
        assert_eq!(anchor.dedup_expand_y, 0.0);
    }

    #[test]
    fn region_anchor_invalid_coordinates_are_rejected_at_enqueue_validation() {
        let bad = anchor_region_with(Some(serde_json::json!({
            "id": 1,
            "cx": 1.5,
            "cy": 0.9,
            "height": 0.06
        })));
        let err = bad.to_config().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("锚点"), "{}", err.message);
        assert!(bad.validate().is_err());

        let good = anchor_region_with(Some(serde_json::json!({
            "id": 1,
            "cx": 0.5,
            "cy": 0.9,
            "height": 0.06
        })));
        let req: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"],
            "regions": [serde_json::to_value(&good).unwrap()]
        }))
        .unwrap();
        assert!(req.validate_regions().is_ok());

        let bad_req: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"],
            "regions": [serde_json::to_value(&bad).unwrap()]
        }))
        .unwrap();
        let err = bad_req.validate_regions().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("锚点"), "{}", err.message);

        // TaskDto 入队校验同样接受合法锚点、拒绝非法锚点。
        let task_json = |region: &SubtitleRegionDto| {
            serde_json::json!({
                "task_id": "t1",
                "path": "/v/a.mp4",
                "name": "a.mp4",
                "status": "waiting",
                "task_dir": "/tmp/t1",
                "regions": [serde_json::to_value(region).unwrap()],
                "run": {
                    "fps": 2.0,
                    "dedup_mode": "iou",
                    "iou_threshold": 0.8,
                    "mad_threshold": 0.02,
                    "stitch_width": 1280,
                    "batch_size": 18,
                    "mode": "auto"
                },
                "export": {"mode": "bilingual", "encoding": "utf8"},
                "progress": {
                    "frames_extracted": 0,
                    "frames_kept": 0,
                    "batches_done": 0,
                    "batches_total": 0,
                    "tokens": 0
                }
            })
        };
        let good_task: TaskDto = serde_json::from_value(task_json(&good)).unwrap();
        assert!(good_task.validate_regions().is_ok());
        let bad_task: TaskDto = serde_json::from_value(task_json(&bad)).unwrap();
        let err = bad_task.validate_regions().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("锚点"), "{}", err.message);
    }

    #[test]
    fn auto_roi_requests_deserialize_optional_mode_and_fallback_to_settings() {
        let mut settings = Settings::default();
        settings.run.mode = OcrMode::En;

        let auto_legacy: AutoDetectRoiRequest = serde_json::from_value(serde_json::json!({
            "path": "/v/a.mp4"
        }))
        .unwrap();
        assert_eq!(auto_legacy.mode, None);
        assert_eq!(auto_legacy.mode.unwrap_or(settings.run.mode), OcrMode::En);

        let auto_override: AutoDetectRoiRequest = serde_json::from_value(serde_json::json!({
            "path": "/v/a.mp4",
            "mode": "zh"
        }))
        .unwrap();
        assert_eq!(auto_override.mode, Some(OcrMode::Zh));
        assert_eq!(auto_override.mode.unwrap_or(settings.run.mode), OcrMode::Zh);

        let frame_legacy: DetectFrameRoisRequest = serde_json::from_value(serde_json::json!({
            "path": "/v/a.mp4",
            "time_ms": 1500
        }))
        .unwrap();
        assert_eq!(frame_legacy.mode, None);
        assert_eq!(frame_legacy.mode.unwrap_or(settings.run.mode), OcrMode::En);

        let frame_override: DetectFrameRoisRequest = serde_json::from_value(serde_json::json!({
            "path": "/v/a.mp4",
            "time_ms": 1500,
            "mode": "bilingual"
        }))
        .unwrap();
        assert_eq!(frame_override.mode, Some(OcrMode::Bilingual));
        assert_eq!(
            frame_override.mode.unwrap_or(settings.run.mode),
            OcrMode::Bilingual
        );
    }

    #[test]
    fn subtitle_anchor_line_dto_defaults_roundtrip_and_validation() {
        let empty: SubtitleAnchorLineDto = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, SubtitleAnchorLineDto::default());
        assert_eq!(empty.id, 1);
        assert_eq!(empty.cx, 0.5);
        assert_eq!(empty.cy, 0.90);
        assert_eq!(empty.height, 0.06);
        assert_eq!(empty.language, None);
        assert_eq!(
            empty.dedup_expand_x,
            ocr_core::types::DEFAULT_ANCHOR_EXPAND_X
        );
        assert_eq!(
            empty.dedup_expand_y,
            ocr_core::types::DEFAULT_ANCHOR_EXPAND_Y
        );
        assert!(empty.vlm_safe_roi.is_none());
        assert_eq!(
            SubtitleAnchorLine::try_from(empty.clone()).unwrap(),
            SubtitleAnchorLine::default()
        );

        let partial: SubtitleAnchorLineDto = serde_json::from_str(
            r#"{"id":3,"language":"ko","vlm_safe_roi":{"x":0.1,"y":0.2,"w":0.8,"h":0.1}}"#,
        )
        .unwrap();
        assert_eq!(partial.id, 3);
        assert_eq!(partial.cy, 0.90);
        assert_eq!(partial.height, 0.06);
        assert_eq!(partial.language.as_deref(), Some("ko"));
        assert_eq!(
            partial.vlm_safe_roi,
            Some(RoiDto {
                x: 0.1,
                y: 0.2,
                w: 0.8,
                h: 0.1
            })
        );
        SubtitleAnchorLine::try_from(partial).unwrap();

        let full = SubtitleAnchorLine {
            id: 2,
            cx: 0.4,
            cy: 0.82,
            height: 0.08,
            language: Some("zh".into()),
            dedup_expand_x: 0.2,
            dedup_expand_y: 0.1,
            vlm_safe_roi: Some(Roi::new(0.05, 0.76, 0.9, 0.08)),
        };
        let dto: SubtitleAnchorLineDto = full.clone().into();
        let json = serde_json::to_string(&dto).unwrap();
        let back: SubtitleAnchorLineDto = serde_json::from_str(&json).unwrap();
        assert_eq!(back, dto);
        assert_eq!(SubtitleAnchorLine::try_from(back).unwrap(), full);

        let mut bad = dto.clone();
        bad.id = 0;
        assert!(SubtitleAnchorLine::try_from(bad).is_err());
        let mut bad = dto.clone();
        bad.cx = f64::NAN;
        assert!(SubtitleAnchorLine::try_from(bad).is_err());
        let mut bad = dto.clone();
        bad.cy = 1.01;
        assert!(SubtitleAnchorLine::try_from(bad).is_err());
        let mut bad = dto.clone();
        bad.height = 0.0;
        assert!(SubtitleAnchorLine::try_from(bad).is_err());
        let mut bad = dto.clone();
        bad.dedup_expand_x = ocr_core::types::MAX_ANCHOR_EXPAND_RATIO + 0.1;
        assert!(SubtitleAnchorLine::try_from(bad).is_err());
        let mut bad = dto;
        bad.vlm_safe_roi = Some(RoiDto {
            x: 0.9,
            y: 0.9,
            w: 0.2,
            h: 0.2,
        });
        assert!(SubtitleAnchorLine::try_from(bad).is_err());
    }

    #[test]
    fn vad_config_dto_defaults_roundtrip_and_validation() {
        let empty: VadConfigDto = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, VadConfigDto::default());
        let expected_default = VadConfig::default();
        assert_eq!(empty.enabled, None);
        assert_eq!(empty.threshold, expected_default.threshold);
        assert_eq!(empty.hysteresis, expected_default.hysteresis);
        assert_eq!(empty.min_speech_ms, expected_default.min_speech_ms);
        assert_eq!(empty.min_silence_ms, expected_default.min_silence_ms);
        assert_eq!(empty.pad_ms, expected_default.pad_ms);
        // DTO 省略 enabled 时必须回退共享 core 默认开关（开启 + 调优参数）。
        assert!(expected_default.enabled);
        assert_eq!(VadConfig::try_from(empty).unwrap(), expected_default);

        let partial: VadConfigDto = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert_eq!(partial.enabled, Some(true));
        assert_eq!(partial.threshold, expected_default.threshold);
        assert_eq!(partial.min_speech_ms, expected_default.min_speech_ms);
        assert!(VadConfig::try_from(partial).unwrap().enabled);

        // 显式 Some(false) 必须保留关闭，不得被默认 true 覆盖。
        let explicit_off: VadConfigDto = serde_json::from_str(r#"{"enabled":false}"#).unwrap();
        assert_eq!(explicit_off.enabled, Some(false));
        assert!(!VadConfig::try_from(explicit_off).unwrap().enabled);

        // 仅指定阈值时 enabled 仍保持未指定，转换到 core 回退默认开启。
        let threshold_only: VadConfigDto = serde_json::from_str(r#"{"threshold":0.6}"#).unwrap();
        assert_eq!(threshold_only.enabled, None);
        let threshold_cfg = VadConfig::try_from(threshold_only).unwrap();
        assert!(threshold_cfg.enabled);
        assert_eq!(threshold_cfg.threshold, 0.6);

        let cfg = VadConfig {
            enabled: true,
            threshold: 0.4,
            hysteresis: 0.1,
            min_speech_ms: 200,
            min_silence_ms: 150,
            pad_ms: 40,
        };
        let dto: VadConfigDto = cfg.clone().into();
        assert_eq!(dto.enabled, Some(true));
        let back: VadConfig = VadConfig::try_from(dto.clone()).unwrap();
        assert_eq!(back, cfg);
        let back_default = VadConfig::default();
        let dto_default: VadConfigDto = back_default.clone().into();
        assert_eq!(dto_default.enabled, Some(true));
        assert_eq!(VadConfig::try_from(dto_default).unwrap(), back_default);

        let mut bad = dto.clone();
        bad.threshold = 0.01;
        assert!(VadConfig::try_from(bad).is_err());
        let mut bad = dto.clone();
        bad.hysteresis = f32::NAN;
        assert!(VadConfig::try_from(bad).is_err());
        let mut bad = dto.clone();
        bad.min_speech_ms = 60_001;
        assert!(VadConfig::try_from(bad).is_err());
        let mut bad = dto.clone();
        bad.min_silence_ms = 60_001;
        assert!(VadConfig::try_from(bad).is_err());
        let mut bad = dto;
        bad.pad_ms = 10_001;
        assert!(VadConfig::try_from(bad).is_err());
    }

    #[test]
    fn anchor_requests_keep_legacy_alias_and_optional_defaults() {
        let legacy: AnalyzeSubtitleAnchorsRequest =
            serde_json::from_value(serde_json::json!({"video_path": "/v/a.mp4"})).unwrap();
        assert_eq!(legacy.path, "/v/a.mp4");
        assert!(legacy.mode.is_none());
        assert!(legacy.use_vad.is_none());
        assert!(legacy.vad_enabled());
        assert!(legacy.vad.is_none());
        assert!(legacy.initial_samples.is_none());
        assert!(legacy.max_samples.is_none());
        assert!(legacy.trim_edge_ratio.is_none());
        assert!(legacy.ffmpeg_path.is_none());
        assert!(legacy.ffprobe_path.is_none());

        let explicit: AnalyzeSubtitleAnchorsRequest = serde_json::from_value(serde_json::json!({
            "path": "/v/b.mp4",
            "mode": "bilingual",
            "use_vad": false,
            "vad": {
                "enabled": true,
                "threshold": 0.6,
                "hysteresis": 0.1,
                "min_speech_ms": 200,
                "min_silence_ms": 120,
                "pad_ms": 25
            },
            "initial_samples": 12,
            "max_samples": 30,
            "trim_edge_ratio": 0.05,
            "ffmpeg_path": "/opt/ffmpeg",
            "ffprobe_path": "/opt/ffprobe"
        }))
        .unwrap();
        assert_eq!(explicit.path, "/v/b.mp4");
        assert_eq!(explicit.mode, Some(OcrMode::Bilingual));
        // 顶层 use_vad 显式 false 优先于嵌套 vad.enabled 显式 true。
        assert!(!explicit.vad_enabled());
        assert_eq!(explicit.vad.as_ref().unwrap().enabled, Some(true));
        assert_eq!(explicit.vad.as_ref().unwrap().threshold, 0.6);
        assert_eq!(explicit.initial_samples, Some(12));
        assert_eq!(explicit.max_samples, Some(30));
        assert_eq!(explicit.trim_edge_ratio, Some(0.05));
        assert_eq!(explicit.ffmpeg_path.as_deref(), Some("/opt/ffmpeg"));
        assert_eq!(explicit.ffprobe_path.as_deref(), Some("/opt/ffprobe"));

        let probe_legacy: ProbeFrameAnchorsRequest = serde_json::from_value(serde_json::json!({
            "video_path": "/v/a.mp4",
            "time_ms": 1500
        }))
        .unwrap();
        assert_eq!(probe_legacy.path, "/v/a.mp4");
        assert_eq!(probe_legacy.time_ms, 1500);
        assert!(probe_legacy.anchors.is_empty());
        assert!(probe_legacy.ffmpeg_path.is_none());
        assert!(probe_legacy.ffprobe_path.is_none());

        let probe: ProbeFrameAnchorsRequest = serde_json::from_value(serde_json::json!({
            "path": "/v/b.mp4",
            "time_ms": 42,
            "anchors": [{
                "id": 1,
                "cx": 0.5,
                "cy": 0.88,
                "height": 0.06,
                "language": "zh",
                "dedup_expand_x": 0.1,
                "dedup_expand_y": 0.0,
                "vlm_safe_roi": {"x": 0.05, "y": 0.84, "w": 0.9, "h": 0.08}
            }],
            "ffmpeg_path": "ffmpeg",
            "ffprobe_path": "ffprobe"
        }))
        .unwrap();
        assert_eq!(probe.anchors.len(), 1);
        assert_eq!(probe.anchors[0].id, 1);
        assert_eq!(probe.anchors[0].language.as_deref(), Some("zh"));
        assert_eq!(
            probe.anchors[0].vlm_safe_roi,
            Some(RoiDto {
                x: 0.05,
                y: 0.84,
                w: 0.9,
                h: 0.08
            })
        );
        SubtitleAnchorLine::try_from(probe.anchors[0].clone()).unwrap();
        assert_eq!(probe.ffmpeg_path.as_deref(), Some("ffmpeg"));
        assert_eq!(probe.ffprobe_path.as_deref(), Some("ffprobe"));
    }

    #[test]
    fn anchor_mapping_results_roundtrip_through_serde() {
        let analyze = AnalyzeSubtitleAnchorsResult {
            lines: vec![SubtitleAnchorLineDto::default()],
            regions: vec![SubtitleRegionDto {
                id: "anchor-1".into(),
                slot: 1,
                roi: RoiDto {
                    x: 0.0,
                    y: 0.84,
                    w: 1.0,
                    h: 0.12,
                },
                language: "auto".into(),
                detected_language: None,
                alignment: SubtitleAlignment::An2,
                wrap: SubtitleWrap::default(),
                origin: Some("auto".into()),
                anchor: None,
                style_rule: None,
                role: RegionRole::General,
                name: None,
            }],
            sampled_frames: 12,
            used_vad_guidance: true,
            used_high_recall_fallback: false,
            low_confidence: true,
            elapsed_ms: 345,
            fallback_hint: Some("回退提示".into()),
            truncated_line_count: 7,
            representative_time_ms: Some(1500),
        };
        let back: AnalyzeSubtitleAnchorsResult =
            serde_json::from_str(&serde_json::to_string(&analyze).unwrap()).unwrap();
        assert_eq!(back, analyze);

        let probe = ProbeFrameAnchorsResult {
            time_ms: 1500,
            items: vec![FrameAnchorProbeItemDto {
                anchor_id: 2,
                matched: true,
                dedup_roi: Some(RoiDto {
                    x: 0.1,
                    y: 0.8,
                    w: 0.8,
                    h: 0.1,
                }),
                ocr_roi: Some(RoiDto {
                    x: 0.05,
                    y: 0.78,
                    w: 0.9,
                    h: 0.14,
                }),
                matched_boxes: vec![AutoRoiBoxDto {
                    x: 0.1,
                    y: 0.8,
                    w: 0.8,
                    h: 0.1,
                    confidence: 0.92,
                    band_index: None,
                }],
            }],
            elapsed_ms: 17,
        };
        let back: ProbeFrameAnchorsResult =
            serde_json::from_str(&serde_json::to_string(&probe).unwrap()).unwrap();
        assert_eq!(back, probe);
    }

    #[test]
    fn anchor_expand_json_roundtrip() {
        // 区域锚点：省略 x、显式写 y=0.0；全局 0.35/0.2。
        let region: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "anchor": {
                "id": 1,
                "cx": 0.5,
                "cy": 0.88,
                "height": 0.06,
                "language": "zh",
                "dedup_expand_y": 0.0
            }
        }))
        .unwrap();
        let cfg = region.to_config_with_expand(0.35, 0.2).unwrap();
        let anchor = cfg.anchor.expect("锚点应透传");
        assert!((anchor.dedup_expand_x - 0.35).abs() < 1e-12);
        assert_eq!(anchor.dedup_expand_y, 0.0);

        let json = serde_json::to_value(&region).unwrap();
        assert!(json["anchor"].get("dedup_expand_x").is_none(), "{json}");
        assert_eq!(json["anchor"]["dedup_expand_y"], 0.0);
        assert!(
            !json.to_string().contains("dedup_expand_explicit"),
            "JSON 不得出现隐藏标记字段：{json}"
        );
        let round: SubtitleRegionDto = serde_json::from_value(json).unwrap();
        let cfg_round = round.to_config_with_expand(0.35, 0.2).unwrap();
        let anchor_round = cfg_round.anchor.expect("往返后锚点应透传");
        assert!((anchor_round.dedup_expand_x - 0.35).abs() < 1e-12);
        assert_eq!(anchor_round.dedup_expand_y, 0.0);

        // 显式默认值（0.1 / 0.0）也必须在往返后保持，不得回退全局。
        let explicit_default: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r2",
            "slot": 2,
            "roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1},
            "anchor": {
                "id": 2,
                "cx": 0.4,
                "cy": 0.1,
                "height": 0.07,
                "dedup_expand_x": 0.1,
                "dedup_expand_y": 0.0
            }
        }))
        .unwrap();
        let explicit_json = serde_json::to_value(&explicit_default).unwrap();
        let explicit_round: SubtitleRegionDto = serde_json::from_value(explicit_json).unwrap();
        let explicit_cfg = explicit_round.to_config_with_expand(0.35, 0.2).unwrap();
        let explicit_anchor = explicit_cfg.anchor.expect("锚点应透传");
        assert!((explicit_anchor.dedup_expand_x - 0.1).abs() < 1e-12);
        assert_eq!(explicit_anchor.dedup_expand_y, 0.0);

        // 区域锚点任一拓展字段显式 null 必须反序列化失败。
        for field in ["dedup_expand_x", "dedup_expand_y"] {
            let mut region_json = serde_json::json!({
                "id": "bad",
                "slot": 1,
                "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
                "anchor": {
                    "id": 1,
                    "cx": 0.5,
                    "cy": 0.88,
                    "height": 0.06,
                    "dedup_expand_x": 0.1,
                    "dedup_expand_y": 0.0
                }
            });
            region_json["anchor"][field] = serde_json::Value::Null;
            assert!(
                serde_json::from_value::<SubtitleRegionDto>(region_json).is_err(),
                "区域锚点 {field}=null 应反序列化失败"
            );
        }

        // 分析结果 lines 原样 JSON 传给 probe_frame_anchors，保留两轴数值与安全带。
        let safe_roi = Roi::new(0.05, 0.82, 0.9, 0.1);
        let line = SubtitleAnchorLine {
            id: 1,
            cx: 0.5,
            cy: 0.86,
            height: 0.06,
            language: Some("zh".into()),
            dedup_expand_x: 0.4,
            dedup_expand_y: 0.0,
            vlm_safe_roi: Some(safe_roi),
        };
        let analyzed = AnalyzeSubtitleAnchorsResult {
            lines: vec![line.into()],
            regions: vec![round],
            truncated_line_count: 0,
            sampled_frames: 1,
            used_vad_guidance: false,
            used_high_recall_fallback: false,
            low_confidence: false,
            elapsed_ms: 1,
            fallback_hint: None,
            representative_time_ms: None,
        };
        let analyzed_json = serde_json::to_value(&analyzed).unwrap();
        let probe_req: ProbeFrameAnchorsRequest = serde_json::from_value(serde_json::json!({
            "path": "/tmp/a.mp4",
            "time_ms": 1500,
            "anchors": analyzed_json["lines"].clone()
        }))
        .unwrap();
        assert_eq!(probe_req.anchors.len(), 1);
        assert_eq!(probe_req.anchors[0].dedup_expand_x, 0.4);
        assert_eq!(probe_req.anchors[0].dedup_expand_y, 0.0);
        assert_eq!(
            probe_req.anchors[0].vlm_safe_roi,
            Some(RoiDto::from(safe_roi))
        );

        // probe_frame_anchors 的锚点任一拓展字段显式 null 也必须失败。
        for field in ["dedup_expand_x", "dedup_expand_y"] {
            let mut bad_lines = analyzed_json["lines"].clone();
            bad_lines[0][field] = serde_json::Value::Null;
            let bad_probe = serde_json::json!({
                "path": "/tmp/a.mp4",
                "time_ms": 1500,
                "anchors": bad_lines
            });
            assert!(
                serde_json::from_value::<ProbeFrameAnchorsRequest>(bad_probe).is_err(),
                "probe 锚点 {field}=null 应反序列化失败"
            );
        }
    }

    #[test]
    fn video_meta_dto_roundtrips_container_and_audio_codec() {
        let meta = VideoMeta {
            path: PathBuf::from("movie.mkv"),
            width: 1920,
            height: 1080,
            duration_ms: 60_000,
            fps: 24.0,
            bit_depth: Some(10),
            codec: Some("hevc".into()),
            pix_fmt: Some("yuv420p10le".into()),
            container: Some("matroska,webm".into()),
            audio_codec: Some("ac3".into()),
            subtitle_streams: Vec::new(),
        };

        let dto = VideoMetaDto::from(meta.clone());
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["container"], "matroska,webm");
        assert_eq!(json["audio_codec"], "ac3");

        let decoded: VideoMetaDto = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.to_meta(), meta);
    }

    #[test]
    fn legacy_video_meta_dto_without_new_fields_deserializes_and_omits_them() {
        let legacy = serde_json::json!({
            "path": "legacy.mp4",
            "width": 1920,
            "height": 1080,
            "duration_ms": 1000,
            "fps": 24.0
        });

        let dto: VideoMetaDto = serde_json::from_value(legacy).unwrap();
        let meta = dto.to_meta();
        assert_eq!(meta.path, PathBuf::from("legacy.mp4"));
        assert_eq!((meta.width, meta.height), (1920, 1080));
        assert_eq!(meta.duration_ms, 1000);
        assert_eq!(meta.fps, 24.0);
        assert_eq!(meta.container, None);
        assert_eq!(meta.audio_codec, None);

        let reserialized = serde_json::to_value(&dto).unwrap();
        assert!(reserialized.get("container").is_none(), "{reserialized}");
        assert!(reserialized.get("audio_codec").is_none(), "{reserialized}");
    }

    #[test]
    fn video_playback_dtos_roundtrip_and_defaults() {
        let minimal_req: PrepareVideoPlaybackRequest =
            serde_json::from_value(serde_json::json!({"path": "/v/a.mp4"})).unwrap();
        assert_eq!(minimal_req.path, "/v/a.mp4");
        assert!(!minimal_req.force_transcode);
        assert_eq!(minimal_req.start_ms, None);

        let req = PrepareVideoPlaybackRequest {
            path: "/v/a.mkv".into(),
            force_transcode: true,
            start_ms: Some(4321),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["path"], "/v/a.mkv");
        assert_eq!(json["force_transcode"], true);
        assert_eq!(json["start_ms"], 4321);
        let back: PrepareVideoPlaybackRequest = serde_json::from_value(json).unwrap();
        assert_eq!(back, req);

        let resp = PrepareVideoPlaybackResponse {
            media_id: "abc".into(),
            url: "http://127.0.0.1:1234/media/abc?token=t".into(),
            mode: "remux".into(),
            seekable: false,
            stream_start_ms: 9999,
            duration_ms: 10_000,
        };
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["media_id"], "abc");
        assert_eq!(json["url"], "http://127.0.0.1:1234/media/abc?token=t");
        assert_eq!(json["mode"], "remux");
        assert_eq!(json["seekable"], false);
        assert_eq!(json["stream_start_ms"], 9999);
        assert_eq!(json["duration_ms"], 10_000);
        let back: PrepareVideoPlaybackResponse = serde_json::from_value(json).unwrap();
        assert_eq!(back, resp);

        let stop_default: StopVideoPlaybackRequest =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(stop_default.media_id, None);
        let stop_some: StopVideoPlaybackRequest =
            serde_json::from_value(serde_json::json!({"media_id": "abc"})).unwrap();
        assert_eq!(stop_some.media_id.as_deref(), Some("abc"));
        let stop_round: StopVideoPlaybackRequest =
            serde_json::from_str(&serde_json::to_string(&stop_some).unwrap()).unwrap();
        assert_eq!(stop_round, stop_some);
    }

    #[test]
    fn legacy_settings_without_mcp_field_gets_default_mcp_config() {
        let legacy = serde_json::json!({
            "vad_defaults_version": VAD_DEFAULTS_VERSION,
            "currency": "CNY",
            "review_concurrency": 6,
            "review_batch_size": 20,
            "preview_comparison_font_size": 20
        });
        let settings: Settings = serde_json::from_value(legacy).unwrap();
        assert!(!settings.mcp.enabled);
        assert_eq!(settings.mcp.bind_mode, McpBindMode::LocalOnly);
        assert_eq!(settings.mcp.port, 37421);
        assert_eq!(settings.mcp.access_mode, McpAccessMode::ReadOnly);
        assert_eq!(settings.mcp, McpSettings::default());
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn settings_and_status_serialization_never_include_token() {
        let settings = Settings::default();
        let text = serde_json::to_string(&settings).unwrap();
        assert!(!text.contains("\"auth_token\""), "{text}");
        assert!(!text.contains("\"token\""), "{text}");

        let status = McpStatusDto {
            state: McpServerState::Running,
            desired_config: McpSettings::default(),
            effective_config: Some(McpSettings::default()),
            effective_listen_addr: Some("127.0.0.1:37421".into()),
            access_mode: McpAccessMode::ReadOnly,
            last_error: None,
            token_configured: true,
        };
        let json = serde_json::to_value(&status).unwrap();
        assert!(json.get("auth_token").is_none());
        assert!(json.get("token").is_none());
        assert!(json["desired_config"].get("auth_token").is_none());
        assert!(json["desired_config"].get("token").is_none());
        let text = serde_json::to_string(&status).unwrap();
        assert!(!text.contains("\"auth_token\""), "{text}");
        assert_eq!(json["state"], "running");
        assert_eq!(json["token_configured"], true);
    }

    #[test]
    fn mcp_settings_validation_rejects_bad_port_and_bind_ip() {
        let defaults = McpSettings::default();
        assert_eq!(
            defaults.bind_socket_addr().unwrap().to_string(),
            "127.0.0.1:37421"
        );

        for port in [0, 80, 1023] {
            let settings = McpSettings {
                port,
                ..McpSettings::default()
            };
            assert!(settings.validate().is_err(), "port={port}");
            assert!(settings.bind_socket_addr().is_err(), "port={port}");
        }
        let min_port = McpSettings {
            port: 1024,
            ..McpSettings::default()
        };
        assert!(min_port.validate().is_ok());
        assert_eq!(min_port.bind_socket_addr().unwrap().port(), 1024);

        for ip in [
            "",
            "   ",
            "not-an-ip",
            "0.0.0.0",
            "::",
            "0:0:0:0:0:0:0:0",
            "::ffff:0.0.0.0",
            "::ffff:0:0",
        ] {
            let mode = McpBindMode::InterfaceIp { ip: ip.into() };
            assert!(mode.resolve_ip().is_err(), "ip={ip:?}");
            let settings = McpSettings {
                bind_mode: mode,
                ..McpSettings::default()
            };
            assert!(settings.validate().is_err(), "ip={ip:?}");
        }

        let lan_ip = McpBindMode::InterfaceIp {
            ip: " 192.168.1.20 ".into(),
        };
        assert_eq!(lan_ip.resolve_ip().unwrap().to_string(), "192.168.1.20");
        let lan_settings = McpSettings {
            bind_mode: lan_ip,
            port: 40000,
            ..McpSettings::default()
        };
        assert_eq!(
            lan_settings.bind_socket_addr().unwrap().to_string(),
            "192.168.1.20:40000"
        );

        let ipv6 = McpBindMode::InterfaceIp {
            ip: "fd7a:115c:a1e0::1".into(),
        };
        assert!(ipv6.resolve_ip().is_ok());

        // Settings::validate 必须传播 MCP 配置错误。
        let mut settings = Settings::default();
        settings.mcp.port = 80;
        assert!(settings.validate().is_err());
        settings.mcp.port = 37421;
        settings.mcp.bind_mode = McpBindMode::InterfaceIp {
            ip: "0.0.0.0".into(),
        };
        assert!(settings.validate().is_err());
    }

    #[test]
    fn mcp_bind_mode_serde_uses_kind_tag() {
        let local = serde_json::json!({"kind": "local_only"});
        let parsed: McpBindMode = serde_json::from_value(local.clone()).unwrap();
        assert_eq!(parsed, McpBindMode::LocalOnly);
        assert_eq!(serde_json::to_value(&parsed).unwrap(), local);

        let iface = McpBindMode::InterfaceIp {
            ip: "100.64.0.1".into(),
        };
        let json = serde_json::to_value(&iface).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": "interface_ip", "ip": "100.64.0.1"})
        );
        let back: McpBindMode = serde_json::from_value(json).unwrap();
        assert_eq!(back, iface);

        let mcp = McpSettings {
            enabled: true,
            bind_mode: iface,
            port: 38000,
            access_mode: McpAccessMode::ReadWrite,
        };
        let back: McpSettings =
            serde_json::from_value(serde_json::to_value(&mcp).unwrap()).unwrap();
        assert_eq!(back, mcp);
    }

    #[test]
    fn subtitle_region_style_rule_serde_normalization_and_config_roundtrip() {
        let camel: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "styleRule": "  忽略连笔花体  \r\n第二行  "
        }))
        .unwrap();
        assert_eq!(
            camel.style_rule.as_deref(),
            Some("  忽略连笔花体  \r\n第二行  ")
        );
        let value = serde_json::to_value(&camel).unwrap();
        assert_eq!(
            value["styleRule"],
            serde_json::json!("  忽略连笔花体  \r\n第二行  ")
        );
        assert!(value.get("style_rule").is_none());
        let cfg = camel.to_config().unwrap();
        assert_eq!(cfg.style_rule.as_deref(), Some("忽略连笔花体\n第二行"));
        let back = SubtitleRegionDto::from_config(&cfg);
        assert_eq!(back.style_rule, cfg.style_rule);
        assert_eq!(back.to_config().unwrap(), cfg);

        let snake: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r2",
            "slot": 2,
            "roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1},
            "style_rule": "仅保留花体"
        }))
        .unwrap();
        assert_eq!(snake.style_rule.as_deref(), Some("仅保留花体"));
        assert_eq!(
            snake.to_config().unwrap().style_rule.as_deref(),
            Some("仅保留花体")
        );

        // 旧 JSON 缺字段按 None 处理，序列化时省略。
        let legacy: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "legacy",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1}
        }))
        .unwrap();
        assert!(legacy.style_rule.is_none());
        assert!(legacy.to_config().unwrap().style_rule.is_none());
        let legacy_json = serde_json::to_value(&legacy).unwrap();
        assert!(legacy_json.get("styleRule").is_none(), "{legacy_json}");
    }

    #[test]
    fn subtitle_region_style_rule_rejects_invalid_and_overlong_rules() {
        let make = |rule: String| -> SubtitleRegionDto {
            serde_json::from_value(serde_json::json!({
                "id": "r1",
                "slot": 1,
                "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
                "styleRule": rule
            }))
            .unwrap()
        };

        let control = make("花体\u{0007}规则".into());
        let err = control.validate().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("styleRule"), "{}", err.message);
        let err = control.to_config().unwrap_err();
        assert_eq!(err.code, "config");

        let overlong = make("花".repeat(501));
        let err = overlong.validate().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(overlong.to_config().is_err());

        let exactly_500 = make("花".repeat(500));
        assert!(exactly_500.validate().is_ok());
        assert_eq!(
            exactly_500
                .to_config()
                .unwrap()
                .style_rule
                .map(|rule| rule.chars().count()),
            Some(500)
        );

        let blank = make(" \r\n   ".into());
        assert!(blank.validate().is_ok());
        assert!(blank.to_config().unwrap().style_rule.is_none());
    }

    #[test]
    fn top_level_style_rule_validation_and_request_aliases() {
        let region_json = serde_json::json!([{
            "id": "r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1}
        }]);

        let req: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"],
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "styleRule": "  忽略花体  "
        }))
        .unwrap();
        assert_eq!(req.style_rule.as_deref(), Some("  忽略花体  "));
        assert!(req.validate_regions().is_ok());

        let snake: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"],
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "style_rule": "仅保留花体"
        }))
        .unwrap();
        assert_eq!(snake.style_rule.as_deref(), Some("仅保留花体"));
        assert!(snake.validate_regions().is_ok());

        let invalid: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"],
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "style_rule": "花体\u{0000}"
        }))
        .unwrap();
        let err = invalid.validate_regions().unwrap_err();
        assert_eq!(err.code, "config");

        let conflict: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"],
            "regions": region_json,
            "style_rule": "忽略花体"
        }))
        .unwrap();
        let err = conflict.validate_regions().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("不得同时设置顶层"), "{}", err.message);

        // regions 显式区域的规则接受 snake_case alias。
        let req: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"],
            "regions": [{
                "id": "r1",
                "slot": 1,
                "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
                "style_rule": "忽略花体"
            }]
        }))
        .unwrap();
        assert!(req.validate_regions().is_ok());

        let preview: PreviewOcrFrameRequest = serde_json::from_value(serde_json::json!({
            "path": "/v/a.mp4",
            "timestamp_sec": 1.5,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "styleRule": "忽略花体"
        }))
        .unwrap();
        assert_eq!(preview.style_rule.as_deref(), Some("忽略花体"));
        assert!(preview.regions.is_empty());

        let preview_snake: PreviewOcrFrameRequest = serde_json::from_value(serde_json::json!({
            "path": "/v/a.mp4",
            "timestamp_sec": 1.5,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "style_rule": "仅保留花体"
        }))
        .unwrap();
        assert_eq!(preview_snake.style_rule.as_deref(), Some("仅保留花体"));
    }

    #[test]
    fn subtitle_region_from_config_normalizes_noncanonical_manifest_style_rule() {
        let mut cfg = SubtitleRegionConfig {
            slot: 2,
            roi: Roi::new(0.1, 0.8, 0.8, 0.1),
            mode: Some(OcrMode::Bilingual),
            alignment: SubtitleAlignment::An2,
            wrap: SubtitleWrap::default(),
            anchor: None,
            style_rule: Some("  忽略连笔花体  \r\n第二行  ".into()),
            role: RegionRole::General,
            name: None,
        };
        let dto = SubtitleRegionDto::from_config(&cfg);
        assert_eq!(dto.slot, 2);
        assert_eq!(dto.style_rule.as_deref(), Some("忽略连笔花体\n第二行"));
        assert_eq!(
            dto.to_config().unwrap().style_rule.as_deref(),
            Some("忽略连笔花体\n第二行")
        );

        cfg.style_rule = Some(" \r\n  ".into());
        let blank = SubtitleRegionDto::from_config(&cfg);
        assert_eq!(blank.style_rule, None);
        assert!(blank.validate().is_ok());

        // 非法规则不得在清单读取时静默丢失，保留原值以便后续校验显式拒绝。
        cfg.style_rule = Some("花体\u{0007}".into());
        let invalid = SubtitleRegionDto::from_config(&cfg);
        assert_eq!(invalid.style_rule.as_deref(), Some("花体\u{0007}"));
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn subtitle_region_role_and_name_are_backward_compatible_and_roundtrip() {
        let legacy: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "legacy",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1}
        }))
        .unwrap();
        assert_eq!(legacy.role, RegionRole::General);
        assert!(legacy.name.is_none());
        assert!(legacy.validate().is_ok());
        let legacy_json = serde_json::to_value(&legacy).unwrap();
        assert!(legacy_json.get("role").is_none(), "{legacy_json}");
        assert!(legacy_json.get("name").is_none(), "{legacy_json}");
        let legacy_cfg = legacy.to_config().unwrap();
        assert_eq!(legacy_cfg.role, RegionRole::General);
        assert!(legacy_cfg.name.is_none());
        let legacy_dto = SubtitleRegionDto::from_config(&legacy_cfg);
        assert_eq!(
            legacy_dto.role,
            RegionRole::General,
            "from_config 不得把 General 改写为 Dialogue"
        );
        assert!(legacy_dto.name.is_none());

        let dto: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r2",
            "slot": 2,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "role": "note",
            "name": "  场景注释  "
        }))
        .unwrap();
        assert_eq!(dto.role, RegionRole::Note);
        assert_eq!(dto.name.as_deref(), Some("  场景注释  "));
        assert!(dto.validate().is_ok());
        let cfg = dto.to_config().unwrap();
        assert_eq!(cfg.role, RegionRole::Note);
        assert_eq!(cfg.name.as_deref(), Some("场景注释"));
        let roundtrip = SubtitleRegionDto::from_config(&cfg);
        assert_eq!(roundtrip.role, RegionRole::Note);
        assert_eq!(roundtrip.name.as_deref(), Some("场景注释"));
        let roundtrip_json = serde_json::to_value(&roundtrip).unwrap();
        assert_eq!(roundtrip_json["role"], "note");
        assert_eq!(roundtrip_json["name"], "场景注释");
        let cfg2 = roundtrip.to_config().unwrap();
        assert_eq!(cfg2.role, RegionRole::Note);
        assert_eq!(cfg2.name.as_deref(), Some("场景注释"));

        // 空白名称归一化为 None，不改变 role。
        let blank: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "role": "ost",
            "name": "  \r\n "
        }))
        .unwrap();
        let blank_cfg = blank.to_config().unwrap();
        assert_eq!(blank_cfg.role, RegionRole::Ost);
        assert!(blank_cfg.name.is_none());
        assert!(SubtitleRegionDto::from_config(&blank_cfg).name.is_none());

        // 名称超长在 validate / to_config 均显式报 config 错误。
        let overlong: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "name": "字".repeat(MAX_REGION_NAME_CHARS + 1)
        }))
        .unwrap();
        let err = overlong.validate().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("区域名称过长"), "{}", err.message);
        let err = overlong.to_config().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("区域名称过长"), "{}", err.message);

        let exact: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "name": format!("  {}  ", "字".repeat(MAX_REGION_NAME_CHARS))
        }))
        .unwrap();
        assert!(exact.validate().is_ok());
    }

    #[test]
    fn top_level_style_rule_requires_primary_roi() {
        let missing: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"],
            "regions": [],
            "style_rule": "  忽略花体  "
        }))
        .unwrap();
        let err = missing.validate_regions().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("顶层 style_rule"), "{}", err.message);

        // 仅有副框或 PGS 请求也不能吞掉顶层规则。
        let secondary_only: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"],
            "regions": [],
            "secondary_roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1},
            "pgs_subtitle_index": 0,
            "style_rule": "忽略花体"
        }))
        .unwrap();
        let err = secondary_only.validate_regions().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("顶层 style_rule"), "{}", err.message);

        // 无规则（含纯空白归一化为 None）的合法 PGS/副框请求保持可用。
        for style_rule in [None, Some(" \r\n  ")] {
            let mut value = serde_json::json!({
                "paths": ["/v/a.mp4"],
                "regions": [],
                "secondary_roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1},
                "pgs_subtitle_index": 0
            });
            if let Some(rule) = style_rule {
                value["style_rule"] = serde_json::json!(rule);
            }
            let req: EnqueueTasksRequest = serde_json::from_value(value).unwrap();
            assert!(req.validate_regions().is_ok());
        }

        let task: TaskDto = serde_json::from_value(serde_json::json!({
            "task_id": "t1",
            "path": "/v/a.mp4",
            "name": "a.mp4",
            "status": "waiting",
            "task_dir": "/tmp/t1",
            "secondary_roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1},
            "style_rule": "忽略花体",
            "run": {
                "fps": 2.0,
                "dedup_mode": "iou",
                "iou_threshold": 0.8,
                "mad_threshold": 0.02,
                "stitch_width": 1280,
                "batch_size": 18,
                "mode": "auto"
            },
            "export": {"mode": "bilingual", "encoding": "utf8"},
            "progress": {
                "frames_extracted": 0,
                "frames_kept": 0,
                "batches_done": 0,
                "batches_total": 0,
                "tokens": 0
            }
        }))
        .unwrap();
        let err = task.validate_regions().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("顶层 style_rule"), "{}", err.message);
    }

    #[test]
    fn legacy_pgs_style_rule_rejected_with_primary_roi_even_without_regions() {
        let req: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": ["/v/a.mp4"],
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "regions": [],
            "pgs_subtitle_index": 0,
            "style_rule": "忽略花体"
        }))
        .unwrap();
        let err = req.validate_regions().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("style_rule"), "{}", err.message);

        // 去掉规则（或仅空白规则）后，合法 PGS 请求不被该校验拒绝。
        let mut without_rule = req.clone();
        without_rule.style_rule = None;
        assert!(without_rule.validate_regions().is_ok());
        let mut blank_rule = req.clone();
        blank_rule.style_rule = Some(" \r\n ".into());
        assert!(blank_rule.validate_regions().is_ok());

        // TaskDto 同上：PGS + 主 ROI + 顶层规则同样拒绝。
        let task: TaskDto = serde_json::from_value(serde_json::json!({
            "task_id": "pgs1",
            "path": "/v/a.mp4",
            "name": "a.mp4",
            "status": "waiting",
            "task_dir": "/tmp/pgs1",
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "pgs_subtitle_index": 0,
            "style_rule": "忽略花体",
            "run": {
                "fps": 2.0,
                "dedup_mode": "iou",
                "iou_threshold": 0.8,
                "mad_threshold": 0.02,
                "stitch_width": 1280,
                "batch_size": 18,
                "mode": "auto"
            },
            "export": {"mode": "bilingual", "encoding": "utf8"},
            "progress": {
                "frames_extracted": 0,
                "frames_kept": 0,
                "batches_done": 0,
                "batches_total": 0,
                "tokens": 0
            }
        }))
        .unwrap();
        let err = task.validate_regions().unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("style_rule"), "{}", err.message);
        let mut task_without_rule = task;
        task_without_rule.style_rule = None;
        assert!(task_without_rule.validate_regions().is_ok());
    }

    #[test]
    fn analyze_region_style_rule_dtos_serde_roundtrip_and_defaults() {
        let req: AnalyzeRegionStyleRuleRequest = serde_json::from_value(serde_json::json!({
            "intent": "exclude_matching",
            "sampleImages": ["aGVsbG8="],
            "contrastImages": ["d29ybGQ="],
            "path": "/videos/ep1.mp4",
            "timestampSec": 12.5,
            "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.2},
            "captureCurrentFrame": true,
            "api": null,
            "ffmpegPath": "/bin/ffmpeg",
            "ffprobePath": "/bin/ffprobe"
        }))
        .unwrap();
        assert_eq!(req.intent, StyleRuleIntent::ExcludeMatching);
        assert_eq!(req.sample_images, vec!["aGVsbG8=".to_string()]);
        assert_eq!(req.contrast_images, vec!["d29ybGQ=".to_string()]);
        assert_eq!(req.path.as_deref(), Some(Path::new("/videos/ep1.mp4")));
        assert_eq!(req.timestamp_sec, Some(12.5));
        assert!(req.capture_current_frame);
        assert!(req.api.is_none());
        assert_eq!(req.ffmpeg_path.as_deref(), Some(Path::new("/bin/ffmpeg")));
        assert_eq!(req.ffprobe_path.as_deref(), Some(Path::new("/bin/ffprobe")));

        // snake_case aliases 兼容核心/MCP 命名。
        let aliases: AnalyzeRegionStyleRuleRequest = serde_json::from_value(serde_json::json!({
            "intent": "keep_matching",
            "sample_images": [],
            "contrast_images": [],
            "video_path": "/videos/ep2.mp4",
            "timestamp_sec": 3.0,
            "capture_current_frame": false,
            "ffmpeg_path": "/ffmpeg",
            "ffprobe_path": "/ffprobe"
        }))
        .unwrap();
        assert_eq!(aliases.intent, StyleRuleIntent::KeepMatching);
        assert!(aliases.sample_images.is_empty());
        assert!(aliases.contrast_images.is_empty());
        assert_eq!(aliases.path.as_deref(), Some(Path::new("/videos/ep2.mp4")));
        assert_eq!(aliases.timestamp_sec, Some(3.0));
        assert!(!aliases.capture_current_frame);

        let minimal: AnalyzeRegionStyleRuleRequest =
            serde_json::from_value(serde_json::json!({"intent": "keep_matching"})).unwrap();
        assert!(minimal.sample_images.is_empty());
        assert!(minimal.contrast_images.is_empty());
        assert!(minimal.path.is_none());
        assert!(minimal.timestamp_sec.is_none());
        assert!(minimal.roi.is_none());
        assert!(!minimal.capture_current_frame);
        assert!(minimal.api.is_none());
        assert!(minimal.ffmpeg_path.is_none());
        assert!(minimal.ffprobe_path.is_none());

        let result = AnalyzeRegionStyleRuleResult {
            usable: true,
            visual_traits: "倾斜花体".into(),
            contrast_traits: "端正规整印刷体".into(),
            warning: String::new(),
            style_rule: Some("仅保留花体".into()),
            exclude_style_rule: Some("忽略花体".into()),
            keep_style_rule: Some("仅保留花体".into()),
            auto_apply: true,
            model: "mock-vl".into(),
            elapsed_ms: 42,
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["usable"], true);
        assert_eq!(json["visualTraits"], "倾斜花体");
        assert_eq!(json["contrastTraits"], "端正规整印刷体");
        assert_eq!(json["warning"], "");
        assert_eq!(json["styleRule"], "仅保留花体");
        assert_eq!(json["excludeStyleRule"], "忽略花体");
        assert_eq!(json["keepStyleRule"], "仅保留花体");
        assert_eq!(json["autoApply"], true);
        assert_eq!(json["model"], "mock-vl");
        assert_eq!(json["elapsedMs"], 42);
        let back: AnalyzeRegionStyleRuleResult = serde_json::from_value(json).unwrap();
        assert_eq!(back, result);

        let empty = AnalyzeRegionStyleRuleResult {
            usable: false,
            visual_traits: String::new(),
            contrast_traits: String::new(),
            warning: "样本模糊".into(),
            style_rule: None,
            exclude_style_rule: None,
            keep_style_rule: None,
            auto_apply: false,
            model: "mock-vl".into(),
            elapsed_ms: 0,
        };
        let json = serde_json::to_value(&empty).unwrap();
        assert!(json.get("styleRule").is_none());
        assert!(json.get("excludeStyleRule").is_none());
        assert!(json.get("keepStyleRule").is_none());
        assert_eq!(json["usable"], false);
        let back: AnalyzeRegionStyleRuleResult = serde_json::from_value(json).unwrap();
        assert_eq!(back, empty);
    }

    #[test]
    fn mcp_server_state_and_token_dto_serde() {
        for (state, expected) in [
            (McpServerState::Disabled, "disabled"),
            (McpServerState::Starting, "starting"),
            (McpServerState::Running, "running"),
            (McpServerState::Stopping, "stopping"),
            (McpServerState::Failed, "failed"),
        ] {
            assert_eq!(
                serde_json::to_string(&state).unwrap(),
                format!("\"{expected}\"")
            );
        }

        let token = McpTokenDto {
            token: "secret-token-value".into(),
        };
        let json = serde_json::to_value(&token).unwrap();
        assert_eq!(json["token"], "secret-token-value");
        let back: McpTokenDto = serde_json::from_value(json).unwrap();
        assert_eq!(back, token);
        let rendered = format!("{token:?}");
        assert!(!rendered.contains("secret-token-value"), "{rendered}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
    }
}
