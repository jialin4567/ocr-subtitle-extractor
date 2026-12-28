//! MCP 业务视觉控制工具（切片 4.2）：`auto_detect_roi` 与 `preview_ocr_frame`。
//!
//! 两个工具均要求 `ReadWrite`，共享 `commands.rs` 中的无 Tauri 核心逻辑：
//! 输入视频路径严格经过 [`McpPathPolicy`] 校验，重型计算受 `heavy_op_semaphore`
//! 限流与默认 60s 超时约束；超时会触发取消标志与取消通知，许可由后台任务持有至其真正结束。
//! `preview_ocr_frame` 仅使用本地 `Settings` 中保存的 API 凭据/端点与 FFmpeg 路径，
//! 禁止请求覆盖敏感或网络路由字段；所有返回结果与错误统一经 `SecretRegistry` 脱敏。

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ocr_core::types::{
    normalize_style_rule, OcrMode, SubtitleAlignment, SubtitleWrap, MAX_SUBTITLE_REGIONS,
};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::sync::Notify;

use crate::commands::{auto_detect_roi_blocking, execute_preview_ocr_frame};
use crate::dto::{
    AutoDetectRoiRequest, AutoDetectRoiResult, IpcError, IpcResult, PreviewOcrFrameRequest,
    PreviewOcrResultDto, RoiDto, Settings, SubtitleRegionDto,
};
use crate::logging::SecretRegistry;
use crate::mcp::{
    McpAccessMode, McpContext, McpToolAnnotations, McpToolCallResult, McpToolDefinition,
    McpToolFuture, ToolRegistry,
};
use crate::mcp_path_policy::PathPolicyError;

use super::tools_media_sub::acquire_heavy_permit;
use super::tools_read::{error_tool_result, json_tool_result};

const DEFAULT_VISION_OP_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_AUTO_ROI_SAMPLES: usize = 1000;
const MIN_STITCH_WIDTH: u32 = 512;
const MAX_STITCH_WIDTH: u32 = 4096;

#[cfg(test)]
thread_local! {
    static TEST_VISION_TIMEOUT_MS: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
    static TEST_AUTO_ROI_EXECUTOR: std::cell::RefCell<Option<AutoRoiTestExecutor>> =
        const { std::cell::RefCell::new(None) };
    static TEST_PREVIEW_EXECUTOR: std::cell::RefCell<Option<PreviewTestExecutor>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
type AutoRoiTestExecutor = Arc<
    dyn Fn(
            Arc<AtomicBool>,
            Arc<Notify>,
        ) -> Pin<Box<dyn Future<Output = IpcResult<AutoDetectRoiResult>> + Send>>
        + Send
        + Sync,
>;

#[cfg(test)]
type PreviewTestExecutor = Arc<
    dyn Fn(
            Arc<AtomicBool>,
            Arc<Notify>,
        ) -> Pin<Box<dyn Future<Output = IpcResult<PreviewOcrResultDto>> + Send>>
        + Send
        + Sync,
>;

#[cfg(test)]
pub(crate) fn set_test_vision_op_timeout(timeout: Option<Duration>) {
    TEST_VISION_TIMEOUT_MS.with(|cell| {
        cell.set(timeout.map(|value| u64::try_from(value.as_millis()).unwrap_or(u64::MAX)));
    });
}

#[cfg(test)]
fn take_test_auto_roi_executor() -> Option<AutoRoiTestExecutor> {
    TEST_AUTO_ROI_EXECUTOR.with(|cell| cell.borrow_mut().take())
}

#[cfg(test)]
fn take_test_preview_executor() -> Option<PreviewTestExecutor> {
    TEST_PREVIEW_EXECUTOR.with(|cell| cell.borrow_mut().take())
}

#[cfg(test)]
fn set_test_auto_roi_executor(executor: Option<AutoRoiTestExecutor>) {
    TEST_AUTO_ROI_EXECUTOR.with(|cell| {
        *cell.borrow_mut() = executor;
    });
}

#[cfg(test)]
fn set_test_preview_executor(executor: Option<PreviewTestExecutor>) {
    TEST_PREVIEW_EXECUTOR.with(|cell| {
        *cell.borrow_mut() = executor;
    });
}

fn vision_op_timeout() -> Duration {
    #[cfg(test)]
    if let Some(ms) = TEST_VISION_TIMEOUT_MS.with(|cell| cell.get()) {
        return Duration::from_millis(ms);
    }
    if let Ok(raw) = std::env::var("OCR_MCP_VISION_TIMEOUT_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            if ms > 0 {
                return Duration::from_millis(ms);
            }
        }
    }
    DEFAULT_VISION_OP_TIMEOUT
}

fn control_annotations() -> McpToolAnnotations {
    McpToolAnnotations {
        read_only_hint: false,
        destructive_hint: true,
    }
}

fn tool_def(name: &str, description: &str, input_schema: Value) -> McpToolDefinition {
    McpToolDefinition {
        name: name.to_string(),
        description: description.to_string(),
        input_schema,
        annotations: control_annotations(),
    }
}

fn roi_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "x": { "type": "number", "minimum": 0, "maximum": 1 },
            "y": { "type": "number", "minimum": 0, "maximum": 1 },
            "w": { "type": "number", "minimum": 0, "maximum": 1 },
            "h": { "type": "number", "minimum": 0, "maximum": 1 }
        },
        "required": ["x", "y", "w", "h"],
        "additionalProperties": false
    })
}

fn wrap_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prefix": { "type": "string", "description": "行首包装前缀，默认空" },
            "suffix": { "type": "string", "description": "行尾包装后缀，默认空" }
        },
        "additionalProperties": false
    })
}

fn handler_auto_detect_roi<'a>(ctx: &'a McpContext, args: Value) -> McpToolFuture<'a> {
    Box::pin(async move { Ok(handle_auto_detect_roi(ctx, args).await) })
}

fn handler_preview_ocr_frame<'a>(ctx: &'a McpContext, args: Value) -> McpToolFuture<'a> {
    Box::pin(async move { Ok(handle_preview_ocr_frame(ctx, args).await) })
}

