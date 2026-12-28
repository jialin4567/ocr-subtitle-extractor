//! MCP 只读诊断工具（切片 3.2a）。
//!
//! 全部工具仅输出白名单字段，任务产物读取统一经过 [`McpPathPolicy`]，
//! 不修改内存任务状态表，也不泄露明文密钥或 MCP Token。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ocr_core::ffmpeg::FfmpegTools;
use ocr_core::pipeline::{plan_batch_count, record_has_ocr_failed, record_in_manifest};
use ocr_core::pre_ocr_filter::PreOcrDecisionRecord;
use ocr_core::types::{
    BatchRecord, DedupAction, DedupDecision, Manifest, Roi, SubtitleRegionConfig, SubtitleWrap,
    MAX_SUBTITLE_REGIONS, OCR_FAILED_MARKER,
};
use ocr_core::vad::SpeechSegment;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::dto::{masked_key, OutputPolicy, RunSettings, TaskDto, TaskStatus};
use crate::logging::FileLogQuery;
use crate::mcp::{
    McpAccessMode, McpContentBlock, McpContext, McpToolAnnotations, McpToolCallResult,
    McpToolDefinition, McpToolDispatchError, McpToolFuture, ToolRegistry,
};
use crate::mcp_path_policy::{McpPathPolicy, PathPolicyError, TaskArtifactKind};
use crate::runner::{CANCELLED_MARKER, COMPLETED_MARKER};
use crate::state::{normalize_dir_path, AppState};

use super::tools_media_sub::{
    heavy_permit_timeout, run_bounded_child_with_permit, ChildOutput, ChildRunError,
    MAX_CHILD_STDERR_BYTES,
};

const DEFAULT_QUERY_LOGS_LIMIT: usize = 100;
const MAX_QUERY_LOGS_LIMIT: usize = 500;
const DEFAULT_LIST_TASKS_LIMIT: usize = 50;
const MAX_LIST_TASKS_LIMIT: usize = 100;
const DEFAULT_FRAME_LIMIT: usize = 50;
const MAX_FRAME_LIMIT: usize = 50;
const MAX_FAILED_ITEMS: usize = 100;
const DEFAULT_DIAGNOSTIC_LIMIT: usize = 100;
const MAX_DIAGNOSTIC_LIMIT: usize = 200;
const MAX_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_JSONL_LINE_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_JSONL_SCAN_BYTES: usize = 64 * 1024 * 1024;
const MAX_VERSION_STDOUT_BYTES: usize = 64 * 1024;
const DEFAULT_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(test)]
thread_local! {
    static TEST_VERSION_PROBE_TIMEOUT_MS: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_version_probe_timeout(timeout: Option<Duration>) {
    TEST_VERSION_PROBE_TIMEOUT_MS.with(|cell| {
        cell.set(timeout.map(|value| u64::try_from(value.as_millis()).unwrap_or(u64::MAX)));
    });
}

fn version_probe_timeout() -> Duration {
    #[cfg(test)]
    if let Some(ms) = TEST_VERSION_PROBE_TIMEOUT_MS.with(|cell| cell.get()) {
        return Duration::from_millis(ms);
    }
    if let Ok(raw) = std::env::var("OCR_MCP_VERSION_TIMEOUT_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            if ms > 0 {
                return Duration::from_millis(ms);
            }
        }
    }
    DEFAULT_VERSION_PROBE_TIMEOUT
}

fn read_only_annotations() -> McpToolAnnotations {
    McpToolAnnotations {
        read_only_hint: true,
        destructive_hint: false,
    }
}

fn tool_def(name: &str, description: &str, input_schema: Value) -> McpToolDefinition {
    McpToolDefinition {
        name: name.to_string(),
        description: description.to_string(),
        input_schema,
        annotations: read_only_annotations(),
    }
}

struct ReadToolContext {
    state: Arc<AppState>,
    path_policy: McpPathPolicy,
}

impl ReadToolContext {
    fn from_ctx(ctx: &McpContext) -> Self {
        Self {
            state: Arc::clone(&ctx.state),
            path_policy: ctx.path_policy.clone(),
        }
    }
}

fn async_read_tool<F>(
    handler: F,
) -> impl for<'a> Fn(&'a McpContext, Value) -> McpToolFuture<'a> + Send + Sync + 'static
where
    F: Fn(&ReadToolContext, Value) -> Result<McpToolCallResult, McpToolDispatchError>
        + Send
        + Sync
        + 'static,
{
    let handler = Arc::new(handler);
    move |ctx: &McpContext, args: Value| -> McpToolFuture<'_> {
        let handler = Arc::clone(&handler);
        let owned = ReadToolContext::from_ctx(ctx);
        Box::pin(async move {
            match tokio::task::spawn_blocking(move || handler(&owned, args)).await {
                Ok(result) => result,
                Err(err) => {
                    let kind = if err.is_panic() { "panic" } else { "cancelled" };
                    tracing::warn!(kind, "只读工具后台任务异常");
                    Err(McpToolDispatchError::Internal(format!(
                        "工具后台任务失败：{kind}"
                    )))
                }
            }
        })
    }
}

/// 注册切片 3.2a 的 5 个只读诊断工具。
pub fn register_read_tools(registry: &mut ToolRegistry) {
    registry.register(
        tool_def(
            "get_app_status",
            "获取应用版本、OS/架构、FFmpeg 可用性、脱敏设置摘要、队列与日志统计以及当前 MCP 权限模式。",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadOnly,
        |ctx, args| Box::pin(handle_get_app_status(ctx, args)),
    );
    registry.register(
        tool_def(
            "query_logs",
            "查询 memory/file/both 日志（按 id 去重升序），支持级别、任务、关键词、since_id 游标与 limit，返回脱敏条目与日志管线计数。",
            json!({
                "type": "object",
                "properties": {
                    "source": {
                        "type": "string",
                        "enum": ["memory", "file", "both"],
                        "description": "日志来源，默认 both"
                    },
                    "level": { "type": "string", "description": "日志级别过滤（忽略大小写）" },
                    "task_id": { "type": "string", "description": "任务 ID 过滤" },
                    "keyword": { "type": "string", "description": "消息文本关键词（忽略大小写）" },
                    "since_id": { "type": "integer", "minimum": 0, "description": "仅返回 id 严格大于该值的日志" },
                    "limit": { "type": "integer", "minimum": 0, "maximum": MAX_QUERY_LOGS_LIMIT, "description": "默认 100，上限 500；0 返回空" }
                },
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadOnly,
        async_read_tool(handle_query_logs),
    );
    registry.register(
        tool_def(
            "list_tasks",
            "合并内存任务表与磁盘任务目录（只读元数据，不修改内存状态），按目录名降序分页返回任务摘要。",
            json!({
                "type": "object",
                "properties": {
                    "include_disk": { "type": "boolean", "description": "是否扫描磁盘任务目录，默认 true" },
                    "offset": { "type": "integer", "minimum": 0, "description": "分页偏移，默认 0" },
                    "limit": { "type": "integer", "minimum": 0, "maximum": MAX_LIST_TASKS_LIMIT, "description": "默认 50，上限 100" }
                },
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadOnly,
        async_read_tool(handle_list_tasks),
    );
    registry.register(
        tool_def(
            "get_task_detail",
            "按内存任务 ID 或磁盘任务目录名读取白名单化的运行参数、各区域 manifest 摘要与 results.jsonl 批次统计。",
            json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "内存任务 ID 或任务目录名" },
                    "include_frames": { "type": "boolean", "description": "是否分页返回 manifest 帧元数据，默认 false" },
                    "frame_offset": { "type": "integer", "minimum": 0, "description": "帧分页偏移，默认 0" },
                    "frame_limit": { "type": "integer", "minimum": 0, "maximum": MAX_FRAME_LIMIT, "description": "帧分页上限，默认且最多 50" }
                },
                "required": ["task_id"],
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadOnly,
        async_read_tool(handle_get_task_detail),
    );
    registry.register(
        tool_def(
            "get_pre_ocr_diagnostics",
            "读取指定任务区域的前置过滤决策、去重决策或 VAD 人声段诊断，跳过损坏行并返回分组聚合统计与过滤分页明细。",
            json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "内存任务 ID 或任务目录名" },
                    "region_index": { "type": "integer", "minimum": 0, "description": "区域索引，默认 0（0=主目录，1=secondary，2+=region_{n+1}）" },
                    "kind": {
                        "type": "string",
                        "enum": ["pre_ocr", "dedup", "vad"],
                        "description": "诊断文件类型，默认 pre_ocr"
                    },
                    "verdict": { "type": "string", "description": "按裁决（pre_ocr）或动作（dedup）过滤" },
                    "frame_id_min": { "type": "integer", "minimum": 0, "description": "最小帧号（含）" },
                    "frame_id_max": { "type": "integer", "minimum": 0, "description": "最大帧号（含）" },
                    "start_ms": { "type": "integer", "minimum": 0, "description": "时间区间起点（毫秒，含），与记录或关联帧区间相交即命中" },
                    "end_ms": { "type": "integer", "minimum": 0, "description": "时间区间终点（毫秒，含）" },
                    "offset": { "type": "integer", "minimum": 0, "description": "明细分页偏移，默认 0" },
                    "limit": { "type": "integer", "minimum": 0, "maximum": MAX_DIAGNOSTIC_LIMIT, "description": "明细分页上限，默认 100，上限 200" }
                },
                "required": ["task_id"],
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadOnly,
        async_read_tool(handle_get_pre_ocr_diagnostics),
    );
}

pub(crate) fn json_tool_result(value: &Value) -> McpToolCallResult {
    McpToolCallResult {
        content: vec![McpContentBlock::Text {
            text: value.to_string(),
        }],
        is_error: false,
    }
}

pub(crate) fn error_tool_result(message: impl Into<String>) -> McpToolCallResult {
    McpToolCallResult {
        content: vec![McpContentBlock::Text {
            text: message.into(),
        }],
        is_error: true,
    }
}

pub(crate) fn invalid_params(message: impl Into<String>) -> McpToolDispatchError {
    McpToolDispatchError::InvalidParams(message.into())
}

pub(crate) fn arguments_object(args: Value) -> Result<Map<String, Value>, McpToolDispatchError> {
    match args {
        Value::Null => Ok(Map::new()),
        Value::Object(map) => Ok(map),
        _ => Err(invalid_params("arguments 必须是 JSON 对象")),
    }
}

pub(crate) fn opt_string(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, McpToolDispatchError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(invalid_params(format!("参数 {key} 必须是字符串"))),
    }
}

pub(crate) fn required_string(
    args: &Map<String, Value>,
    key: &str,
) -> Result<String, McpToolDispatchError> {
    match args.get(key) {
        None | Some(Value::Null) => Err(invalid_params(format!("缺少必填参数 {key}"))),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Err(invalid_params(format!("参数 {key} 不能为空")))
            } else {
                Ok(trimmed.to_string())
            }
        }
        Some(_) => Err(invalid_params(format!("参数 {key} 必须是字符串"))),
    }
}

pub(crate) fn opt_u64(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<u64>, McpToolDispatchError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(num)) => num
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid_params(format!("参数 {key} 必须是非负整数"))),
        Some(_) => Err(invalid_params(format!("参数 {key} 必须是非负整数"))),
    }
}

pub(crate) fn opt_usize(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<usize>, McpToolDispatchError> {
    opt_u64(args, key)?
        .map(|value| {
            usize::try_from(value).map_err(|_| invalid_params(format!("参数 {key} 超出范围")))
        })
        .transpose()
}

pub(crate) fn opt_u32(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<u32>, McpToolDispatchError> {
    opt_u64(args, key)?
        .map(|value| {
            u32::try_from(value).map_err(|_| invalid_params(format!("参数 {key} 超出范围")))
        })
        .transpose()
}

pub(crate) fn opt_bool(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, McpToolDispatchError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_params(format!("参数 {key} 必须是布尔值"))),
    }
}
fn task_status_str(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Waiting => "waiting",
        TaskStatus::Probing => "probing",
        TaskStatus::Extracting => "extracting",
        TaskStatus::Recognizing => "recognizing",
        TaskStatus::Paused => "paused",
        TaskStatus::Partial => "partial",
        TaskStatus::Done => "done",
        TaskStatus::Error => "error",
        TaskStatus::Cancelled => "cancelled",
    }
}

fn output_policy_str(policy: OutputPolicy) -> &'static str {
    match policy {
        OutputPolicy::VideoDir => "video_dir",
        OutputPolicy::TaskDir => "task_dir",
    }
}

fn sanitize_api_base_url(raw: &str) -> String {
    let without_fragment = raw.trim().split('#').next().unwrap_or("");
    let without_query = without_fragment.split('?').next().unwrap_or("");
    let Some((scheme, rest)) = without_query.split_once("://") else {
        return without_query.to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let path = &rest[authority_end..];
    let host = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    format!("{scheme}://{host}{path}")
}

async fn probe_ffmpeg_version(ctx: &McpContext, ffmpeg: &Path) -> Option<String> {
    let permit = match tokio::time::timeout(
        heavy_permit_timeout(),
        Arc::clone(&ctx.heavy_op_semaphore).acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) | Err(_) => {
            tracing::warn!(category = "busy", "FFmpeg 版本探测未能获取并发许可");
            return None;
        }
    };
    let mut command = tokio::process::Command::new(ffmpeg);
    command.arg("-version");
    match run_bounded_child_with_permit(
        command,
        permit,
        version_probe_timeout(),
        MAX_VERSION_STDOUT_BYTES,
        MAX_CHILD_STDERR_BYTES,
    )
    .await
    {
        (
            Ok(ChildOutput {
                stdout,
                success,
                exit_code,
                ..
            }),
            _permit,
        ) => {
            if !success {
                tracing::warn!(
                    category = "version_probe_failed",
                    exit_code = ?exit_code,
                    "FFmpeg 版本探测返回非零退出码"
                );
                return None;
            }
            String::from_utf8_lossy(&stdout)
                .lines()
                .next()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(ToString::to_string)
        }
        (Err(ChildRunError::Timeout), _) => {
            tracing::warn!(
                category = "timeout",
                "FFmpeg 版本探测超时，已终止并回收子进程"
            );
            None
        }
        (Err(ChildRunError::Cancelled), _) => {
            tracing::warn!(category = "cancelled", "FFmpeg 版本探测被取消");
            None
        }
        (Err(ChildRunError::TooLarge(stream)), _) => {
            tracing::warn!(
                category = "output_too_large",
                stream,
                "FFmpeg 版本探测输出超过上限"
            );
            None
        }
        (Err(ChildRunError::Spawn(kind)), _) => {
            tracing::warn!(category = "spawn_failed", error_kind = ?kind, "启动 FFmpeg 版本探测失败");
            None
        }
        (Err(ChildRunError::Io(kind)), _) => {
            tracing::warn!(category = "io_error", error_kind = ?kind, "FFmpeg 版本探测子进程通信失败");
            None
        }
    }
}

async fn handle_get_app_status(
    ctx: &McpContext,
    args: Value,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let _ = arguments_object(args)?;
    let state = &ctx.state;
    let settings = state.settings_snapshot();
    let api = settings.effective_api();
    let ffmpeg_path = settings.ffmpeg_pathbuf();
    let ffprobe_path = settings.ffprobe_pathbuf();
    let detected =
        tokio::task::spawn_blocking(move || FfmpegTools::detect_with(ffmpeg_path, ffprobe_path))
            .await;
    let (ffmpeg_available, ffmpeg_version) = match detected {
        Ok(Ok(tools)) => (true, probe_ffmpeg_version(ctx, &tools.ffmpeg).await),
        Ok(Err(_)) => (false, None),
        Err(err) => {
            let kind = if err.is_panic() { "panic" } else { "cancelled" };
            tracing::warn!(kind, "FFmpeg 工具检测后台任务异常");
            (false, None)
        }
    };

    let tasks = state.tasks_snapshot();
    let mut counts_by_status: BTreeMap<&'static str, usize> = BTreeMap::new();
    for task in &tasks {
        *counts_by_status
            .entry(task_status_str(task.status))
            .or_insert(0) += 1;
    }
    let stats = state.log_pipeline.stats();
    let auth = ctx.current_auth();

    let settings_summary = json!({
        "api_base_url": sanitize_api_base_url(&api.base_url),
        "model": api.model,
        "api_key_masked": masked_key(&api.api_key),
        "has_api_key": !api.api_key.trim().is_empty(),
        "profile_count": settings.profiles.len(),
        "active_profile_id": settings.active_ocr_profile_id,
        "pre_ocr_filter_mode": settings.run.pre_ocr_filter.mode.as_str(),
        "vad_enabled": settings.run.vad.enabled,
        "output_policy": output_policy_str(settings.output_policy),
        "auto_clean_frames": settings.auto_clean_frames,
    });

    let value = json!({
        "app_version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "tasks_root": state.tasks_root().display().to_string(),
        "log_dir": state.log_dir().display().to_string(),
        "ffmpeg_available": ffmpeg_available,
        "ffmpeg_version": ffmpeg_version,
        "settings_summary": settings_summary,
        "queue": {
            "active_task_id": state.active_task(),
            "auto_advance": state.auto_advance(),
            "total_tasks": tasks.len(),
            "counts_by_status": counts_by_status,
        },
        "logging": {
            "dropped_count": stats.dropped_count,
            "write_error_count": stats.write_error_count,
        },
        "mcp": {
            "access_mode": auth.access_mode,
        },
    });
    Ok(json_tool_result(&value))
}

#[derive(Debug, Clone)]
struct QueryLogItem {
    id: u64,
    ts: u64,
    level: String,
    task_id: Option<String>,
    stage: Option<String>,
    text: String,
    source: String,
    target: Option<String>,
}

impl QueryLogItem {
    fn from_memory(entry: crate::dto::LogPayload) -> Self {
        Self {
            id: entry.id,
            ts: entry.ts,
            level: entry.level,
            task_id: entry.task_id,
            stage: entry.stage,
            text: entry.text,
            source: entry.source,
            target: None,
        }
    }

    fn from_file(record: crate::logging::PersistedLogRecord) -> Self {
        Self {
            id: record.id,
            ts: record.ts_ms,
            level: record.level,
            task_id: record.task_id,
            stage: None,
            text: record.message,
            source: record.source,
            target: Some(record.target),
        }
    }

    fn redacted(self, registry: &crate::logging::SecretRegistry) -> Self {
        Self {
            id: self.id,
            ts: self.ts,
            level: registry.redact(&self.level),
            task_id: self.task_id.map(|value| registry.redact(&value)),
            stage: self.stage.map(|value| registry.redact(&value)),
            text: registry.redact(&self.text),
            source: registry.redact(&self.source),
            target: self.target.map(|value| registry.redact(&value)),
        }
    }
}

