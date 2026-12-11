//! IPC 数据契约。所有结构体字段与前端 `src/ipc/types.ts` 一一对应。
//!
//! 错误与日志中不得出现 `api_key` 明文：`ApiSettings` 手写 `Debug` 做脱敏。

use std::path::{Path, PathBuf};

use ocr_core::config::ApiConfig;
use ocr_core::error::OcrError;
use ocr_core::ffmpeg::SubtitleStreamInfo;
use ocr_core::types::{DedupMode, Encoding, ExportMode, OcrMode, Roi, VideoMeta};
use serde::{Deserialize, Serialize};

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
            subtitle_streams: self.subtitle_streams.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
// 设置
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize, Deserialize)]
pub struct ApiSettings {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub concurrency: u8,
    pub timeout_secs: u64,
    pub json_object: bool,
    /// 关闭模型思考/推理输出；旧 settings.json 缺省为 true。
    #[serde(default = "default_true")]
    pub disable_thinking: bool,
    /// 合并到请求体顶层的额外字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<serde_json::Map<String, serde_json::Value>>,
}

fn default_true() -> bool {
    true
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
            concurrency: 4,
            timeout_secs: 120,
            json_object: true,
            disable_thinking: true,
            extra_body: None,
        }
    }
}

impl ApiSettings {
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
        }
    }

    pub fn validate(&self) -> IpcResult<()> {
        if self.base_url.trim().is_empty() {
            return Err(IpcError::new("config", "缺少 API Base URL"));
        }
        if !(3..=5).contains(&self.concurrency) {
            return Err(IpcError::new("config", "并发数应在 3~5"));
        }
        if self.timeout_secs == 0 || self.timeout_secs > 3600 {
            return Err(IpcError::new("config", "请求超时应在 1~3600 秒"));
        }
        if self.model.trim().is_empty() {
            return Err(IpcError::new("config", "缺少模型名"));
        }
        self.to_api_config().validate().map_err(IpcError::from)
    }

    pub fn masked_key(&self) -> String {
        masked_key(&self.api_key)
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
    if key.chars().count() < 6 || !text.contains(key) {
        return text.to_string();
    }
    text.replace(key, &masked_key(key))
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
}

impl Default for RunSettings {
    fn default() -> Self {
        Self {
            fps: 2.0,
            dedup_mode: DedupMode::Iou,
            iou_threshold: 0.80,
            mad_threshold: 0.02,
            stitch_width: 1280,
            batch_size: 18,
            mode: OcrMode::Bilingual,
        }
    }
}

impl RunSettings {
    pub fn validate(&self) -> IpcResult<()> {
        if !(1.0..=5.0).contains(&self.fps) || !self.fps.is_finite() {
            return Err(IpcError::new("config", "fps 应在 1~5"));
        }
        if !(15..=20).contains(&self.batch_size) {
            return Err(IpcError::new("config", "每批行数应在 15~20"));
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Settings {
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
        if let Some(cost) = self.cost_per_million_tokens {
            if !cost.is_finite() || cost < 0.0 {
                return Err(IpcError::new("config", "每百万 token 价格应为非负有限数值"));
            }
        }
        Ok(())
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
    pub prompt_tokens: u64,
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
    pub ts: u64,
    pub level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    pub text: String,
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
    /// 若来自内封 PGS 直出任务，续跑时恢复到 `TaskDto`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pgs_subtitle_index: Option<usize>,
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
    /// 覆盖当前 API 设置；缺省读取全局设置。
    #[serde(default)]
    pub api: Option<ApiSettings>,
    /// 覆盖拼图宽度；缺省读取当前设置。
    #[serde(default)]
    pub stitch_width: Option<u32>,
    #[serde(default)]
    pub ffmpeg_path: Option<PathBuf>,
    #[serde(default)]
    pub ffprobe_path: Option<PathBuf>,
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
}

#[derive(Debug, Clone, Deserialize)]
pub struct EnqueueTasksRequest {
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    #[serde(default)]
    pub roi: Option<RoiDto>,
    /// 传入后对该批视频使用内封 PGS 字幕轨直出 OCR（0-based）。
    #[serde(default)]
    pub pgs_subtitle_index: Option<usize>,
    #[serde(default)]
    pub run: RunSettings,
    #[serde(default)]
    pub export: ExportSettings,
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
    fn run_settings_ranges_are_checked() {
        let mut run = RunSettings::default();
        assert!(run.validate().is_ok());
        run.fps = 6.0;
        assert!(run.validate().is_err());
        run = RunSettings::default();
        run.batch_size = 21;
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
    fn secrets_are_redacted_from_logs_and_errors() {
        let key = "sk-1234567890abcdef";
        let text = format!("HTTP 401：{{\"error\":\"invalid key {key}\"}}");
        let redacted = redact_secret(&text, key);
        assert!(!redacted.contains(key), "{redacted}");
        assert!(redacted.contains("sk-1***cdef"), "{redacted}");

        let err = redact_ipc_error(IpcError::new("api", text.clone()), key);
        assert!(!err.message.contains(key), "{err:?}");
        // 空/过短密钥不参与替换，避免误伤普通文本。
        assert_eq!(redact_secret("abc", "abc"), "abc");
    }

    #[test]
    fn builtin_sample_is_jpeg() {
        assert!(BUILTIN_SAMPLE_JPEG.starts_with(&[0xFF, 0xD8]));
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
    }
}