/// 注册切片 4.2 的 2 个视觉类 `ReadWrite` 工具。
pub fn register_vision_tools(registry: &mut ToolRegistry) {
    registry.register(
        tool_def(
            "auto_detect_roi",
            "对合法视频执行自动框选（两阶段抽样文本检测与字幕带聚类），返回预填区域与诊断明细；重型计算受并发限流与 60s 超时取消保护。",
            json!({
                "type": "object",
                "properties": {
                    "video_path": { "type": "string", "description": "合法视频绝对路径（白名单媒体扩展名）" },
                    "path": { "type": "string", "description": "video_path 的兼容别名，二者只能提供其一" },
                    "max_regions": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 6,
                        "description": "最多保留字幕带数量（1~6，默认 4）"
                    },
                    "initial_samples": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_AUTO_ROI_SAMPLES,
                        "description": "第一阶段抽样帧数"
                    },
                    "max_samples": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_AUTO_ROI_SAMPLES,
                        "description": "两阶段抽样总上限"
                    },
                    "trim_edge_ratio": {
                        "type": "number",
                        "minimum": 0,
                        "maximum": 0.45,
                        "description": "避开片头片尾的比例（0~0.45）"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["auto", "bilingual", "zh", "en"],
                        "description": "识别模式，缺省使用当前设置"
                    }
                },
                "anyOf": [
                    { "required": ["video_path"] },
                    { "required": ["path"] }
                ],
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadWrite,
        handler_auto_detect_roi,
    );

    registry.register(
        tool_def(
            "preview_ocr_frame",
            "对合法视频指定时间点抽帧，按 ROI（或最多 6 个 regions）裁剪，并按 (mode, target_language, style_rule) 异构分组独立请求 VLM 单帧试识别并保留各框结果；仅使用本地设置中的 API/FFmpeg 配置，重型操作受并发限流与 60s 超时取消保护。",
            json!({
                "type": "object",
                "properties": {
                    "video_path": { "type": "string", "description": "合法视频绝对路径（白名单媒体扩展名）" },
                    "path": { "type": "string", "description": "video_path 的兼容别名，二者只能提供其一" },
                    "timestamp_sec": {
                        "type": "number",
                        "minimum": 0,
                        "description": "抽帧时间点（秒，有限且 >= 0）"
                    },
                    "roi": {
                        "type": "object",
                        "properties": {
                            "x": { "type": "number", "minimum": 0, "maximum": 1 },
                            "y": { "type": "number", "minimum": 0, "maximum": 1 },
                            "w": { "type": "number", "minimum": 0, "maximum": 1 },
                            "h": { "type": "number", "minimum": 0, "maximum": 1 }
                        },
                        "required": ["x", "y", "w", "h"],
                        "additionalProperties": false,
                        "description": "单框主字幕区域相对比例；提供非空 regions 时可省略"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["auto", "bilingual", "zh", "en"],
                        "description": "识别模式，缺省使用当前设置"
                    },
                    "target_language": {
                        "type": "string",
                        "description": "仅 en 单语模式生效的目标语言，缺省使用当前设置"
                    },
                    "style_rule": {
                        "type": "string",
                        "description": "可选：兼容旧单框 roi 入口的视觉样式筛选规则（最多 500 字符）；提供非空 regions 时不得同时传入"
                    },
                    "stitch_width": {
                        "type": "integer",
                        "minimum": MIN_STITCH_WIDTH,
                        "maximum": MAX_STITCH_WIDTH,
                        "description": "试识别拼图宽度（512~4096），缺省使用当前设置"
                    },
                    "primary_wrap": {
                        "type": "object",
                        "properties": {
                            "prefix": { "type": "string" },
                            "suffix": { "type": "string" }
                        },
                        "additionalProperties": false,
                        "description": "试识别正文首尾包装，缺省不包装"
                    },
                    "wrap": {
                        "type": "object",
                        "properties": {
                            "prefix": { "type": "string" },
                            "suffix": { "type": "string" }
                        },
                        "additionalProperties": false,
                        "description": "primary_wrap 的兼容别名"
                    },
                    "regions": {
                        "type": "array",
                        "maxItems": MAX_SUBTITLE_REGIONS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "slot": { "type": "integer", "minimum": 1, "maximum": MAX_SUBTITLE_REGIONS },
                                "roi": roi_schema(),
                                "language": { "type": "string" },
                                "alignment": {
                                    "type": "string",
                                    "enum": ["an1", "an2", "an3", "an4", "an5", "an6", "an7", "an8", "an9"]
                                },
                                "wrap": wrap_schema(),
                                "style_rule": {
                                    "type": "string",
                                    "description": "可选：本区域视觉样式筛选规则（最多 500 字符）"
                                }
                            },
                            "required": ["roi"],
                            "additionalProperties": false
                        },
                        "description": "多字幕框配置（最多 6 个）；非空时逐框识别"
                    }
                },
                "required": ["timestamp_sec"],
                "anyOf": [
                    { "required": ["video_path"] },
                    { "required": ["path"] }
                ],
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadWrite,
        handler_preview_ocr_frame,
    );
}

// ---------------------------------------------------------------------------
// 公共错误、脱敏与路径辅助
// ---------------------------------------------------------------------------

fn tool_error(code: &str, message: &str) -> McpToolCallResult {
    error_tool_result(json!({ "error": code, "message": message }).to_string())
}

fn tool_error_redacted(
    ctx: &McpContext,
    code: &str,
    message: &str,
    hint: Option<&str>,
) -> McpToolCallResult {
    let registry = &ctx.state.secret_registry;
    let mut payload = Map::new();
    payload.insert("error".into(), Value::String(code.to_string()));
    payload.insert("message".into(), Value::String(registry.redact(message)));
    if let Some(hint) = hint {
        payload.insert("hint".into(), Value::String(registry.redact(hint)));
    }
    error_tool_result(Value::Object(payload).to_string())
}

fn ensure_read_write(ctx: &McpContext) -> Result<(), McpToolCallResult> {
    if ctx.current_auth().access_mode == McpAccessMode::ReadWrite {
        Ok(())
    } else {
        Err(tool_error(
            "permission_denied",
            "当前 MCP 服务为只读模式，禁止调用写入/控制类工具",
        ))
    }
}

fn parse_tool_args<T: DeserializeOwned>(args: Value) -> Result<T, McpToolCallResult> {
    match args {
        Value::Object(_) => serde_json::from_value::<T>(args).map_err(|_| {
            tool_error(
                "invalid_params",
                "参数格式不合法、缺少必填项或包含不支持的字段",
            )
        }),
        _ => Err(tool_error("invalid_params", "参数必须是 JSON 对象")),
    }
}

/// 显式拒绝任何试图覆盖 API 凭据、网络路由或可执行路径的字段（防 SSRF / 凭据泄露）。
fn reject_forbidden_override_fields(
    ctx: &McpContext,
    args: &Value,
) -> Result<(), McpToolCallResult> {
    fn scan(ctx: &McpContext, value: &Value) -> Result<(), McpToolCallResult> {
        match value {
            Value::Object(map) => {
                for (key, item) in map {
                    let normalized: String = key
                        .chars()
                        .filter(|ch| ch.is_ascii_alphanumeric())
                        .map(|ch| ch.to_ascii_lowercase())
                        .collect();
                    let forbidden = matches!(
                        normalized.as_str(),
                        "api"
                            | "apikey"
                            | "baseurl"
                            | "endpoint"
                            | "provider"
                            | "providers"
                            | "profiles"
                            | "activeocrprofileid"
                            | "activeprofileid"
                            | "authtoken"
                            | "token"
                            | "proxyurl"
                            | "extrabody"
                            | "ffmpegpath"
                            | "ffprobepath"
                    ) || normalized.contains("apikey")
                        || normalized.contains("baseurl")
                        || normalized.contains("secret");
                    if forbidden {
                        return Err(tool_error_redacted(
                            ctx,
                            "invalid_params",
                            &format!("不允许通过 MCP 提供或覆盖敏感/网络配置字段：{key}"),
                            None,
                        ));
                    }
                    scan(ctx, item)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    scan(ctx, item)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    scan(ctx, args)
}

fn join_error_kind(err: &tokio::task::JoinError) -> &'static str {
    if err.is_panic() {
        "panic"
    } else {
        "cancelled"
    }
}

fn path_error_category(err: &PathPolicyError) -> &'static str {
    match err {
        PathPolicyError::InvalidPath(_) => "invalid_path",
        PathPolicyError::ForbiddenPath(_) => "forbidden_path",
        PathPolicyError::UnsupportedExtension(_) => "unsupported_extension",
        PathPolicyError::NotFound(_) => "not_found",
        PathPolicyError::AlreadyExists(_) => "already_exists",
        PathPolicyError::RevisionRequired(_) => "revision_required",
        PathPolicyError::RevisionConflict(_) => "revision_conflict",
        PathPolicyError::Io(_) => "io_error",
    }
}

fn path_error_result(err: &PathPolicyError) -> McpToolCallResult {
    tracing::warn!(
        category = path_error_category(err),
        "MCP 视觉工具路径安全校验失败"
    );
    match err {
        PathPolicyError::InvalidPath(_) => {
            tool_error("invalid_path", "路径非法或格式不受支持（需使用绝对路径）")
        }
        PathPolicyError::ForbiddenPath(_) => {
            tool_error("forbidden_path", "路径被安全策略禁止访问、写入或覆盖")
        }
        PathPolicyError::UnsupportedExtension(_) => {
            tool_error("unsupported_extension", "不支持的扩展名")
        }
        PathPolicyError::NotFound(_) => tool_error("not_found", "目标文件不存在"),
        PathPolicyError::AlreadyExists(_) => tool_error("already_exists", "目标已存在且不允许覆盖"),
        PathPolicyError::RevisionRequired(_) => tool_error(
            "revision_required",
            "覆写已有文件必须提供有效的 expected_revision",
        ),
        PathPolicyError::RevisionConflict(_) => tool_error(
            "revision_conflict",
            "文件内容已变化，请重新读取并使用最新 revision 重试",
        ),
        PathPolicyError::Io(_) => tool_error(
            "io_error",
            "文件系统操作失败，请检查文件权限或磁盘空间后重试",
        ),
    }
}

async fn validate_media_path(
    ctx: &McpContext,
    raw_path: &str,
) -> Result<PathBuf, McpToolCallResult> {
    let policy = ctx.path_policy.clone();
    let owned = raw_path.to_string();
    match tokio::task::spawn_blocking(move || {
        policy.validate_external_read_media(Path::new(&owned))
    })
    .await
    {
        Ok(Ok(path)) => Ok(path),
        Ok(Err(err)) => Err(path_error_result(&err)),
        Err(err) => {
            tracing::warn!(
                kind = join_error_kind(&err),
                "MCP 视觉工具路径校验后台任务异常终止"
            );
            Err(tool_error("internal", "路径校验任务异常终止，请稍后重试"))
        }
    }
}

fn redact_value(value: &mut Value, registry: &SecretRegistry) {
    match value {
        Value::String(text) => *text = registry.redact(text),
        Value::Array(items) => {
            for item in items {
                redact_value(item, registry);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                redact_value(item, registry);
            }
        }
        _ => {}
    }
}

fn json_result_redacted(ctx: &McpContext, value: &Value) -> McpToolCallResult {
    let mut redacted = value.clone();
    redact_value(&mut redacted, &ctx.state.secret_registry);
    json_tool_result(&redacted)
}

fn result_text(result: &McpToolCallResult) -> &str {
    result
        .content
        .first()
        .and_then(|block| match block {
            crate::mcp::McpContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 重型操作执行：信号量 + 超时取消（许可随后台任务生命周期释放）
// ---------------------------------------------------------------------------

enum VisionOpFailure {
    Busy(McpToolCallResult),
    Timeout(Duration),
    Join(&'static str),
    Ipc(IpcError),
}

fn vision_timeout_message(timeout: Duration) -> String {
    let secs = timeout.as_secs();
    if secs > 0 {
        format!("操作超过 {secs} 秒未完成，已触发取消，请稍后重试")
    } else {
        format!(
            "操作超过 {} 毫秒未完成，已触发取消，请稍后重试",
            timeout.as_millis().max(1)
        )
    }
}

fn failure_code_message(ctx: &McpContext, failure: &VisionOpFailure) -> (String, String) {
    match failure {
        VisionOpFailure::Busy(result) => {
            let registry = &ctx.state.secret_registry;
            if let Ok(value) = serde_json::from_str::<Value>(result_text(result)) {
                let code = value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("busy")
                    .to_string();
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("重型媒体任务繁忙")
                    .to_string();
                (code, registry.redact(&message))
            } else {
                ("busy".to_string(), "重型媒体任务繁忙".to_string())
            }
        }
        VisionOpFailure::Timeout(timeout) => (
            "timeout".to_string(),
            ctx.state
                .secret_registry
                .redact(&vision_timeout_message(*timeout)),
        ),
        VisionOpFailure::Join(kind) => {
            ("internal".to_string(), format!("后台任务异常终止：{kind}"))
        }
        VisionOpFailure::Ipc(err) => {
            let code = if err.code.trim().is_empty() {
                "internal".to_string()
            } else {
                err.code.clone()
            };
            (code, ctx.state.secret_registry.redact(&err.message))
        }
    }
}

fn failure_tool_result(ctx: &McpContext, failure: VisionOpFailure) -> McpToolCallResult {
    match failure {
        VisionOpFailure::Busy(result) => result,
        VisionOpFailure::Timeout(timeout) => {
            tool_error_redacted(ctx, "timeout", &vision_timeout_message(timeout), None)
        }
        VisionOpFailure::Join(_) => tool_error("internal", "后台任务异常终止，请稍后重试"),
        VisionOpFailure::Ipc(err) => tool_error_redacted(
            ctx,
            if err.code.trim().is_empty() {
                "internal"
            } else {
                err.code.as_str()
            },
            &err.message,
            err.hint.as_deref(),
        ),
    }
}

async fn run_vision_op<T, F>(
    ctx: &McpContext,
    cancel: Arc<AtomicBool>,
    notify: Arc<Notify>,
    operation: F,
) -> Result<T, VisionOpFailure>
where
    T: Send + 'static,
    F: Future<Output = IpcResult<T>> + Send + 'static,
{
    let permit = match acquire_heavy_permit(ctx).await {
        Ok(permit) => permit,
        Err(result) => return Err(VisionOpFailure::Busy(result)),
    };
    let timeout = vision_op_timeout();
    let handle = tokio::spawn(async move {
        // 许可必须跟随后台任务真实生命周期：任务退出后自动 drop，超时返回不会提前释放。
        let _permit = permit;
        operation.await
    });
    match tokio::time::timeout(timeout, handle).await {
        Ok(Ok(Ok(value))) => Ok(value),
        Ok(Ok(Err(err))) => Err(VisionOpFailure::Ipc(err)),
        Ok(Err(join_err)) => Err(VisionOpFailure::Join(join_error_kind(&join_err))),
        Err(_) => {
            cancel.store(true, Ordering::SeqCst);
            notify.notify_waiters();
            Err(VisionOpFailure::Timeout(timeout))
        }
    }
}

async fn execute_auto_roi_operation(
    settings: Settings,
    req: AutoDetectRoiRequest,
    cancel: Arc<AtomicBool>,
    notify: Arc<Notify>,
) -> IpcResult<AutoDetectRoiResult> {
    #[cfg(test)]
    if let Some(executor) = take_test_auto_roi_executor() {
        return executor(cancel, notify).await;
    }
    let _ = notify;
    tokio::task::spawn_blocking(move || auto_detect_roi_blocking(&settings, &req, &cancel))
        .await
        .map_err(|e| IpcError::new("io", format!("自动框选任务异常：{e}")))?
}

async fn execute_preview_operation(
    settings: Settings,
    req: PreviewOcrFrameRequest,
    cancel: Arc<AtomicBool>,
    notify: Arc<Notify>,
) -> IpcResult<PreviewOcrResultDto> {
    #[cfg(test)]
    if let Some(executor) = take_test_preview_executor() {
        return executor(cancel, notify).await;
    }
    execute_preview_ocr_frame(&settings, req, cancel, Some(notify)).await
}

// ---------------------------------------------------------------------------
// 参数解析
// ---------------------------------------------------------------------------

fn resolve_video_path(
    video_path: Option<String>,
    path: Option<String>,
) -> Result<String, McpToolCallResult> {
    let normalize = |value: Option<String>| -> Result<Option<String>, McpToolCallResult> {
        match value {
            None => Ok(None),
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(tool_error(
                        "invalid_params",
                        "video_path/path 必须是非空字符串",
                    ));
                }
                if trimmed.contains('\0') {
                    return Err(tool_error("invalid_params", "视频路径包含非法字符"));
                }
                Ok(Some(trimmed.to_string()))
            }
        }
    };
    let from_video = normalize(video_path)?;
    let from_path = normalize(path)?;
    match (from_video, from_path) {
        (Some(path), None) | (None, Some(path)) => Ok(path),
        (None, None) => Err(tool_error(
            "invalid_params",
            "缺少必填参数 video_path（或兼容别名 path）",
        )),
        (Some(_), Some(_)) => Err(tool_error(
            "invalid_params",
            "video_path 与 path 只能提供其一",
        )),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AutoDetectRoiArgs {
    #[serde(default)]
    video_path: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    max_regions: Option<usize>,
    #[serde(default)]
    initial_samples: Option<usize>,
    #[serde(default)]
    max_samples: Option<usize>,
    #[serde(default)]
    trim_edge_ratio: Option<f64>,
    #[serde(default)]
    mode: Option<OcrMode>,
}

impl AutoDetectRoiArgs {
    fn into_request(
        self,
        canonical_path: PathBuf,
    ) -> Result<AutoDetectRoiRequest, McpToolCallResult> {
        if let Some(max_regions) = self.max_regions {
            if !(1..=MAX_SUBTITLE_REGIONS).contains(&max_regions) {
                return Err(tool_error(
                    "invalid_params",
                    "max_regions 必须在 1~6 范围内",
                ));
            }
        }
        for (label, value) in [
            ("initial_samples", self.initial_samples),
            ("max_samples", self.max_samples),
        ] {
            if let Some(value) = value {
                if value == 0 || value > MAX_AUTO_ROI_SAMPLES {
                    return Err(tool_error(
                        "invalid_params",
                        &format!("{label} 必须在 1~{MAX_AUTO_ROI_SAMPLES} 范围内"),
                    ));
                }
            }
        }
        if let (Some(initial), Some(max)) = (self.initial_samples, self.max_samples) {
            if max < initial {
                return Err(tool_error(
                    "invalid_params",
                    "max_samples 不能小于 initial_samples",
                ));
            }
        }
        let trim_edge_ratio = match self.trim_edge_ratio {
            Some(ratio) => {
                let ratio_f32 = ratio as f32;
                if !ratio.is_finite() || !ratio_f32.is_finite() || !(0.0..=0.45).contains(&ratio) {
                    return Err(tool_error(
                        "invalid_params",
                        "trim_edge_ratio 必须是 0~0.45 的有限数字",
                    ));
                }
                Some(ratio_f32)
            }
            None => None,
        };
        Ok(AutoDetectRoiRequest {
            path: canonical_path,
            max_regions: self.max_regions,
            initial_samples: self.initial_samples,
            max_samples: self.max_samples,
            trim_edge_ratio,
            mode: self.mode,
            // MCP 不暴露可执行路径覆盖，始终使用本地设置。
            ffmpeg_path: None,
            ffprobe_path: None,
        })
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewRoiArgs {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl PreviewRoiArgs {
    fn validate(self) -> Result<RoiDto, McpToolCallResult> {
        let dto = RoiDto {
            x: self.x,
            y: self.y,
            w: self.w,
            h: self.h,
        };
        dto.validate()
            .map_err(|err| tool_error("invalid_params", &format!("ROI 非法：{}", err.message)))?;
        Ok(dto)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewWrapArgs {
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    suffix: String,
}

impl From<PreviewWrapArgs> for SubtitleWrap {
    fn from(args: PreviewWrapArgs) -> Self {
        SubtitleWrap::new(args.prefix, args.suffix)
    }
}

fn default_region_slot() -> u8 {
    1
}

fn default_region_language() -> String {
    "auto".to_string()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PreviewRegionArgs {
    #[serde(default)]
    id: String,
    #[serde(default = "default_region_slot")]
    slot: u8,
    roi: PreviewRoiArgs,
    #[serde(default = "default_region_language")]
    language: String,
    #[serde(default)]
    alignment: SubtitleAlignment,
    #[serde(default)]
    wrap: PreviewWrapArgs,
    #[serde(default, rename = "style_rule", alias = "styleRule")]
    style_rule: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewOcrArgs {
    #[serde(default)]
    video_path: Option<String>,
    #[serde(default)]
    path: Option<String>,
    timestamp_sec: f64,
    #[serde(default)]
    roi: Option<PreviewRoiArgs>,
    #[serde(default)]
    mode: Option<OcrMode>,
    #[serde(default)]
    target_language: Option<String>,
    #[serde(default, rename = "style_rule", alias = "styleRule")]
    style_rule: Option<String>,
    #[serde(default)]
    stitch_width: Option<u32>,
    #[serde(default, alias = "wrap")]
    primary_wrap: PreviewWrapArgs,
    #[serde(default)]
    regions: Vec<PreviewRegionArgs>,
}

impl PreviewOcrArgs {
    fn into_request(
        self,
        canonical_path: PathBuf,
    ) -> Result<PreviewOcrFrameRequest, McpToolCallResult> {
        if !self.timestamp_sec.is_finite() || self.timestamp_sec < 0.0 {
            return Err(tool_error(
                "invalid_params",
                "timestamp_sec 必须是有限且 >= 0 的数字",
            ));
        }
        if let Some(width) = self.stitch_width {
            if !(MIN_STITCH_WIDTH..=MAX_STITCH_WIDTH).contains(&width) {
                return Err(tool_error(
                    "invalid_params",
                    &format!("stitch_width 必须在 {MIN_STITCH_WIDTH}~{MAX_STITCH_WIDTH} 范围内"),
                ));
            }
        }
        if self.regions.len() > MAX_SUBTITLE_REGIONS {
            return Err(tool_error(
                "invalid_params",
                &format!("regions 最多 {MAX_SUBTITLE_REGIONS} 个"),
            ));
        }
        let top_level_style_rule =
            normalize_style_rule(self.style_rule.as_deref()).map_err(|err| {
                tool_error("invalid_params", &format!("顶层 style_rule 不合法：{err}"))
            })?;
        if !self.regions.is_empty() && top_level_style_rule.is_some() {
            return Err(tool_error(
                "invalid_params",
                "已提供 regions 时不得同时设置顶层 style_rule（请写入对应字幕区域）",
            ));
        }
        let mut seen_slots = BTreeSet::new();
        let mut regions = Vec::with_capacity(self.regions.len());
        for region in self.regions {
            if !(1..=MAX_SUBTITLE_REGIONS as u8).contains(&region.slot) {
                return Err(tool_error(
                    "invalid_params",
                    &format!("regions.slot 必须在 1~{MAX_SUBTITLE_REGIONS} 范围内"),
                ));
            }
            if !seen_slots.insert(region.slot) {
                return Err(tool_error("invalid_params", "regions 中存在重复的 slot"));
            }
            let roi = region.roi.validate()?;
            let style_rule = normalize_style_rule(region.style_rule.as_deref()).map_err(|err| {
                tool_error(
                    "invalid_params",
                    &format!(
                        "regions 中第 {} 个区域 style_rule 不合法：{err}",
                        region.slot
                    ),
                )
            })?;
            regions.push(SubtitleRegionDto {
                id: region.id,
                slot: region.slot,
                roi,
                language: region.language,
                detected_language: None,
                alignment: region.alignment,
                wrap: region.wrap.into(),
                origin: None,
                anchor: None,
                style_rule,
                role: Default::default(),
                name: None,
            });
        }
        let roi = match self.roi {
            Some(roi) => roi.validate()?,
            None => {
                if let Some(first) = regions.first() {
                    first.roi.clone()
                } else {
                    return Err(tool_error(
                        "invalid_params",
                        "缺少必填参数 roi（或提供非空 regions）",
                    ));
                }
            }
        };
        let target_language = self
            .target_language
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        Ok(PreviewOcrFrameRequest {
            path: canonical_path,
            timestamp_sec: self.timestamp_sec,
            roi,
            mode: self.mode,
            target_language,
            // 忽略任何请求级覆盖：MCP 始终读取本地 settings.effective_api()。
            api: None,
            stitch_width: self.stitch_width,
            primary_wrap: self.primary_wrap.into(),
            regions,
            style_rule: top_level_style_rule,
            ffmpeg_path: None,
            ffprobe_path: None,
        })
    }
}

// ---------------------------------------------------------------------------
// 工具处理
// ---------------------------------------------------------------------------

async fn handle_auto_detect_roi(ctx: &McpContext, args: Value) -> McpToolCallResult {
    if let Err(result) = ensure_read_write(ctx) {
        return result;
    }
    if let Err(result) = reject_forbidden_override_fields(ctx, &args) {
        return result;
    }
    let parsed: AutoDetectRoiArgs = match parse_tool_args(args) {
        Ok(value) => value,
        Err(result) => return result,
    };
    let video_path = match resolve_video_path(parsed.video_path.clone(), parsed.path.clone()) {
        Ok(path) => path,
        Err(result) => return result,
    };
    let canonical = match validate_media_path(ctx, &video_path).await {
        Ok(path) => path,
        Err(result) => return result,
    };
    let req = match parsed.into_request(canonical) {
        Ok(request) => request,
        Err(result) => return result,
    };
    let video_name = ctx.state.secret_registry.redact(
        &req.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "<unknown>".to_string()),
    );
    let requested_mode = req.mode;
    let requested_max_regions = req.max_regions;
    let settings = ctx.state.settings_snapshot();

    let started = Instant::now();
    let cancel = Arc::new(AtomicBool::new(false));
    let notify = Arc::new(Notify::new());
    let op_cancel = Arc::clone(&cancel);
    let op_notify = Arc::clone(&notify);
    let result = run_vision_op(ctx, cancel, notify, async move {
        execute_auto_roi_operation(settings, req, op_cancel, op_notify).await
    })
    .await;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    match &result {
        Ok(out) => {
            let coords: Vec<[f32; 4]> = out
                .regions
                .iter()
                .map(|region| [region.roi.x, region.roi.y, region.roi.w, region.roi.h])
                .collect();
            let backend = ctx.state.secret_registry.redact(&out.backend);
            tracing::info!(
                video = %video_name,
                mode = ?requested_mode,
                max_regions = ?requested_max_regions,
                regions = out.regions.len(),
                region_coords = ?coords,
                backend = %backend,
                low_confidence = out.low_confidence,
                elapsed_ms = elapsed_ms,
                "MCP 自动框选完成"
            );
        }
        Err(failure) => {
            let (code, message) = failure_code_message(ctx, failure);
            tracing::warn!(
                video = %video_name,
                mode = ?requested_mode,
                max_regions = ?requested_max_regions,
                elapsed_ms = elapsed_ms,
                error_code = %code,
                error = %message,
                "MCP 自动框选失败"
            );
        }
    }

    match result {
        Ok(out) => match serde_json::to_value(&out) {
            Ok(value) => json_result_redacted(ctx, &value),
            Err(_) => tool_error("internal", "自动框选结果序列化失败"),
        },
        Err(failure) => failure_tool_result(ctx, failure),
    }
}

async fn handle_preview_ocr_frame(ctx: &McpContext, args: Value) -> McpToolCallResult {
    if let Err(result) = ensure_read_write(ctx) {
        return result;
    }
    if let Err(result) = reject_forbidden_override_fields(ctx, &args) {
        return result;
    }
    let parsed: PreviewOcrArgs = match parse_tool_args(args) {
        Ok(value) => value,
        Err(result) => return result,
    };
    let video_path = match resolve_video_path(parsed.video_path.clone(), parsed.path.clone()) {
        Ok(path) => path,
        Err(result) => return result,
    };
    let canonical = match validate_media_path(ctx, &video_path).await {
        Ok(path) => path,
        Err(result) => return result,
    };
    let req = match parsed.into_request(canonical) {
        Ok(request) => request,
        Err(result) => return result,
    };
    let video_name = ctx.state.secret_registry.redact(
        &req.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "<unknown>".to_string()),
    );
    let timestamp_sec = req.timestamp_sec;
    let region_coords: Vec<[f32; 4]> = if req.regions.is_empty() {
        vec![[req.roi.x, req.roi.y, req.roi.w, req.roi.h]]
    } else {
        let mut regions = req.regions.clone();
        regions.sort_by_key(|region| region.slot);
        regions
            .iter()
            .map(|region| [region.roi.x, region.roi.y, region.roi.w, region.roi.h])
            .collect()
    };
    let settings = ctx.state.settings_snapshot();

    let started = Instant::now();
    let cancel = Arc::new(AtomicBool::new(false));
    let notify = Arc::new(Notify::new());
    let op_cancel = Arc::clone(&cancel);
    let op_notify = Arc::clone(&notify);
    let result = run_vision_op(ctx, cancel, notify, async move {
        execute_preview_operation(settings, req, op_cancel, op_notify).await
    })
    .await;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    match &result {
        Ok(out) => {
            let model = ctx.state.secret_registry.redact(&out.model);
            tracing::info!(
                video = %video_name,
                timestamp_sec = timestamp_sec,
                regions = region_coords.len(),
                region_coords = ?region_coords,
                model = %model,
                elapsed_ms = elapsed_ms,
                tokens = out.total_tokens,
                region_results = out.region_results.len(),
                text_chars = out.text.chars().count(),
                parse_failed = out.parse_error.is_some(),
                "MCP 单帧试识别完成"
            );
        }
        Err(failure) => {
            let (code, message) = failure_code_message(ctx, failure);
            tracing::warn!(
                video = %video_name,
                timestamp_sec = timestamp_sec,
                regions = region_coords.len(),
                region_coords = ?region_coords,
                elapsed_ms = elapsed_ms,
                error_code = %code,
                error = %message,
                "MCP 单帧试识别失败"
            );
        }
    }

    match result {
        Ok(out) => match serde_json::to_value(&out) {
            Ok(value) => json_result_redacted(ctx, &value),
            Err(_) => tool_error("internal", "单帧试识别结果序列化失败"),
        },
        Err(failure) => failure_tool_result(ctx, failure),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicU64;
    use std::sync::{Mutex, RwLock};

    use crate::dto::{ApiSettings, PreviewOcrRegionResult};
    use crate::event_sink::{EventSink, NoopEventSink};
    use crate::mcp::auth::default_allowed_hosts;
    use crate::mcp::{
        build_default_tool_registry, McpAuthSnapshot, McpContentBlock, McpToolDispatchError,
        McpToolDispatcher, DEFAULT_HEAVY_OP_PERMITS,
    };
    use crate::mcp_path_policy::McpPathPolicy;
    use crate::state::AppState;
    use crate::task_service::TaskService;

    use super::super::tools_media_sub::set_test_heavy_permit_timeout;
    use super::*;

    const TEST_TOKEN: &str = "test-token-0123456789";
    const TEST_API_KEY: &str = "sk-secret-test-key-123456";

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(name: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = PathBuf::from(format!(
                "/tmp/opencode/mcp-4-2-{name}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("创建测试临时目录失败");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct VisionTestGuard;

    impl VisionTestGuard {
        fn new() -> Self {
            Self
        }
    }

    impl Drop for VisionTestGuard {
        fn drop(&mut self) {
            set_test_vision_op_timeout(None);
            set_test_auto_roi_executor(None);
            set_test_preview_executor(None);
            set_test_heavy_permit_timeout(None);
        }
    }

    struct TestEnv {
        root: TempRoot,
        ctx: Arc<McpContext>,
        video_path: PathBuf,
    }

    impl TestEnv {
        fn new(name: &str, settings: Settings) -> Self {
            let root = TempRoot::new(name);
            let config_dir = root.path().join("config");
            let tasks_root = root.path().join("tasks");
            let exe_dir = root.path().join("exe");
            let log_dir = root.path().join("logs");
            for dir in [&config_dir, &tasks_root, &exe_dir, &log_dir] {
                fs::create_dir_all(dir).expect("创建测试目录失败");
            }
            let video_path = root.path().join("episode.mp4");
            fs::write(&video_path, b"fake-video-bytes").expect("写入测试视频失败");
            let state = Arc::new(AppState::new_with_log_dir(
                settings,
                config_dir.clone(),
                tasks_root.clone(),
                exe_dir,
                log_dir.clone(),
            ));
            let events: Arc<dyn EventSink> = Arc::new(NoopEventSink);
            let task_service = TaskService::new(Arc::clone(&state), events);
            let path_policy = McpPathPolicy::new(tasks_root, config_dir, log_dir);
            let bind_addr = "127.0.0.1:0".parse().expect("测试监听地址非法");
            let snapshot = McpAuthSnapshot::new(
                TEST_TOKEN,
                McpAccessMode::ReadWrite,
                default_allowed_hosts(bind_addr),
                Vec::new(),
            );
            let auth = Arc::new(RwLock::new(Arc::new(snapshot)));
            let dispatcher: Arc<dyn McpToolDispatcher> = Arc::new(build_default_tool_registry());
            let ctx = Arc::new(McpContext::new(
                state,
                task_service,
                path_policy,
                auth,
                dispatcher,
            ));
            Self {
                root,
                ctx,
                video_path,
            }
        }
    }

    fn settings_with_api_key() -> Settings {
        Settings {
            api: ApiSettings {
                base_url: "http://127.0.0.1:9/v1".to_string(),
                api_key: TEST_API_KEY.to_string(),
                model: "test-model".to_string(),
                ..ApiSettings::default()
            },
            ..Settings::default()
        }
    }

    fn set_context_access(env: &TestEnv, mode: McpAccessMode) {
        let bind_addr = "127.0.0.1:0".parse().expect("测试监听地址非法");
        env.ctx.replace_auth_snapshot(McpAuthSnapshot::new(
            TEST_TOKEN,
            mode,
            default_allowed_hosts(bind_addr),
            Vec::new(),
        ));
    }

    async fn call_tool_with_ctx_auth(
        env: &TestEnv,
        name: &str,
        arguments: Value,
    ) -> McpToolCallResult {
        let auth = env.ctx.current_auth();
        env.ctx
            .tool_dispatcher
            .call_tool(&env.ctx, auth.as_ref(), name, arguments)
            .await
            .unwrap_or_else(|err| panic!("工具 {name} 返回协议错误：{err}"))
    }

    fn tool_text(result: &McpToolCallResult) -> &str {
        match result.content.first() {
            Some(McpContentBlock::Text { text }) => text,
            other => panic!("期望文本内容块，实际：{other:?}"),
        }
    }

    fn ok_json(result: &McpToolCallResult) -> Value {
        assert!(
            !result.is_error,
            "期望成功结果，实际错误：{}",
            tool_text(result)
        );
        serde_json::from_str(tool_text(result)).expect("成功结果文本不是合法 JSON")
    }

    fn err_json(result: &McpToolCallResult) -> Value {
        assert!(
            result.is_error,
            "期望错误结果，实际成功：{}",
            tool_text(result)
        );
        serde_json::from_str(tool_text(result)).expect("错误结果文本不是合法 JSON")
    }

    fn auto_args(video_path: &Path) -> Value {
        json!({
            "video_path": video_path.display().to_string(),
            "max_regions": 2
        })
    }

    fn preview_args(video_path: &Path) -> Value {
        json!({
            "video_path": video_path.display().to_string(),
            "timestamp_sec": 1.5,
            "roi": { "x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3 }
        })
    }

    fn mock_auto_result(backend: &str, hint: Option<String>) -> AutoDetectRoiResult {
        AutoDetectRoiResult {
            regions: vec![SubtitleRegionDto {
                id: "r1".to_string(),
                slot: 1,
                roi: RoiDto {
                    x: 0.1,
                    y: 0.2,
                    w: 0.5,
                    h: 0.3,
                },
                language: "auto".to_string(),
                detected_language: None,
                alignment: SubtitleAlignment::An2,
                wrap: SubtitleWrap::default(),
                origin: None,
                anchor: None,
                style_rule: None,
                role: Default::default(),
                name: None,
            }],
            bands: Vec::new(),
            samples: Vec::new(),
            sampled_frames: 2,
            hit_frames: 1,
            low_confidence: false,
            backend: backend.to_string(),
            elapsed_ms: 5,
            fallback_hint: hint,
            representative_time_ms: Some(1500),
            line_boxes: Vec::new(),
        }
    }

    fn install_auto_executor<F>(build: F)
    where
        F: Fn(
                Arc<AtomicBool>,
                Arc<Notify>,
            ) -> Pin<Box<dyn Future<Output = IpcResult<AutoDetectRoiResult>> + Send>>
            + Send
            + Sync
            + 'static,
    {
        set_test_auto_roi_executor(Some(Arc::new(build)));
    }

    fn install_preview_executor<F>(build: F)
    where
        F: Fn(
                Arc<AtomicBool>,
                Arc<Notify>,
            ) -> Pin<Box<dyn Future<Output = IpcResult<PreviewOcrResultDto>> + Send>>
            + Send
            + Sync
            + 'static,
    {
        set_test_preview_executor(Some(Arc::new(build)));
    }

    fn resize_heavy_permits(env: &mut TestEnv, permits: usize) {
        let ctx = &env.ctx;
        env.ctx = Arc::new(McpContext {
            state: Arc::clone(&ctx.state),
            task_service: ctx.task_service.clone(),
            path_policy: ctx.path_policy.clone(),
            auth: ctx.auth.clone(),
            tool_dispatcher: Arc::clone(&ctx.tool_dispatcher),
            heavy_op_semaphore: Arc::new(tokio::sync::Semaphore::new(permits)),
            idempotency: Arc::clone(&ctx.idempotency),
            accepting: std::sync::atomic::AtomicBool::new(ctx.is_accepting()),
            before_dispatch_hook: std::sync::Mutex::new(None),
        });
    }

    #[test]
    fn registry_exposes_vision_tools_as_read_write_with_strict_schemas() {
        let registry = build_default_tool_registry();
        let tools = registry.list_tools();
        let forbidden_keys = [
            "api",
            "api_key",
            "apiKey",
            "base_url",
            "baseUrl",
            "endpoint",
            "provider",
            "profiles",
            "active_ocr_profile_id",
            "ffmpeg_path",
            "ffprobe_path",
        ];
        for name in ["auto_detect_roi", "preview_ocr_frame"] {
            assert_eq!(
                registry.required_access(name),
                Some(McpAccessMode::ReadWrite),
                "工具 {name} 必须注册为 ReadWrite"
            );
            let tool = tools
                .iter()
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("缺少工具 {name}"));
            assert_eq!(
                tool.annotations,
                McpToolAnnotations {
                    read_only_hint: false,
                    destructive_hint: true,
                },
                "工具 {name} annotations 不符合控制工具约定"
            );
            let schema = &tool.input_schema;
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["additionalProperties"], false);
            let properties = schema["properties"]
                .as_object()
                .expect("inputSchema.properties 必须是对象");
            for forbidden in forbidden_keys {
                assert!(
                    !properties.contains_key(forbidden),
                    "工具 {name} schema 不应暴露字段 {forbidden}"
                );
            }
            let any_of = schema["anyOf"].as_array().expect("schema 缺少 anyOf");
            assert!(any_of
                .iter()
                .any(|item| item == &json!({"required": ["video_path"]})));
            assert!(any_of
                .iter()
                .any(|item| item == &json!({"required": ["path"]})));
        }

        let preview = tools
            .iter()
            .find(|tool| tool.name == "preview_ocr_frame")
            .expect("缺少 preview_ocr_frame");
        let preview_schema = &preview.input_schema;
        let required = preview_schema["required"]
            .as_array()
            .expect("preview schema 缺少 required");
        assert!(required.contains(&json!("timestamp_sec")));
        assert_eq!(
            preview_schema["properties"]["roi"]["additionalProperties"],
            false
        );
        assert_eq!(
            preview_schema["properties"]["primary_wrap"]["additionalProperties"],
            false
        );
        assert_eq!(preview_schema["properties"]["style_rule"]["type"], "string");
        let region_item = &preview_schema["properties"]["regions"]["items"];
        assert_eq!(region_item["additionalProperties"], false);
        assert_eq!(
            region_item["properties"]["roi"]["additionalProperties"],
            false
        );
        assert_eq!(
            region_item["properties"]["wrap"]["additionalProperties"],
            false
        );
        assert_eq!(region_item["properties"]["style_rule"]["type"], "string");
        assert!(region_item["properties"]["style_rule"]["description"]
            .as_str()
            .unwrap_or_default()
            .contains("500"));
        assert_eq!(preview_schema["properties"]["regions"]["maxItems"], 6);
    }

    #[test]
    fn preview_ocr_args_normalizes_and_validates_style_rules() {
        let path = PathBuf::from("/tmp/opencode/mock-preview.mp4");
        let parse = |value: Value| -> PreviewOcrArgs {
            serde_json::from_value(value).expect("preview 参数反序列化失败")
        };

        // 多区域：逐区域归一化（兼容 snake_case 与 camelCase），空白规则归一化为 None。
        let args = parse(json!({
            "video_path": "/tmp/opencode/episode.mp4",
            "timestamp_sec": 1.0,
            "regions": [
                {
                    "slot": 1,
                    "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3},
                    "style_rule": "  忽略连笔花体  \r\n第二行  "
                },
                {
                    "slot": 2,
                    "roi": {"x": 0.1, "y": 0.6, "w": 0.5, "h": 0.3},
                    "styleRule": " \r\n "
                }
            ]
        }));
        let request = args
            .into_request(path.clone())
            .expect("合法多区域参数应通过");
        assert_eq!(
            request.regions[0].style_rule.as_deref(),
            Some("忽略连笔花体\n第二行")
        );
        assert_eq!(request.regions[1].style_rule, None);
        assert_eq!(request.style_rule, None);

        // 旧单框 roi 入口：顶层 style_rule 归一化透传（含 styleRule 别名）。
        let legacy = parse(json!({
            "video_path": "/tmp/opencode/episode.mp4",
            "timestamp_sec": 1.0,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "styleRule": "  仅保留花体  \r\n第二行  "
        }));
        let request = legacy
            .into_request(path.clone())
            .expect("合法单框参数应通过");
        assert!(request.regions.is_empty());
        assert_eq!(request.style_rule.as_deref(), Some("仅保留花体\n第二行"));

        // regions 非空时顶层空白 style_rule 归一化为 None，允许通过。
        let blank_top_level = parse(json!({
            "video_path": "/tmp/opencode/episode.mp4",
            "timestamp_sec": 1.0,
            "regions": [
                {"slot": 1, "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3}}
            ],
            "style_rule": " \r\n "
        }));
        assert!(
            blank_top_level.into_request(path.clone()).is_ok(),
            "空白顶层规则归一化为 None 后不应与 regions 冲突"
        );

        let invalid_cases = [
            json!({
                "video_path": "/tmp/opencode/episode.mp4",
                "timestamp_sec": 1.0,
                "regions": [{
                    "slot": 1,
                    "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3},
                    "style_rule": "花体\u{0007}"
                }]
            }),
            json!({
                "video_path": "/tmp/opencode/episode.mp4",
                "timestamp_sec": 1.0,
                "regions": [{
                    "slot": 1,
                    "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3},
                    "style_rule": "花".repeat(501)
                }]
            }),
            json!({
                "video_path": "/tmp/opencode/episode.mp4",
                "timestamp_sec": 1.0,
                "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
                "style_rule": "花体\u{0007}"
            }),
            json!({
                "video_path": "/tmp/opencode/episode.mp4",
                "timestamp_sec": 1.0,
                "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
                "style_rule": "花".repeat(501)
            }),
            json!({
                "video_path": "/tmp/opencode/episode.mp4",
                "timestamp_sec": 1.0,
                "regions": [
                    {"slot": 1, "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3}}
                ],
                "style_rule": "忽略花体"
            }),
        ];
        for args in invalid_cases {
            let error = err_json(&parse(args).into_request(path.clone()).unwrap_err());
            assert_eq!(
                error["error"], "invalid_params",
                "非法或冲突 style_rule 应返回 invalid_params：{error}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_write_tools_are_rejected_in_read_only_mode() {
        let env = TestEnv::new("readonly", settings_with_api_key());
        let _guard = VisionTestGuard::new();
        set_context_access(&env, McpAccessMode::ReadOnly);

        for (name, args) in [
            ("auto_detect_roi", auto_args(&env.video_path)),
            ("preview_ocr_frame", preview_args(&env.video_path)),
        ] {
            let auth = env.ctx.current_auth();
            let err = env
                .ctx
                .tool_dispatcher
                .call_tool(&env.ctx, auth.as_ref(), name, args.clone())
                .await
                .expect_err("只读模式必须拦截 ReadWrite 工具");
            assert!(
                matches!(err, McpToolDispatchError::PermissionDenied(_)),
                "工具 {name} 应返回 PermissionDenied，实际：{err:?}"
            );

            // 防御性二次校验：即使绕过分发器权限门禁，处理函数也必须拒绝只读上下文。
            let rw_auth =
                McpAuthSnapshot::new(TEST_TOKEN, McpAccessMode::ReadWrite, Vec::new(), Vec::new());
            let result = env
                .ctx
                .tool_dispatcher
                .call_tool(&env.ctx, &rw_auth, name, args)
                .await
                .expect("应返回结构化工具错误而非协议错误");
            let error = err_json(&result);
            assert_eq!(error["error"], "permission_denied", "工具 {name}：{error}");
        }
        set_context_access(&env, McpAccessMode::ReadWrite);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn media_path_policy_rejects_invalid_unsupported_forbidden_and_missing_paths() {
        let env = TestEnv::new("paths", settings_with_api_key());
        let _guard = VisionTestGuard::new();
        let unsupported = env.root.path().join("notes.txt");
        fs::write(&unsupported, b"not a video").expect("写入非视频文件失败");
        let missing = env.root.path().join("missing.mp4");
        let cases = [
            (unsupported, "unsupported_extension"),
            (missing, "not_found"),
            (PathBuf::from("/etc/secret.mp4"), "forbidden_path"),
            (PathBuf::from("relative.mp4"), "invalid_path"),
        ];
        for (path, expected_code) in cases {
            let auto = call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&path)).await;
            let auto_error = err_json(&auto);
            assert_eq!(
                auto_error["error"],
                expected_code,
                "auto_detect_roi 路径 {}：{auto_error}",
                path.display()
            );

            let preview =
                call_tool_with_ctx_auth(&env, "preview_ocr_frame", preview_args(&path)).await;
            let preview_error = err_json(&preview);
            assert_eq!(
                preview_error["error"],
                expected_code,
                "preview_ocr_frame 路径 {}：{preview_error}",
                path.display()
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_parameters_are_rejected_before_heavy_execution() {
        let env = TestEnv::new("invalid-params", settings_with_api_key());
        let _guard = VisionTestGuard::new();
        let video = env.video_path.display().to_string();

        let auto_cases = vec![
            json!({}),
            json!({"video_path": ""}),
            json!({"video_path": "  "}),
            json!({"video_path": video, "path": video}),
            json!({"video_path": video, "max_regions": 0}),
            json!({"video_path": video, "max_regions": 7}),
            json!({"video_path": video, "initial_samples": 0}),
            json!({"video_path": video, "max_samples": 1001}),
            json!({"video_path": video, "initial_samples": 20, "max_samples": 10}),
            json!({"video_path": video, "trim_edge_ratio": 0.5}),
            json!({"video_path": video, "trim_edge_ratio": -0.1}),
            json!({"video_path": video, "mode": "bogus"}),
            json!({"video_path": video, "unknown_field": true}),
        ];
        for args in auto_cases {
            let result = call_tool_with_ctx_auth(&env, "auto_detect_roi", args.clone()).await;
            let error = err_json(&result);
            assert_eq!(
                error["error"], "invalid_params",
                "auto_detect_roi 参数 {args} 应返回 invalid_params：{error}"
            );
        }

        let preview_cases = vec![
            json!({"video_path": video, "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3}}),
            json!({"video_path": video, "timestamp_sec": -1.0, "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3}}),
            json!({"video_path": video, "timestamp_sec": 1.0}),
            json!({"video_path": video, "timestamp_sec": 1.0, "roi": {"x": 0.9, "y": 0.2, "w": 0.2, "h": 0.3}}),
            json!({"video_path": video, "timestamp_sec": 1.0, "roi": {"x": 0.1, "y": 0.2, "w": 0.0, "h": 0.3}}),
            json!({"video_path": video, "timestamp_sec": 1.0, "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3}, "stitch_width": 500}),
            json!({"video_path": video, "timestamp_sec": 1.0, "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3}, "stitch_width": 5000}),
            json!({
                "video_path": video,
                "timestamp_sec": 1.0,
                "regions": [
                    {"slot": 1, "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3}},
                    {"slot": 1, "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3}}
                ]
            }),
            json!({
                "video_path": video,
                "timestamp_sec": 1.0,
                "regions": [{"slot": 0, "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3}}]
            }),
            json!({
                "video_path": video,
                "timestamp_sec": 1.0,
                "regions": (1..=7)
                    .map(|slot| json!({
                        "slot": slot,
                        "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3}
                    }))
                    .collect::<Vec<_>>()
            }),
            json!({
                "video_path": video,
                "timestamp_sec": 1.0,
                "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3},
                "mode": "bogus"
            }),
            json!({
                "video_path": video,
                "timestamp_sec": 1.0,
                "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3, "api_key": "x"}
            }),
        ];
        for args in preview_cases {
            let result = call_tool_with_ctx_auth(&env, "preview_ocr_frame", args.clone()).await;
            let error = err_json(&result);
            assert_eq!(
                error["error"], "invalid_params",
                "preview_ocr_frame 参数 {args} 应返回 invalid_params：{error}"
            );
        }
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn preview_and_auto_roi_explicitly_reject_sensitive_override_fields() {
        let env = TestEnv::new("sensitive", settings_with_api_key());
        let _guard = VisionTestGuard::new();
        let forbidden_fields = [
            "api",
            "api_key",
            "apiKey",
            "base_url",
            "baseUrl",
            "endpoint",
            "provider",
            "profiles",
            "active_ocr_profile_id",
            "ffmpeg_path",
            "ffprobe_path",
        ];
        for field in forbidden_fields {
            let mut args = preview_args(&env.video_path);
            let value = match field {
                "api" | "profiles" | "provider" => json!({}),
                _ => json!("http://evil.example/v1"),
            };
            args.as_object_mut()
                .expect("预览参数必须是对象")
                .insert(field.to_string(), value);
            let result = call_tool_with_ctx_auth(&env, "preview_ocr_frame", args).await;
            let error = err_json(&result);
            assert_eq!(
                error["error"], "invalid_params",
                "字段 {field} 必须被显式拒绝：{error}"
            );
            let message = error["message"].as_str().unwrap_or_default();
            assert!(
                message.contains(field),
                "错误消息应明确包含被拒字段 {field}：{message}"
            );
        }

        // 嵌套在 regions 内同样必须显式拒绝。
        let nested_args = json!({
            "video_path": env.video_path.display().to_string(),
            "timestamp_sec": 1.0,
            "regions": [{
                "slot": 1,
                "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3},
                "api_key": "sk-injected"
            }]
        });
        let nested = call_tool_with_ctx_auth(&env, "preview_ocr_frame", nested_args).await;
        let nested_error = err_json(&nested);
        assert_eq!(nested_error["error"], "invalid_params");
        assert!(nested_error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("api_key"));

        for field in ["api_key", "base_url", "endpoint"] {
            let mut args = auto_args(&env.video_path);
            args.as_object_mut()
                .expect("自动框选参数必须是对象")
                .insert(field.to_string(), json!("http://evil.example/v1"));
            let result = call_tool_with_ctx_auth(&env, "auto_detect_roi", args).await;
            let error = err_json(&result);
            assert_eq!(error["error"], "invalid_params");
            assert!(error["message"]
                .as_str()
                .unwrap_or_default()
                .contains(field));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn full_semaphore_returns_busy_and_never_runs_operation() {
        let env = TestEnv::new("busy", settings_with_api_key());
        let _guard = VisionTestGuard::new();
        set_test_heavy_permit_timeout(Some(Duration::from_millis(30)));
        let started = Arc::new(AtomicBool::new(false));
        let auto_started = Arc::clone(&started);
        install_auto_executor(move |_cancel, _notify| {
            let started = Arc::clone(&auto_started);
            Box::pin(async move {
                started.store(true, Ordering::SeqCst);
                Err(IpcError::new("unexpected", "busy 时不应执行"))
            })
        });
        let preview_started = Arc::clone(&started);
        install_preview_executor(move |_cancel, _notify| {
            let started = Arc::clone(&preview_started);
            Box::pin(async move {
                started.store(true, Ordering::SeqCst);
                Err(IpcError::new("unexpected", "busy 时不应执行"))
            })
        });

        let semaphore = Arc::clone(&env.ctx.heavy_op_semaphore);
        let mut held = Vec::new();
        for _ in 0..DEFAULT_HEAVY_OP_PERMITS {
            held.push(
                Arc::clone(&semaphore)
                    .acquire_owned()
                    .await
                    .expect("占满重型许可失败"),
            );
        }
        assert_eq!(semaphore.available_permits(), 0);

        let auto_result =
            call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&env.video_path)).await;
        let auto_error = err_json(&auto_result);
        assert_eq!(auto_error["error"], "busy", "{auto_error}");

        let preview_result =
            call_tool_with_ctx_auth(&env, "preview_ocr_frame", preview_args(&env.video_path)).await;
        let preview_error = err_json(&preview_result);
        assert_eq!(preview_error["error"], "busy", "{preview_error}");
        assert!(!started.load(Ordering::SeqCst), "满载时不应启动作业");

        drop(held);
        assert_eq!(semaphore.available_permits(), DEFAULT_HEAVY_OP_PERMITS);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn timeout_cancels_execution_and_releases_both_tools_permits() {
        let env = TestEnv::new("timeout", settings_with_api_key());
        let _guard = VisionTestGuard::new();
        set_test_vision_op_timeout(Some(Duration::from_millis(60)));

        let started = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let auto_started = Arc::clone(&started);
        let auto_cancelled = Arc::clone(&cancelled);
        install_auto_executor(move |cancel, notify| {
            let started = Arc::clone(&auto_started);
            let cancelled = Arc::clone(&auto_cancelled);
            Box::pin(async move {
                started.store(true, Ordering::SeqCst);
                while !cancel.load(Ordering::SeqCst) {
                    let _ = tokio::time::timeout(Duration::from_millis(5), notify.notified()).await;
                }
                cancelled.store(true, Ordering::SeqCst);
                Err(IpcError::new("cancelled", "已取消"))
            })
        });

        let started_at = Instant::now();
        let result =
            call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&env.video_path)).await;
        let elapsed = started_at.elapsed();
        let error = err_json(&result);
        assert_eq!(error["error"], "timeout", "{error}");
        assert!(
            elapsed >= Duration::from_millis(50),
            "超时过早：{elapsed:?}"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cancelled.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "自动框选任务未观察到取消标志");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(started.load(Ordering::SeqCst));
        let deadline = Instant::now() + Duration::from_secs(2);
        while env.ctx.heavy_op_semaphore.available_permits() != DEFAULT_HEAVY_OP_PERMITS {
            assert!(
                Instant::now() < deadline,
                "取消后退出的后台任务应归还自动框选许可"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS,
            "取消生效且后台任务退出后必须归还自动框选许可"
        );

        let preview_started = Arc::new(AtomicBool::new(false));
        let preview_cancelled = Arc::new(AtomicBool::new(false));
        let started2 = Arc::clone(&preview_started);
        let cancelled2 = Arc::clone(&preview_cancelled);
        install_preview_executor(move |cancel, notify| {
            let started = Arc::clone(&started2);
            let cancelled = Arc::clone(&cancelled2);
            Box::pin(async move {
                started.store(true, Ordering::SeqCst);
                while !cancel.load(Ordering::SeqCst) {
                    let _ = tokio::time::timeout(Duration::from_millis(5), notify.notified()).await;
                }
                cancelled.store(true, Ordering::SeqCst);
                Err(IpcError::new("cancelled", "已取消"))
            })
        });

        let result =
            call_tool_with_ctx_auth(&env, "preview_ocr_frame", preview_args(&env.video_path)).await;
        let error = err_json(&result);
        assert_eq!(error["error"], "timeout", "{error}");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !preview_cancelled.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "单帧试识别任务未观察到取消标志");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(preview_started.load(Ordering::SeqCst));
        let deadline = Instant::now() + Duration::from_secs(2);
        while env.ctx.heavy_op_semaphore.available_permits() != DEFAULT_HEAVY_OP_PERMITS {
            assert!(
                Instant::now() < deadline,
                "取消后退出的后台任务应归还单帧试识别许可"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS,
            "取消生效且后台任务退出后必须归还单帧试识别许可"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn timeout_keeps_permit_until_ignoring_cancel_auto_task_exits() {
        let mut env = TestEnv::new("timeout-hold-auto", settings_with_api_key());
        resize_heavy_permits(&mut env, 1);
        let _guard = VisionTestGuard::new();
        set_test_vision_op_timeout(Some(Duration::from_millis(60)));
        set_test_heavy_permit_timeout(Some(Duration::from_millis(30)));

        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let started_bg = Arc::clone(&started);
        let release_bg = Arc::clone(&release);
        install_auto_executor(move |_cancel, _notify| {
            let started = Arc::clone(&started_bg);
            let release = Arc::clone(&release_bg);
            Box::pin(async move {
                started.store(true, Ordering::SeqCst);
                let _ = release.acquire().await;
                Ok(mock_auto_result("released", None))
            })
        });

        let result =
            call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&env.video_path)).await;
        let error = err_json(&result);
        assert_eq!(error["error"], "timeout", "{error}");
        assert!(started.load(Ordering::SeqCst), "后台任务应已进入执行");
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            0,
            "后台任务未退出前不得提前归还许可"
        );

        let second_entered = Arc::new(AtomicBool::new(false));
        let second_entered_bg = Arc::clone(&second_entered);
        install_auto_executor(move |_cancel, _notify| {
            let entered = Arc::clone(&second_entered_bg);
            Box::pin(async move {
                entered.store(true, Ordering::SeqCst);
                Ok(mock_auto_result("second", None))
            })
        });
        let second =
            call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&env.video_path)).await;
        let second_error = err_json(&second);
        assert_eq!(second_error["error"], "busy", "{second_error}");
        assert!(
            !second_entered.load(Ordering::SeqCst),
            "后台任务仍持有许可时新请求不得进入执行阶段"
        );
        assert_eq!(env.ctx.heavy_op_semaphore.available_permits(), 0);

        release.add_permits(1);
        let deadline = Instant::now() + Duration::from_secs(2);
        while env.ctx.heavy_op_semaphore.available_permits() == 0 {
            assert!(Instant::now() < deadline, "后台任务退出后应归还许可");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(env.ctx.heavy_op_semaphore.available_permits(), 1);

        let recovered =
            call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&env.video_path)).await;
        ok_json(&recovered);
        assert!(
            second_entered.load(Ordering::SeqCst),
            "许可归还后应恢复正常执行"
        );
        assert_eq!(env.ctx.heavy_op_semaphore.available_permits(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn timeout_with_capacity_two_blocks_third_operation_until_background_tasks_exit() {
        let mut env = TestEnv::new("timeout-hold-two", settings_with_api_key());
        resize_heavy_permits(&mut env, 2);
        let _guard = VisionTestGuard::new();
        set_test_vision_op_timeout(Some(Duration::from_millis(60)));
        set_test_heavy_permit_timeout(Some(Duration::from_millis(30)));

        let release = Arc::new(tokio::sync::Semaphore::new(0));
        for index in 0..2 {
            let started = Arc::new(AtomicBool::new(false));
            let started_bg = Arc::clone(&started);
            let release_bg = Arc::clone(&release);
            install_auto_executor(move |_cancel, _notify| {
                let started = Arc::clone(&started_bg);
                let release = Arc::clone(&release_bg);
                Box::pin(async move {
                    started.store(true, Ordering::SeqCst);
                    let _ = release.acquire().await;
                    Ok(mock_auto_result("released", None))
                })
            });
            let result =
                call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&env.video_path)).await;
            let error = err_json(&result);
            assert_eq!(
                error["error"],
                "timeout",
                "第 {} 个操作：{error}",
                index + 1
            );
            assert!(
                started.load(Ordering::SeqCst),
                "第 {} 个操作应已进入执行",
                index + 1
            );
        }
        assert_eq!(env.ctx.heavy_op_semaphore.available_permits(), 0);

        let third_entered = Arc::new(AtomicBool::new(false));
        let third_entered_bg = Arc::clone(&third_entered);
        install_auto_executor(move |_cancel, _notify| {
            let entered = Arc::clone(&third_entered_bg);
            Box::pin(async move {
                entered.store(true, Ordering::SeqCst);
                Ok(mock_auto_result("third", None))
            })
        });
        let third =
            call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&env.video_path)).await;
        let third_error = err_json(&third);
        assert_eq!(third_error["error"], "busy", "{third_error}");
        assert!(
            !third_entered.load(Ordering::SeqCst),
            "两个超时后台任务仍存活时第三个操作不得进入执行阶段"
        );

        release.add_permits(2);
        let deadline = Instant::now() + Duration::from_secs(2);
        while env.ctx.heavy_op_semaphore.available_permits() < 2 {
            assert!(Instant::now() < deadline, "后台任务退出后应归还全部许可");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(env.ctx.heavy_op_semaphore.available_permits(), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn preview_timeout_keeps_permit_until_ignoring_cancel_task_exits() {
        let mut env = TestEnv::new("timeout-hold-preview", settings_with_api_key());
        resize_heavy_permits(&mut env, 1);
        let _guard = VisionTestGuard::new();
        set_test_vision_op_timeout(Some(Duration::from_millis(60)));
        set_test_heavy_permit_timeout(Some(Duration::from_millis(30)));

        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let started_bg = Arc::clone(&started);
        let release_bg = Arc::clone(&release);
        install_preview_executor(move |_cancel, _notify| {
            let started = Arc::clone(&started_bg);
            let release = Arc::clone(&release_bg);
            Box::pin(async move {
                started.store(true, Ordering::SeqCst);
                let _ = release.acquire().await;
                Ok(PreviewOcrResultDto {
                    text: "released".into(),
                    secondary_text: String::new(),
                    elapsed_ms: 5,
                    total_tokens: 1,
                    model: "test-model".into(),
                    parse_error: None,
                    region_results: Vec::new(),
                })
            })
        });

        let result =
            call_tool_with_ctx_auth(&env, "preview_ocr_frame", preview_args(&env.video_path)).await;
        let error = err_json(&result);
        assert_eq!(error["error"], "timeout", "{error}");
        assert!(started.load(Ordering::SeqCst), "后台任务应已进入执行");
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            0,
            "忽略取消的后台任务退出前不得归还许可"
        );

        let second_entered = Arc::new(AtomicBool::new(false));
        let second_entered_bg = Arc::clone(&second_entered);
        install_preview_executor(move |_cancel, _notify| {
            let entered = Arc::clone(&second_entered_bg);
            Box::pin(async move {
                entered.store(true, Ordering::SeqCst);
                Ok(PreviewOcrResultDto {
                    text: "second".into(),
                    secondary_text: String::new(),
                    elapsed_ms: 5,
                    total_tokens: 1,
                    model: "test-model".into(),
                    parse_error: None,
                    region_results: Vec::new(),
                })
            })
        });
        let second =
            call_tool_with_ctx_auth(&env, "preview_ocr_frame", preview_args(&env.video_path)).await;
        let second_error = err_json(&second);
        assert_eq!(second_error["error"], "busy", "{second_error}");
        assert!(!second_entered.load(Ordering::SeqCst));

        release.add_permits(1);
        let deadline = Instant::now() + Duration::from_secs(2);
        while env.ctx.heavy_op_semaphore.available_permits() == 0 {
            assert!(Instant::now() < deadline, "后台任务退出后应归还许可");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(env.ctx.heavy_op_semaphore.available_permits(), 1);

        let recovered =
            call_tool_with_ctx_auth(&env, "preview_ocr_frame", preview_args(&env.video_path)).await;
        ok_json(&recovered);
        assert!(second_entered.load(Ordering::SeqCst));
        assert_eq!(env.ctx.heavy_op_semaphore.available_permits(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn success_and_error_results_are_redacted_without_permit_leaks() {
        let env = TestEnv::new("redaction", settings_with_api_key());
        let _guard = VisionTestGuard::new();

        let auto_out = mock_auto_result(
            "mock-backend",
            Some(format!("fallback hint {TEST_API_KEY}")),
        );
        install_auto_executor(move |_cancel, _notify| {
            let auto_out = auto_out.clone();
            Box::pin(async move { Ok(auto_out) })
        });
        let auto_result =
            call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&env.video_path)).await;
        let auto_value = ok_json(&auto_result);
        let fallback = auto_value["fallback_hint"].as_str().unwrap_or_default();
        assert!(fallback.contains("[REDACTED]"), "{auto_value}");
        assert!(!fallback.contains(TEST_API_KEY), "{auto_value}");
        assert_eq!(auto_value["regions"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS
        );

        let base64 = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==";
        let preview_out = PreviewOcrResultDto {
            text: format!("hello {TEST_API_KEY}"),
            secondary_text: base64.to_string(),
            elapsed_ms: 9,
            total_tokens: 42,
            model: "test-model".to_string(),
            parse_error: Some(format!("parse failed {TEST_API_KEY}")),
            region_results: vec![PreviewOcrRegionResult {
                id: "r1".to_string(),
                slot: 1,
                text: format!("region {TEST_API_KEY}"),
                secondary_text: base64.to_string(),
                tokens: 21,
                parse_error: Some(format!("region parse {TEST_API_KEY}")),
            }],
        };
        install_preview_executor(move |_cancel, _notify| {
            let preview_out = preview_out.clone();
            Box::pin(async move { Ok(preview_out) })
        });
        let preview_result =
            call_tool_with_ctx_auth(&env, "preview_ocr_frame", preview_args(&env.video_path)).await;
        let preview_value = ok_json(&preview_result);
        let preview_text = preview_value.to_string();
        assert!(preview_text.contains("[REDACTED]"), "{preview_value}");
        assert!(
            preview_text.contains("[IMAGE_DATA_OMITTED]"),
            "{preview_value}"
        );
        assert!(!preview_text.contains(TEST_API_KEY), "{preview_value}");
        assert!(!preview_text.contains("iVBORw0KGgo"), "{preview_value}");
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS
        );

        install_auto_executor(move |_cancel, _notify| {
            Box::pin(async move {
                Err(IpcError::new(
                    "media",
                    format!("ffmpeg failed with {TEST_API_KEY}"),
                ))
            })
        });
        let auto_error_result =
            call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&env.video_path)).await;
        let auto_error = err_json(&auto_error_result);
        assert_eq!(auto_error["error"], "media", "{auto_error}");
        let auto_message = auto_error["message"].as_str().unwrap_or_default();
        assert!(auto_message.contains("[REDACTED]"), "{auto_error}");
        assert!(!auto_message.contains(TEST_API_KEY), "{auto_error}");
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS
        );

        install_preview_executor(move |_cancel, _notify| {
            Box::pin(async move {
                Err(
                    IpcError::new("api", format!("upstream failed {TEST_API_KEY} {base64}"))
                        .with_hint(format!("hint {TEST_API_KEY}")),
                )
            })
        });
        let preview_error_result =
            call_tool_with_ctx_auth(&env, "preview_ocr_frame", preview_args(&env.video_path)).await;
        let preview_error = err_json(&preview_error_result);
        assert_eq!(preview_error["error"], "api", "{preview_error}");
        let preview_error_text = preview_error.to_string();
        assert!(preview_error_text.contains("[REDACTED]"), "{preview_error}");
        assert!(
            preview_error_text.contains("[IMAGE_DATA_OMITTED]"),
            "{preview_error}"
        );
        assert!(
            !preview_error_text.contains(TEST_API_KEY),
            "{preview_error}"
        );
        assert!(
            !preview_error_text.contains("iVBORw0KGgo"),
            "{preview_error}"
        );
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS
        );
    }

    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("捕获缓冲锁中毒")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn diagnostics_log_structured_fields_and_never_log_key_or_image_data() {
        use tracing_subscriber::prelude::*;

        let env = TestEnv::new("diagnostics", settings_with_api_key());
        let _guard = VisionTestGuard::new();
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sink = Arc::clone(&captured);
        let fmt_layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_target(false)
            .with_writer(move || CaptureWriter(Arc::clone(&sink)));
        let subscriber = tracing_subscriber::registry().with(fmt_layer);
        let tracing_guard = tracing::subscriber::set_default(subscriber);

        // 预览成功日志：模型字段中的密钥也必须脱敏。
        let model_with_key = format!("model-{TEST_API_KEY}");
        install_preview_executor(move |_cancel, _notify| {
            let model = model_with_key.clone();
            Box::pin(async move {
                Ok(PreviewOcrResultDto {
                    text: "hello".to_string(),
                    secondary_text: String::new(),
                    elapsed_ms: 9,
                    total_tokens: 7,
                    model,
                    parse_error: None,
                    region_results: Vec::new(),
                })
            })
        });
        let preview_ok =
            call_tool_with_ctx_auth(&env, "preview_ocr_frame", preview_args(&env.video_path)).await;
        let preview_ok_value = ok_json(&preview_ok);
        assert!(preview_ok_value["model"]
            .as_str()
            .unwrap_or_default()
            .contains("[REDACTED]"));

        // 预览失败日志：脱敏后的错误摘要不得含明文密钥或图片 base64。
        let secret_error = format!(
            "upstream failed {TEST_API_KEY} data:image/png;base64,iVBORw0KGgoAAAANSUhEUg=="
        );
        let secret_error_for_task = secret_error.clone();
        install_preview_executor(move |_cancel, _notify| {
            let message = secret_error_for_task.clone();
            Box::pin(async move { Err(IpcError::new("api", message)) })
        });
        let preview_err =
            call_tool_with_ctx_auth(&env, "preview_ocr_frame", preview_args(&env.video_path)).await;
        err_json(&preview_err);

        // 自动框选成功与失败诊断日志。
        let auto_out = mock_auto_result("mock-backend", None);
        install_auto_executor(move |_cancel, _notify| {
            let auto_out = auto_out.clone();
            Box::pin(async move { Ok(auto_out) })
        });
        let auto_ok =
            call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&env.video_path)).await;
        ok_json(&auto_ok);

        install_auto_executor(move |_cancel, _notify| {
            let _ = secret_error.clone();
            Box::pin(async move {
                Err(IpcError::new(
                    "media",
                    format!("auto failed {TEST_API_KEY}"),
                ))
            })
        });
        let auto_err =
            call_tool_with_ctx_auth(&env, "auto_detect_roi", auto_args(&env.video_path)).await;
        err_json(&auto_err);

        drop(tracing_guard);
        let logs = String::from_utf8(captured.lock().expect("捕获缓冲锁中毒").clone())
            .expect("日志不是合法 UTF-8");

        for expected in [
            "MCP 单帧试识别完成",
            "MCP 单帧试识别失败",
            "MCP 自动框选完成",
            "MCP 自动框选失败",
            "video=episode.mp4",
            "timestamp_sec=1.5",
            "regions=1",
            "region_coords=",
            "elapsed_ms=",
            "tokens=7",
            "error_code=api",
            "error_code=media",
        ] {
            assert!(
                logs.contains(expected),
                "诊断日志缺少字段 {expected}：{logs}"
            );
        }
        assert!(
            !logs.contains(TEST_API_KEY),
            "诊断日志泄露明文 API Key：{logs}"
        );
        assert!(
            !logs.contains("iVBORw0KGgo"),
            "诊断日志泄露图片 base64：{logs}"
        );
    }
}