fn handle_query_logs(
    ctx: &ReadToolContext,
    args: Value,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let args = arguments_object(args)?;
    let source = opt_string(&args, "source")?
        .unwrap_or_else(|| "both".to_string())
        .to_ascii_lowercase();
    let read_memory = match source.as_str() {
        "memory" => true,
        "file" => false,
        "both" => true,
        _ => return Err(invalid_params("source 必须是 memory、file 或 both")),
    };
    let read_file = match source.as_str() {
        "memory" => false,
        "file" => true,
        "both" => true,
        _ => unreachable!(),
    };
    let level = opt_string(&args, "level")?;
    let task_id = opt_string(&args, "task_id")?;
    let keyword = opt_string(&args, "keyword")?;
    let keyword_lower = keyword.as_deref().map(str::to_lowercase);
    let since_id = opt_u64(&args, "since_id")?;
    let limit = opt_usize(&args, "limit")?
        .unwrap_or(DEFAULT_QUERY_LOGS_LIMIT)
        .min(MAX_QUERY_LOGS_LIMIT);

    let state = &ctx.state;
    let registry = state.secret_registry.as_ref();
    let mut merged: BTreeMap<u64, QueryLogItem> = BTreeMap::new();
    let mut file_has_more = false;

    if read_memory {
        let memory = state.logs_snapshot(None, None, None);
        for entry in memory {
            let item = QueryLogItem::from_memory(entry).redacted(registry);
            let passes_level = level
                .as_deref()
                .map(|expected| item.level.eq_ignore_ascii_case(expected))
                .unwrap_or(true);
            let passes_task = task_id
                .as_deref()
                .map(|expected| item.task_id.as_deref() == Some(expected))
                .unwrap_or(true);
            let passes_since = since_id.map(|cursor| item.id > cursor).unwrap_or(true);
            let passes_keyword = keyword_lower
                .as_deref()
                .map(|kw| item.text.to_lowercase().contains(kw))
                .unwrap_or(true);
            if passes_level && passes_task && passes_since && passes_keyword {
                merged.entry(item.id).or_insert(item);
            }
        }
    }

    if read_file {
        let (records, has_more_in_file) = state.log_pipeline.query_file_logs_redacted(
            &FileLogQuery {
                level: level.clone(),
                task_id: task_id.clone(),
                keyword: keyword.clone(),
                since_id,
                limit: Some(limit),
            },
            registry,
        );
        file_has_more = has_more_in_file;
        for record in records {
            let item = QueryLogItem::from_file(record);
            merged.entry(item.id).or_insert(item);
        }
    }

    let filtered: Vec<QueryLogItem> = merged.into_values().collect();

    let (selected, has_more) = if since_id.is_some() {
        let mut iter = filtered.into_iter();
        let selected: Vec<QueryLogItem> = iter.by_ref().take(limit).collect();
        let has_more = iter.next().is_some() || file_has_more;
        (selected, has_more)
    } else {
        let len = filtered.len();
        let start = len.saturating_sub(limit);
        let has_more = start > 0 || file_has_more;
        (filtered.into_iter().skip(start).collect(), has_more)
    };

    let items: Vec<Value> = selected
        .into_iter()
        .map(|item| {
            let mut object = Map::new();
            object.insert("id".into(), json!(item.id));
            object.insert("ts".into(), json!(item.ts));
            object.insert("level".into(), json!(item.level));
            if let Some(task_id) = item.task_id {
                object.insert("task_id".into(), json!(task_id));
            }
            if let Some(stage) = item.stage {
                object.insert("stage".into(), json!(stage));
            }
            if let Some(target) = item.target {
                object.insert("target".into(), json!(target));
            }
            object.insert("text".into(), json!(item.text));
            object.insert("source".into(), json!(item.source));
            Value::Object(object)
        })
        .collect();

    let stats = state.log_pipeline.stats();
    let value = json!({
        "items": items,
        "total_returned": items.len(),
        "has_more": has_more,
        "dropped_count": stats.dropped_count,
        "write_error_count": stats.write_error_count,
    });
    Ok(json_tool_result(&value))
}
fn is_regular_file_no_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_file() && !meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_dir() && !meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn task_dir_name(task_dir: &Path, fallback: &str) -> String {
    task_dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn handle_list_tasks(
    ctx: &ReadToolContext,
    args: Value,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let args = arguments_object(args)?;
    let include_disk = opt_bool(&args, "include_disk")?.unwrap_or(true);
    let offset = opt_usize(&args, "offset")?.unwrap_or(0);
    let limit = opt_usize(&args, "limit")?
        .unwrap_or(DEFAULT_LIST_TASKS_LIMIT)
        .min(MAX_LIST_TASKS_LIMIT);

    let state = &ctx.state;
    let path_policy = &ctx.path_policy;
    let mut rows: Vec<Value> = Vec::new();
    let mut sort_keys: Vec<(String, String)> = Vec::new();
    let mut seen_dirs: BTreeSet<PathBuf> = BTreeSet::new();

    for task in state.tasks_snapshot() {
        let raw_dir = PathBuf::from(&task.task_dir);
        let verified_dir = path_policy.verify_owned_task_dir(&raw_dir).ok();
        if let Some(verified) = verified_dir.as_deref() {
            seen_dirs.insert(normalize_dir_path(verified));
        }
        let dir_name = task_dir_name(&raw_dir, &task.task_id);
        let (has_completed, has_cancelled, output_path) = match verified_dir.as_deref() {
            Some(verified) => {
                let has_completed = is_regular_file_no_symlink(&verified.join(COMPLETED_MARKER));
                let has_cancelled = is_regular_file_no_symlink(&verified.join(CANCELLED_MARKER));
                let output_path = task.srt_path.clone().or_else(|| {
                    let candidate = verified.join("output.srt");
                    is_regular_file_no_symlink(&candidate).then(|| candidate.display().to_string())
                });
                (has_completed, has_cancelled, output_path)
            }
            None => (false, false, task.srt_path.clone()),
        };
        let error = task
            .error
            .as_ref()
            .map(|err| state.secret_registry.redact(&err.message));
        sort_keys.push((dir_name.clone(), task.task_id.clone()));
        rows.push(json!({
            "task_id": task.task_id,
            "dir_name": dir_name,
            "source": "memory",
            "status": task_status_str(task.status),
            "cancelling": task.cancelling,
            "video_name": task.name,
            "output_path": output_path,
            "error": error,
            "has_completed_marker": has_completed,
            "has_cancelled_marker": has_cancelled,
        }));
    }

    if include_disk {
        let root = state.tasks_root();
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_symlink() || !file_type.is_dir() {
                    continue;
                }
                let Some(dir_name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let Ok(dir) = path_policy.resolve_task_dir(&dir_name) else {
                    continue;
                };
                if state.is_removing_dir(&dir) {
                    continue;
                }
                let norm = normalize_dir_path(&dir);
                if seen_dirs.contains(&norm) {
                    continue;
                }
                let has_completed = is_regular_file_no_symlink(&dir.join(COMPLETED_MARKER));
                let has_cancelled = is_regular_file_no_symlink(&dir.join(CANCELLED_MARKER));
                let has_manifest = is_regular_file_no_symlink(&dir.join(ocr_core::MANIFEST_FILE));
                if !has_completed && !has_cancelled && !has_manifest {
                    continue;
                }
                seen_dirs.insert(norm);
                let status = if has_cancelled {
                    "cancelled"
                } else if has_completed {
                    "done"
                } else {
                    "paused"
                };
                let output_path = {
                    let candidate = dir.join("output.srt");
                    is_regular_file_no_symlink(&candidate).then(|| candidate.display().to_string())
                };
                sort_keys.push((dir_name.clone(), dir_name.clone()));
                rows.push(json!({
                    "task_id": dir_name,
                    "dir_name": dir_name,
                    "source": "disk",
                    "status": status,
                    "cancelling": false,
                    "video_name": Value::Null,
                    "output_path": output_path,
                    "error": Value::Null,
                    "has_completed_marker": has_completed,
                    "has_cancelled_marker": has_cancelled,
                }));
            }
        }
    }

    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by(|&a, &b| sort_keys[b].cmp(&sort_keys[a]));
    let total = order.len();
    let page_indices: Vec<usize> = order.into_iter().skip(offset).take(limit).collect();
    let has_more = offset.saturating_add(page_indices.len()) < total;
    let items: Vec<Value> = page_indices
        .into_iter()
        .map(|index| rows[index].clone())
        .collect();

    let value = json!({
        "items": items,
        "total": total,
        "offset": offset,
        "limit": limit,
        "has_more": has_more,
    });
    Ok(json_tool_result(&value))
}

#[derive(Debug)]
pub(crate) enum ResolvedTaskDir {
    Memory(Box<TaskDto>),
    Disk,
}

pub(crate) fn resolve_task_directory(
    ctx: &McpContext,
    task_id: &str,
) -> Result<(PathBuf, ResolvedTaskDir), PathPolicyError> {
    resolve_task_directory_parts(&ctx.state, &ctx.path_policy, task_id)
}

fn resolve_task_directory_parts(
    state: &AppState,
    path_policy: &McpPathPolicy,
    task_id: &str,
) -> Result<(PathBuf, ResolvedTaskDir), PathPolicyError> {
    if let Some(task) = state.task(task_id) {
        let dir = path_policy.verify_owned_task_dir(Path::new(&task.task_dir))?;
        return Ok((dir, ResolvedTaskDir::Memory(Box::new(task))));
    }
    let dir = path_policy.resolve_task_dir(task_id)?;
    if !is_real_directory(&dir) {
        return Err(PathPolicyError::NotFound(dir));
    }
    Ok((dir, ResolvedTaskDir::Disk))
}

pub(crate) fn open_artifact_file(
    ctx: &McpContext,
    task_dir: &Path,
    region_index: usize,
    kind: &TaskArtifactKind,
) -> Result<Option<File>, PathPolicyError> {
    open_artifact_file_parts(&ctx.path_policy, task_dir, region_index, kind)
}

fn open_artifact_file_parts(
    path_policy: &McpPathPolicy,
    task_dir: &Path,
    region_index: usize,
    kind: &TaskArtifactKind,
) -> Result<Option<File>, PathPolicyError> {
    match path_policy.open_task_artifact_file(task_dir, region_index, kind) {
        Ok((_path, file)) => Ok(Some(file)),
        Err(PathPolicyError::NotFound(_)) => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) fn read_bytes_from_file(file: File) -> Result<Vec<u8>, PathPolicyError> {
    let mut bytes = Vec::new();
    let limit = (MAX_ARTIFACT_BYTES as u64).saturating_add(1);
    let mut limited = file.take(limit);
    limited
        .read_to_end(&mut bytes)
        .map_err(|err| PathPolicyError::Io(err.to_string()))?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(PathPolicyError::Io(format!(
            "文件超过 {MAX_ARTIFACT_BYTES} 字节上限"
        )));
    }
    Ok(bytes)
}

enum JsonlLine {
    Line(Vec<u8>),
    TooLong,
    Eof,
}

struct JsonlByteReader<R> {
    reader: R,
    max_line_bytes: usize,
    scan_budget: usize,
    scanned_bytes: usize,
    truncated: bool,
}

impl<R: BufRead> JsonlByteReader<R> {
    fn new(reader: R, max_line_bytes: usize, scan_budget: usize) -> Self {
        Self {
            reader,
            max_line_bytes,
            scan_budget,
            scanned_bytes: 0,
            truncated: false,
        }
    }

    fn truncated(&self) -> bool {
        self.truncated
    }

    fn next_line(&mut self) -> io::Result<JsonlLine> {
        if self.truncated {
            return Ok(JsonlLine::Eof);
        }
        let mut out: Vec<u8> = Vec::new();
        let mut overflow = false;
        let mut saw_any = false;
        loop {
            let buf = self.reader.fill_buf()?;
            if buf.is_empty() {
                if !saw_any {
                    return Ok(JsonlLine::Eof);
                }
                return Ok(if overflow {
                    JsonlLine::TooLong
                } else {
                    JsonlLine::Line(out)
                });
            }
            let remaining = self.scan_budget.saturating_sub(self.scanned_bytes);
            if remaining == 0 {
                self.truncated = true;
                return Ok(JsonlLine::Eof);
            }
            let usable = buf.len().min(remaining);
            let slice = &buf[..usable];
            let newline_pos = slice.iter().position(|&byte| byte == b'\n');
            let content_len = newline_pos.unwrap_or(slice.len());
            let consume_len = newline_pos
                .map(|position| position + 1)
                .unwrap_or(slice.len());
            saw_any = true;
            if !overflow {
                let content = &slice[..content_len];
                if out.len().saturating_add(content.len()) > self.max_line_bytes {
                    overflow = true;
                    out = Vec::new();
                } else {
                    out.extend_from_slice(content);
                }
            }
            self.reader.consume(consume_len);
            self.scanned_bytes = self.scanned_bytes.saturating_add(consume_len);
            if newline_pos.is_some() {
                return Ok(if overflow {
                    JsonlLine::TooLong
                } else {
                    JsonlLine::Line(out)
                });
            }
        }
    }
}

pub(crate) struct JsonlStreamStats {
    pub(crate) corrupted_lines: usize,
    pub(crate) truncated: bool,
}

pub(crate) fn stream_jsonl_records<R, T, F>(
    reader: R,
    max_line_bytes: usize,
    max_scan_bytes: usize,
    mut on_record: F,
) -> io::Result<JsonlStreamStats>
where
    R: BufRead,
    T: DeserializeOwned,
    F: FnMut(T),
{
    let mut reader = JsonlByteReader::new(reader, max_line_bytes, max_scan_bytes);
    let mut corrupted_lines = 0usize;
    loop {
        match reader.next_line()? {
            JsonlLine::Eof => break,
            JsonlLine::TooLong => {
                corrupted_lines += 1;
            }
            JsonlLine::Line(bytes) => {
                let Ok(text) = std::str::from_utf8(&bytes) else {
                    corrupted_lines += 1;
                    continue;
                };
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<T>(trimmed) {
                    Ok(record) => on_record(record),
                    Err(_) => corrupted_lines += 1,
                }
            }
        }
    }
    Ok(JsonlStreamStats {
        corrupted_lines,
        truncated: reader.truncated(),
    })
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

pub(crate) fn path_error_message(err: &PathPolicyError) -> String {
    tracing::warn!(category = path_error_category(err), "MCP 路径安全校验失败");
    match err {
        PathPolicyError::InvalidPath(_) => "invalid_path: 路径安全校验失败，路径非法".to_string(),
        PathPolicyError::ForbiddenPath(detail) => {
            if detail.contains(".ssh") {
                "forbidden_path: 路径安全校验失败，禁止访问（.ssh 敏感目录）".to_string()
            } else {
                "forbidden_path: 路径安全校验失败，禁止访问".to_string()
            }
        }
        PathPolicyError::UnsupportedExtension(_) => {
            "unsupported_extension: 不支持的扩展名".to_string()
        }
        PathPolicyError::NotFound(_) => "not_found: 任务或产物不存在".to_string(),
        PathPolicyError::AlreadyExists(_) => "already_exists: 目标已存在且不允许覆盖".to_string(),
        PathPolicyError::RevisionRequired(_) => {
            "revision_required: 覆写已有文件必须提供 expected_revision".to_string()
        }
        PathPolicyError::RevisionConflict(_) => "revision_conflict: 字幕版本冲突".to_string(),
        PathPolicyError::Io(_) => "io_error: 文件读取失败或超过大小上限".to_string(),
    }
}
fn roi_json(roi: &Roi) -> Value {
    json!({
        "x": roi.x,
        "y": roi.y,
        "w": roi.w,
        "h": roi.h,
    })
}

fn wrap_json(wrap: &SubtitleWrap) -> Value {
    json!({
        "prefix": wrap.prefix,
        "suffix": wrap.suffix,
    })
}

fn region_config_json(region: &SubtitleRegionConfig) -> Value {
    let anchor = region
        .anchor
        .as_ref()
        .and_then(|value| serde_json::to_value(value).ok())
        .unwrap_or(Value::Null);
    json!({
        "slot": region.slot,
        "roi": roi_json(&region.roi),
        "mode": region.mode.map(|mode| mode.as_str()),
        "alignment": region.alignment.as_str(),
        "wrap": wrap_json(&region.wrap),
        "anchor": anchor,
        "style_rule": region.style_rule,
    })
}

fn run_settings_summary(run: &RunSettings) -> Value {
    json!({
        "fps": run.fps,
        "mode": run.mode.as_str(),
        "target_language": run.target_language,
        "dedup_mode": run.dedup_mode.as_str(),
        "iou_threshold": run.iou_threshold,
        "mad_threshold": run.mad_threshold,
        "stitch_width": run.stitch_width,
        "batch_size": run.batch_size,
        "text_det_dedup": run.text_det_dedup,
        "pixel_diff_thresh": run.pixel_diff_thresh,
        "min_duration_ms": run.min_duration_ms,
        "end_time_mode": serde_json::to_value(run.end_time_mode).unwrap_or(Value::Null),
        "min_gap_ms": run.min_gap_ms,
        "anchor_expand_x": run.anchor_expand_x,
        "anchor_expand_y": run.anchor_expand_y,
        "vad": {
            "enabled": run.vad.enabled,
            "threshold": run.vad.threshold,
            "hysteresis": run.vad.hysteresis,
            "min_speech_ms": run.vad.min_speech_ms,
            "min_silence_ms": run.vad.min_silence_ms,
            "pad_ms": run.vad.pad_ms,
        },
        "pre_ocr_filter": {
            "mode": run.pre_ocr_filter.mode.as_str(),
            "box_visual_gate": run.pre_ocr_filter.box_visual_gate.as_str(),
            "weak_speech_prob_thresh": run.pre_ocr_filter.weak_speech_prob_thresh,
            "audio_window_margin_ms": run.pre_ocr_filter.audio_window_margin_ms,
            "min_speech_coverage": run.pre_ocr_filter.min_speech_coverage,
            "strong_det_conf": run.pre_ocr_filter.strong_det_conf,
            "neg_det_conf_max": run.pre_ocr_filter.neg_det_conf_max,
            "neg_max_prob_max": run.pre_ocr_filter.neg_max_prob_max,
            "max_neg_valid_det_frames": run.pre_ocr_filter.max_neg_valid_det_frames,
            "neg_horizontal_coverage_max": run.pre_ocr_filter.neg_horizontal_coverage_max,
        },
    })
}

fn manifest_summary(
    manifest: &Manifest,
    include_frames: bool,
    frame_offset: usize,
    frame_limit: usize,
) -> Value {
    let regions: Vec<Value> = manifest.regions.iter().map(region_config_json).collect();
    let effective_regions: Vec<Value> = manifest
        .effective_regions()
        .iter()
        .map(region_config_json)
        .collect();
    let mut object = Map::new();
    object.insert("schema_version".into(), json!(manifest.schema_version));
    object.insert("tool_version".into(), json!(manifest.tool_version));
    object.insert(
        "resolution".into(),
        json!({
            "width": manifest.video.width,
            "height": manifest.video.height,
        }),
    );
    object.insert("duration_ms".into(), json!(manifest.video.duration_ms));
    object.insert("video_fps".into(), json!(manifest.video.fps));
    object.insert("fps".into(), json!(manifest.fps));
    object.insert("mode".into(), json!(manifest.mode.as_str()));
    object.insert("target_language".into(), json!(manifest.target_language));
    object.insert("dedup_mode".into(), json!(manifest.dedup_mode.as_str()));
    object.insert("stitch_width".into(), json!(manifest.stitch_width));
    object.insert("batch_size".into(), json!(manifest.batch_size));
    object.insert("roi".into(), roi_json(&manifest.roi));
    object.insert(
        "secondary_roi".into(),
        manifest
            .secondary_roi
            .as_ref()
            .map(roi_json)
            .unwrap_or(Value::Null),
    );
    object.insert(
        "primary_alignment".into(),
        json!(manifest.primary_alignment.as_str()),
    );
    object.insert(
        "secondary_alignment".into(),
        json!(manifest.secondary_alignment.as_str()),
    );
    object.insert("primary_wrap".into(), wrap_json(&manifest.primary_wrap));
    object.insert("secondary_wrap".into(), wrap_json(&manifest.secondary_wrap));
    object.insert("regions".into(), Value::Array(regions));
    object.insert("effective_regions".into(), Value::Array(effective_regions));
    object.insert(
        "effective_style_rule".into(),
        json!(manifest.effective_style_rule),
    );
    object.insert("frame_count".into(), json!(manifest.frames.len()));
    object.insert("vad_enabled".into(), json!(manifest.vad_enabled));
    object.insert(
        "pixel_diff_thresh".into(),
        json!(manifest.pixel_diff_thresh),
    );
    object.insert("min_duration_ms".into(), json!(manifest.min_duration_ms));
    object.insert("end_time_mode".into(), json!(manifest.end_time_mode));
    object.insert(
        "pgs_subtitle_index".into(),
        json!(manifest.pgs_subtitle_index),
    );

    if include_frames {
        let total = manifest.frames.len();
        let frames: Vec<Value> = manifest
            .frames
            .iter()
            .skip(frame_offset)
            .take(frame_limit)
            .map(|frame| {
                json!({
                    "id": frame.id,
                    "start_ms": frame.start_ms,
                    "end_ms": frame.end_ms,
                    "image": frame.image.to_string_lossy(),
                })
            })
            .collect();
        let returned = frames.len();
        let has_more = frame_offset.saturating_add(returned) < total;
        object.insert("frames".into(), Value::Array(frames));
        object.insert(
            "frames_pagination".into(),
            json!({
                "offset": frame_offset,
                "limit": frame_limit,
                "returned": returned,
                "total": total,
                "has_more": has_more,
            }),
        );
    }

    Value::Object(object)
}

fn expected_batches_for(manifest: Option<&Manifest>) -> Option<usize> {
    manifest.map(|manifest| plan_batch_count(&manifest.frames, manifest.batch_size))
}

fn empty_results_stats(manifest: Option<&Manifest>) -> Value {
    let expected_batches = expected_batches_for(manifest);
    json!({
        "exists": false,
        "total_batches": 0,
        "history_records": 0,
        "valid_batches": 0,
        "corrupted_lines": 0,
        "total_items": 0,
        "failed_batches": 0,
        "succeeded_batches": 0,
        "expected_batches": expected_batches,
        "pending_batches": expected_batches,
        "failed_item_count": 0,
        "failed_items": [],
        "failed_items_truncated": false,
        "truncated": false,
    })
}

struct ResumeBatchTracker {
    frame_positions: HashMap<u32, usize>,
    completed_ids: BTreeSet<u32>,
}

impl ResumeBatchTracker {
    fn new(manifest: &Manifest) -> Self {
        Self {
            frame_positions: manifest
                .frames
                .iter()
                .enumerate()
                .map(|(position, frame)| (frame.id, position))
                .collect(),
            completed_ids: BTreeSet::new(),
        }
    }

    fn observe(&mut self, manifest: &Manifest, record: &BatchRecord) {
        let batch_size = manifest.batch_size as usize;
        let classic = record_in_manifest(record, &manifest.frames, batch_size, manifest.mode);
        let subset = !classic
            && record_frames_valid_in_manifest(record, &self.frame_positions, manifest.mode);
        if !classic && !subset {
            return;
        }
        if record_has_ocr_failed(record) {
            for item in &record.items {
                self.completed_ids.remove(&item.id);
            }
        } else {
            for item in &record.items {
                self.completed_ids.insert(item.id);
            }
        }
    }

    fn completed_batches(&self, batch_size: u32) -> usize {
        if self.completed_ids.is_empty() {
            0
        } else {
            self.completed_ids
                .len()
                .div_ceil(batch_size.max(1) as usize)
        }
    }
}

fn record_frames_valid_in_manifest(
    record: &BatchRecord,
    frame_positions: &HashMap<u32, usize>,
    mode: ocr_core::types::OcrMode,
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

fn read_results_stats(file: File, manifest: Option<&Manifest>) -> Result<Value, PathPolicyError> {
    read_results_stats_with_limits(file, manifest, MAX_JSONL_LINE_BYTES, MAX_JSONL_SCAN_BYTES)
}

fn read_results_stats_with_limits(
    file: File,
    manifest: Option<&Manifest>,
    max_line_bytes: usize,
    max_scan_bytes: usize,
) -> Result<Value, PathPolicyError> {
    let mut history_records = 0usize;
    let mut total_items = 0usize;
    let mut failed_item_count = 0usize;
    let mut failed_items: Vec<Value> = Vec::new();
    let mut latest_batch_status: BTreeMap<usize, bool> = BTreeMap::new();
    let mut fallback_valid_batches = 0usize;
    let mut tracker = manifest
        .filter(|manifest| !manifest.frames.is_empty())
        .map(ResumeBatchTracker::new);
    let expected_for_manifest =
        manifest.map(|manifest| plan_batch_count(&manifest.frames, manifest.batch_size));

    let stream_stats = stream_jsonl_records::<_, BatchRecord, _>(
        BufReader::new(file),
        max_line_bytes,
        max_scan_bytes,
        |record: BatchRecord| {
            history_records += 1;
            let failed = record_has_ocr_failed(&record);
            if let (Some(tracker), Some(manifest)) = (tracker.as_mut(), manifest) {
                let batch_size = manifest.batch_size as usize;
                let classic =
                    record_in_manifest(&record, &manifest.frames, batch_size, manifest.mode);
                let subset = !classic
                    && record_frames_valid_in_manifest(
                        &record,
                        &tracker.frame_positions,
                        manifest.mode,
                    );
                if classic || subset {
                    tracker.observe(manifest, &record);
                    let expected = expected_for_manifest.unwrap_or(0);
                    let mut touched: BTreeSet<usize> = BTreeSet::new();
                    for item in &record.items {
                        if let Some(&pos) = tracker.frame_positions.get(&item.id) {
                            if let Some(planned) = pos.checked_div(batch_size) {
                                if planned < expected {
                                    touched.insert(planned);
                                }
                            }
                        }
                    }
                    for planned in touched {
                        latest_batch_status.insert(planned, failed);
                    }
                }
            } else if manifest.is_none() {
                latest_batch_status.insert(record.batch_index as usize, failed);
                if !failed {
                    fallback_valid_batches += 1;
                }
            }
            total_items += record.items.len();
            for item in &record.items {
                if item.zh.contains(OCR_FAILED_MARKER) || item.en.contains(OCR_FAILED_MARKER) {
                    failed_item_count += 1;
                    if failed_items.len() < MAX_FAILED_ITEMS {
                        failed_items.push(json!({
                            "batch_index": record.batch_index,
                            "first_id": record.first_id,
                            "last_id": record.last_id,
                            "item_id": item.id,
                        }));
                    }
                }
            }
        },
    )
    .map_err(|err| PathPolicyError::Io(err.to_string()))?;

    let valid_batches = match (&tracker, manifest) {
        (Some(tracker), Some(manifest)) => tracker.completed_batches(manifest.batch_size),
        (None, Some(_)) => 0,
        _ => fallback_valid_batches,
    };
    let (expected_batches, succeeded_batches, failed_batches, pending_batches) = match manifest {
        Some(_) => {
            let expected = expected_for_manifest.unwrap_or(0);
            let failed = latest_batch_status
                .values()
                .filter(|failed| **failed)
                .count();
            let succeeded = latest_batch_status.len().saturating_sub(failed);
            let pending = expected.saturating_sub(succeeded + failed);
            (Some(expected), succeeded, failed, Some(pending))
        }
        None => {
            let failed = latest_batch_status
                .values()
                .filter(|failed| **failed)
                .count();
            let succeeded = latest_batch_status.len().saturating_sub(failed);
            (None, succeeded, failed, None)
        }
    };
    let failed_items_truncated = failed_item_count > failed_items.len();

    Ok(json!({
        "exists": true,
        "total_batches": history_records,
        "history_records": history_records,
        "valid_batches": valid_batches,
        "corrupted_lines": stream_stats.corrupted_lines,
        "total_items": total_items,
        "failed_batches": failed_batches,
        "succeeded_batches": succeeded_batches,
        "expected_batches": expected_batches,
        "pending_batches": pending_batches,
        "failed_item_count": failed_item_count,
        "failed_items": failed_items,
        "failed_items_truncated": failed_items_truncated,
        "truncated": stream_stats.truncated,
    }))
}

fn handle_get_task_detail(
    ctx: &ReadToolContext,
    args: Value,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let args = arguments_object(args)?;
    let task_id = required_string(&args, "task_id")?;
    let include_frames = opt_bool(&args, "include_frames")?.unwrap_or(false);
    let frame_offset = opt_usize(&args, "frame_offset")?.unwrap_or(0);
    let frame_limit = opt_usize(&args, "frame_limit")?
        .unwrap_or(DEFAULT_FRAME_LIMIT)
        .min(MAX_FRAME_LIMIT);

    let (task_dir, resolved) =
        match resolve_task_directory_parts(&ctx.state, &ctx.path_policy, &task_id) {
            Ok(value) => value,
            Err(err) => return Ok(error_tool_result(path_error_message(&err))),
        };
    let dir_name = task_dir_name(&task_dir, &task_id);

    let has_completed = is_regular_file_no_symlink(&task_dir.join(COMPLETED_MARKER));
    let has_cancelled = is_regular_file_no_symlink(&task_dir.join(CANCELLED_MARKER));
    let (output_task_id, source, status, cancelling, video_name, output_path, error) =
        match resolved {
            ResolvedTaskDir::Memory(task) => {
                let task = *task;
                let output_path = task.srt_path.clone().or_else(|| {
                    let candidate = task_dir.join("output.srt");
                    is_regular_file_no_symlink(&candidate).then(|| candidate.display().to_string())
                });
                let error = task
                    .error
                    .as_ref()
                    .map(|err| ctx.state.secret_registry.redact(&err.message));
                (
                    task.task_id,
                    "memory",
                    task_status_str(task.status).to_string(),
                    task.cancelling,
                    Value::String(task.name),
                    output_path,
                    error,
                )
            }
            ResolvedTaskDir::Disk => {
                let status = if has_cancelled {
                    "cancelled"
                } else if has_completed {
                    "done"
                } else {
                    "paused"
                };
                let output_path = {
                    let candidate = task_dir.join("output.srt");
                    is_regular_file_no_symlink(&candidate).then(|| candidate.display().to_string())
                };
                (
                    dir_name.clone(),
                    "disk",
                    status.to_string(),
                    false,
                    Value::Null,
                    output_path,
                    None,
                )
            }
        };

    let run_settings_value = match open_artifact_file_parts(
        &ctx.path_policy,
        &task_dir,
        0,
        &TaskArtifactKind::RunSettings,
    ) {
        Ok(Some(file)) => match read_bytes_from_file(file) {
            Ok(bytes) => serde_json::from_slice::<RunSettings>(&bytes)
                .ok()
                .map(|run| run_settings_summary(&run))
                .unwrap_or(Value::Null),
            Err(err) => return Ok(error_tool_result(path_error_message(&err))),
        },
        Ok(None) => Value::Null,
        Err(err) => return Ok(error_tool_result(path_error_message(&err))),
    };

    let mut regions: Vec<Value> = Vec::new();
    for region_index in 0..MAX_SUBTITLE_REGIONS {
        let region_label = match region_index {
            0 => "root".to_string(),
            1 => "secondary".to_string(),
            n => format!("region_{}", n + 1),
        };
        if region_index > 0 {
            let candidate = task_dir.join(&region_label);
            if !is_real_directory(&candidate) {
                continue;
            }
        }

        let manifest_file = match open_artifact_file_parts(
            &ctx.path_policy,
            &task_dir,
            region_index,
            &TaskArtifactKind::Manifest,
        ) {
            Ok(file) => file,
            Err(err) => return Ok(error_tool_result(path_error_message(&err))),
        };
        let has_manifest_file = manifest_file.is_some();
        let (manifest, manifest_corrupted) = match manifest_file {
            Some(file) => {
                let bytes = match read_bytes_from_file(file) {
                    Ok(bytes) => bytes,
                    Err(err) => return Ok(error_tool_result(path_error_message(&err))),
                };
                match serde_json::from_slice::<Manifest>(&bytes) {
                    Ok(manifest) => (Some(manifest), false),
                    Err(_) => (None, true),
                }
            }
            None => (None, false),
        };
        let manifest_value = manifest
            .as_ref()
            .map(|manifest| manifest_summary(manifest, include_frames, frame_offset, frame_limit))
            .unwrap_or(Value::Null);

        let results_file = match open_artifact_file_parts(
            &ctx.path_policy,
            &task_dir,
            region_index,
            &TaskArtifactKind::Results,
        ) {
            Ok(file) => file,
            Err(err) => return Ok(error_tool_result(path_error_message(&err))),
        };
        let has_results_file = results_file.is_some();
        let results_value = match results_file {
            Some(file) => match read_results_stats(file, manifest.as_ref()) {
                Ok(value) => value,
                Err(err) => return Ok(error_tool_result(path_error_message(&err))),
            },
            None => empty_results_stats(manifest.as_ref()),
        };

        regions.push(json!({
            "region_index": region_index,
            "region_name": region_label,
            "exists": has_manifest_file || has_results_file,
            "has_manifest": has_manifest_file,
            "has_results": has_results_file,
            "manifest_corrupted": manifest_corrupted,
            "manifest": manifest_value,
            "results": results_value,
        }));
    }

    let value = json!({
        "task_id": output_task_id,
        "dir_name": dir_name,
        "source": source,
        "status": status,
        "cancelling": cancelling,
        "video_name": video_name,
        "output_path": output_path,
        "error": error,
        "has_completed_marker": has_completed,
        "has_cancelled_marker": has_cancelled,
        "task_dir": task_dir.display().to_string(),
        "run_settings": run_settings_value,
        "regions": regions,
    });
    Ok(json_tool_result(&value))
}

fn interval_intersects(
    record_start_ms: u64,
    record_end_ms: u64,
    query_start_ms: Option<u64>,
    query_end_ms: Option<u64>,
) -> bool {
    query_start_ms
        .map(|start_ms| record_end_ms >= start_ms)
        .unwrap_or(true)
        && query_end_ms
            .map(|end_ms| record_start_ms <= end_ms)
            .unwrap_or(true)
}

#[derive(Debug, Deserialize)]
struct VadSegmentsEnvelope {
    #[serde(default)]
    fingerprint: Option<String>,
    segments: Vec<SpeechSegment>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum VadSegmentsPayload {
    Envelope(VadSegmentsEnvelope),
    Bare(Vec<SpeechSegment>),
}

fn dedup_action_str(action: DedupAction) -> &'static str {
    match action {
        DedupAction::Keep => "keep",
        DedupAction::Drop => "drop",
    }
}

fn diagnostics_summary(
    total: usize,
    by_verdict: &BTreeMap<String, usize>,
    by_action: &BTreeMap<String, usize>,
    by_reason: &BTreeMap<String, usize>,
    total_duration_ms: Option<u64>,
) -> Value {
    let mut object = Map::new();
    object.insert("total".into(), json!(total));
    object.insert("by_verdict".into(), json!(by_verdict));
    object.insert("by_action".into(), json!(by_action));
    object.insert("by_reason".into(), json!(by_reason));
    if let Some(total_duration_ms) = total_duration_ms {
        object.insert("total_duration_ms".into(), json!(total_duration_ms));
    }
    Value::Object(object)
}

fn empty_diagnostics_result(
    task_id: &str,
    dir_name: &str,
    region_index: usize,
    kind: &str,
    offset: usize,
    limit: usize,
    time_range: (Option<u64>, Option<u64>),
) -> Value {
    let (start_ms, end_ms) = time_range;
    let empty_map = BTreeMap::new();
    let summary = diagnostics_summary(
        0,
        &empty_map,
        &empty_map,
        &empty_map,
        (kind == "vad").then_some(0),
    );
    json!({
        "task_id": task_id,
        "dir_name": dir_name,
        "region_index": region_index,
        "kind": kind,
        "exists": false,
        "corrupted_lines": 0,
        "truncated": false,
        "total": 0,
        "matched": 0,
        "returned": 0,
        "offset": offset,
        "limit": limit,
        "has_more": false,
        "start_ms": start_ms,
        "end_ms": end_ms,
        "time_filter_applied": false,
        "time_filter_incomplete": false,
        "unmapped_time_count": 0,
        "fingerprint": Value::Null,
        "summary": summary,
        "items": [],
    })
}

fn handle_get_pre_ocr_diagnostics(
    ctx: &ReadToolContext,
    args: Value,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let args = arguments_object(args)?;
    let task_id = required_string(&args, "task_id")?;
    let region_index = opt_usize(&args, "region_index")?.unwrap_or(0);
    let kind = opt_string(&args, "kind")?
        .unwrap_or_else(|| "pre_ocr".to_string())
        .to_ascii_lowercase();
    if !matches!(kind.as_str(), "pre_ocr" | "dedup" | "vad") {
        return Err(invalid_params("kind 必须是 pre_ocr、dedup 或 vad"));
    }
    let verdict = opt_string(&args, "verdict")?.map(|value| value.to_ascii_lowercase());
    let frame_id_min = opt_u32(&args, "frame_id_min")?;
    let frame_id_max = opt_u32(&args, "frame_id_max")?;
    if let (Some(min), Some(max)) = (frame_id_min, frame_id_max) {
        if min > max {
            return Err(invalid_params("frame_id_min 不能大于 frame_id_max"));
        }
    }
    let start_ms = opt_u64(&args, "start_ms")?;
    let end_ms = opt_u64(&args, "end_ms")?;
    if let (Some(start), Some(end)) = (start_ms, end_ms) {
        if start > end {
            return Err(invalid_params("start_ms 不能大于 end_ms"));
        }
    }
    let time_requested = start_ms.is_some() || end_ms.is_some();
    let offset = opt_usize(&args, "offset")?.unwrap_or(0);
    let limit = opt_usize(&args, "limit")?
        .unwrap_or(DEFAULT_DIAGNOSTIC_LIMIT)
        .min(MAX_DIAGNOSTIC_LIMIT);

    let (task_dir, _resolved) =
        match resolve_task_directory_parts(&ctx.state, &ctx.path_policy, &task_id) {
            Ok(value) => value,
            Err(err) => return Ok(error_tool_result(path_error_message(&err))),
        };
    let dir_name = task_dir_name(&task_dir, &task_id);

    let artifact_kind = match kind.as_str() {
        "pre_ocr" => TaskArtifactKind::PreOcrDecisions,
        "dedup" => TaskArtifactKind::DedupDecisions,
        "vad" => TaskArtifactKind::VadSegments,
        _ => unreachable!("kind 已在前面校验"),
    };
    let file =
        match open_artifact_file_parts(&ctx.path_policy, &task_dir, region_index, &artifact_kind) {
            Ok(file) => file,
            Err(err) => return Ok(error_tool_result(path_error_message(&err))),
        };
    let Some(file) = file else {
        let value = empty_diagnostics_result(
            &task_id,
            &dir_name,
            region_index,
            &kind,
            offset,
            limit,
            (start_ms, end_ms),
        );
        return Ok(json_tool_result(&value));
    };

    struct DiagnosticsCollect {
        total: usize,
        matched: usize,
        corrupted_lines: usize,
        truncated: bool,
        summary: Value,
        items: Vec<Value>,
        fingerprint: Option<String>,
        time_filter_applied: bool,
        time_filter_incomplete: bool,
        unmapped_time_count: usize,
    }

    let collected = match kind.as_str() {
        "pre_ocr" => {
            let mut total = 0usize;
            let mut matched = 0usize;
            let mut by_verdict: BTreeMap<String, usize> = BTreeMap::new();
            let mut by_reason: BTreeMap<String, usize> = BTreeMap::new();
            let mut items: Vec<Value> = Vec::new();
            let stream_stats = stream_jsonl_records::<_, PreOcrDecisionRecord, _>(
                BufReader::new(file),
                MAX_JSONL_LINE_BYTES,
                MAX_JSONL_SCAN_BYTES,
                |record: PreOcrDecisionRecord| {
                    total += 1;
                    *by_verdict
                        .entry(record.verdict.as_str().to_string())
                        .or_insert(0) += 1;
                    *by_reason
                        .entry(record.reason.as_str().to_string())
                        .or_insert(0) += 1;
                    let passes_verdict = verdict
                        .as_deref()
                        .map(|expected| record.verdict.as_str().eq_ignore_ascii_case(expected))
                        .unwrap_or(true);
                    let passes_frame_min = frame_id_min
                        .map(|min| record.frame_id >= min)
                        .unwrap_or(true);
                    let passes_frame_max = frame_id_max
                        .map(|max| record.frame_id <= max)
                        .unwrap_or(true);
                    let passes_time =
                        interval_intersects(record.start_ms, record.end_ms, start_ms, end_ms);
                    if passes_verdict && passes_frame_min && passes_frame_max && passes_time {
                        if matched >= offset && items.len() < limit {
                            items.push(serde_json::to_value(&record).unwrap_or(Value::Null));
                        }
                        matched += 1;
                    }
                },
            );
            let stream_stats = match stream_stats {
                Ok(stats) => stats,
                Err(err) => {
                    return Ok(error_tool_result(path_error_message(&PathPolicyError::Io(
                        err.to_string(),
                    ))))
                }
            };
            let by_action = BTreeMap::new();
            let summary = diagnostics_summary(total, &by_verdict, &by_action, &by_reason, None);
            DiagnosticsCollect {
                total,
                matched,
                corrupted_lines: stream_stats.corrupted_lines,
                truncated: stream_stats.truncated,
                summary,
                items,
                fingerprint: None,
                time_filter_applied: time_requested,
                time_filter_incomplete: false,
                unmapped_time_count: 0,
            }
        }
        "dedup" => {
            let mut frame_times: Option<HashMap<u32, (u64, u64)>> = None;
            if time_requested {
                match open_artifact_file_parts(
                    &ctx.path_policy,
                    &task_dir,
                    region_index,
                    &TaskArtifactKind::Manifest,
                ) {
                    Ok(Some(manifest_file)) => {
                        let bytes = match read_bytes_from_file(manifest_file) {
                            Ok(bytes) => bytes,
                            Err(err) => return Ok(error_tool_result(path_error_message(&err))),
                        };
                        if let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) {
                            if !manifest.frames.is_empty() {
                                frame_times = Some(
                                    manifest
                                        .frames
                                        .iter()
                                        .map(|frame| (frame.id, (frame.start_ms, frame.end_ms)))
                                        .collect(),
                                );
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(err) => return Ok(error_tool_result(path_error_message(&err))),
                }
            }
            let mut total = 0usize;
            let mut matched = 0usize;
            let mut by_action: BTreeMap<String, usize> = BTreeMap::new();
            let mut items: Vec<Value> = Vec::new();
            let mut unmapped_time_count = 0usize;
            let mut time_filter_incomplete = time_requested && frame_times.is_none();
            let stream_stats = stream_jsonl_records::<_, DedupDecision, _>(
                BufReader::new(file),
                MAX_JSONL_LINE_BYTES,
                MAX_JSONL_SCAN_BYTES,
                |record: DedupDecision| {
                    total += 1;
                    *by_action
                        .entry(dedup_action_str(record.action).to_string())
                        .or_insert(0) += 1;
                    let passes_verdict = verdict
                        .as_deref()
                        .map(|expected| {
                            dedup_action_str(record.action).eq_ignore_ascii_case(expected)
                        })
                        .unwrap_or(true);
                    let passes_frame_min = frame_id_min
                        .map(|min| record.frame_index >= min)
                        .unwrap_or(true);
                    let passes_frame_max = frame_id_max
                        .map(|max| record.frame_index <= max)
                        .unwrap_or(true);
                    if !(passes_verdict && passes_frame_min && passes_frame_max) {
                        return;
                    }
                    if time_requested {
                        let Some(frame_times) = &frame_times else {
                            time_filter_incomplete = true;
                            unmapped_time_count += 1;
                            return;
                        };
                        match frame_times.get(&record.frame_index) {
                            Some(&(record_start, record_end)) => {
                                if !interval_intersects(record_start, record_end, start_ms, end_ms)
                                {
                                    return;
                                }
                            }
                            None => {
                                time_filter_incomplete = true;
                                unmapped_time_count += 1;
                                return;
                            }
                        }
                    }
                    if matched >= offset && items.len() < limit {
                        items.push(serde_json::to_value(&record).unwrap_or(Value::Null));
                    }
                    matched += 1;
                },
            );
            let stream_stats = match stream_stats {
                Ok(stats) => stats,
                Err(err) => {
                    return Ok(error_tool_result(path_error_message(&PathPolicyError::Io(
                        err.to_string(),
                    ))))
                }
            };
            let by_verdict = BTreeMap::new();
            let by_reason = BTreeMap::new();
            let summary = diagnostics_summary(total, &by_verdict, &by_action, &by_reason, None);
            DiagnosticsCollect {
                total,
                matched,
                corrupted_lines: stream_stats.corrupted_lines,
                truncated: stream_stats.truncated,
                summary,
                items,
                fingerprint: None,
                time_filter_applied: time_requested && !time_filter_incomplete,
                time_filter_incomplete,
                unmapped_time_count,
            }
        }
        "vad" => {
            let bytes = match read_bytes_from_file(file) {
                Ok(bytes) => bytes,
                Err(err) => return Ok(error_tool_result(path_error_message(&err))),
            };
            let (fingerprint, segments, corrupted_lines) =
                match serde_json::from_slice::<VadSegmentsPayload>(&bytes) {
                    Ok(VadSegmentsPayload::Envelope(envelope)) => {
                        (envelope.fingerprint, envelope.segments, 0)
                    }
                    Ok(VadSegmentsPayload::Bare(segments)) => (None, segments, 0),
                    Err(_) => (None, Vec::new(), 1),
                };
            let total = segments.len();
            let total_duration_ms: u64 = segments
                .iter()
                .map(|segment| segment.end_ms.saturating_sub(segment.start_ms))
                .sum();
            let mut matched = 0usize;
            let mut items: Vec<Value> = Vec::new();
            for (index, segment) in segments.iter().enumerate() {
                if time_requested
                    && !interval_intersects(segment.start_ms, segment.end_ms, start_ms, end_ms)
                {
                    continue;
                }
                if matched >= offset && items.len() < limit {
                    items.push(json!({
                        "index": index,
                        "start_ms": segment.start_ms,
                        "end_ms": segment.end_ms,
                        "duration_ms": segment.end_ms.saturating_sub(segment.start_ms),
                    }));
                }
                matched += 1;
            }
            let by_verdict = BTreeMap::new();
            let by_action = BTreeMap::new();
            let by_reason = BTreeMap::new();
            let summary = diagnostics_summary(
                total,
                &by_verdict,
                &by_action,
                &by_reason,
                Some(total_duration_ms),
            );
            DiagnosticsCollect {
                total,
                matched,
                corrupted_lines,
                truncated: false,
                summary,
                items,
                fingerprint,
                time_filter_applied: time_requested,
                time_filter_incomplete: false,
                unmapped_time_count: 0,
            }
        }
        _ => unreachable!("kind 已在前面校验"),
    };

    let DiagnosticsCollect {
        total,
        matched,
        corrupted_lines,
        truncated,
        summary,
        items,
        fingerprint,
        time_filter_applied,
        time_filter_incomplete,
        unmapped_time_count,
    } = collected;

    let returned = items.len();
    let has_more = offset.saturating_add(returned) < matched;
    let value = json!({
        "task_id": task_id,
        "dir_name": dir_name,
        "region_index": region_index,
        "kind": kind,
        "exists": true,
        "corrupted_lines": corrupted_lines,
        "truncated": truncated,
        "total": total,
        "matched": matched,
        "returned": returned,
        "offset": offset,
        "limit": limit,
        "has_more": has_more,
        "start_ms": start_ms,
        "end_ms": end_ms,
        "time_filter_applied": time_filter_applied,
        "time_filter_incomplete": time_filter_incomplete,
        "unmapped_time_count": unmapped_time_count,
        "fingerprint": fingerprint,
        "summary": summary,
        "items": items,
    });
    Ok(json_tool_result(&value))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, RwLock};
    use std::time::Duration;

    use ocr_core::config::{PreOcrFilterConfig, PreOcrFilterMode};
    use ocr_core::types::SubtitleAlignment;
    use ocr_core::vad::VadConfig;

    use crate::dto::{
        ApiSettings, ExportSettings, IpcError, LogPayload, ProviderProfileDto, Settings,
        TaskProgress,
    };
    use crate::event_sink::{EventSink, NoopEventSink};
    use crate::logging::PersistedLogRecord;
    use crate::mcp::auth::default_allowed_hosts;
    use crate::mcp::{
        build_default_tool_registry, McpAccessMode, McpAuthSnapshot, McpContext, McpToolDispatcher,
        RunningMcpHttpServer,
    };
    use crate::mcp_path_policy::McpPathPolicy;
    use crate::state::AppState;
    use crate::task_service::TaskService;

    const TEST_TOKEN: &str = "test-token-0123456789";

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(name: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = PathBuf::from(format!(
                "/tmp/opencode/mcp-3-2a/{name}-{}-{seq}",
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

    struct TestServer {
        ctx: Arc<McpContext>,
        server: RunningMcpHttpServer,
        client: reqwest::Client,
        base_url: String,
        token: String,
    }

    impl TestServer {
        fn state(&self) -> Arc<AppState> {
            Arc::clone(&self.ctx.state)
        }

        fn set_access_mode(&self, mode: McpAccessMode) {
            let current = self.ctx.current_auth();
            self.ctx.replace_auth_snapshot(McpAuthSnapshot::new(
                current.token.clone(),
                mode,
                current.allowed_hosts.clone(),
                current.allowed_origins.clone(),
            ));
        }

        async fn post_json(&self, payload: Value) -> Value {
            let response = self
                .client
                .post(format!("{}/mcp", self.base_url))
                .header("content-type", "application/json")
                .header("accept", "application/json")
                .header("authorization", format!("Bearer {}", self.token))
                .json(&payload)
                .send()
                .await
                .expect("POST /mcp 失败");
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            response.json::<Value>().await.expect("响应不是合法 JSON")
        }

        async fn list_tools(&self) -> Vec<Value> {
            let response = self
                .post_json(json!({
                    "jsonrpc": "2.0",
                    "id": 99,
                    "method": "tools/list"
                }))
                .await;
            assert!(
                response.get("error").is_none(),
                "tools/list 返回错误：{response}"
            );
            response["result"]["tools"]
                .as_array()
                .cloned()
                .expect("tools/list 缺少 tools 数组")
        }

        async fn call_tool_ok(&self, name: &str, arguments: Value) -> Value {
            let response = self
                .post_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}
                }))
                .await;
            assert!(
                response.get("error").is_none(),
                "工具 {name} 返回 RPC 错误：{response}"
            );
            let result = &response["result"];
            assert_eq!(
                result["isError"], false,
                "工具 {name} 返回工具错误：{result}"
            );
            let text = result["content"][0]["text"]
                .as_str()
                .expect("工具结果缺少 text 内容");
            serde_json::from_str(text)
                .unwrap_or_else(|err| panic!("工具 {name} 文本不是 JSON：{err}; text={text}"))
        }

        async fn call_tool_error_result(&self, name: &str, arguments: Value) -> String {
            let response = self
                .post_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}
                }))
                .await;
            assert!(
                response.get("error").is_none(),
                "期望工具 isError，却返回 RPC 错误：{response}"
            );
            let result = &response["result"];
            assert_eq!(result["isError"], true, "期望工具 isError：{result}");
            result["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        }

        async fn call_tool_rpc_error(&self, name: &str, arguments: Value) -> Value {
            let response = self
                .post_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}
                }))
                .await;
            response
                .get("error")
                .cloned()
                .unwrap_or_else(|| panic!("期望 RPC 错误，却得到：{response}"))
        }

        async fn shutdown(self) {
            let TestServer {
                ctx,
                server,
                client,
                ..
            } = self;
            drop(client);
            let _ = ctx
                .state
                .log_pipeline
                .flush_and_shutdown(Duration::from_secs(3));
            assert!(server.shutdown_and_wait(Duration::from_secs(3)).await);
        }
    }

    async fn start_test_server(
        name: &str,
        settings: Settings,
        access_mode: McpAccessMode,
    ) -> (TempRoot, TestServer) {
        let root = TempRoot::new(name);
        let config_dir = root.path().join("config");
        let tasks_root = root.path().join("tasks");
        let exe_dir = root.path().join("exe");
        let log_dir = root.path().join("logs");
        for dir in [&config_dir, &tasks_root, &exe_dir, &log_dir] {
            fs::create_dir_all(dir).expect("创建测试目录失败");
        }

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("绑定测试监听端口失败");
        let addr = listener.local_addr().expect("读取测试监听地址失败");
        let snapshot = McpAuthSnapshot::new(
            TEST_TOKEN,
            access_mode,
            default_allowed_hosts(addr),
            Vec::new(),
        );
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
        let auth = Arc::new(RwLock::new(Arc::new(snapshot)));
        let dispatcher: Arc<dyn McpToolDispatcher> = Arc::new(build_default_tool_registry());
        let ctx = Arc::new(McpContext::new(
            state,
            task_service,
            path_policy,
            auth,
            dispatcher,
        ));
        let server = RunningMcpHttpServer::start_on_listener(listener, Arc::clone(&ctx));
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("创建测试 HTTP 客户端失败");
        let base_url = format!("http://{}", server.local_addr);
        (
            root,
            TestServer {
                ctx,
                server,
                client,
                base_url,
                token: TEST_TOKEN.to_string(),
            },
        )
    }

    fn make_task(task_id: &str, task_dir: &Path, status: TaskStatus, name: &str) -> TaskDto {
        TaskDto {
            task_id: task_id.into(),
            path: "/videos/demo.mp4".into(),
            name: name.into(),
            status,
            task_dir: task_dir.display().to_string(),
            roi: None,
            primary_alignment: SubtitleAlignment::An2,
            secondary_roi: None,
            secondary_alignment: SubtitleAlignment::An8,
            primary_wrap: Default::default(),
            secondary_wrap: Default::default(),
            regions: Vec::new(),
            style_rule: None,
            pgs_subtitle_index: None,
            run: RunSettings::default(),
            export: ExportSettings::default(),
            progress: TaskProgress::default(),
            aspect_deviation_percent: None,
            srt_path: None,
            subtitle_count: None,
            failed_rows: None,
            batch_errors: None,
            error: None,
            resumable: false,
            cancelling: false,
            state_seq: 0,
        }
    }

    fn write_text(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("创建父目录失败");
        }
        fs::write(path, text).expect("写入测试文件失败");
    }

    fn write_lines(path: &Path, lines: &[String]) {
        let mut text = lines.join("\n");
        if !lines.is_empty() {
            text.push('\n');
        }
        write_text(path, &text);
    }

    fn frame_json(id: u32) -> Value {
        json!({
            "id": id,
            "start_ms": u64::from(id.saturating_sub(1)) * 500,
            "end_ms": u64::from(id) * 500,
            "image": format!("frames/frame-{id}.jpg"),
        })
    }

    fn write_manifest(dir: &Path, frames: Vec<Value>, regions: Option<Vec<Value>>) {
        write_manifest_with_style_rule(dir, frames, regions, None);
    }

    fn write_manifest_with_style_rule(
        dir: &Path,
        frames: Vec<Value>,
        regions: Option<Vec<Value>>,
        effective_style_rule: Option<&str>,
    ) {
        fs::create_dir_all(dir).expect("创建任务目录失败");
        let mut value = json!({
            "schema_version": 1,
            "tool_version": "mcp-test",
            "video": {
                "path": "video.mp4",
                "width": 1280,
                "height": 720,
                "duration_ms": 60000,
                "fps": 30.0
            },
            "roi": {"x": 0.0, "y": 0.8, "w": 1.0, "h": 0.2},
            "mode": "auto",
            "fps": 2.0,
            "dedup_mode": "iou",
            "stitch_width": 1024,
            "batch_size": 4,
            "frames": frames
        });
        if let Some(regions) = regions {
            value["regions"] = Value::Array(regions);
        }
        if let Some(effective_style_rule) = effective_style_rule {
            value["effective_style_rule"] = Value::String(effective_style_rule.to_string());
        }
        write_text(
            &dir.join("manifest.json"),
            &serde_json::to_string(&value).expect("序列化 manifest 失败"),
        );
    }

    fn result_line(batch_index: u32, first_id: u32, last_id: u32, items: Vec<Value>) -> String {
        json!({
            "batch_index": batch_index,
            "first_id": first_id,
            "last_id": last_id,
            "mode": "auto",
            "attempts": 1,
            "items": items
        })
        .to_string()
    }

    fn pre_ocr_record_json(frame_id: u32, verdict: &str, reason: &str) -> Value {
        json!({
            "frame_id": frame_id,
            "start_ms": u64::from(frame_id) * 500,
            "end_ms": u64::from(frame_id) * 500 + 400,
            "region_scope": "anchor",
            "mode": "observe",
            "audio_evidence": "silent",
            "visual_evidence": if verdict == "pass" { "strong" } else { "confident_negative" },
            "verdict": verdict,
            "reason": reason,
            "audio_observation": {
                "evidence": "silent",
                "max_prob": 0.05,
                "max_rms_db": -60,
                "hits_speech_segment": false,
                "window_start_ms": 0,
                "window_end_ms": 400
            },
            "visual_observation": null
        })
    }

    fn dedup_record_json(frame_index: u32, action: &str) -> Value {
        json!({
            "frame_index": frame_index,
            "score": 0.9,
            "threshold": 0.8,
            "action": action
        })
    }

    #[cfg(unix)]
    fn create_symlink(src: &Path, dst: &Path) -> bool {
        std::os::unix::fs::symlink(src, dst).is_ok()
    }

    #[cfg(not(unix))]
    fn create_symlink(_src: &Path, _dst: &Path) -> bool {
        false
    }

    #[tokio::test]
    async fn tools_list_exposes_readonly_diagnostics_in_both_access_modes() {
        let (_root, env) =
            start_test_server("tools-list", Settings::default(), McpAccessMode::ReadOnly).await;

        let registry = build_default_tool_registry();
        let expected_readonly_names = [
            "get_app_status",
            "get_pre_ocr_diagnostics",
            "get_task_detail",
            "list_tasks",
            "query_logs",
            "read_task_results",
            "extract_frame_preview",
            "probe_video",
            "load_subtitle_file",
            "spellcheck_subtitles",
        ];
        let expected_control_names = [
            "start_task",
            "control_task",
            "save_subtitle_file",
            "export_text_subtitle",
            "auto_detect_roi",
            "preview_ocr_frame",
        ];
        assert_eq!(
            registry.len(),
            expected_readonly_names.len() + expected_control_names.len()
        );
        for name in expected_readonly_names {
            assert_eq!(
                registry.required_access(name),
                Some(McpAccessMode::ReadOnly),
                "工具 {name} 必须以只读权限注册"
            );
        }
        for name in expected_control_names {
            assert_eq!(
                registry.required_access(name),
                Some(McpAccessMode::ReadWrite),
                "工具 {name} 必须以读写权限注册"
            );
        }

        let tools = env.list_tools().await;
        assert_eq!(
            tools.len(),
            expected_readonly_names.len() + expected_control_names.len()
        );
        let by_name: BTreeMap<&str, &Value> = tools
            .iter()
            .filter_map(|tool| Some((tool["name"].as_str()?, tool)))
            .collect();
        for name in expected_readonly_names {
            let tool = by_name
                .get(name)
                .unwrap_or_else(|| panic!("tools/list 缺少工具 {name}"));
            assert_eq!(
                tool["annotations"],
                json!({"readOnlyHint": true, "destructiveHint": false}),
                "工具 {name} annotations 不符合只读约束"
            );
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(
                !tool["description"].as_str().unwrap_or_default().is_empty(),
                "工具 {name} 缺少描述"
            );
        }
        for name in expected_control_names {
            let tool = by_name
                .get(name)
                .unwrap_or_else(|| panic!("tools/list 缺少工具 {name}"));
            let expected_destructive = name != "start_task";
            assert_eq!(
                tool["annotations"],
                json!({
                    "readOnlyHint": false,
                    "destructiveHint": expected_destructive,
                }),
                "工具 {name} annotations 不符合读写控制约束"
            );
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(
                !tool["description"].as_str().unwrap_or_default().is_empty(),
                "工具 {name} 缺少描述"
            );
        }
        assert_eq!(
            by_name["start_task"]["inputSchema"]["required"],
            json!(["videos"])
        );
        assert_eq!(
            by_name["control_task"]["inputSchema"]["required"],
            json!(["task_id", "action"])
        );
        assert_eq!(
            by_name["control_task"]["inputSchema"]["properties"]["action"]["enum"],
            json!(["pause", "resume", "cancel"])
        );
        assert_eq!(
            by_name["save_subtitle_file"]["inputSchema"]["required"],
            json!(["path", "content"])
        );
        assert_eq!(
            by_name["export_text_subtitle"]["inputSchema"]["required"],
            json!(["video_path", "stream_index", "output_path"])
        );
        assert!(by_name["get_task_detail"]["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("task_id")));
        assert!(
            by_name["get_pre_ocr_diagnostics"]["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .contains(&json!("task_id"))
        );
        assert_eq!(
            by_name["query_logs"]["inputSchema"]["properties"]["source"]["enum"],
            json!(["memory", "file", "both"])
        );
        assert_eq!(
            by_name["list_tasks"]["inputSchema"]["properties"]["include_disk"]["type"],
            "boolean"
        );

        // ReadOnly 模式可调用只读工具。
        let read_only_status = env.call_tool_ok("get_app_status", json!({})).await;
        assert_eq!(read_only_status["mcp"]["access_mode"], "read_only");

        // 热切到 ReadWrite 后仍可调用只读工具。
        env.set_access_mode(McpAccessMode::ReadWrite);
        let read_write_status = env.call_tool_ok("get_app_status", json!({})).await;
        assert_eq!(read_write_status["mcp"]["access_mode"], "read_write");
        assert_eq!(read_write_status["app_version"], env!("CARGO_PKG_VERSION"));

        env.shutdown().await;
    }

    #[tokio::test]
    async fn get_app_status_redacts_secrets_and_summarizes_state() {
        let base_key = "sk-base-secret-1234567890";
        let profile_key = "sk-profile-secret-9876543210";
        let settings = Settings {
            api: ApiSettings {
                base_url: "https://base.example/v1".into(),
                api_key: base_key.into(),
                model: "base-model".into(),
                ..ApiSettings::default()
            },
            profiles: vec![ProviderProfileDto {
                id: "p1".into(),
                name: "Provider One".into(),
                api: ApiSettings {
                    base_url: "https://api.example/v1".into(),
                    api_key: profile_key.into(),
                    model: "profile-model".into(),
                    ..ApiSettings::default()
                },
                input_cost_per_million: None,
                output_cost_per_million: None,
                currency: "CNY".into(),
            }],
            active_ocr_profile_id: Some("p1".into()),
            output_policy: OutputPolicy::TaskDir,
            auto_clean_frames: true,
            run: RunSettings {
                pre_ocr_filter: PreOcrFilterConfig {
                    mode: PreOcrFilterMode::Enforce,
                    ..PreOcrFilterConfig::default()
                },
                vad: VadConfig {
                    enabled: false,
                    ..VadConfig::default()
                },
                ..RunSettings::default()
            },
            ..Settings::default()
        };

        let (_root, env) = start_test_server("app-status", settings, McpAccessMode::ReadOnly).await;
        let state = env.state();
        let tasks_root = state.tasks_root();
        for (id, status, name) in [
            ("task-a", TaskStatus::Paused, "demo-a.mp4"),
            ("task-b", TaskStatus::Done, "demo-b.mp4"),
        ] {
            let dir = tasks_root.join(id);
            fs::create_dir_all(&dir).expect("创建任务目录失败");
            state.insert_task(
                make_task(id, &dir, status, name),
                Arc::new(AtomicBool::new(false)),
            );
        }
        state.set_auto_advance(false);

        let result = env.call_tool_ok("get_app_status", json!({})).await;
        assert_eq!(result["app_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(result["os"], std::env::consts::OS);
        assert_eq!(result["arch"], std::env::consts::ARCH);
        assert_eq!(
            result["tasks_root"],
            state.tasks_root().display().to_string()
        );
        assert_eq!(result["log_dir"], state.log_dir().display().to_string());
        assert!(result["ffmpeg_available"].is_boolean());
        assert!(
            result["ffmpeg_version"].is_string() || result["ffmpeg_version"].is_null(),
            "ffmpeg_version 必须是字符串或 null"
        );

        let summary = &result["settings_summary"];
        assert_eq!(summary["api_base_url"], "https://api.example/v1");
        assert_eq!(summary["model"], "profile-model");
        assert_eq!(summary["api_key_masked"], masked_key(profile_key));
        assert_eq!(summary["has_api_key"], true);
        assert_eq!(summary["profile_count"], 1);
        assert_eq!(summary["active_profile_id"], "p1");
        assert_eq!(summary["pre_ocr_filter_mode"], "enforce");
        assert_eq!(summary["vad_enabled"], false);
        assert_eq!(summary["output_policy"], "task_dir");
        assert_eq!(summary["auto_clean_frames"], true);
        assert!(summary.get("api_key").is_none());
        assert!(summary.get("profiles").is_none());

        assert_eq!(result["queue"]["active_task_id"], Value::Null);
        assert_eq!(result["queue"]["auto_advance"], false);
        assert_eq!(result["queue"]["total_tasks"], 2);
        assert_eq!(result["queue"]["counts_by_status"]["paused"], 1);
        assert_eq!(result["queue"]["counts_by_status"]["done"], 1);
        let stats = state.log_pipeline.stats();
        assert_eq!(result["logging"]["dropped_count"], stats.dropped_count);
        assert_eq!(
            result["logging"]["write_error_count"],
            stats.write_error_count
        );
        assert_eq!(result["mcp"]["access_mode"], "read_only");

        let text = result.to_string();
        for secret in [base_key, profile_key, TEST_TOKEN] {
            assert!(!text.contains(secret), "响应泄露明文密钥：{secret}");
        }
        assert!(text.contains(&masked_key(profile_key)));
        assert!(result.get("settings").is_none());

        env.shutdown().await;
    }

    #[tokio::test]
    async fn query_logs_and_diagnostics_handle_corruption_redaction_and_aggregation() {
        let base_key = "sk-log-secret-1234567890";
        let settings = Settings {
            api: ApiSettings {
                base_url: "https://log.example/v1".into(),
                api_key: base_key.into(),
                model: "log-model".into(),
                ..ApiSettings::default()
            },
            ..Settings::default()
        };
        let (_root, env) = start_test_server("logs-diag", settings, McpAccessMode::ReadOnly).await;
        let state = env.state();

        // ---- query_logs: 内存 + 文件去重/过滤/分页/脱敏 ----
        let log_dir = state.log_dir();
        let file_records = [
            PersistedLogRecord {
                id: 10,
                ts_ms: 1000,
                level: "info".into(),
                target: "ocr_desktop".into(),
                source: "app".into(),
                task_id: Some("t1".into()),
                message: format!("file secret {base_key} apple"),
            },
            PersistedLogRecord {
                id: 11,
                ts_ms: 1100,
                level: "warn".into(),
                target: "ocr_desktop".into(),
                source: "tracing".into(),
                task_id: Some("t2".into()),
                message: "file warn banana".into(),
            },
            PersistedLogRecord {
                id: 12,
                ts_ms: 1200,
                level: "error".into(),
                target: "ocr_desktop".into(),
                source: "app".into(),
                task_id: None,
                message: "file error cherry".into(),
            },
        ];
        let file_content = format!(
            "{}\n",
            file_records
                .iter()
                .map(|record| serde_json::to_string(record).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
        );
        write_text(&log_dir.join("app.jsonl"), &file_content);

        state.push_log(LogPayload {
            id: 2,
            ts: 200,
            level: "info".into(),
            task_id: Some("t1".into()),
            stage: Some("ocr".into()),
            text: format!("memory secret {base_key} apple"),
            source: "app".into(),
        });
        state.push_log(LogPayload {
            id: 10,
            ts: 1000,
            level: "info".into(),
            task_id: Some("t1".into()),
            stage: Some("stage-dup".into()),
            text: "memory duplicate banana".into(),
            source: "app".into(),
        });
        state.push_log(LogPayload {
            id: 13,
            ts: 1300,
            level: "warn".into(),
            task_id: Some("t2".into()),
            stage: None,
            text: "memory warn banana".into(),
            source: "app".into(),
        });

        let all = env.call_tool_ok("query_logs", json!({})).await;
        let items = all["items"].as_array().expect("items 必须是数组");
        let ids: Vec<u64> = items
            .iter()
            .map(|item| item["id"].as_u64().expect("id 必须是整数"))
            .collect();
        assert_eq!(ids, vec![2, 10, 11, 12, 13]);
        assert_eq!(all["total_returned"], 5);
        assert_eq!(all["has_more"], false);
        assert!(all.get("dropped_count").is_some());
        assert!(all.get("write_error_count").is_some());

        let item2 = &items[0];
        assert_eq!(item2["source"], "app");
        assert_eq!(item2["task_id"], "t1");
        assert_eq!(item2["stage"], "ocr");
        let item2_text = item2["text"].as_str().unwrap();
        assert!(item2_text.contains("[REDACTED]"));
        assert!(!item2_text.contains(base_key));
        assert!(item2_text.contains("memory secret"));

        let id10 = items.iter().find(|item| item["id"] == 10).unwrap();
        assert_eq!(id10["text"], "memory duplicate banana");
        assert_eq!(id10["stage"], "stage-dup");

        let file_only = env
            .call_tool_ok("query_logs", json!({"source": "file"}))
            .await;
        let file_ids: Vec<u64> = file_only["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_u64().unwrap())
            .collect();
        assert_eq!(file_ids, vec![10, 11, 12]);
        let file10 = &file_only["items"][0];
        let file10_text = file10["text"].as_str().unwrap();
        assert!(file10_text.contains("[REDACTED]"));
        assert!(!file10_text.contains(base_key));
        assert!(file10_text.contains("file secret"));

        let memory_only = env
            .call_tool_ok("query_logs", json!({"source": "memory"}))
            .await;
        let memory_ids: Vec<u64> = memory_only["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_u64().unwrap())
            .collect();
        assert_eq!(memory_ids, vec![2, 10, 13]);

        let warn = env
            .call_tool_ok("query_logs", json!({"level": "warn"}))
            .await;
        let warn_ids: Vec<u64> = warn["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_u64().unwrap())
            .collect();
        assert_eq!(warn_ids, vec![11, 13]);

        let t1 = env
            .call_tool_ok("query_logs", json!({"task_id": "t1"}))
            .await;
        let t1_ids: Vec<u64> = t1["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_u64().unwrap())
            .collect();
        assert_eq!(t1_ids, vec![2, 10]);

        let keyword = env
            .call_tool_ok("query_logs", json!({"keyword": "BANANA"}))
            .await;
        let keyword_ids: Vec<u64> = keyword["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_u64().unwrap())
            .collect();
        assert_eq!(keyword_ids, vec![10, 11, 13]);

        let cursor = env
            .call_tool_ok("query_logs", json!({"since_id": 10, "limit": 2}))
            .await;
        let cursor_ids: Vec<u64> = cursor["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_u64().unwrap())
            .collect();
        assert_eq!(cursor_ids, vec![11, 12]);
        assert_eq!(cursor["total_returned"], 2);
        assert_eq!(cursor["has_more"], true);

        let cursor_all = env
            .call_tool_ok("query_logs", json!({"since_id": 10, "limit": 10}))
            .await;
        assert_eq!(
            cursor_all["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![11, 12, 13]
        );
        assert_eq!(cursor_all["has_more"], false);

        let latest = env.call_tool_ok("query_logs", json!({"limit": 2})).await;
        assert_eq!(
            latest["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            vec![12, 13]
        );
        assert_eq!(latest["has_more"], true);

        let zero = env.call_tool_ok("query_logs", json!({"limit": 0})).await;
        assert!(zero["items"].as_array().unwrap().is_empty());
        assert_eq!(zero["total_returned"], 0);

        let bad_source = env
            .call_tool_rpc_error("query_logs", json!({"source": "bad"}))
            .await;
        assert_eq!(bad_source["code"], -32602);
        let bad_limit = env
            .call_tool_rpc_error("query_logs", json!({"limit": -1}))
            .await;
        assert_eq!(bad_limit["code"], -32602);

        // ---- get_pre_ocr_diagnostics: JSONL 容错/聚合/过滤/分页 ----
        let tasks_root = state.tasks_root();
        let diag_dir = tasks_root.join("diag-task");
        let pre_lines = vec![
            pre_ocr_record_json(1, "pass", "audio_speech").to_string(),
            pre_ocr_record_json(2, "would_filter", "silent_confident_negative").to_string(),
            pre_ocr_record_json(3, "would_filter", "silent_confident_negative").to_string(),
            pre_ocr_record_json(4, "filter", "silent_confident_negative").to_string(),
            "{broken".to_string(),
            "{\"frame_id\":5".to_string(),
        ];
        write_lines(&diag_dir.join("pre_ocr_decisions.jsonl"), &pre_lines);
        let dedup_lines = vec![
            dedup_record_json(1, "keep").to_string(),
            dedup_record_json(2, "drop").to_string(),
            dedup_record_json(3, "drop").to_string(),
            "{broken-dedup".to_string(),
        ];
        write_lines(&diag_dir.join("dedup_decisions.jsonl"), &dedup_lines);
        write_text(
            &diag_dir.join("vad_segments.json"),
            &json!({
                "fingerprint": "fp-1",
                "segments": [
                    {"start_ms": 0, "end_ms": 1000},
                    {"start_ms": 2000, "end_ms": 2600}
                ]
            })
            .to_string(),
        );
        write_text(
            &diag_dir.join("secondary/vad_segments.json"),
            &json!([{"start_ms": 100, "end_ms": 300}]).to_string(),
        );
        write_text(
            &diag_dir.join("region_4/vad_segments.json"),
            "{not-valid-vad",
        );

        let pre = env
            .call_tool_ok("get_pre_ocr_diagnostics", json!({"task_id": "diag-task"}))
            .await;
        assert_eq!(pre["exists"], true);
        assert_eq!(pre["kind"], "pre_ocr");
        assert_eq!(pre["region_index"], 0);
        assert_eq!(pre["corrupted_lines"], 2);
        assert_eq!(pre["total"], 4);
        assert_eq!(pre["matched"], 4);
        assert_eq!(pre["returned"], 4);
        assert_eq!(pre["has_more"], false);
        assert_eq!(pre["summary"]["total"], 4);
        assert_eq!(
            pre["summary"]["by_verdict"],
            json!({"pass": 1, "would_filter": 2, "filter": 1})
        );
        assert_eq!(
            pre["summary"]["by_reason"],
            json!({"audio_speech": 1, "silent_confident_negative": 3})
        );
        assert_eq!(pre["summary"]["by_action"], json!({}));
        assert_eq!(pre["items"].as_array().unwrap().len(), 4);
        assert_eq!(pre["items"][0]["frame_id"], 1);
        assert_eq!(pre["items"][0]["verdict"], "pass");

        let pre_filtered = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({
                    "task_id": "diag-task",
                    "verdict": "would_filter",
                    "frame_id_min": 2,
                    "frame_id_max": 3,
                    "limit": 1
                }),
            )
            .await;
        assert_eq!(pre_filtered["total"], 4);
        assert_eq!(pre_filtered["matched"], 2);
        assert_eq!(pre_filtered["returned"], 1);
        assert_eq!(pre_filtered["has_more"], true);
        assert_eq!(pre_filtered["items"][0]["frame_id"], 2);

        let pre_filtered_page2 = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({
                    "task_id": "diag-task",
                    "verdict": "would_filter",
                    "frame_id_min": 2,
                    "frame_id_max": 3,
                    "offset": 1,
                    "limit": 1
                }),
            )
            .await;
        assert_eq!(pre_filtered_page2["matched"], 2);
        assert_eq!(pre_filtered_page2["returned"], 1);
        assert_eq!(pre_filtered_page2["has_more"], false);
        assert_eq!(pre_filtered_page2["items"][0]["frame_id"], 3);

        let dedup = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({"task_id": "diag-task", "kind": "dedup"}),
            )
            .await;
        assert_eq!(dedup["corrupted_lines"], 1);
        assert_eq!(dedup["total"], 3);
        assert_eq!(dedup["summary"]["by_action"], json!({"keep": 1, "drop": 2}));
        assert_eq!(dedup["summary"]["by_verdict"], json!({}));
        assert_eq!(dedup["summary"]["by_reason"], json!({}));

        let dedup_filtered = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({
                    "task_id": "diag-task",
                    "kind": "dedup",
                    "verdict": "drop",
                    "frame_id_min": 2,
                    "frame_id_max": 2
                }),
            )
            .await;
        assert_eq!(dedup_filtered["matched"], 1);
        assert_eq!(dedup_filtered["items"][0]["frame_index"], 2);
        assert_eq!(dedup_filtered["items"][0]["action"], "drop");

        let vad = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({"task_id": "diag-task", "kind": "vad"}),
            )
            .await;
        assert_eq!(vad["exists"], true);
        assert_eq!(vad["corrupted_lines"], 0);
        assert_eq!(vad["total"], 2);
        assert_eq!(vad["fingerprint"], "fp-1");
        assert_eq!(vad["summary"]["total"], 2);
        assert_eq!(vad["summary"]["total_duration_ms"], 1600);
        assert_eq!(vad["summary"]["by_verdict"], json!({}));
        assert_eq!(vad["summary"]["by_action"], json!({}));
        assert_eq!(vad["summary"]["by_reason"], json!({}));
        assert_eq!(vad["items"][0]["duration_ms"], 1000);
        assert_eq!(vad["items"][1]["duration_ms"], 600);

        let vad_page = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({
                    "task_id": "diag-task",
                    "kind": "vad",
                    "offset": 1,
                    "limit": 1
                }),
            )
            .await;
        assert_eq!(vad_page["returned"], 1);
        assert_eq!(vad_page["has_more"], false);
        assert_eq!(vad_page["items"][0]["index"], 1);
        assert_eq!(vad_page["items"][0]["start_ms"], 2000);

        let vad_secondary = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({
                    "task_id": "diag-task",
                    "kind": "vad",
                    "region_index": 1
                }),
            )
            .await;
        assert_eq!(vad_secondary["exists"], true);
        assert_eq!(vad_secondary["total"], 1);
        assert_eq!(vad_secondary["fingerprint"], Value::Null);
        assert_eq!(vad_secondary["items"][0]["start_ms"], 100);
        assert_eq!(vad_secondary["items"][0]["duration_ms"], 200);

        let vad_corrupted = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({
                    "task_id": "diag-task",
                    "kind": "vad",
                    "region_index": 3
                }),
            )
            .await;
        assert_eq!(vad_corrupted["exists"], true);
        assert_eq!(vad_corrupted["corrupted_lines"], 1);
        assert_eq!(vad_corrupted["total"], 0);
        assert!(vad_corrupted["items"].as_array().unwrap().is_empty());

        let missing_region = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({
                    "task_id": "diag-task",
                    "kind": "pre_ocr",
                    "region_index": 2
                }),
            )
            .await;
        assert_eq!(missing_region["exists"], false);
        assert_eq!(missing_region["total"], 0);
        assert_eq!(missing_region["summary"]["total"], 0);
        assert_eq!(missing_region["summary"]["by_verdict"], json!({}));
        assert!(missing_region["items"].as_array().unwrap().is_empty());

        for args in [
            json!({"task_id": "diag-task", "kind": "bogus"}),
            json!({"task_id": "diag-task", "frame_id_min": 5, "frame_id_max": 1}),
            json!({"task_id": "diag-task", "offset": -1}),
        ] {
            let error = env
                .call_tool_rpc_error("get_pre_ocr_diagnostics", args)
                .await;
            assert_eq!(error["code"], -32602);
        }

        // 路径越权：任务 ID 穿越与产物符号链接逃逸均被拦截。
        let traversal = env
            .call_tool_error_result("get_pre_ocr_diagnostics", json!({"task_id": "../outside"}))
            .await;
        assert!(traversal.contains("路径安全"), "意外错误：{traversal}");

        let outside_file = tasks_root
            .parent()
            .expect("tasks_root 应有父目录")
            .join("outside-pre-ocr.jsonl");
        write_lines(
            &outside_file,
            &[pre_ocr_record_json(99, "pass", "audio_speech").to_string()],
        );
        let symlink_dir = tasks_root.join("diag-symlink");
        fs::create_dir_all(&symlink_dir).expect("创建符号链接测试任务目录失败");
        if create_symlink(&outside_file, &symlink_dir.join("pre_ocr_decisions.jsonl")) {
            let blocked = env
                .call_tool_error_result(
                    "get_pre_ocr_diagnostics",
                    json!({"task_id": "diag-symlink"}),
                )
                .await;
            assert!(blocked.contains("路径安全"), "意外错误：{blocked}");
            assert!(!blocked.contains("\"frame_id\":99"));
        }

        env.shutdown().await;
    }

    #[tokio::test]
    async fn list_tasks_and_task_detail_merge_paginate_and_block_path_escape() {
        let detail_key = "sk-detail-secret-1234567890";
        let settings = Settings {
            api: ApiSettings {
                base_url: "https://detail.example/v1".into(),
                api_key: detail_key.into(),
                model: "detail-model".into(),
                ..ApiSettings::default()
            },
            ..Settings::default()
        };
        let (root, env) = start_test_server("task-detail", settings, McpAccessMode::ReadOnly).await;
        let state = env.state();
        let tasks_root = state.tasks_root();

        // 内存任务目录及其多区域产物。
        let mem_dir = tasks_root.join("m-detail");
        fs::create_dir_all(&mem_dir).expect("创建内存任务目录失败");
        write_text(&mem_dir.join(COMPLETED_MARKER), "");
        write_text(
            &mem_dir.join("output.srt"),
            "1\n00:00:00,000 --> 00:00:01,000\nhello\n",
        );
        let mem_regions = vec![
            json!({
                "slot": 1,
                "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
                "style_rule": "忽略连笔花体\n第二行"
            }),
            json!({
                "slot": 2,
                "roi": {"x": 0.1, "y": 0.1, "w": 0.8, "h": 0.08}
            }),
        ];
        write_manifest_with_style_rule(
            &mem_dir,
            vec![],
            Some(mem_regions),
            Some("忽略连笔花体\n第二行"),
        );
        let mut run_value =
            serde_json::to_value(RunSettings::default()).expect("序列化 RunSettings 失败");
        run_value["batch_size"] = json!(4);
        run_value["api_key"] = json!("should-not-leak-run-settings");
        run_value["mcp_token"] = json!("should-not-leak-run-settings-token");
        write_text(
            &mem_dir.join("task_run_settings.json"),
            &run_value.to_string(),
        );
        let root_results = vec![
            result_line(
                0,
                1,
                2,
                vec![
                    json!({"id": 1, "zh": "你好", "en": "hi"}),
                    json!({"id": 2, "zh": "[OCR_FAILED]", "en": ""}),
                ],
            ),
            result_line(
                1,
                3,
                4,
                vec![
                    json!({"id": 3, "zh": "再见", "en": "bye"}),
                    json!({"id": 4, "zh": "谢谢", "en": "thanks"}),
                ],
            ),
            "{broken-results".to_string(),
        ];
        write_lines(&mem_dir.join("results.jsonl"), &root_results);

        let secondary_dir = mem_dir.join("secondary");
        fs::create_dir_all(&secondary_dir).expect("创建 secondary 目录失败");
        let frames60: Vec<Value> = (1..=60).map(frame_json).collect();
        write_manifest(&secondary_dir, frames60, None);

        let region3_dir = mem_dir.join("region_3");
        fs::create_dir_all(&region3_dir).expect("创建 region_3 目录失败");
        let failed_items: Vec<Value> = (1..=105)
            .map(|id| json!({"id": id, "zh": "[OCR_FAILED]", "en": ""}))
            .collect();
        write_lines(
            &region3_dir.join("results.jsonl"),
            &[result_line(0, 1, 105, failed_items)],
        );

        let region7_dir = mem_dir.join("region_7");
        fs::create_dir_all(&region7_dir).expect("创建 region_7 目录失败");
        write_manifest(&region7_dir, vec![], None);

        // 磁盘任务目录：完成/取消/仅 manifest/空目录/正在移除/符号链接。
        let d_done = tasks_root.join("d-done");
        fs::create_dir_all(&d_done).expect("创建 d-done 失败");
        write_text(&d_done.join(COMPLETED_MARKER), "");
        let c_cancelled = tasks_root.join("c-cancelled");
        fs::create_dir_all(&c_cancelled).expect("创建 c-cancelled 失败");
        write_text(&c_cancelled.join(CANCELLED_MARKER), "");
        let b_paused = tasks_root.join("b-paused");
        fs::create_dir_all(&b_paused).expect("创建 b-paused 失败");
        write_manifest(
            &b_paused,
            vec![],
            Some(vec![json!({
                "slot": 1,
                "roi": {"x": 0.0, "y": 0.8, "w": 1.0, "h": 0.2}
            })]),
        );
        let _a_empty = tasks_root.join("a-empty");
        fs::create_dir_all(&_a_empty).expect("创建 a-empty 失败");
        let z_removing = tasks_root.join("z-removing");
        fs::create_dir_all(&z_removing).expect("创建 z-removing 失败");
        write_text(&z_removing.join(COMPLETED_MARKER), "");
        state.insert_task(
            make_task("z-task", &z_removing, TaskStatus::Paused, "z.mp4"),
            Arc::new(AtomicBool::new(false)),
        );
        let _ticket = state.begin_remove_task("z-task").expect("登记移除任务失败");
        let _removed_task = state
            .finalize_remove_task("z-task")
            .expect("完成移除登记失败");
        let removing_guard = state.removing_dir_guard(&z_removing);

        let outside_dir = root.path().join("outside-task-dir");
        fs::create_dir_all(&outside_dir).expect("创建外部目录失败");
        write_manifest(&outside_dir, vec![], None);
        let y_link = tasks_root.join("y-link");
        let symlink_dir_created = create_symlink(&outside_dir, &y_link);

        let mut mem_task = make_task("mem-1", &mem_dir, TaskStatus::Done, "demo.mp4");
        mem_task.cancelling = true;
        mem_task.error = Some(IpcError::new(
            "api",
            format!("failed with key {detail_key}"),
        ));
        state.insert_task(mem_task, Arc::new(AtomicBool::new(false)));

        // ---- list_tasks 合并、去重、排序、分页 ----
        let list = env.call_tool_ok("list_tasks", json!({})).await;
        let items = list["items"].as_array().expect("items 必须是数组");
        let names: Vec<&str> = items
            .iter()
            .map(|item| item["dir_name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["m-detail", "d-done", "c-cancelled", "b-paused"]);
        assert_eq!(list["total"], 4);
        assert_eq!(list["offset"], 0);
        assert_eq!(list["limit"], 50);
        assert_eq!(list["has_more"], false);

        let mem_item = &items[0];
        assert_eq!(mem_item["task_id"], "mem-1");
        assert_eq!(mem_item["source"], "memory");
        assert_eq!(mem_item["status"], "done");
        assert_eq!(mem_item["cancelling"], true);
        assert_eq!(mem_item["video_name"], "demo.mp4");
        assert!(mem_item["output_path"]
            .as_str()
            .unwrap_or_default()
            .ends_with("output.srt"));
        let mem_error = mem_item["error"].as_str().expect("内存任务错误应为字符串");
        assert!(mem_error.contains("[REDACTED]"));
        assert!(!mem_error.contains(detail_key));
        assert_eq!(mem_item["has_completed_marker"], true);
        assert_eq!(mem_item["has_cancelled_marker"], false);

        let d_item = &items[1];
        assert_eq!(d_item["task_id"], "d-done");
        assert_eq!(d_item["source"], "disk");
        assert_eq!(d_item["status"], "done");
        assert_eq!(d_item["video_name"], Value::Null);
        assert_eq!(d_item["has_completed_marker"], true);
        assert_eq!(d_item["has_cancelled_marker"], false);

        let c_item = &items[2];
        assert_eq!(c_item["status"], "cancelled");
        assert_eq!(c_item["has_cancelled_marker"], true);
        assert_eq!(c_item["has_completed_marker"], false);

        let b_item = &items[3];
        assert_eq!(b_item["status"], "paused");
        assert_eq!(b_item["has_completed_marker"], false);
        assert_eq!(b_item["has_cancelled_marker"], false);

        let memory_only = env
            .call_tool_ok("list_tasks", json!({"include_disk": false}))
            .await;
        assert_eq!(memory_only["total"], 1);
        assert_eq!(memory_only["items"][0]["dir_name"], "m-detail");
        assert_eq!(memory_only["items"][0]["source"], "memory");

        let page = env
            .call_tool_ok("list_tasks", json!({"offset": 1, "limit": 2}))
            .await;
        assert_eq!(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["dir_name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["d-done", "c-cancelled"]
        );
        assert_eq!(page["total"], 4);
        assert_eq!(page["offset"], 1);
        assert_eq!(page["limit"], 2);
        assert_eq!(page["has_more"], true);

        let last_page = env
            .call_tool_ok("list_tasks", json!({"offset": 3, "limit": 2}))
            .await;
        assert_eq!(
            last_page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["dir_name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["b-paused"]
        );
        assert_eq!(last_page["has_more"], false);

        let clamped = env.call_tool_ok("list_tasks", json!({"limit": 999})).await;
        assert_eq!(clamped["limit"], 100);
        assert_eq!(
            state.tasks_snapshot().len(),
            1,
            "list_tasks 不得修改内存任务表"
        );

        drop(removing_guard);

        // ---- get_task_detail：run_settings 白名单 + 多区域 manifest/results ----
        let detail = env
            .call_tool_ok("get_task_detail", json!({"task_id": "mem-1"}))
            .await;
        assert_eq!(detail["task_id"], "mem-1");
        assert_eq!(detail["dir_name"], "m-detail");
        assert_eq!(detail["source"], "memory");
        assert_eq!(detail["status"], "done");
        assert_eq!(detail["cancelling"], true);
        assert_eq!(detail["video_name"], "demo.mp4");
        assert_eq!(detail["has_completed_marker"], true);
        assert_eq!(detail["has_cancelled_marker"], false);
        assert_eq!(
            detail["task_dir"],
            fs::canonicalize(&mem_dir).unwrap().display().to_string()
        );
        let detail_error = detail["error"].as_str().expect("error 应为字符串");
        assert!(detail_error.contains("[REDACTED]"));
        assert!(!detail_error.contains(detail_key));

        let run_settings = &detail["run_settings"];
        assert_eq!(run_settings["batch_size"], 4);
        assert_eq!(run_settings["vad"]["enabled"], true);
        assert_eq!(run_settings["pre_ocr_filter"]["mode"], "observe");
        assert_eq!(run_settings["pre_ocr_filter"]["box_visual_gate"], "off");
        assert!(run_settings.get("api_key").is_none());
        assert!(run_settings.get("mcp_token").is_none());
        let detail_text = detail.to_string();
        assert!(!detail_text.contains("should-not-leak-run-settings"));
        assert!(!detail_text.contains("should-not-leak-run-settings-token"));

        let regions = detail["regions"].as_array().expect("regions 必须是数组");
        assert_eq!(regions.len(), 3);
        let region_indices: Vec<u64> = regions
            .iter()
            .map(|region| region["region_index"].as_u64().unwrap())
            .collect();
        assert_eq!(region_indices, vec![0, 1, 2]);
        let region_names: Vec<&str> = regions
            .iter()
            .map(|region| region["region_name"].as_str().unwrap())
            .collect();
        assert_eq!(region_names, vec!["root", "secondary", "region_3"]);
        assert!(regions
            .iter()
            .all(|region| region["region_name"] != "region_7"));

        let root_region = &regions[0];
        assert_eq!(root_region["exists"], true);
        assert_eq!(root_region["has_manifest"], true);
        assert_eq!(root_region["manifest"]["frame_count"], 0);
        assert!(root_region["manifest"].get("frames").is_none());
        assert_eq!(root_region["manifest"]["resolution"]["width"], 1280);
        assert_eq!(root_region["manifest"]["resolution"]["height"], 720);
        assert_eq!(root_region["manifest"]["duration_ms"], 60000);
        assert_eq!(root_region["manifest"]["fps"], 2.0);
        assert_eq!(root_region["manifest"]["dedup_mode"], "iou");
        assert_eq!(
            root_region["manifest"]["regions"][0]["style_rule"],
            "忽略连笔花体\n第二行"
        );
        assert_eq!(
            root_region["manifest"]["regions"][1]["style_rule"],
            Value::Null
        );
        assert_eq!(
            root_region["manifest"]["effective_regions"][0]["style_rule"],
            "忽略连笔花体\n第二行"
        );
        assert_eq!(
            root_region["manifest"]["effective_regions"][1]["style_rule"],
            Value::Null
        );
        assert_eq!(
            root_region["manifest"]["effective_style_rule"],
            "忽略连笔花体\n第二行"
        );
        let root_results = &root_region["results"];
        assert_eq!(root_results["exists"], true);
        assert_eq!(root_results["total_batches"], 2);
        assert_eq!(root_results["valid_batches"], 0);
        assert_eq!(root_results["corrupted_lines"], 1);
        assert_eq!(root_results["total_items"], 4);
        assert_eq!(root_results["failed_batches"], 0);
        assert_eq!(root_results["failed_item_count"], 1);
        assert_eq!(root_results["failed_items"].as_array().unwrap().len(), 1);
        assert_eq!(root_results["failed_items"][0]["item_id"], 2);
        assert_eq!(root_results["failed_items_truncated"], false);

        let secondary_region = &regions[1];
        assert_eq!(secondary_region["exists"], true);
        assert_eq!(secondary_region["has_manifest"], true);
        assert_eq!(secondary_region["has_results"], false);
        assert_eq!(secondary_region["manifest"]["frame_count"], 60);
        assert!(secondary_region["manifest"].get("frames").is_none());

        let region3 = &regions[2];
        assert_eq!(region3["exists"], true);
        assert_eq!(region3["has_manifest"], false);
        assert_eq!(region3["manifest"], Value::Null);
        let region3_results = &region3["results"];
        assert_eq!(region3_results["total_batches"], 1);
        assert_eq!(region3_results["total_items"], 105);
        assert_eq!(region3_results["failed_item_count"], 105);
        assert_eq!(
            region3_results["failed_items"].as_array().unwrap().len(),
            100
        );
        assert_eq!(region3_results["failed_items_truncated"], true);

        // include_frames=true 时按帧分页且上限 50。
        let framed = env
            .call_tool_ok(
                "get_task_detail",
                json!({
                    "task_id": "mem-1",
                    "include_frames": true,
                    "frame_offset": 0,
                    "frame_limit": 999
                }),
            )
            .await;
        let reg = framed["regions"].as_array().unwrap();
        assert_eq!(reg[0]["manifest"]["frames"], json!([]));
        let frames = reg[1]["manifest"]["frames"]
            .as_array()
            .expect("include_frames=true 应返回 frames");
        assert_eq!(frames.len(), 50);
        assert_eq!(frames[0]["id"], 1);
        assert_eq!(frames[49]["id"], 50);
        assert_eq!(
            reg[1]["manifest"]["frames_pagination"],
            json!({
                "offset": 0,
                "limit": 50,
                "returned": 50,
                "total": 60,
                "has_more": true
            })
        );

        let framed_tail = env
            .call_tool_ok(
                "get_task_detail",
                json!({
                    "task_id": "mem-1",
                    "include_frames": true,
                    "frame_offset": 50,
                    "frame_limit": 50
                }),
            )
            .await;
        let tail_manifest = &framed_tail["regions"][1]["manifest"];
        let tail_frames = tail_manifest["frames"].as_array().unwrap();
        assert_eq!(tail_frames.len(), 10);
        assert_eq!(tail_frames[0]["id"], 51);
        assert_eq!(tail_frames[9]["id"], 60);
        assert_eq!(tail_manifest["frames_pagination"]["has_more"], false);

        // 纯磁盘任务详情：无产物时返回空区域与 null run_settings。
        let disk_detail = env
            .call_tool_ok("get_task_detail", json!({"task_id": "d-done"}))
            .await;
        assert_eq!(disk_detail["task_id"], "d-done");
        assert_eq!(disk_detail["source"], "disk");
        assert_eq!(disk_detail["status"], "done");
        assert_eq!(disk_detail["has_completed_marker"], true);
        assert_eq!(disk_detail["video_name"], Value::Null);
        assert_eq!(disk_detail["run_settings"], Value::Null);
        let disk_regions = disk_detail["regions"].as_array().unwrap();
        assert_eq!(disk_regions.len(), 1);
        assert_eq!(disk_regions[0]["region_name"], "root");
        assert_eq!(disk_regions[0]["exists"], false);
        assert_eq!(disk_regions[0]["manifest"], Value::Null);
        assert_eq!(disk_regions[0]["results"]["exists"], false);

        // 旧清单缺少 style_rule / effective_style_rule：兼容输出 null 且不报错。
        let legacy_detail = env
            .call_tool_ok("get_task_detail", json!({"task_id": "b-paused"}))
            .await;
        let legacy_manifest = &legacy_detail["regions"][0]["manifest"];
        let legacy_manifest_object = legacy_manifest
            .as_object()
            .expect("旧清单 manifest 必须是 JSON 对象");
        assert!(
            legacy_manifest_object.contains_key("effective_style_rule"),
            "旧清单兼容输出应显式包含 effective_style_rule 键：{legacy_manifest}"
        );
        assert_eq!(legacy_manifest["effective_style_rule"], Value::Null);
        let legacy_region = legacy_manifest["regions"][0]
            .as_object()
            .expect("旧清单 regions[0] 必须是 JSON 对象");
        assert!(
            legacy_region.contains_key("style_rule"),
            "旧清单兼容输出应显式包含 regions[].style_rule 键：{legacy_manifest}"
        );
        assert_eq!(legacy_manifest["regions"][0]["style_rule"], Value::Null);
        let legacy_effective_region = legacy_manifest["effective_regions"][0]
            .as_object()
            .expect("旧清单 effective_regions[0] 必须是 JSON 对象");
        assert!(
            legacy_effective_region.contains_key("style_rule"),
            "旧清单兼容输出应显式包含 effective_regions[].style_rule 键：{legacy_manifest}"
        );
        assert_eq!(
            legacy_manifest["effective_regions"][0]["style_rule"],
            Value::Null
        );

        // ---- 路径越权拦截 ----
        let missing = env
            .call_tool_error_result("get_task_detail", json!({"task_id": "missing-task"}))
            .await;
        assert!(missing.contains("不存在"), "意外错误：{missing}");

        let traversal = env
            .call_tool_error_result("get_task_detail", json!({"task_id": "../outside"}))
            .await;
        assert!(traversal.contains("路径安全"), "意外错误：{traversal}");

        if symlink_dir_created {
            let symlink_task = env
                .call_tool_error_result("get_task_detail", json!({"task_id": "y-link"}))
                .await;
            assert!(
                symlink_task.contains("路径安全"),
                "意外错误：{symlink_task}"
            );
        }

        let escaped_dir = root.path().join("escaped-task");
        fs::create_dir_all(&escaped_dir).expect("创建越权任务目录失败");
        write_manifest(&escaped_dir, vec![], None);
        state.insert_task(
            make_task("bad-mem", &escaped_dir, TaskStatus::Paused, "evil.mp4"),
            Arc::new(AtomicBool::new(false)),
        );
        let escaped = env
            .call_tool_error_result("get_task_detail", json!({"task_id": "bad-mem"}))
            .await;
        assert!(escaped.contains("路径安全"), "意外错误：{escaped}");
        assert!(!escaped.contains("mcp-test"));

        let outside_marker = "outside-secret-marker";
        let outside_manifest = root.path().join("outside-manifest.json");
        write_text(
            &outside_manifest,
            &json!({"schema_version": 1, "tool_version": outside_marker}).to_string(),
        );
        let sym_artifact_dir = tasks_root.join("sym-artifact-task");
        fs::create_dir_all(&sym_artifact_dir).expect("创建符号链接产物任务目录失败");
        if create_symlink(&outside_manifest, &sym_artifact_dir.join("manifest.json")) {
            let blocked = env
                .call_tool_error_result("get_task_detail", json!({"task_id": "sym-artifact-task"}))
                .await;
            assert!(blocked.contains("路径安全"), "意外错误：{blocked}");
            assert!(!blocked.contains(outside_marker));
        }

        env.shutdown().await;
    }

    #[tokio::test]
    async fn read_tools_redaction_and_safe_error_outlet() {
        let base_key = "sk-redaction-secret-1234567890";
        let url_user = "url-user-sentinel";
        let url_pass = "url-pass-sentinel";
        let url_query = "query-secret-sentinel";
        let url_fragment = "fragment-secret-sentinel";
        let failed_zh = "failed-zh-text-sentinel";
        let failed_en = "failed-en-text-sentinel";
        let settings = Settings {
            api: ApiSettings {
                base_url: format!(
                    "https://{url_user}:{url_pass}@api.example:8443/v1?key={url_query}#{url_fragment}"
                ),
                api_key: base_key.into(),
                model: "redaction-model".into(),
                ..ApiSettings::default()
            },
            ..Settings::default()
        };
        let (root, env) = start_test_server("redaction", settings, McpAccessMode::ReadOnly).await;
        let state = env.state();
        let tasks_root = state.tasks_root();

        let status = env.call_tool_ok("get_app_status", json!({})).await;
        assert_eq!(
            status["settings_summary"]["api_base_url"],
            "https://api.example:8443/v1"
        );
        let status_text = status.to_string();
        for sentinel in [url_user, url_pass, url_query, url_fragment, base_key] {
            assert!(
                !status_text.contains(sentinel),
                "状态摘要泄露哨兵：{sentinel}; {status_text}"
            );
        }

        let detail_dir = tasks_root.join("redaction-detail");
        fs::create_dir_all(&detail_dir).expect("创建脱敏测试任务目录失败");
        write_manifest(&detail_dir, vec![frame_json(1)], None);
        write_lines(
            &detail_dir.join("results.jsonl"),
            &[result_line(
                0,
                1,
                1,
                vec![json!({
                    "id": 9,
                    "zh": format!("{failed_zh} {OCR_FAILED_MARKER}"),
                    "en": failed_en,
                })],
            )],
        );
        let detail = env
            .call_tool_ok("get_task_detail", json!({"task_id": "redaction-detail"}))
            .await;
        let root_results = &detail["regions"][0]["results"];
        assert_eq!(root_results["failed_item_count"], 1);
        assert_eq!(root_results["failed_items"][0]["item_id"], 9);
        assert_eq!(root_results["failed_items"][0]["batch_index"], 0);
        assert!(root_results["failed_items"][0].get("zh").is_none());
        assert!(root_results["failed_items"][0].get("en").is_none());
        let detail_text = detail.to_string();
        assert!(!detail_text.contains(failed_zh));
        assert!(!detail_text.contains(failed_en));

        let log_dir = state.log_dir();
        let file_records = [PersistedLogRecord {
            id: 31,
            ts_ms: 3100,
            level: "info".into(),
            target: format!("target-{base_key}"),
            source: format!("source-{base_key}"),
            task_id: Some("t-redact".into()),
            message: format!("file log contains {base_key} sentinel"),
        }];
        write_lines(
            &log_dir.join("app.jsonl"),
            &file_records
                .iter()
                .map(|record| serde_json::to_string(record).unwrap())
                .collect::<Vec<_>>(),
        );
        state.push_log(LogPayload {
            id: 30,
            ts: 3000,
            level: "info".into(),
            task_id: Some("t-redact".into()),
            stage: Some("ocr".into()),
            text: format!("memory log contains {base_key} sentinel"),
            source: format!("source-{base_key}"),
        });

        for source in ["memory", "file", "both"] {
            let secret_query = env
                .call_tool_ok("query_logs", json!({"source": source, "keyword": base_key}))
                .await;
            assert!(
                secret_query["items"].as_array().unwrap().is_empty(),
                "仅匹配未脱敏凭证哨兵的 keyword 不应命中 source={source}: {secret_query}"
            );
        }
        let all_logs = env.call_tool_ok("query_logs", json!({})).await;
        let all_logs_text = all_logs.to_string();
        assert!(
            !all_logs_text.contains(base_key),
            "日志查询输出泄露密钥：{all_logs_text}"
        );
        assert!(all_logs_text.contains("[REDACTED]"));
        let file_item = all_logs["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == 31)
            .expect("缺少文件日志条目");
        assert!(file_item["source"].as_str().unwrap().contains("[REDACTED]"));
        assert!(file_item["target"].as_str().unwrap().contains("[REDACTED]"));

        let missing_error = env
            .call_tool_error_result(
                "get_task_detail",
                json!({"task_id": "missing-redaction-task"}),
            )
            .await;
        assert!(missing_error.contains("not_found"), "错误：{missing_error}");
        assert!(missing_error.contains("不存在"), "错误：{missing_error}");
        let traversal_error = env
            .call_tool_error_result("get_task_detail", json!({"task_id": "../outside"}))
            .await;
        assert!(
            traversal_error.contains("路径安全校验失败"),
            "错误：{traversal_error}"
        );
        assert!(
            traversal_error.contains("invalid_path") || traversal_error.contains("forbidden_path"),
            "错误应包含稳定类别：{traversal_error}"
        );
        let absolute_root = root.path().display().to_string();
        for error in [&missing_error, &traversal_error] {
            assert!(
                !error.contains(&absolute_root),
                "错误泄露本机绝对路径：{error}"
            );
            assert!(!error.contains(&tasks_root.display().to_string()));
        }

        // 反例 2（#1）：文件日志含 1 条匹配 keyword 记录 + 500 条更新的不匹配记录，
        // 不带 since_id、limit=1 仍能查到该早期匹配记录。
        let mut keyword_records = Vec::with_capacity(501);
        keyword_records.push(
            serde_json::to_string(&PersistedLogRecord {
                id: 100,
                ts_ms: 10_100,
                level: "info".into(),
                target: "ocr_desktop".into(),
                source: "app".into(),
                task_id: Some("t-window".into()),
                message: "early-needle-match-sentinel".into(),
            })
            .unwrap(),
        );
        for seq in 1..=500u64 {
            keyword_records.push(
                serde_json::to_string(&PersistedLogRecord {
                    id: 100 + seq,
                    ts_ms: 10_100 + seq,
                    level: "info".into(),
                    target: "ocr_desktop".into(),
                    source: "app".into(),
                    task_id: Some("t-window".into()),
                    message: format!("newer non-matching filler log #{seq}"),
                })
                .unwrap(),
            );
        }
        write_lines(&log_dir.join("app.jsonl"), &keyword_records);
        let keyword_hit = env
            .call_tool_ok(
                "query_logs",
                json!({
                    "source": "file",
                    "keyword": "early-needle-match-sentinel",
                    "limit": 1
                }),
            )
            .await;
        let hit_items = keyword_hit["items"].as_array().unwrap();
        assert_eq!(
            hit_items.len(),
            1,
            "应越过 500 条不匹配日志命中早期记录：{keyword_hit}"
        );
        assert_eq!(hit_items[0]["id"], 100);
        assert_eq!(keyword_hit["has_more"], false);

        env.shutdown().await;

        // 反例 1（#1）：生产日志层（TracingLogLayer + on_important）+ 假媒体工具带路径/stderr 哨兵，
        // 断言直接错误与后续 query_logs（memory/file/both）均不含哨兵。
        #[cfg(unix)]
        {
            use crate::logging::{ImportantLogCallback, TracingLogLayer};
            use std::os::unix::fs::PermissionsExt;
            use tracing_subscriber::prelude::*;

            let log_root = TempRoot::new("redaction-tracing-layer");
            let tools_dir = log_root.path().join("bin");
            fs::create_dir_all(&tools_dir).expect("创建假媒体工具目录失败");
            let ffmpeg_bin = tools_dir.join("ffmpeg");
            let ffprobe_bin = tools_dir.join("ffprobe");
            let stderr_sentinel = "stderr-path-sentinel /private/secret/media-dir/clip.mp4";
            let path_sentinel = "path-policy-sentinel";
            for (bin, label) in [(&ffmpeg_bin, "ffmpeg"), (&ffprobe_bin, "ffprobe")] {
                write_text(
                    bin,
                    &format!(
                        "#!/bin/sh\necho \"{label} failed {stderr_sentinel} $*\" >&2\nexit 1\n"
                    ),
                );
                fs::set_permissions(bin, fs::Permissions::from_mode(0o755))
                    .expect("设置假媒体工具可执行权限失败");
            }
            let media_settings = Settings {
                ffmpeg_path: Some(ffmpeg_bin.display().to_string()),
                ffprobe_path: Some(ffprobe_bin.display().to_string()),
                ..Settings::default()
            };

            let handle = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("创建单线程测试运行时失败");
                let (media_root, media_env) = runtime.block_on(start_test_server(
                    "redaction-layer-srv",
                    media_settings,
                    McpAccessMode::ReadOnly,
                ));
                let media_state = media_env.state();
                let callback_state = Arc::clone(&media_state);
                let on_important: ImportantLogCallback = Arc::new(move |record| {
                    callback_state.push_persisted_log(record);
                });
                let layer =
                    TracingLogLayer::new((*media_state.log_pipeline).clone(), Some(on_important));
                let subscriber = tracing_subscriber::registry().with(layer);
                let dispatch = tracing::Dispatch::new(subscriber);

                tracing::dispatcher::with_default(&dispatch, || {
                    runtime.block_on(async move {
                        let media_dir = media_root.path().join("media");
                        let clip_path = media_dir.join("clip.mp4");
                        write_text(&clip_path, "placeholder");
                        let forbidden_path =
                            media_root.path().join(format!(".ssh/{path_sentinel}.mp4"));

                        let err_path = media_env
                            .call_tool_error_result(
                                "extract_frame_preview",
                                json!({
                                    "video_path": forbidden_path.display().to_string(),
                                    "timestamp_sec": 1.0
                                }),
                            )
                            .await;
                        let err_ffmpeg = media_env
                            .call_tool_error_result(
                                "extract_frame_preview",
                                json!({
                                    "video_path": clip_path.display().to_string(),
                                    "timestamp_sec": 1.0
                                }),
                            )
                            .await;
                        let err_probe = media_env
                            .call_tool_error_result(
                                "probe_video",
                                json!({
                                    "video_path": clip_path.display().to_string()
                                }),
                            )
                            .await;

                        let abs_root = media_root.path().display().to_string();
                        let panic_sentinel =
                            format!("panic-path-sentinel {abs_root}/secret/file.srt");
                        crate::mcp::tools_media_sub::inject_read_task_results_panic_for_test(Some(
                            panic_sentinel.clone(),
                        ));
                        let err_panic = media_env
                            .call_tool_error_result(
                                "read_task_results",
                                json!({"task_id": "any-task"}),
                            )
                            .await;
                        let panic_json: Value = serde_json::from_str(&err_panic)
                            .expect("panic 后台任务应返回结构化 internal JSON");
                        assert_eq!(panic_json["error"], "internal");
                        assert_eq!(panic_json["message"], "后台任务异常终止，请稍后重试");

                        for direct_err in [&err_path, &err_ffmpeg, &err_probe, &err_panic] {
                            assert!(
                                !direct_err.contains(path_sentinel),
                                "直接错误泄露路径哨兵：{direct_err}"
                            );
                            assert!(
                                !direct_err.contains(stderr_sentinel),
                                "直接错误泄露 stderr 哨兵：{direct_err}"
                            );
                            assert!(
                                !direct_err.contains("panic-path-sentinel"),
                                "直接错误泄露 panic 哨兵：{direct_err}"
                            );
                            assert!(
                                !direct_err.contains("/private/secret/media-dir"),
                                "直接错误泄露 stderr 路径：{direct_err}"
                            );
                            assert!(
                                !direct_err.contains(&abs_root),
                                "直接错误泄露绝对路径：{direct_err}"
                            );
                        }

                        // 等待异步日志线程将 TracingLogLayer 的 WARN 事件落盘（含 panic 类别日志）。
                        let mut file_warns = Value::Null;
                        for _ in 0..100 {
                            let resp = media_env
                                .call_tool_ok(
                                    "query_logs",
                                    json!({"source": "file", "level": "warn"}),
                                )
                                .await;
                            if resp["items"].as_array().map(|a| a.len()).unwrap_or(0) >= 4 {
                                file_warns = resp;
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        assert!(
                            file_warns["items"].as_array().map(|a| a.len()).unwrap_or(0) >= 4,
                            "TracingLogLayer 应将安全 warn 日志写入磁盘：{file_warns}"
                        );
                        assert!(
                            file_warns.to_string().contains("kind=panic"),
                            "生产日志层应收到 kind=panic 安全警告：{file_warns}"
                        );

                        for source in ["memory", "file", "both"] {
                            let logs = media_env
                                .call_tool_ok("query_logs", json!({"source": source}))
                                .await;
                            let text = logs.to_string();
                            assert!(
                                !text.contains(path_sentinel),
                                "source={source} 泄露路径哨兵：{text}"
                            );
                            assert!(
                                !text.contains(stderr_sentinel),
                                "source={source} 泄露 stderr 哨兵：{text}"
                            );
                            assert!(
                                !text.contains("panic-path-sentinel"),
                                "source={source} 泄露 panic 哨兵：{text}"
                            );
                            assert!(
                                !text.contains("/private/secret/media-dir"),
                                "source={source} 泄露 stderr 路径：{text}"
                            );
                            assert!(
                                !text.contains(&abs_root),
                                "source={source} 泄露绝对路径：{text}"
                            );
                        }

                        media_env.shutdown().await;
                    });
                });
            });
            handle.join().expect("生产日志层测试线程异常");
        }
    }

    #[tokio::test]
    async fn list_tasks_ignores_outside_memory_markers_and_dedups_owned_dirs() {
        let (_root, env) = start_test_server(
            "list-tasks-guard",
            Settings::default(),
            McpAccessMode::ReadOnly,
        )
        .await;
        let state = env.state();
        let tasks_root = state.tasks_root();
        let outside_dir = tasks_root
            .parent()
            .expect("tasks_root 应有父目录")
            .join("outside-memory-task");
        fs::create_dir_all(&outside_dir).expect("创建外部目录失败");
        write_text(&outside_dir.join(COMPLETED_MARKER), "");
        write_text(&outside_dir.join(CANCELLED_MARKER), "");
        write_manifest(&outside_dir, vec![], None);
        write_text(
            &outside_dir.join("output.srt"),
            "1\n00:00:00,000 --> 00:00:01,000\noutside\n",
        );
        state.insert_task(
            make_task(
                "outside-mem",
                &outside_dir,
                TaskStatus::Paused,
                "outside.mp4",
            ),
            Arc::new(AtomicBool::new(false)),
        );

        let first = env
            .call_tool_ok("list_tasks", json!({"include_disk": false}))
            .await;
        let first_item = &first["items"][0];
        assert_eq!(first["items"].as_array().unwrap().len(), 1);
        assert_eq!(first_item["has_completed_marker"], false);
        assert_eq!(first_item["has_cancelled_marker"], false);
        assert_eq!(first_item["output_path"], Value::Null);

        fs::remove_file(outside_dir.join(COMPLETED_MARKER)).expect("删除完成标记失败");
        fs::remove_file(outside_dir.join(CANCELLED_MARKER)).expect("删除取消标记失败");
        fs::remove_file(outside_dir.join("manifest.json")).expect("删除 manifest 失败");
        fs::remove_file(outside_dir.join("output.srt")).expect("删除 output.srt 失败");
        let second = env
            .call_tool_ok("list_tasks", json!({"include_disk": false}))
            .await;
        assert_eq!(first, second, "外部目录 marker 存在与否不应改变列表返回值");

        let owned_dir = tasks_root.join("dup-owned");
        fs::create_dir_all(&owned_dir).expect("创建合法任务目录失败");
        write_text(&owned_dir.join(COMPLETED_MARKER), "");
        state.insert_task(
            make_task("dup-mem", &owned_dir, TaskStatus::Done, "dup.mp4"),
            Arc::new(AtomicBool::new(false)),
        );
        let merged = env.call_tool_ok("list_tasks", json!({})).await;
        let items = merged["items"].as_array().expect("items 应为数组");
        let dup_count = items
            .iter()
            .filter(|item| item["dir_name"] == "dup-owned")
            .count();
        assert_eq!(dup_count, 1, "合法目录合并去重后只能出现一次：{merged}");
        let dup = items
            .iter()
            .find(|item| item["dir_name"] == "dup-owned")
            .unwrap();
        assert_eq!(dup["source"], "memory");

        env.shutdown().await;
    }

    #[tokio::test]
    async fn jsonl_streaming_resource_limits_skip_oversized_and_truncate() {
        let mut payload = String::new();
        payload.push_str("{\"id\":1}\n");
        payload.push_str(&format!("{{\"id\":2,\"pad\":\"{}\"}}\n", "x".repeat(4096)));
        payload.push_str("{\"id\":3}\n");
        payload.push_str("{broken-resource-limit\n");
        let mut ids = Vec::new();
        let stats = stream_jsonl_records::<_, Value, _>(
            std::io::Cursor::new(payload.as_bytes()),
            64,
            1024 * 1024,
            |value| ids.push(value["id"].as_u64().unwrap()),
        )
        .expect("流式读取失败");
        assert_eq!(ids, vec![1, 3]);
        assert_eq!(stats.corrupted_lines, 2);
        assert!(!stats.truncated);

        let budget_payload = "{\"id\":1}\n{\"id\":2}\n";
        let mut budget_ids = Vec::new();
        let budget_stats = stream_jsonl_records::<_, Value, _>(
            std::io::Cursor::new(budget_payload.as_bytes()),
            1024,
            5,
            |value| budget_ids.push(value["id"].as_u64().unwrap()),
        )
        .expect("预算流式读取失败");
        assert!(budget_stats.truncated);
        assert!(budget_ids.is_empty());

        let (_root, env) = start_test_server(
            "resource-limits",
            Settings::default(),
            McpAccessMode::ReadOnly,
        )
        .await;
        let state = env.state();
        let diag_dir = state.tasks_root().join("resource-limit-task");
        fs::create_dir_all(&diag_dir).expect("创建资源限制诊断目录失败");
        let mut lines: Vec<String> = (1..=260)
            .map(|frame_id| pre_ocr_record_json(frame_id, "pass", "audio_speech").to_string())
            .collect();
        lines.push("{broken-tail-resource-limit".to_string());
        write_lines(&diag_dir.join("pre_ocr_decisions.jsonl"), &lines);

        let page = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({
                    "task_id": "resource-limit-task",
                    "kind": "pre_ocr",
                    "offset": 100,
                    "limit": 20
                }),
            )
            .await;
        assert_eq!(page["total"], 260);
        assert_eq!(page["matched"], 260);
        assert_eq!(page["returned"], 20);
        assert_eq!(page["has_more"], true);
        assert_eq!(page["corrupted_lines"], 1);
        assert_eq!(page["truncated"], false);
        assert_eq!(page["summary"]["total"], 260);
        assert_eq!(page["summary"]["by_verdict"], json!({"pass": 260}));
        assert_eq!(page["items"].as_array().unwrap().len(), 20);
        assert_eq!(page["items"][0]["frame_id"], 101);
        assert_eq!(page["items"][19]["frame_id"], 120);

        env.shutdown().await;
    }

    #[tokio::test]
    async fn diagnostic_contract_time_window_and_batch_progress() {
        let (_root, env) = start_test_server(
            "diagnostic-contract",
            Settings::default(),
            McpAccessMode::ReadOnly,
        )
        .await;
        let state = env.state();
        let tasks_root = state.tasks_root();

        let time_dir = tasks_root.join("diag-time");
        fs::create_dir_all(&time_dir).expect("创建时间过滤诊断目录失败");
        let mut first = pre_ocr_record_json(1, "pass", "audio_speech");
        first["start_ms"] = json!(0);
        first["end_ms"] = json!(100);
        let mut second = pre_ocr_record_json(2, "would_filter", "silent_confident_negative");
        second["start_ms"] = json!(200);
        second["end_ms"] = json!(300);
        write_lines(
            &time_dir.join("pre_ocr_decisions.jsonl"),
            &[first.to_string(), second.to_string()],
        );
        let filtered = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({
                    "task_id": "diag-time",
                    "kind": "pre_ocr",
                    "start_ms": 220,
                    "end_ms": 250
                }),
            )
            .await;
        assert_eq!(filtered["total"], 2);
        assert_eq!(filtered["matched"], 1);
        assert_eq!(filtered["returned"], 1);
        assert_eq!(filtered["time_filter_applied"], true);
        assert_eq!(filtered["items"][0]["frame_id"], 2);
        assert_eq!(filtered["summary"]["total"], 2);
        assert_eq!(
            filtered["summary"]["by_verdict"],
            json!({"pass": 1, "would_filter": 1})
        );

        write_manifest(&time_dir, vec![frame_json(1), frame_json(2)], None);
        write_lines(
            &time_dir.join("dedup_decisions.jsonl"),
            &[
                dedup_record_json(1, "keep").to_string(),
                dedup_record_json(2, "drop").to_string(),
            ],
        );
        let dedup_filtered = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({
                    "task_id": "diag-time",
                    "kind": "dedup",
                    "start_ms": 600,
                    "end_ms": 700
                }),
            )
            .await;
        assert_eq!(dedup_filtered["matched"], 1);
        assert_eq!(dedup_filtered["time_filter_applied"], true);
        assert_eq!(dedup_filtered["time_filter_incomplete"], false);
        assert_eq!(dedup_filtered["unmapped_time_count"], 0);
        assert_eq!(dedup_filtered["items"][0]["frame_index"], 2);
        assert_eq!(dedup_filtered["summary"]["total"], 2);
        assert_eq!(
            dedup_filtered["summary"]["by_action"],
            json!({"keep": 1, "drop": 1})
        );

        // 反例 2（#9）：dedup 含 1 条区间内已知记录 + 1 条无时间映射记录，
        // summary.total=2，时间过滤后仅返已知交集那 1 条，并明确报告过滤不完整。
        let dedup_incomplete_dir = tasks_root.join("diag-dedup-unmapped");
        write_manifest(&dedup_incomplete_dir, vec![frame_json(2)], None);
        write_lines(
            &dedup_incomplete_dir.join("dedup_decisions.jsonl"),
            &[
                dedup_record_json(2, "keep").to_string(),
                dedup_record_json(99, "drop").to_string(),
            ],
        );
        let dedup_incomplete = env
            .call_tool_ok(
                "get_pre_ocr_diagnostics",
                json!({
                    "task_id": "diag-dedup-unmapped",
                    "kind": "dedup",
                    "start_ms": 600,
                    "end_ms": 700
                }),
            )
            .await;
        assert_eq!(dedup_incomplete["total"], 2);
        assert_eq!(dedup_incomplete["summary"]["total"], 2);
        assert_eq!(
            dedup_incomplete["summary"]["by_action"],
            json!({"keep": 1, "drop": 1})
        );
        assert_eq!(dedup_incomplete["matched"], 1);
        assert_eq!(dedup_incomplete["returned"], 1);
        assert_eq!(dedup_incomplete["items"].as_array().unwrap().len(), 1);
        assert_eq!(dedup_incomplete["items"][0]["frame_index"], 2);
        assert_eq!(dedup_incomplete["time_filter_applied"], false);
        assert_eq!(dedup_incomplete["time_filter_incomplete"], true);
        assert_eq!(dedup_incomplete["unmapped_time_count"], 1);

        let invalid_range = env
            .call_tool_rpc_error(
                "get_pre_ocr_diagnostics",
                json!({"task_id": "diag-time", "start_ms": 300, "end_ms": 200}),
            )
            .await;
        assert_eq!(invalid_range["code"], -32602);

        let batch_dir = tasks_root.join("diag-batch");
        let frames: Vec<Value> = (1..=8).map(frame_json).collect();
        write_manifest(&batch_dir, frames, None);
        let no_results = env
            .call_tool_ok("get_task_detail", json!({"task_id": "diag-batch"}))
            .await;
        let stats = &no_results["regions"][0]["results"];
        assert_eq!(stats["expected_batches"], 2);
        assert_eq!(stats["succeeded_batches"], 0);
        assert_eq!(stats["failed_batches"], 0);
        assert_eq!(stats["pending_batches"], 2);
        assert_eq!(stats["history_records"], 0);

        write_lines(
            &batch_dir.join("results.jsonl"),
            &[result_line(
                0,
                1,
                1,
                vec![json!({"id": 1, "zh": OCR_FAILED_MARKER, "en": ""})],
            )],
        );
        let failed = env
            .call_tool_ok("get_task_detail", json!({"task_id": "diag-batch"}))
            .await;
        let stats = &failed["regions"][0]["results"];
        assert_eq!(stats["expected_batches"], 2);
        assert_eq!(stats["succeeded_batches"], 0);
        assert_eq!(stats["failed_batches"], 1);
        assert_eq!(stats["pending_batches"], 1);
        assert_eq!(stats["history_records"], 1);

        write_lines(
            &batch_dir.join("results.jsonl"),
            &[
                result_line(
                    0,
                    1,
                    1,
                    vec![json!({"id": 1, "zh": OCR_FAILED_MARKER, "en": ""})],
                ),
                result_line(0, 1, 1, vec![json!({"id": 1, "zh": "ok", "en": "ok"})]),
            ],
        );
        let retried = env
            .call_tool_ok("get_task_detail", json!({"task_id": "diag-batch"}))
            .await;
        let stats = &retried["regions"][0]["results"];
        assert_eq!(stats["succeeded_batches"], 1);
        assert_eq!(stats["failed_batches"], 0);
        assert_eq!(stats["pending_batches"], 1);
        assert_eq!(stats["history_records"], 2);

        let no_manifest_dir = tasks_root.join("diag-no-manifest");
        fs::create_dir_all(&no_manifest_dir).expect("创建无 manifest 测试目录失败");
        write_lines(
            &no_manifest_dir.join("results.jsonl"),
            &[result_line(
                0,
                1,
                1,
                vec![json!({"id": 1, "zh": "ok", "en": "ok"})],
            )],
        );
        let no_manifest = env
            .call_tool_ok("get_task_detail", json!({"task_id": "diag-no-manifest"}))
            .await;
        let stats = &no_manifest["regions"][0]["results"];
        assert_eq!(stats["expected_batches"], Value::Null);
        assert_eq!(stats["pending_batches"], Value::Null);
        assert_eq!(stats["history_records"], 1);

        // 反例 1（#9）：manifest 计划 2 批，results.jsonl 仅 1 条指向不存在帧的合法成功 JSON，
        // 无关记录只计入 history_records，不消耗 pending_batches。
        let stale_batch_dir = tasks_root.join("diag-stale-batch");
        let planned_frames: Vec<Value> = (1..=8).map(frame_json).collect();
        write_manifest(&stale_batch_dir, planned_frames, None);
        write_lines(
            &stale_batch_dir.join("results.jsonl"),
            &[result_line(
                0,
                99,
                99,
                vec![json!({"id": 99, "zh": "stale", "en": "stale"})],
            )],
        );
        let stale_detail = env
            .call_tool_ok("get_task_detail", json!({"task_id": "diag-stale-batch"}))
            .await;
        let stale_stats = &stale_detail["regions"][0]["results"];
        assert_eq!(stale_stats["expected_batches"], 2);
        assert_eq!(stale_stats["history_records"], 1);
        assert_eq!(stale_stats["valid_batches"], 0);
        assert_eq!(stale_stats["succeeded_batches"], 0);
        assert_eq!(stale_stats["failed_batches"], 0);
        assert_eq!(stale_stats["pending_batches"], 2);

        // 反例 3（#9）：空 manifest.frames + 1 条旧成功记录，history_records=1，其余批计数均为 0。
        let empty_frames_dir = tasks_root.join("diag-empty-frames");
        write_manifest(&empty_frames_dir, vec![], None);
        write_lines(
            &empty_frames_dir.join("results.jsonl"),
            &[result_line(
                0,
                1,
                1,
                vec![json!({"id": 1, "zh": "old", "en": "old"})],
            )],
        );
        let empty_frames_detail = env
            .call_tool_ok("get_task_detail", json!({"task_id": "diag-empty-frames"}))
            .await;
        let empty_stats = &empty_frames_detail["regions"][0]["results"];
        assert_eq!(empty_stats["expected_batches"], 0);
        assert_eq!(empty_stats["history_records"], 1);
        assert_eq!(empty_stats["valid_batches"], 0);
        assert_eq!(empty_stats["succeeded_batches"], 0);
        assert_eq!(empty_stats["failed_batches"], 0);
        assert_eq!(empty_stats["pending_batches"], 0);

        // 反例 4（#9）：清单帧 1..=8、批大小 4；两条成功记录均为 batch_index=0，分别覆盖 1..=4 与 5..=8，
        // 必须按覆盖帧归属到计划批 0 与计划批 1。
        let resumed_attr_dir = tasks_root.join("diag-resumed-attribution");
        let resumed_frames: Vec<Value> = (1..=8).map(frame_json).collect();
        write_manifest(&resumed_attr_dir, resumed_frames, None);
        write_lines(
            &resumed_attr_dir.join("results.jsonl"),
            &[
                result_line(
                    0,
                    1,
                    4,
                    (1..=4)
                        .map(|id| json!({"id": id, "zh": "ok", "en": "ok"}))
                        .collect(),
                ),
                result_line(
                    0,
                    5,
                    8,
                    (5..=8)
                        .map(|id| json!({"id": id, "zh": "ok", "en": "ok"}))
                        .collect(),
                ),
            ],
        );
        let resumed_detail = env
            .call_tool_ok(
                "get_task_detail",
                json!({"task_id": "diag-resumed-attribution"}),
            )
            .await;
        let resumed_stats = &resumed_detail["regions"][0]["results"];
        assert_eq!(resumed_stats["expected_batches"], 2);
        assert_eq!(resumed_stats["history_records"], 2);
        assert_eq!(resumed_stats["valid_batches"], 2);
        assert_eq!(resumed_stats["succeeded_batches"], 2);
        assert_eq!(resumed_stats["failed_batches"], 0);
        assert_eq!(resumed_stats["pending_batches"], 0);

        env.shutdown().await;
    }
}
