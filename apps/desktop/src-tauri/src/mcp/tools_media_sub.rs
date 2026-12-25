//! MCP 只读媒体与字幕诊断工具（切片 3.2b）。
//!
//! 本模块实现剩余 5 个只读诊断工具：任务结果/字幕读取、关键帧预览、
//! 外部视频探测、字幕文件解析与本地词典拼写检查。全部工具仅读不写，
//! 外部媒体/字幕访问统一经过 [`McpPathPolicy`](crate::mcp_path_policy::McpPathPolicy)，
//! 重型媒体操作受 `McpContext.heavy_op_semaphore` 与超时约束。

use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::{ImageFormat, ImageReader, Limits};
use ocr_core::ffmpeg::{
    bit_depth_from_pix_fmt, FfmpegTools, SubtitleStreamInfo, SubtitleStreamKind,
};
use ocr_core::pipeline::record_has_ocr_failed;
use ocr_core::types::BatchRecord;
use serde_json::{json, Map, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::OwnedSemaphorePermit;

use crate::dto::{SpellcheckIssueDto, SubtitleCueDto};
use crate::mcp::{
    McpAccessMode, McpContentBlock, McpContext, McpToolAnnotations, McpToolCallResult,
    McpToolDefinition, McpToolDispatchError, McpToolFuture, ToolRegistry,
};
use crate::mcp_path_policy::{
    compute_bytes_revision, McpPathPolicy, PathPolicyError, TaskArtifactKind,
};
use crate::proof_dict::{
    extract_words, load_ignored_words, resolve_dictionary_dir, DictionaryData, MAX_DICTIONARY_BYTES,
};
use crate::proof_subtitle::parse_subtitle;
use crate::state::AppState;

use super::tools_read::{
    arguments_object, error_tool_result, invalid_params, json_tool_result, open_artifact_file,
    opt_bool, opt_string, opt_u32, opt_usize, path_error_message, required_string,
    resolve_task_directory, stream_jsonl_records, MAX_JSONL_LINE_BYTES, MAX_JSONL_SCAN_BYTES,
};

const DEFAULT_RESULTS_LIMIT: usize = 20;
const MAX_RESULTS_LIMIT: usize = 50;
const MIN_SRT_MAX_BYTES: usize = 4;
const DEFAULT_SRT_MAX_BYTES: usize = 32 * 1024;
const MAX_SRT_MAX_BYTES: usize = 64 * 1024;
const MAX_UTF8_LOOKAHEAD_BYTES: usize = 4;
const DEFAULT_PREVIEW_WIDTH: u32 = 1280;
const MIN_PREVIEW_WIDTH: u32 = 160;
const MAX_PREVIEW_WIDTH: u32 = 1280;
const MAX_PREVIEW_HEIGHT: u32 = 1280;
const MAX_IMAGE_DIMENSION: u32 = 8192;
const MAX_IMAGE_PIXELS: u64 = 16_000_000;
const MAX_IMAGE_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PREVIEW_JPEG_BYTES: usize = 8 * 1024 * 1024;
const MAX_PREVIEW_BASE64_BYTES: usize = 12 * 1024 * 1024;
const JPEG_PREVIEW_QUALITY: u8 = 82;
const MAX_IMAGE_SOURCE_BYTES: usize = 20 * 1024 * 1024;
const MAX_SUBTITLE_FILE_BYTES: usize = 10 * 1024 * 1024;
const MAX_PROBE_STDOUT_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_CHILD_STDERR_BYTES: usize = 64 * 1024;
const DEFAULT_SUBTITLE_LIMIT: usize = 100;
const MAX_SUBTITLE_LIMIT: usize = 200;
const MAX_SPELLCHECK_CUES: usize = 500;
const MAX_SPELLCHECK_CUE_CHARS: usize = 2000;
const MAX_SPELLCHECK_TEXT_BYTES: usize = 256 * 1024;
const MAX_SPELLCHECK_ISSUES: usize = 1000;
#[cfg(not(test))]
const DEFAULT_HEAVY_PERMIT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
const DEFAULT_HEAVY_PERMIT_TIMEOUT: Duration = Duration::from_millis(500);
const DEFAULT_MEDIA_OP_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(test)]
thread_local! {
    static TEST_HEAVY_PERMIT_TIMEOUT_MS: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
    static TEST_MEDIA_OP_TIMEOUT_MS: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
    static TEST_JSONL_SCAN_BYTES: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_heavy_permit_timeout(timeout: Option<Duration>) {
    TEST_HEAVY_PERMIT_TIMEOUT_MS.with(|cell| {
        cell.set(timeout.map(|value| u64::try_from(value.as_millis()).unwrap_or(u64::MAX)));
    });
}

#[cfg(test)]
fn set_test_media_op_timeout(timeout: Option<Duration>) {
    TEST_MEDIA_OP_TIMEOUT_MS.with(|cell| {
        cell.set(timeout.map(|value| u64::try_from(value.as_millis()).unwrap_or(u64::MAX)));
    });
}

#[cfg(test)]
fn set_test_jsonl_scan_bytes(limit: Option<usize>) {
    TEST_JSONL_SCAN_BYTES.with(|cell| {
        cell.set(limit);
    });
}

fn jsonl_scan_bytes_limit() -> usize {
    #[cfg(test)]
    if let Some(limit) = TEST_JSONL_SCAN_BYTES.with(|cell| cell.get()) {
        return limit;
    }
    MAX_JSONL_SCAN_BYTES
}

fn env_timeout_ms(key: &str) -> Option<Duration> {
    let raw = std::env::var(key).ok()?;
    let ms = raw.trim().parse::<u64>().ok()?;
    (ms > 0).then(|| Duration::from_millis(ms))
}

pub(crate) fn heavy_permit_timeout() -> Duration {
    #[cfg(test)]
    if let Some(ms) = TEST_HEAVY_PERMIT_TIMEOUT_MS.with(|cell| cell.get()) {
        return Duration::from_millis(ms);
    }
    if let Some(timeout) = env_timeout_ms("OCR_MCP_HEAVY_PERMIT_TIMEOUT_MS") {
        return timeout;
    }
    DEFAULT_HEAVY_PERMIT_TIMEOUT
}

fn media_op_timeout() -> Duration {
    #[cfg(test)]
    if let Some(ms) = TEST_MEDIA_OP_TIMEOUT_MS.with(|cell| cell.get()) {
        return Duration::from_millis(ms);
    }
    env_timeout_ms("OCR_MCP_MEDIA_TIMEOUT_MS").unwrap_or(DEFAULT_MEDIA_OP_TIMEOUT)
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

fn handler_read_task_results<'a>(ctx: &'a McpContext, args: Value) -> McpToolFuture<'a> {
    Box::pin(handle_read_task_results(ctx, args))
}

fn handler_extract_frame_preview<'a>(ctx: &'a McpContext, args: Value) -> McpToolFuture<'a> {
    Box::pin(handle_extract_frame_preview(ctx, args))
}

fn handler_probe_video<'a>(ctx: &'a McpContext, args: Value) -> McpToolFuture<'a> {
    Box::pin(handle_probe_video(ctx, args))
}

fn handler_load_subtitle_file<'a>(ctx: &'a McpContext, args: Value) -> McpToolFuture<'a> {
    Box::pin(handle_load_subtitle_file(ctx, args))
}

fn handler_spellcheck_subtitles<'a>(ctx: &'a McpContext, args: Value) -> McpToolFuture<'a> {
    Box::pin(handle_spellcheck_subtitles(ctx, args))
}

/// 注册切片 3.2b 的 5 个只读媒体/字幕诊断工具。
pub fn register_media_sub_tools(registry: &mut ToolRegistry) {
    registry.register(
        tool_def(
            "read_task_results",
            "读取指定任务区域的 results.jsonl 批次明细（支持仅失败批、批号范围与分页）或分段读取已导出的 SRT 文本。",
            json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "内存任务 ID 或任务目录名" },
                    "kind": {
                        "type": "string",
                        "enum": ["results", "srt"],
                        "description": "读取类型，默认 results"
                    },
                    "region_index": { "type": "integer", "minimum": 0, "description": "区域索引，默认 0" },
                    "only_failed": { "type": "boolean", "description": "仅返回包含 OCR 失败项的批次，默认 false" },
                    "batch_from": { "type": "integer", "minimum": 0, "description": "起始批号（含）" },
                    "batch_to": { "type": "integer", "minimum": 0, "description": "结束批号（含）" },
                    "limit": { "type": "integer", "minimum": 0, "maximum": MAX_RESULTS_LIMIT, "description": "results 模式返回批次数，默认 20，上限 50" },
                    "byte_offset": { "type": "integer", "minimum": 0, "description": "srt 模式字节偏移，默认 0" },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": MIN_SRT_MAX_BYTES,
                        "maximum": MAX_SRT_MAX_BYTES,
                        "description": "srt 模式单次最大字节数，默认 32768，范围 4..=65536"
                    }
                },
                "required": ["task_id"],
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadOnly,
        handler_read_task_results,
    );

    registry.register(
        tool_def(
            "extract_frame_preview",
            "提取任务已登记关键帧，或外部合法视频指定时间戳画面，等比缩放到最大宽/高 1280px 的 JPEG 并以 MCP 原生 image content block 返回。",
            json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "任务帧模式：任务 ID 或任务目录名" },
                    "frame_id": { "type": "integer", "minimum": 0, "description": "任务帧模式：manifest 中登记的帧号" },
                    "region_index": { "type": "integer", "minimum": 0, "description": "任务帧模式：区域索引，默认 0" },
                    "video_path": { "type": "string", "description": "外部视频模式：合法视频绝对路径" },
                    "timestamp_sec": { "type": "number", "minimum": 0, "description": "外部视频模式：抽帧时间戳（秒，>= 0）" },
                    "max_width": {
                        "type": "integer",
                        "minimum": MIN_PREVIEW_WIDTH,
                        "maximum": MAX_PREVIEW_WIDTH,
                        "description": "输出最大宽度，默认 1280，范围 160..=1280"
                    }
                },
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadOnly,
        handler_extract_frame_preview,
    );

    registry.register(
        tool_def(
            "probe_video",
            "探测外部合法视频的分辨率、时长、帧率、编码、音频编码与内封字幕轨摘要。",
            json!({
                "type": "object",
                "properties": {
                    "video_path": { "type": "string", "description": "合法视频绝对路径（白名单媒体扩展名）" }
                },
                "required": ["video_path"],
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadOnly,
        handler_probe_video,
    );

    registry.register(
        tool_def(
            "load_subtitle_file",
            "解析合法 .srt/.ass/.ssa/.vtt 字幕文件，分页返回 cues，并返回 64 位 SHA-256 revision 供乐观锁校验。",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "合法字幕文件绝对路径" },
                    "offset": { "type": "integer", "minimum": 0, "description": "cue 分页偏移，默认 0" },
                    "limit": { "type": "integer", "minimum": 0, "maximum": MAX_SUBTITLE_LIMIT, "description": "分页上限，默认 100，上限 200" }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadOnly,
        handler_load_subtitle_file,
    );

    registry.register(
        tool_def(
            "spellcheck_subtitles",
            "使用本地已安装词典执行字幕拼写检查（不联网、不调用 VLM）；词典缺失时返回结构化错误提示。",
            json!({
                "type": "object",
                "properties": {
                    "language": { "type": "string", "description": "词典语言代码，例如 en_US" },
                    "cues": {
                        "type": "array",
                        "maxItems": MAX_SPELLCHECK_CUES,
                        "description": "待检查字幕条目，最多 500 条",
                        "items": {
                            "type": "object",
                            "properties": {
                                "index": { "type": "integer", "minimum": 0, "description": "字幕序号" },
                                "text": { "type": "string", "maxLength": MAX_SPELLCHECK_CUE_CHARS, "description": "字幕文本，最多 2000 字符" }
                            },
                            "required": ["index", "text"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["language", "cues"],
                "additionalProperties": false
            }),
        ),
        McpAccessMode::ReadOnly,
        handler_spellcheck_subtitles,
    );
}

fn media_error_result(code: &str, message: &str, hint: Option<&str>) -> McpToolCallResult {
    let payload = match hint {
        Some(hint) => json!({"error": code, "message": message, "hint": hint}),
        None => json!({"error": code, "message": message}),
    };
    error_tool_result(payload.to_string())
}

fn internal_error_result() -> McpToolCallResult {
    media_error_result("internal", "后台任务异常终止，请稍后重试", None)
}

fn join_error_kind(err: &tokio::task::JoinError) -> &'static str {
    if err.is_panic() {
        "panic"
    } else {
        "cancelled"
    }
}

#[cfg(test)]
static TEST_PANIC_READ_TASK_RESULTS: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn inject_read_task_results_panic_for_test(message: Option<String>) {
    *TEST_PANIC_READ_TASK_RESULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = message;
}

fn required_f64(args: &Map<String, Value>, key: &str) -> Result<f64, McpToolDispatchError> {
    match args.get(key) {
        None | Some(Value::Null) => Err(invalid_params(format!("缺少必填参数 {key}"))),
        Some(Value::Number(num)) => num
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or_else(|| invalid_params(format!("参数 {key} 必须是有限数字"))),
        Some(_) => Err(invalid_params(format!("参数 {key} 必须是数字"))),
    }
}

pub(crate) async fn acquire_heavy_permit(
    ctx: &McpContext,
) -> Result<OwnedSemaphorePermit, McpToolCallResult> {
    let semaphore = Arc::clone(&ctx.heavy_op_semaphore);
    match tokio::time::timeout(heavy_permit_timeout(), semaphore.acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_closed)) => Err(media_error_result(
            "busy",
            "重型媒体任务繁忙（并发已达上限），请稍后重试",
            None,
        )),
        Err(_) => Err(media_error_result(
            "busy",
            "重型媒体任务繁忙（并发已达上限），请稍后重试",
            None,
        )),
    }
}

fn own_context(ctx: &McpContext) -> McpContext {
    McpContext {
        state: Arc::clone(&ctx.state),
        task_service: ctx.task_service.clone(),
        path_policy: ctx.path_policy.clone(),
        auth: ctx.auth.clone(),
        tool_dispatcher: Arc::clone(&ctx.tool_dispatcher),
        heavy_op_semaphore: Arc::clone(&ctx.heavy_op_semaphore),
        idempotency: Arc::clone(&ctx.idempotency),
        accepting: std::sync::atomic::AtomicBool::new(ctx.is_accepting()),
        #[cfg(test)]
        before_dispatch_hook: std::sync::Mutex::new(None),
    }
}

enum BoundedReadError {
    TooLarge,
    Io(std::io::Error),
}

fn read_file_bounded(file: File, limit: usize) -> Result<Vec<u8>, BoundedReadError> {
    let mut bytes = Vec::with_capacity(limit.min(256 * 1024));
    let mut limited = file.take((limit as u64).saturating_add(1));
    limited
        .read_to_end(&mut bytes)
        .map_err(BoundedReadError::Io)?;
    if bytes.len() > limit {
        return Err(BoundedReadError::TooLarge);
    }
    Ok(bytes)
}
struct ReadTaskResultsParams {
    task_id: String,
    kind: String,
    region_index: usize,
    only_failed: bool,
    batch_from: Option<usize>,
    batch_to: Option<usize>,
    limit: usize,
    byte_offset: usize,
    max_bytes: usize,
}

struct SrtPage {
    byte_offset: usize,
    next_offset: usize,
    has_more: bool,
    content: String,
}

#[derive(Debug)]
enum SrtReadError {
    Io(io::Error),
    InvalidUtf8,
}

fn read_srt_page<R: Read + Seek>(
    reader: &mut R,
    total_bytes: usize,
    byte_offset: usize,
    max_bytes: usize,
) -> Result<SrtPage, SrtReadError> {
    if byte_offset >= total_bytes {
        return Ok(SrtPage {
            byte_offset: total_bytes,
            next_offset: total_bytes,
            has_more: false,
            content: String::new(),
        });
    }
    reader
        .seek(SeekFrom::Start(byte_offset as u64))
        .map_err(SrtReadError::Io)?;
    let window_limit = max_bytes.saturating_add(MAX_UTF8_LOOKAHEAD_BYTES);
    let mut window = Vec::with_capacity(window_limit.min(MAX_SRT_MAX_BYTES + 4));
    {
        let mut limited = reader.by_ref().take(window_limit as u64);
        limited.read_to_end(&mut window).map_err(SrtReadError::Io)?;
    }
    if window.is_empty() {
        return Ok(SrtPage {
            byte_offset,
            next_offset: byte_offset,
            has_more: false,
            content: String::new(),
        });
    }

    let actual_end_offset = byte_offset.saturating_add(window.len());
    let reached_eof = window.len() < window_limit || actual_end_offset >= total_bytes;

    // 若 byte_offset 落在多字节 UTF-8 字符中间，跳过最多 3 个续字节落到下一个字符边界。
    let mut skip = 0usize;
    while skip < window.len() && skip < 3 && (window[skip] & 0b1100_0000) == 0b1000_0000 {
        skip += 1;
    }
    let adjusted_start = byte_offset + skip;
    let candidate = &window[skip..];
    let limit_end = max_bytes.min(candidate.len());
    let end = match std::str::from_utf8(&candidate[..limit_end]) {
        Ok(_) => limit_end,
        Err(err) => {
            if err.error_len().is_some() {
                return Err(SrtReadError::InvalidUtf8);
            }
            if reached_eof && limit_end == candidate.len() {
                return Err(SrtReadError::InvalidUtf8);
            }
            err.valid_up_to()
        }
    };
    if limit_end > 0 && end == 0 {
        return Err(SrtReadError::InvalidUtf8);
    }
    let content = std::str::from_utf8(&candidate[..end])
        .map_err(|_| SrtReadError::InvalidUtf8)?
        .to_string();
    let next_offset = adjusted_start + end;
    let effective_total = if reached_eof {
        total_bytes.min(actual_end_offset)
    } else {
        total_bytes
    };
    let has_more = next_offset < effective_total;
    Ok(SrtPage {
        byte_offset: adjusted_start,
        next_offset,
        has_more,
        content,
    })
}

struct ResultsStreamSummary {
    total_batches: usize,
    total_matched: usize,
    corrupted_lines: usize,
    truncated: bool,
    selected: Vec<BatchRecord>,
}

fn stream_results_records_with_limits<R: BufRead>(
    reader: R,
    params: &ReadTaskResultsParams,
    max_line_bytes: usize,
    max_scan_bytes: usize,
) -> io::Result<ResultsStreamSummary> {
    let mut total_batches = 0usize;
    let mut total_matched = 0usize;
    let mut selected: Vec<BatchRecord> = Vec::with_capacity(params.limit.min(MAX_RESULTS_LIMIT));
    let stats = stream_jsonl_records::<_, BatchRecord, _>(
        reader,
        max_line_bytes,
        max_scan_bytes,
        |record: BatchRecord| {
            total_batches += 1;
            let matches_failed = !params.only_failed || record_has_ocr_failed(&record);
            let batch_index = usize::try_from(record.batch_index).unwrap_or(usize::MAX);
            let matches_from = params
                .batch_from
                .map(|from| batch_index >= from)
                .unwrap_or(true);
            let matches_to = params.batch_to.map(|to| batch_index <= to).unwrap_or(true);
            if matches_failed && matches_from && matches_to {
                total_matched += 1;
                if selected.len() < params.limit {
                    selected.push(record);
                }
            }
        },
    )?;
    Ok(ResultsStreamSummary {
        total_batches,
        total_matched,
        corrupted_lines: stats.corrupted_lines,
        truncated: stats.truncated,
        selected,
    })
}

fn stream_results_records(
    file: File,
    params: &ReadTaskResultsParams,
    max_scan_bytes: usize,
) -> io::Result<ResultsStreamSummary> {
    stream_results_records_with_limits(
        BufReader::new(file),
        params,
        MAX_JSONL_LINE_BYTES,
        max_scan_bytes,
    )
}

fn read_task_results_blocking(
    ctx: &McpContext,
    params: ReadTaskResultsParams,
    max_scan_bytes: usize,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    #[cfg(test)]
    if let Some(message) = TEST_PANIC_READ_TASK_RESULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        panic!("{message}");
    }
    let (task_dir, _resolved) = match resolve_task_directory(ctx, &params.task_id) {
        Ok(dir) => dir,
        Err(err) => return Ok(error_tool_result(path_error_message(&err))),
    };

    if params.kind == "srt" {
        let file = match open_artifact_file(
            ctx,
            &task_dir,
            params.region_index,
            &TaskArtifactKind::OutputSrt,
        ) {
            Ok(file) => file,
            Err(err) => return Ok(error_tool_result(path_error_message(&err))),
        };
        let Some(mut file) = file else {
            let value = json!({
                "exists": false,
                "total_bytes": 0,
                "byte_offset": params.byte_offset,
                "next_offset": params.byte_offset,
                "has_more": false,
                "content": "",
            });
            return Ok(json_tool_result(&value));
        };
        let total_bytes = match file
            .metadata()
            .ok()
            .and_then(|meta| usize::try_from(meta.len()).ok())
        {
            Some(len) => len,
            None => {
                tracing::warn!(category = "io_error", "读取 output.srt 元数据失败");
                return Ok(media_error_result("io_error", "读取字幕文件失败", None));
            }
        };
        let page = match read_srt_page(&mut file, total_bytes, params.byte_offset, params.max_bytes)
        {
            Ok(page) => page,
            Err(SrtReadError::Io(err)) => {
                tracing::warn!(category = "io_error", error_kind = ?err.kind(), "读取 output.srt 失败");
                return Ok(media_error_result("io_error", "读取字幕文件失败", None));
            }
            Err(SrtReadError::InvalidUtf8) => {
                return Ok(media_error_result(
                    "invalid_utf8",
                    "output.srt 不是合法 UTF-8 文本，无法按字节安全分段",
                    None,
                ));
            }
        };
        let value = json!({
            "exists": true,
            "total_bytes": total_bytes,
            "byte_offset": page.byte_offset,
            "next_offset": page.next_offset,
            "has_more": page.has_more,
            "content": page.content,
        });
        return Ok(json_tool_result(&value));
    }

    let file = match open_artifact_file(
        ctx,
        &task_dir,
        params.region_index,
        &TaskArtifactKind::Results,
    ) {
        Ok(file) => file,
        Err(err) => return Ok(error_tool_result(path_error_message(&err))),
    };
    let Some(file) = file else {
        let value = json!({
            "task_id": params.task_id,
            "region_index": params.region_index,
            "kind": "results",
            "exists": false,
            "only_failed": params.only_failed,
            "batch_from": params.batch_from,
            "batch_to": params.batch_to,
            "limit": params.limit,
            "total_batches": 0,
            "total_matched": 0,
            "returned": 0,
            "has_more": false,
            "next_batch_from": Value::Null,
            "corrupted_lines": 0,
            "truncated": false,
            "batches": [],
        });
        return Ok(json_tool_result(&value));
    };

    let summary = match stream_results_records(file, &params, max_scan_bytes) {
        Ok(summary) => summary,
        Err(err) => {
            tracing::warn!(category = "io_error", error_kind = ?err.kind(), "流式读取 results.jsonl 失败");
            return Ok(media_error_result("io_error", "读取任务结果失败", None));
        }
    };
    let returned = summary.selected.len();
    let has_more = returned < summary.total_matched;
    let next_batch_from = if has_more {
        summary
            .selected
            .last()
            .and_then(|record| record.batch_index.checked_add(1))
            .map(Value::from)
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let batches: Vec<Value> = summary
        .selected
        .into_iter()
        .map(|record| serde_json::to_value(record).unwrap_or(Value::Null))
        .collect();
    let value = json!({
        "task_id": params.task_id,
        "region_index": params.region_index,
        "kind": "results",
        "exists": true,
        "only_failed": params.only_failed,
        "batch_from": params.batch_from,
        "batch_to": params.batch_to,
        "limit": params.limit,
        "total_batches": summary.total_batches,
        "total_matched": summary.total_matched,
        "returned": returned,
        "has_more": has_more,
        "next_batch_from": next_batch_from,
        "corrupted_lines": summary.corrupted_lines,
        "truncated": summary.truncated,
        "batches": batches,
    });
    Ok(json_tool_result(&value))
}

async fn handle_read_task_results(
    ctx: &McpContext,
    args: Value,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let args = arguments_object(args)?;
    let task_id = required_string(&args, "task_id")?;
    let kind = opt_string(&args, "kind")?
        .unwrap_or_else(|| "results".to_string())
        .to_ascii_lowercase();
    if !matches!(kind.as_str(), "results" | "srt") {
        return Err(invalid_params("kind 必须是 results 或 srt"));
    }
    let region_index = opt_usize(&args, "region_index")?.unwrap_or(0);
    let only_failed = opt_bool(&args, "only_failed")?.unwrap_or(false);
    let batch_from = opt_usize(&args, "batch_from")?;
    let batch_to = opt_usize(&args, "batch_to")?;
    if let (Some(from), Some(to)) = (batch_from, batch_to) {
        if from > to {
            return Err(invalid_params("batch_from 不能大于 batch_to"));
        }
    }
    let limit = opt_usize(&args, "limit")?
        .unwrap_or(DEFAULT_RESULTS_LIMIT)
        .min(MAX_RESULTS_LIMIT);
    let byte_offset = opt_usize(&args, "byte_offset")?.unwrap_or(0);
    let max_bytes = match opt_usize(&args, "max_bytes")? {
        Some(value) if value < MIN_SRT_MAX_BYTES => {
            return Err(invalid_params(format!(
                "max_bytes 必须在 {MIN_SRT_MAX_BYTES}..={MAX_SRT_MAX_BYTES} 范围内"
            )));
        }
        Some(value) => value.min(MAX_SRT_MAX_BYTES),
        None => DEFAULT_SRT_MAX_BYTES,
    };

    let owned_ctx = own_context(ctx);
    let max_scan_bytes = jsonl_scan_bytes_limit();
    let params = ReadTaskResultsParams {
        task_id,
        kind,
        region_index,
        only_failed,
        batch_from,
        batch_to,
        limit,
        byte_offset,
        max_bytes,
    };
    match tokio::task::spawn_blocking(move || {
        read_task_results_blocking(&owned_ctx, params, max_scan_bytes)
    })
    .await
    {
        Ok(result) => result,
        Err(err) => {
            tracing::warn!(
                kind = join_error_kind(&err),
                "read_task_results 后台任务异常"
            );
            Ok(internal_error_result())
        }
    }
}

async fn handle_load_subtitle_file(
    ctx: &McpContext,
    args: Value,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let args = arguments_object(args)?;
    let path_text = required_string(&args, "path")?;
    let offset = opt_usize(&args, "offset")?.unwrap_or(0);
    let limit = opt_usize(&args, "limit")?
        .unwrap_or(DEFAULT_SUBTITLE_LIMIT)
        .min(MAX_SUBTITLE_LIMIT);
    let policy = ctx.path_policy.clone();
    let join = tokio::task::spawn_blocking(move || {
        let (canonical, file) = match policy.open_external_read_subtitle(Path::new(&path_text)) {
            Ok(value) => value,
            Err(err) => return Ok(error_tool_result(path_error_message(&err))),
        };
        let bytes = match read_file_bounded(file, MAX_SUBTITLE_FILE_BYTES) {
            Ok(bytes) => bytes,
            Err(BoundedReadError::TooLarge) => {
                return Ok(media_error_result(
                    "file_too_large",
                    "字幕文件超过安全大小上限",
                    None,
                ));
            }
            Err(BoundedReadError::Io(err)) => {
                tracing::warn!(category = "io_error", error_kind = ?err.kind(), "读取字幕文件失败");
                return Ok(media_error_result("io_error", "读取字幕文件失败", None));
            }
        };
        let revision = compute_bytes_revision(&bytes);
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => {
                return Ok(media_error_result(
                    "invalid_utf8",
                    "字幕文件不是合法 UTF-8 文本",
                    None,
                ));
            }
        };
        let format = canonical
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let cues = parse_subtitle(&text, Some(&canonical));
        let total_cues = cues.len();
        let page: Vec<SubtitleCueDto> = cues.into_iter().skip(offset).take(limit).collect();
        let returned = page.len();
        let has_more = offset.saturating_add(returned) < total_cues;
        let cues_value = serde_json::to_value(&page).unwrap_or(Value::Array(Vec::new()));
        let value = json!({
            "path": canonical.display().to_string(),
            "format": format,
            "revision": revision,
            "total_cues": total_cues,
            "offset": offset,
            "limit": limit,
            "has_more": has_more,
            "cues": cues_value,
        });
        Ok::<McpToolCallResult, McpToolDispatchError>(json_tool_result(&value))
    })
    .await;
    match join {
        Ok(result) => result,
        Err(err) => {
            tracing::warn!(
                kind = join_error_kind(&err),
                "load_subtitle_file 后台任务异常"
            );
            Ok(internal_error_result())
        }
    }
}
struct PreviewFailure {
    code: &'static str,
    message: &'static str,
}

impl PreviewFailure {
    fn image(message: &'static str) -> Self {
        Self {
            code: "image_decode_failed",
            message,
        }
    }

    fn into_tool_result(self) -> McpToolCallResult {
        media_error_result(self.code, self.message, None)
    }
}

fn compute_preview_dimensions(orig_w: u32, orig_h: u32, max_width: u32) -> (u32, u32) {
    let mut width = orig_w;
    let mut height = orig_h;
    if width > max_width {
        height = ((u64::from(height) * u64::from(max_width) + u64::from(width) / 2)
            / u64::from(width))
        .max(1) as u32;
        width = max_width;
    }
    if height > MAX_PREVIEW_HEIGHT {
        width = ((u64::from(width) * u64::from(MAX_PREVIEW_HEIGHT) + u64::from(height) / 2)
            / u64::from(height))
        .max(1) as u32;
        height = MAX_PREVIEW_HEIGHT;
    }
    (width.max(1), height.max(1))
}

fn build_preview_result(
    source_bytes: &[u8],
    max_width: u32,
    mut meta: Map<String, Value>,
) -> Result<McpToolCallResult, PreviewFailure> {
    if source_bytes.is_empty() || source_bytes.len() > MAX_IMAGE_SOURCE_BYTES {
        tracing::warn!(
            bytes = source_bytes.len(),
            limit = MAX_IMAGE_SOURCE_BYTES,
            "图片预览源字节数超限"
        );
        return Err(PreviewFailure::image("图片文件超过安全大小上限"));
    }

    let header_reader = ImageReader::new(Cursor::new(source_bytes))
        .with_guessed_format()
        .map_err(|err| {
            tracing::warn!(error = %err, "图片格式嗅探失败");
            PreviewFailure::image("图片解码失败")
        })?;
    let Some(format) = header_reader.format() else {
        return Err(PreviewFailure::image(
            "不支持的图片格式（仅支持 JPEG/PNG/WEBP）",
        ));
    };
    if !matches!(
        format,
        ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
    ) {
        return Err(PreviewFailure::image(
            "不支持的图片格式（仅支持 JPEG/PNG/WEBP）",
        ));
    }
    let (orig_width, orig_height) = header_reader.into_dimensions().map_err(|err| {
        tracing::warn!(error = %err, "读取图片尺寸失败");
        PreviewFailure::image("无法读取图片尺寸")
    })?;
    if orig_width == 0
        || orig_height == 0
        || orig_width > MAX_IMAGE_DIMENSION
        || orig_height > MAX_IMAGE_DIMENSION
        || u64::from(orig_width) * u64::from(orig_height) > MAX_IMAGE_PIXELS
    {
        tracing::warn!(
            width = orig_width,
            height = orig_height,
            max_dimension = MAX_IMAGE_DIMENSION,
            max_pixels = MAX_IMAGE_PIXELS,
            "拒绝超像素预算的图片"
        );
        return Err(PreviewFailure::image("图片尺寸超过安全上限"));
    }

    let mut decode_reader = ImageReader::new(Cursor::new(source_bytes))
        .with_guessed_format()
        .map_err(|err| {
            tracing::warn!(error = %err, "图片解码器初始化失败");
            PreviewFailure::image("图片解码失败")
        })?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC_BYTES);
    decode_reader.limits(limits);
    let decoded = decode_reader.decode().map_err(|err| {
        tracing::warn!(error = %err, "图片完整解码失败");
        PreviewFailure::image("图片解码失败")
    })?;

    let (target_width, target_height) =
        compute_preview_dimensions(orig_width, orig_height, max_width);
    let resized = if target_width != orig_width || target_height != orig_height {
        decoded.resize_exact(
            target_width,
            target_height,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        decoded
    };
    let width = resized.width();
    let height = resized.height();
    let rgb = resized.to_rgb8();
    let mut jpeg = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, JPEG_PREVIEW_QUALITY);
    encoder.encode_image(&rgb).map_err(|err| {
        tracing::warn!(error = %err, "JPEG 编码失败");
        PreviewFailure::image("图片编码失败")
    })?;
    if jpeg.is_empty() || jpeg.len() > MAX_PREVIEW_JPEG_BYTES {
        tracing::warn!(
            bytes = jpeg.len(),
            limit = MAX_PREVIEW_JPEG_BYTES,
            "JPEG 输出大小超限"
        );
        return Err(PreviewFailure::image("预览图片超过安全大小上限"));
    }
    let data = base64::engine::general_purpose::STANDARD.encode(&jpeg);
    if data.len() > MAX_PREVIEW_BASE64_BYTES {
        tracing::warn!(
            bytes = data.len(),
            limit = MAX_PREVIEW_BASE64_BYTES,
            "Base64 预览响应超限"
        );
        return Err(PreviewFailure::image("预览图片超过安全大小上限"));
    }

    meta.insert("orig_width".into(), json!(orig_width));
    meta.insert("orig_height".into(), json!(orig_height));
    meta.insert("width".into(), json!(width));
    meta.insert("height".into(), json!(height));
    meta.insert("bytes".into(), json!(jpeg.len()));
    let meta_text = Value::Object(meta).to_string();
    Ok(McpToolCallResult {
        content: vec![
            McpContentBlock::Image {
                data,
                mime_type: "image/jpeg".to_string(),
            },
            McpContentBlock::Text { text: meta_text },
        ],
        is_error: false,
    })
}

async fn handle_extract_frame_preview(
    ctx: &McpContext,
    args: Value,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let args = arguments_object(args)?;
    let max_width = opt_u32(&args, "max_width")?
        .unwrap_or(DEFAULT_PREVIEW_WIDTH)
        .clamp(MIN_PREVIEW_WIDTH, MAX_PREVIEW_WIDTH);
    let task_id = opt_string(&args, "task_id")?;
    let video_path = opt_string(&args, "video_path")?;
    match (task_id, video_path) {
        (Some(task_id), None) => {
            let frame_id = opt_u32(&args, "frame_id")?
                .ok_or_else(|| invalid_params("任务帧模式缺少必填参数 frame_id"))?;
            let region_index = opt_usize(&args, "region_index")?.unwrap_or(0);
            extract_task_frame(ctx, &task_id, region_index, frame_id, max_width).await
        }
        (None, Some(video_path)) => {
            let timestamp_sec = required_f64(&args, "timestamp_sec")?;
            if timestamp_sec < 0.0 {
                return Err(invalid_params("timestamp_sec 必须是有限且 >= 0 的数字"));
            }
            extract_external_frame(ctx, &video_path, timestamp_sec, max_width).await
        }
        (None, None) => Err(invalid_params("必须提供 task_id 或 video_path 之一")),
        (Some(_), Some(_)) => Err(invalid_params("task_id 与 video_path 不能同时提供")),
    }
}

async fn extract_task_frame(
    ctx: &McpContext,
    task_id: &str,
    region_index: usize,
    frame_id: u32,
    max_width: u32,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let permit = match acquire_heavy_permit(ctx).await {
        Ok(permit) => permit,
        Err(result) => return Ok(result),
    };
    let owned_ctx = own_context(ctx);
    let task_id_owned = task_id.to_string();
    let join = tokio::task::spawn_blocking(move || -> Result<McpToolCallResult, McpToolDispatchError> {
        let _permit = permit;
        let (task_dir, _resolved) = match resolve_task_directory(&owned_ctx, &task_id_owned) {
            Ok(dir) => dir,
            Err(err) => return Ok(error_tool_result(path_error_message(&err))),
        };
        let file = match open_artifact_file(
            &owned_ctx,
            &task_dir,
            region_index,
            &TaskArtifactKind::Frame(frame_id),
        ) {
            Ok(Some(file)) => file,
            Ok(None) => {
                return Ok(media_error_result(
                    "not_found",
                    "帧不存在或未在 manifest 中登记",
                    None,
                ));
            }
            Err(err) => return Ok(error_tool_result(path_error_message(&err))),
        };
        let bytes = match read_file_bounded(file, MAX_IMAGE_SOURCE_BYTES) {
            Ok(bytes) => bytes,
            Err(BoundedReadError::TooLarge) => {
                return Ok(media_error_result(
                    "image_decode_failed",
                    "图片文件超过安全大小上限",
                    None,
                ));
            }
            Err(BoundedReadError::Io(err)) => {
                tracing::warn!(category = "io_error", error_kind = ?err.kind(), "读取任务帧图片失败");
                return Ok(media_error_result(
                    "image_decode_failed",
                    "读取图片文件失败",
                    None,
                ));
            }
        };
        let mut meta = Map::new();
        meta.insert("source".into(), json!("task_frame"));
        meta.insert("task_id".into(), json!(task_id_owned));
        meta.insert("region_index".into(), json!(region_index));
        meta.insert("frame_id".into(), json!(frame_id));
        match build_preview_result(&bytes, max_width, meta) {
            Ok(result) => Ok(result),
            Err(failure) => Ok(failure.into_tool_result()),
        }
    })
    .await;
    match join {
        Ok(result) => result,
        Err(err) => {
            tracing::warn!(kind = join_error_kind(&err), "任务帧预览后台任务异常");
            Ok(internal_error_result())
        }
    }
}

fn ffmpeg_paths(ctx: &McpContext) -> (Option<PathBuf>, Option<PathBuf>) {
    let settings = ctx.state.settings_snapshot();
    (settings.ffmpeg_pathbuf(), settings.ffprobe_pathbuf())
}

enum MediaPrepareError {
    Path(PathPolicyError),
    Tools(String),
}

fn validate_media_and_detect_tools(
    policy: &McpPathPolicy,
    video_path: &str,
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
) -> Result<(PathBuf, FfmpegTools), MediaPrepareError> {
    let canonical = policy
        .validate_external_read_media(Path::new(video_path))
        .map_err(MediaPrepareError::Path)?;
    let tools = FfmpegTools::detect_with(ffmpeg, ffprobe)
        .map_err(|err| MediaPrepareError::Tools(err.to_string()))?;
    Ok((canonical, tools))
}

fn media_prepare_error_result(
    err: MediaPrepareError,
    failure_code: &'static str,
    failure_message: &'static str,
) -> McpToolCallResult {
    match err {
        MediaPrepareError::Path(err) => error_tool_result(path_error_message(&err)),
        MediaPrepareError::Tools(_raw) => {
            tracing::warn!(category = "ffmpeg_detect_failed", "FFmpeg 工具检测失败");
            media_error_result(
                failure_code,
                failure_message,
                Some("请检查 FFmpeg/FFprobe 安装或设置后重试"),
            )
        }
    }
}

enum ChildReadError {
    Io(io::Error),
    TooLarge(&'static str),
}

async fn read_stream_bounded<R>(
    reader: Option<R>,
    limit: usize,
    stream: &'static str,
) -> Result<Vec<u8>, ChildReadError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let Some(mut reader) = reader else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(limit.min(64 * 1024));
    let mut buf = [0u8; 8192];
    loop {
        let read = reader.read(&mut buf).await.map_err(ChildReadError::Io)?;
        if read == 0 {
            break;
        }
        if out.len().saturating_add(read) > limit {
            return Err(ChildReadError::TooLarge(stream));
        }
        out.extend_from_slice(&buf[..read]);
    }
    Ok(out)
}

pub(crate) enum ChildRunError {
    Timeout,
    Cancelled,
    TooLarge(&'static str),
    Spawn(io::ErrorKind),
    Io(io::ErrorKind),
}

pub(crate) struct ChildOutput {
    pub(crate) stdout: Vec<u8>,
    #[allow(dead_code)]
    pub(crate) stderr: Vec<u8>,
    pub(crate) success: bool,
    pub(crate) exit_code: Option<i32>,
}

const REAP_WAIT_MAX_ATTEMPTS: usize = 16;
#[cfg(not(test))]
const REAP_WAIT_RETRY_DELAY: Duration = Duration::from_millis(20);
#[cfg(test)]
const REAP_WAIT_RETRY_DELAY: Duration = Duration::from_millis(5);

#[cfg(test)]
struct TestChildReapHook {
    entered_tx: Option<tokio::sync::oneshot::Sender<()>>,
    release_notify: Arc<tokio::sync::Notify>,
    released: Arc<AtomicBool>,
    fail_wait_attempts: std::sync::atomic::AtomicUsize,
    wait_failed_tx: Option<tokio::sync::oneshot::Sender<()>>,
    retry_release_notify: Option<Arc<tokio::sync::Notify>>,
    retry_released: Option<Arc<AtomicBool>>,
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

#[cfg(test)]
static TEST_CHILD_REAP_HOOK: std::sync::Mutex<Option<TestChildReapHook>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn set_test_child_reap_hook(hook: Option<TestChildReapHook>) {
    *TEST_CHILD_REAP_HOOK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
}

async fn reap_child_wait(
    child: &mut tokio::process::Child,
) -> io::Result<std::process::ExitStatus> {
    #[cfg(test)]
    let injected_failure = {
        let locked = TEST_CHILD_REAP_HOOK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locked.as_ref().is_some_and(|hook| {
            let mut cur = hook.fail_wait_attempts.load(Ordering::SeqCst);
            loop {
                let Some(next) = cur.checked_sub(1) else {
                    break false;
                };
                match hook.fail_wait_attempts.compare_exchange(
                    cur,
                    next,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break true,
                    Err(actual) => cur = actual,
                }
            }
        })
    };
    #[cfg(test)]
    if injected_failure {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "injected child wait failure",
        ));
    }
    child.wait().await
}

struct CancelOnDrop {
    tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.tx.take();
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(());
        }
    }
}

pub(crate) async fn run_bounded_child_with_permit(
    mut command: tokio::process::Command,
    permit: OwnedSemaphorePermit,
    timeout: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
) -> (
    Result<ChildOutput, ChildRunError>,
    Option<OwnedSemaphorePermit>,
) {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }

    let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let mut guard = CancelOnDrop {
        tx: Some(cancel_tx),
    };

    let handle = tokio::spawn(async move {
        if matches!(
            cancel_rx.try_recv(),
            Ok(()) | Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ) {
            drop(permit);
            return (Err(ChildRunError::Cancelled), None);
        }

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                drop(permit);
                return (Err(ChildRunError::Spawn(err.kind())), None);
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let run_future = async {
            let (stdout, stderr) = tokio::try_join!(
                read_stream_bounded(stdout, stdout_limit, "stdout"),
                read_stream_bounded(stderr, stderr_limit, "stderr"),
            )
            .map_err(|err| match err {
                ChildReadError::Io(err) => ChildRunError::Io(err.kind()),
                ChildReadError::TooLarge(stream) => ChildRunError::TooLarge(stream),
            })?;
            let status = child
                .wait()
                .await
                .map_err(|err| ChildRunError::Io(err.kind()))?;
            Ok::<ChildOutput, ChildRunError>(ChildOutput {
                stdout,
                stderr,
                success: status.success(),
                exit_code: status.code(),
            })
        };

        let outcome = tokio::select! {
            biased;
            _ = &mut cancel_rx => Err(ChildRunError::Cancelled),
            timed = tokio::time::timeout(timeout, run_future) => {
                match timed {
                    Ok(result) => result,
                    Err(_) => Err(ChildRunError::Timeout),
                }
            }
        };

        if outcome.is_err() {
            #[cfg(test)]
            let (
                mut entered_tx,
                release_notify,
                released,
                mut wait_failed_tx,
                retry_release_notify,
                retry_released,
                events,
            ) = {
                let mut locked = TEST_CHILD_REAP_HOOK
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match locked.as_mut() {
                    Some(hook) => (
                        hook.entered_tx.take(),
                        Some(Arc::clone(&hook.release_notify)),
                        Some(Arc::clone(&hook.released)),
                        hook.wait_failed_tx.take(),
                        hook.retry_release_notify.clone(),
                        hook.retry_released.clone(),
                        Some(Arc::clone(&hook.events)),
                    ),
                    None => (None, None, None, None, None, None, None),
                }
            };
            #[cfg(test)]
            if let (Some(release_notify), Some(released)) = (release_notify, released) {
                while !released.load(Ordering::SeqCst) {
                    let notified = release_notify.notified();
                    if let Some(tx) = entered_tx.take() {
                        let _ = tx.send(());
                    }
                    if released.load(Ordering::SeqCst) {
                        break;
                    }
                    notified.await;
                }
            }
            let mut reaped = false;
            for attempt in 0..REAP_WAIT_MAX_ATTEMPTS {
                let _ = child.kill().await;
                match reap_child_wait(&mut child).await {
                    Ok(_) => {
                        reaped = true;
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(
                            category = "reap_wait_failed",
                            attempt,
                            error_kind = ?err.kind(),
                            "子进程回收等待失败，继续重试"
                        );
                        #[cfg(test)]
                        if let (Some(notify), Some(released)) =
                            (&retry_release_notify, &retry_released)
                        {
                            while !released.load(Ordering::SeqCst) {
                                let notified = notify.notified();
                                if let Some(tx) = wait_failed_tx.take() {
                                    let _ = tx.send(());
                                }
                                if released.load(Ordering::SeqCst) {
                                    break;
                                }
                                notified.await;
                            }
                        }
                        tokio::time::sleep(REAP_WAIT_RETRY_DELAY).await;
                    }
                }
            }
            if reaped {
                #[cfg(test)]
                if let Some(events) = &events {
                    events
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push("child_reaped");
                }
                drop(permit);
                #[cfg(test)]
                if let Some(events) = &events {
                    events
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push("permit_released");
                }
            } else {
                tracing::warn!(
                    category = "reap_unconfirmed",
                    "子进程回收多次确认失败，保留并发许可避免槽位泄漏"
                );
                std::mem::forget(permit);
            }
            (outcome, None)
        } else {
            (outcome, Some(permit))
        }
    });

    match handle.await {
        Ok(result) => {
            guard.disarm();
            result
        }
        Err(_) => {
            guard.disarm();
            (Err(ChildRunError::Io(io::ErrorKind::Other)), None)
        }
    }
}

async fn extract_external_frame(
    ctx: &McpContext,
    video_path: &str,
    timestamp_sec: f64,
    max_width: u32,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let permit = match acquire_heavy_permit(ctx).await {
        Ok(permit) => permit,
        Err(result) => return Ok(result),
    };
    let policy = ctx.path_policy.clone();
    let video_path_owned = video_path.to_string();
    let (ffmpeg, ffprobe) = ffmpeg_paths(ctx);
    let prepared = tokio::task::spawn_blocking(move || {
        validate_media_and_detect_tools(&policy, &video_path_owned, ffmpeg, ffprobe)
    })
    .await;
    let (_canonical, tools) = match prepared {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => {
            return Ok(media_prepare_error_result(
                err,
                "ffmpeg_failed",
                "外部视频抽帧失败，请稍后重试",
            ));
        }
        Err(err) => {
            tracing::warn!(kind = join_error_kind(&err), "外部视频抽帧准备任务异常");
            return Ok(internal_error_result());
        }
    };

    let at_ms = (timestamp_sec * 1000.0).round();
    let at_ms = if at_ms >= u64::MAX as f64 {
        u64::MAX
    } else {
        at_ms as u64
    };
    let filter = format!(
        "scale='min({max_width},iw)':'min({MAX_PREVIEW_HEIGHT},ih)':force_original_aspect_ratio=decrease,format=rgb24"
    );
    let mut command = tokio::process::Command::new(&tools.ffmpeg);
    command
        .args(["-nostdin", "-loglevel", "error"])
        .arg("-ss")
        .arg(format!("{:.3}", at_ms as f64 / 1000.0))
        .arg("-i")
        .arg(&_canonical)
        .args(["-frames:v", "1", "-vf"])
        .arg(&filter)
        .args(["-f", "image2pipe", "-c:v", "mjpeg", "-q:v", "2", "pipe:1"]);
    let (output, permit) = match run_bounded_child_with_permit(
        command,
        permit,
        media_op_timeout(),
        MAX_IMAGE_SOURCE_BYTES,
        MAX_CHILD_STDERR_BYTES,
    )
    .await
    {
        (Ok(output), Some(permit)) => (output, permit),
        (Ok(_), None) => return Ok(internal_error_result()),
        (Err(ChildRunError::Timeout), _) => {
            tracing::warn!(category = "timeout", "外部视频抽帧超时，已终止并回收子进程");
            return Ok(media_error_result("timeout", "外部视频抽帧超时", None));
        }
        (Err(ChildRunError::Cancelled), _) => {
            tracing::warn!(
                category = "cancelled",
                "外部视频抽帧被取消，已终止并回收子进程"
            );
            return Ok(media_error_result(
                "ffmpeg_failed",
                "外部视频抽帧失败，请稍后重试",
                None,
            ));
        }
        (Err(ChildRunError::TooLarge(stream)), _) => {
            tracing::warn!(
                category = "output_too_large",
                stream,
                "外部视频抽帧子进程输出超过字节上限"
            );
            return Ok(media_error_result(
                "ffmpeg_failed",
                "外部视频抽帧失败，请稍后重试",
                None,
            ));
        }
        (Err(ChildRunError::Spawn(kind)), _) => {
            tracing::warn!(category = "spawn_failed", error_kind = ?kind, "启动 ffmpeg 抽帧失败");
            return Ok(media_error_result(
                "ffmpeg_failed",
                "外部视频抽帧失败，请检查 FFmpeg 配置",
                None,
            ));
        }
        (Err(ChildRunError::Io(kind)), _) => {
            tracing::warn!(category = "io_error", error_kind = ?kind, "外部视频抽帧子进程通信失败");
            return Ok(media_error_result(
                "ffmpeg_failed",
                "外部视频抽帧失败，请稍后重试",
                None,
            ));
        }
    };
    if !output.success || output.stdout.is_empty() {
        tracing::warn!(
            category = "ffmpeg_failed",
            exit_code = ?output.exit_code,
            stdout_empty = output.stdout.is_empty(),
            stderr_bytes = output.stderr.len(),
            "外部视频抽帧 ffmpeg 返回失败"
        );
        return Ok(media_error_result(
            "ffmpeg_failed",
            "外部视频抽帧失败，请检查视频文件后重试",
            None,
        ));
    }
    if !output.stdout.starts_with(&[0xFF, 0xD8]) {
        tracing::warn!("外部视频抽帧输出不是合法 JPEG");
        return Ok(media_error_result(
            "ffmpeg_failed",
            "外部视频抽帧失败，输出不是有效图片",
            None,
        ));
    }

    let mut meta = Map::new();
    meta.insert("source".into(), json!("external_video"));
    meta.insert("video_path".into(), json!(video_path));
    meta.insert("timestamp_sec".into(), json!(timestamp_sec));
    let bytes = output.stdout;
    let join = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        match build_preview_result(&bytes, max_width, meta) {
            Ok(result) => result,
            Err(failure) => failure.into_tool_result(),
        }
    })
    .await;
    match join {
        Ok(result) => Ok(result),
        Err(err) => {
            tracing::warn!(kind = join_error_kind(&err), "外部视频预览解码后台任务异常");
            Ok(internal_error_result())
        }
    }
}
fn is_attached_pic(stream: &Value) -> bool {
    stream["disposition"]["attached_pic"].as_i64() == Some(1)
}

fn select_video_stream(json_value: &Value) -> Option<&Value> {
    let streams = json_value["streams"].as_array()?;
    streams
        .iter()
        .find(|stream| stream["codec_type"] == "video" && !is_attached_pic(stream))
        .or_else(|| {
            streams
                .iter()
                .find(|stream| stream["codec_type"] == "video")
        })
}

fn parse_duration_secs(value: &Value) -> Option<f64> {
    value
        .as_str()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs >= 0.0)
}

fn normalize_probe_token(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(|raw| raw.trim().to_ascii_lowercase())
        .filter(|token| !token.is_empty())
}

fn audio_stream_from_json(json_value: &Value) -> Option<&Value> {
    let streams = json_value["streams"].as_array()?;
    let mut first_audio = None;
    for stream in streams {
        if stream["codec_type"] != "audio" {
            continue;
        }
        if stream["disposition"]["default"].as_i64() == Some(1) {
            return Some(stream);
        }
        if first_audio.is_none() {
            first_audio = Some(stream);
        }
    }
    first_audio
}

fn parse_ratio(raw: &str) -> Option<f64> {
    let text = raw.trim();
    if let Some((num, den)) = text.split_once('/') {
        let num: f64 = num.trim().parse().ok()?;
        let den: f64 = den.trim().parse().ok()?;
        (den != 0.0).then_some(num / den)
    } else {
        text.parse().ok()
    }
}

fn effective_fps(stream: &Value) -> f64 {
    ["avg_frame_rate", "r_frame_rate"]
        .iter()
        .filter_map(|key| stream[*key].as_str())
        .find_map(|raw| {
            parse_ratio(raw).filter(|value| value.is_finite() && *value > 0.0 && *value <= 1000.0)
        })
        .unwrap_or(0.0)
}

fn subtitle_streams_from_json(json_value: &Value) -> Vec<SubtitleStreamInfo> {
    let Some(streams) = json_value["streams"].as_array() else {
        return Vec::new();
    };
    let mut result = Vec::new();
    let mut subtitle_index = 0usize;
    for (position, stream) in streams.iter().enumerate() {
        if stream["codec_type"].as_str() != Some("subtitle") {
            continue;
        }
        let codec_name = stream["codec_name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let kind = SubtitleStreamKind::from_codec_name(&codec_name);
        let tags = &stream["tags"];
        let language = tags["language"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToString::to_string);
        let title = tags["title"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(ToString::to_string);
        let disposition = &stream["disposition"];
        let is_default = disposition["default"].as_i64().unwrap_or(0) == 1;
        let is_forced = disposition["forced"].as_i64().unwrap_or(0) == 1;
        let stream_index = stream["index"]
            .as_u64()
            .map(|value| value as usize)
            .unwrap_or(position);
        result.push(SubtitleStreamInfo {
            stream_index,
            subtitle_index,
            codec_name,
            kind,
            language,
            title,
            is_default,
            is_forced,
        });
        subtitle_index += 1;
    }
    result
}

fn parse_probe_output(video_path: &str, stdout: &[u8]) -> Result<Value, &'static str> {
    let json_value: Value = match serde_json::from_slice(stdout) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(error = %err, "ffprobe 输出不是合法 JSON");
            return Err("invalid_json");
        }
    };
    let Some(stream) = select_video_stream(&json_value) else {
        tracing::warn!("ffprobe 输出中未找到视频流");
        return Err("missing_video_stream");
    };
    let width = stream["width"].as_u64().unwrap_or(0) as u32;
    let height = stream["height"].as_u64().unwrap_or(0) as u32;
    if width == 0 || height == 0 {
        tracing::warn!(width, height, "ffprobe 未返回有效分辨率");
        return Err("invalid_dimensions");
    }
    let duration_ms = parse_duration_secs(&json_value["format"]["duration"])
        .or_else(|| parse_duration_secs(&stream["duration"]))
        .map(|secs| {
            let ms = (secs * 1000.0).round();
            if ms >= u64::MAX as f64 {
                u64::MAX
            } else {
                ms as u64
            }
        })
        .unwrap_or(0);
    let fps = effective_fps(stream);
    let pix_fmt = stream["pix_fmt"].as_str().map(ToString::to_string);
    let bit_depth = pix_fmt.as_deref().and_then(bit_depth_from_pix_fmt);
    let subtitle_streams = subtitle_streams_from_json(&json_value);
    let subtitle_count = subtitle_streams.len();
    let container = normalize_probe_token(&json_value["format"]["format_name"]);
    let audio_codec = audio_stream_from_json(&json_value)
        .and_then(|audio| normalize_probe_token(&audio["codec_name"]));
    Ok(json!({
        "video_path": video_path,
        "width": width,
        "height": height,
        "duration_ms": duration_ms,
        "fps": fps,
        "bit_depth": bit_depth,
        "codec": stream["codec_name"].as_str().map(ToString::to_string),
        "pix_fmt": pix_fmt,
        "container": container,
        "audio_codec": audio_codec,
        "subtitle_stream_count": subtitle_count,
        "subtitle_streams": subtitle_streams,
    }))
}

async fn handle_probe_video(
    ctx: &McpContext,
    args: Value,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let args = arguments_object(args)?;
    let video_path = required_string(&args, "video_path")?;
    let permit = match acquire_heavy_permit(ctx).await {
        Ok(permit) => permit,
        Err(result) => return Ok(result),
    };
    let policy = ctx.path_policy.clone();
    let video_path_for_prepare = video_path.clone();
    let (ffmpeg, ffprobe) = ffmpeg_paths(ctx);
    let prepared = tokio::task::spawn_blocking(move || {
        validate_media_and_detect_tools(&policy, &video_path_for_prepare, ffmpeg, ffprobe)
    })
    .await;
    let (canonical, tools) = match prepared {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => {
            return Ok(media_prepare_error_result(
                err,
                "probe_failed",
                "视频探测失败，请稍后重试",
            ));
        }
        Err(err) => {
            tracing::warn!(kind = join_error_kind(&err), "视频探测准备任务异常");
            return Ok(internal_error_result());
        }
    };

    let mut command = tokio::process::Command::new(&tools.ffprobe);
    command
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            "-i",
        ])
        .arg(&canonical);
    let (output, permit) = match run_bounded_child_with_permit(
        command,
        permit,
        media_op_timeout(),
        MAX_PROBE_STDOUT_BYTES,
        MAX_CHILD_STDERR_BYTES,
    )
    .await
    {
        (Ok(output), Some(permit)) => (output, permit),
        (Ok(_), None) => return Ok(internal_error_result()),
        (Err(ChildRunError::Timeout), _) => {
            tracing::warn!(category = "timeout", "视频探测超时，已终止并回收子进程");
            return Ok(media_error_result("timeout", "视频探测超时", None));
        }
        (Err(ChildRunError::Cancelled), _) => {
            tracing::warn!(category = "cancelled", "视频探测被取消，已终止并回收子进程");
            return Ok(media_error_result(
                "probe_failed",
                "视频探测失败，请稍后重试",
                None,
            ));
        }
        (Err(ChildRunError::TooLarge(stream)), _) => {
            tracing::warn!(
                category = "output_too_large",
                stream,
                "ffprobe 输出超过字节上限"
            );
            return Ok(media_error_result(
                "probe_failed",
                "视频探测失败，请稍后重试",
                None,
            ));
        }
        (Err(ChildRunError::Spawn(kind)), _) => {
            tracing::warn!(category = "spawn_failed", error_kind = ?kind, "启动 ffprobe 失败");
            return Ok(media_error_result(
                "probe_failed",
                "视频探测失败，请检查 FFprobe 配置",
                None,
            ));
        }
        (Err(ChildRunError::Io(kind)), _) => {
            tracing::warn!(category = "io_error", error_kind = ?kind, "视频探测子进程通信失败");
            return Ok(media_error_result(
                "probe_failed",
                "视频探测失败，请稍后重试",
                None,
            ));
        }
    };
    if !output.success {
        tracing::warn!(
            category = "probe_failed",
            exit_code = ?output.exit_code,
            stderr_bytes = output.stderr.len(),
            "ffprobe 探测返回失败"
        );
        return Ok(media_error_result(
            "probe_failed",
            "视频探测失败，请检查视频文件后重试",
            None,
        ));
    }
    let stdout = output.stdout;
    let video_path_for_meta = video_path;
    let join = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        parse_probe_output(&video_path_for_meta, &stdout)
    })
    .await;
    match join {
        Ok(Ok(value)) => Ok(json_tool_result(&value)),
        Ok(Err(reason)) => {
            tracing::warn!(reason, "视频探测结果解析失败");
            Ok(media_error_result(
                "probe_failed",
                "视频探测失败，请检查视频文件后重试",
                None,
            ))
        }
        Err(err) => {
            tracing::warn!(kind = join_error_kind(&err), "视频探测解析后台任务异常");
            Ok(internal_error_result())
        }
    }
}

fn validate_language_code(raw: &str) -> Result<String, McpToolDispatchError> {
    let code = raw.trim();
    if code.is_empty() {
        return Err(invalid_params("language 不能为空"));
    }
    if code.len() > 64
        || !code
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(invalid_params(
            "language 代码非法（仅允许 ASCII 字母、数字、下划线和连字符）",
        ));
    }
    Ok(code.to_string())
}

fn parse_spellcheck_cues(
    value: Option<&Value>,
) -> Result<Vec<(usize, String)>, McpToolDispatchError> {
    let Some(value) = value else {
        return Err(invalid_params("缺少必填参数 cues"));
    };
    let Some(items) = value.as_array() else {
        return Err(invalid_params("参数 cues 必须是数组"));
    };
    if items.len() > MAX_SPELLCHECK_CUES {
        return Err(invalid_params(format!(
            "cues 条目数 {} 超过上限 {MAX_SPELLCHECK_CUES}",
            items.len()
        )));
    }
    let mut cues = Vec::with_capacity(items.len());
    for (position, item) in items.iter().enumerate() {
        let Some(object) = item.as_object() else {
            return Err(invalid_params(format!("cues[{position}] 必须是对象")));
        };
        let index = object
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| invalid_params(format!("cues[{position}].index 必须是非负整数")))?;
        let text = object
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_params(format!("cues[{position}].text 必须是字符串")))?;
        if text.chars().count() > MAX_SPELLCHECK_CUE_CHARS {
            return Err(invalid_params(format!(
                "cues[{position}].text 超过单条 {MAX_SPELLCHECK_CUE_CHARS} 字符上限"
            )));
        }
        cues.push((index, text.to_string()));
    }
    Ok(cues)
}

fn dictionary_dir_for_state(state: &AppState) -> PathBuf {
    let default_data_dir = state
        .default_tasks_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state.default_tasks_root.clone());
    resolve_dictionary_dir(&state.exe_dir, &default_data_dir, cfg!(not(test)))
}

#[derive(Debug)]
struct SpellcheckError {
    code: &'static str,
    message: String,
    hint: String,
}

impl SpellcheckError {
    fn new(code: &'static str, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: hint.into(),
        }
    }

    fn dictionary_missing(language: &str) -> Self {
        Self::new(
            "dictionary_missing",
            format!("词典 {language} 尚未安装"),
            "请先在桌面端校对工作台下载该语言 .dic 词典后重试",
        )
    }

    fn to_tool_result(&self, language: &str) -> McpToolCallResult {
        let payload = json!({
            "error": self.code,
            "language": language,
            "message": self.message,
            "hint": self.hint,
        });
        error_tool_result(payload.to_string())
    }
}

fn spellcheck_failure_result(
    language: &str,
    code: &str,
    message: &str,
    hint: &str,
) -> McpToolCallResult {
    let payload = json!({
        "error": code,
        "language": language,
        "message": message,
        "hint": hint,
    });
    error_tool_result(payload.to_string())
}

fn spellcheck_blocking(
    language: String,
    cues: Vec<(usize, String)>,
    dictionary_dir: PathBuf,
    stop: Arc<AtomicBool>,
) -> Result<Value, SpellcheckError> {
    if stop.load(Ordering::SeqCst) {
        return Ok(json!({
            "language": language,
            "cue_count": cues.len(),
            "issue_count": 0,
            "issues": [],
            "truncated": false,
            "stopped": true,
        }));
    }
    let dictionary_path = dictionary_dir.join(format!("{language}.dic"));
    let file = match File::open(&dictionary_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(SpellcheckError::dictionary_missing(&language));
        }
        Err(err) => {
            tracing::warn!(category = "io_error", error_kind = ?err.kind(), "打开词典文件失败");
            return Err(SpellcheckError::new(
                "io",
                "读取词典失败",
                "请检查词典目录权限后重试",
            ));
        }
    };
    if file
        .metadata()
        .map(|meta| meta.len() > MAX_DICTIONARY_BYTES as u64)
        .unwrap_or(false)
    {
        return Err(SpellcheckError::new(
            "dictionary_too_large",
            format!("词典 {language} 超过安全大小上限"),
            "请重新下载或替换该语言词典",
        ));
    }
    let raw = match read_file_bounded(file, MAX_DICTIONARY_BYTES) {
        Ok(raw) => raw,
        Err(BoundedReadError::TooLarge) => {
            return Err(SpellcheckError::new(
                "dictionary_too_large",
                format!("词典 {language} 超过安全大小上限"),
                "请重新下载或替换该语言词典",
            ));
        }
        Err(BoundedReadError::Io(err)) => {
            tracing::warn!(category = "io_error", error_kind = ?err.kind(), "读取词典失败");
            return Err(SpellcheckError::new(
                "io",
                "读取词典失败",
                "请检查词典目录权限后重试",
            ));
        }
    };
    let text = String::from_utf8_lossy(&raw);
    let dictionary = DictionaryData::from_dic_text(&text);
    if dictionary.word_count() == 0 {
        return Err(SpellcheckError::new(
            "parse",
            format!("词典 {language} 内容为空或格式无效"),
            "请重新下载该语言词典",
        ));
    }
    if stop.load(Ordering::SeqCst) {
        return Ok(json!({
            "language": language,
            "cue_count": cues.len(),
            "issue_count": 0,
            "issues": [],
            "truncated": false,
            "stopped": true,
        }));
    }
    let ignored = load_ignored_words(&dictionary_dir.join("ignored_words.txt"));
    let mut issues: Vec<SpellcheckIssueDto> = Vec::new();
    let mut truncated = false;
    let mut stopped = false;
    'cues: for (position, (cue_index, cue_text)) in cues.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            stopped = true;
            break;
        }
        if issues.len() >= MAX_SPELLCHECK_ISSUES {
            truncated = true;
            break;
        }
        let effective_index = if *cue_index > 0 {
            *cue_index
        } else {
            position + 1
        };
        for (word, start_char, end_char) in extract_words(cue_text) {
            if stop.load(Ordering::Relaxed) {
                stopped = true;
                break 'cues;
            }
            if issues.len() >= MAX_SPELLCHECK_ISSUES {
                truncated = true;
                break 'cues;
            }
            let lower = word.to_lowercase();
            if lower.is_empty() || dictionary.contains(&lower) || ignored.contains(&lower) {
                continue;
            }
            let suggestions = dictionary.suggest(&word, 5);
            issues.push(SpellcheckIssueDto {
                cue_index: effective_index,
                word,
                start_char,
                end_char,
                suggestions,
            });
        }
    }
    let issue_count = issues.len();
    Ok(json!({
        "language": language,
        "cue_count": cues.len(),
        "issue_count": issue_count,
        "issues": issues,
        "truncated": truncated,
        "stopped": stopped,
    }))
}

async fn handle_spellcheck_subtitles(
    ctx: &McpContext,
    args: Value,
) -> Result<McpToolCallResult, McpToolDispatchError> {
    let args = arguments_object(args)?;
    let language = validate_language_code(&required_string(&args, "language")?)?;
    let cues = parse_spellcheck_cues(args.get("cues"))?;
    let total_text_bytes: usize = cues.iter().map(|(_, text)| text.len()).sum();
    if total_text_bytes > MAX_SPELLCHECK_TEXT_BYTES {
        return Ok(spellcheck_failure_result(
            &language,
            "input_too_large",
            "待检查字幕文本超过 256 KiB 安全上限",
            "请减少 cues 数量或缩短单条文本后重试",
        ));
    }
    let permit = match acquire_heavy_permit(ctx).await {
        Ok(permit) => permit,
        Err(_) => {
            return Ok(spellcheck_failure_result(
                &language,
                "busy",
                "重型媒体任务繁忙（并发已达上限），请稍后重试",
                "请稍后重试",
            ));
        }
    };
    let dictionary_dir = dictionary_dir_for_state(&ctx.state);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_task = Arc::clone(&stop);
    let language_for_task = language.clone();
    let join = tokio::task::spawn_blocking(move || -> Result<Value, SpellcheckError> {
        let _permit = permit;
        spellcheck_blocking(language_for_task, cues, dictionary_dir, stop_for_task)
    });
    match tokio::time::timeout(media_op_timeout(), join).await {
        Ok(Ok(Ok(value))) => Ok(json_tool_result(&value)),
        Ok(Ok(Err(err))) => Ok(err.to_tool_result(&language)),
        Ok(Err(err)) => {
            tracing::warn!(kind = join_error_kind(&err), "拼写检查后台任务异常");
            Ok(spellcheck_failure_result(
                &language,
                "internal",
                "拼写检查后台任务异常终止",
                "请稍后重试",
            ))
        }
        Err(_) => {
            stop.store(true, Ordering::SeqCst);
            tracing::warn!("拼写检查超时，已通知后台任务停止");
            Ok(spellcheck_failure_result(
                &language,
                "timeout",
                "拼写检查超时",
                "请减少 cues 数量或单条文本长度后重试",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, RwLock};

    use sha2::{Digest, Sha256};

    use crate::dto::Settings;
    use crate::event_sink::{EventSink, NoopEventSink};
    use crate::mcp::auth::default_allowed_hosts;
    use crate::mcp::{
        build_default_tool_registry, McpAccessMode, McpAuthSnapshot, McpToolDispatcher,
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
                "/tmp/opencode/mcp-3-2b-{name}-{}-{seq}",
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

        async fn call_tool_raw(&self, name: &str, arguments: Value) -> Value {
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
            response["result"].clone()
        }

        async fn call_tool_ok(&self, name: &str, arguments: Value) -> Value {
            let result = self.call_tool_raw(name, arguments).await;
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
            let result = self.call_tool_raw(name, arguments).await;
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

    fn write_text(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("创建父目录失败");
        }
        fs::write(path, text).expect("写入测试文件失败");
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

    fn sha256_hex(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    fn write_test_jpeg(path: &Path, width: u32, height: u32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("创建测试 JPEG 父目录失败");
        }
        let image = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 0x80])
        });
        let mut bytes = Vec::new();
        let mut encoder =
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, JPEG_PREVIEW_QUALITY);
        encoder.encode_image(&image).expect("生成测试 JPEG 失败");
        fs::write(path, bytes).expect("写入测试 JPEG 失败");
    }

    #[cfg(unix)]
    fn write_executable_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        write_text(path, body);
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .expect("设置测试脚本可执行权限失败");
    }

    #[cfg(unix)]
    fn shell_quote(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
    }

    fn count_available_permits(ctx: &McpContext) -> usize {
        ctx.heavy_op_semaphore.available_permits()
    }

    struct CountingReader<R> {
        inner: R,
        bytes_read: usize,
    }

    impl<R: Read> Read for CountingReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let read = self.inner.read(buf)?;
            self.bytes_read += read;
            Ok(read)
        }
    }

    impl<R: Seek> Seek for CountingReader<R> {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[tokio::test]
    async fn tools_list_exposes_ten_readonly_tools_in_both_access_modes() {
        let (_root, env) =
            start_test_server("tools-list", Settings::default(), McpAccessMode::ReadOnly).await;

        let expected_names = [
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
        let registry = build_default_tool_registry();
        assert_eq!(
            registry.len(),
            expected_names.len() + expected_control_names.len()
        );
        for name in expected_names {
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

        for mode in [McpAccessMode::ReadOnly, McpAccessMode::ReadWrite] {
            env.set_access_mode(mode);
            let tools = env.list_tools().await;
            assert_eq!(
                tools.len(),
                expected_names.len() + expected_control_names.len()
            );
            let by_name: BTreeMap<&str, &Value> = tools
                .iter()
                .filter_map(|tool| Some((tool["name"].as_str()?, tool)))
                .collect();
            for name in expected_names {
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
                assert_eq!(
                    tool["annotations"],
                    json!({
                        "readOnlyHint": false,
                        "destructiveHint": name != "start_task",
                    }),
                    "工具 {name} annotations 不符合读写控制约束"
                );
                assert_eq!(tool["inputSchema"]["type"], "object");
                assert!(
                    !tool["description"].as_str().unwrap_or_default().is_empty(),
                    "工具 {name} 缺少描述"
                );
            }
            assert!(by_name["read_task_results"]["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .contains(&json!("task_id")));
            assert!(by_name["probe_video"]["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .contains(&json!("video_path")));
            assert!(by_name["load_subtitle_file"]["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .contains(&json!("path")));
            let spell_required = by_name["spellcheck_subtitles"]["inputSchema"]["required"]
                .as_array()
                .unwrap();
            assert!(spell_required.contains(&json!("language")));
            assert!(spell_required.contains(&json!("cues")));
            assert_eq!(
                by_name["spellcheck_subtitles"]["inputSchema"]["properties"]["cues"]["maxItems"],
                MAX_SPELLCHECK_CUES
            );
            assert_eq!(
                by_name["load_subtitle_file"]["inputSchema"]["properties"]["limit"]["maximum"],
                MAX_SUBTITLE_LIMIT
            );
        }

        env.shutdown().await;
    }

    #[tokio::test]
    async fn read_task_results_filters_failed_batches_and_reports_corrupted_lines() {
        let (root, env) =
            start_test_server("task-results", Settings::default(), McpAccessMode::ReadOnly).await;
        let task_dir = root.path().join("tasks/task-results");
        let result_lines = [
            result_line(
                0,
                1,
                1,
                vec![json!({"id": 1, "zh": "成功 1", "en": "ok 1"})],
            ),
            result_line(
                1,
                2,
                2,
                vec![json!({"id": 2, "zh": "[OCR_FAILED]", "en": ""})],
            ),
            result_line(
                2,
                3,
                3,
                vec![json!({"id": 3, "zh": "成功 3", "en": "ok 3"})],
            ),
            result_line(
                3,
                4,
                4,
                vec![json!({"id": 4, "zh": "", "en": "[OCR_FAILED]"})],
            ),
        ];
        let mut jsonl = result_lines.join("\n");
        jsonl.push_str("\n{\"batch_index\":4,\"first_id\":5");
        write_text(&task_dir.join("results.jsonl"), &jsonl);

        let all = env
            .call_tool_ok("read_task_results", json!({"task_id": "task-results"}))
            .await;
        assert_eq!(all["kind"], "results");
        assert_eq!(all["exists"], true);
        assert_eq!(all["total_batches"], 4);
        assert_eq!(all["total_matched"], 4);
        assert_eq!(all["returned"], 4);
        assert_eq!(all["limit"], DEFAULT_RESULTS_LIMIT);
        assert_eq!(all["has_more"], false);
        assert_eq!(all["corrupted_lines"], 1);
        assert_eq!(all["batches"].as_array().unwrap().len(), 4);
        assert_eq!(all["batches"][0]["batch_index"], 0);
        assert_eq!(all["batches"][3]["batch_index"], 3);

        let failed = env
            .call_tool_ok(
                "read_task_results",
                json!({"task_id": "task-results", "only_failed": true}),
            )
            .await;
        assert_eq!(failed["total_matched"], 2);
        assert_eq!(failed["returned"], 2);
        assert_eq!(failed["corrupted_lines"], 1);
        let failed_indices: Vec<u64> = failed["batches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|batch| batch["batch_index"].as_u64().unwrap())
            .collect();
        assert_eq!(failed_indices, vec![1, 3]);

        let page1 = env
            .call_tool_ok(
                "read_task_results",
                json!({
                    "task_id": "task-results",
                    "batch_from": 1,
                    "batch_to": 3,
                    "limit": 1
                }),
            )
            .await;
        assert_eq!(page1["total_matched"], 3);
        assert_eq!(page1["returned"], 1);
        assert_eq!(page1["has_more"], true);
        assert_eq!(page1["next_batch_from"], 2);
        assert_eq!(page1["batches"][0]["batch_index"], 1);

        let page2 = env
            .call_tool_ok(
                "read_task_results",
                json!({
                    "task_id": "task-results",
                    "batch_from": page1["next_batch_from"],
                    "batch_to": 3,
                    "limit": 1
                }),
            )
            .await;
        assert_eq!(page2["next_batch_from"], 3);
        assert_eq!(page2["batches"][0]["batch_index"], 2);

        let page3 = env
            .call_tool_ok(
                "read_task_results",
                json!({
                    "task_id": "task-results",
                    "batch_from": page2["next_batch_from"],
                    "batch_to": 3,
                    "limit": 1
                }),
            )
            .await;
        assert_eq!(page3["has_more"], false);
        assert_eq!(page3["next_batch_from"], Value::Null);
        assert_eq!(page3["batches"][0]["batch_index"], 3);

        let clamped = env
            .call_tool_ok(
                "read_task_results",
                json!({"task_id": "task-results", "limit": 999}),
            )
            .await;
        assert_eq!(clamped["limit"], MAX_RESULTS_LIMIT);

        let bad_range = env
            .call_tool_rpc_error(
                "read_task_results",
                json!({"task_id": "task-results", "batch_from": 3, "batch_to": 1}),
            )
            .await;
        assert_eq!(bad_range["code"], -32602);

        let traversal = env
            .call_tool_error_result("read_task_results", json!({"task_id": "../outside"}))
            .await;
        assert!(
            traversal.contains("路径安全校验失败"),
            "路径穿越应被拒绝：{traversal}"
        );

        env.shutdown().await;
    }

    #[tokio::test]
    async fn read_task_results_paginates_output_srt_on_utf8_boundaries() {
        let (root, env) =
            start_test_server("task-srt", Settings::default(), McpAccessMode::ReadOnly).await;
        let tools = env.list_tools().await;
        let read_tool = tools
            .iter()
            .find(|tool| tool["name"] == "read_task_results")
            .expect("tools/list 缺少 read_task_results");
        assert_eq!(
            read_tool["inputSchema"]["properties"]["max_bytes"]["minimum"],
            MIN_SRT_MAX_BYTES
        );
        assert_eq!(
            read_tool["inputSchema"]["properties"]["max_bytes"]["maximum"],
            MAX_SRT_MAX_BYTES
        );

        let task_dir = root.path().join("tasks/task-results");
        let srt_path = task_dir.join("output.srt");
        let srt = "\u{feff}1\r\n00:00:00,000 --> 00:00:01,000\r\n你好，世界！字幕分段测试。\r\n\r\n2\r\n00:00:01,000 --> 00:00:02,500\r\n第二段：中文与 ASCII 混排。\r\n";
        write_text(&srt_path, srt);

        let mut offset = 0usize;
        let mut rebuilt = String::new();
        let mut pages = 0usize;
        loop {
            let page = env
                .call_tool_ok(
                    "read_task_results",
                    json!({
                        "task_id": "task-results",
                        "kind": "srt",
                        "byte_offset": offset,
                        "max_bytes": 7
                    }),
                )
                .await;
            assert_eq!(page["exists"], true);
            assert_eq!(page["total_bytes"], srt.len());
            assert_eq!(page["byte_offset"], offset);
            let content = page["content"].as_str().expect("srt 分段缺少 content");
            assert!(!content.is_empty(), "每个分页都应至少返回一个完整字符");
            rebuilt.push_str(content);
            pages += 1;
            let next_offset = page["next_offset"].as_u64().unwrap() as usize;
            assert!(srt.is_char_boundary(next_offset));
            assert!(next_offset > offset, "分页必须推进偏移");
            let has_more = page["has_more"].as_bool().unwrap();
            assert_eq!(has_more, next_offset < srt.len());
            offset = next_offset;
            if !has_more {
                break;
            }
            assert!(pages < 200, "SRT 分页次数异常，可能存在死循环");
        }
        assert_eq!(rebuilt, srt);
        assert!(pages > 5);

        let chinese_start = srt.find('你').expect("测试文本缺少多字节字符");
        let inside_char = chinese_start + 1;
        let boundary_page = env
            .call_tool_ok(
                "read_task_results",
                json!({
                    "task_id": "task-results",
                    "kind": "srt",
                    "byte_offset": inside_char,
                    "max_bytes": 6
                }),
            )
            .await;
        let boundary_offset = boundary_page["byte_offset"].as_u64().unwrap() as usize;
        assert!(boundary_offset > inside_char);
        assert!(srt.is_char_boundary(boundary_offset));
        let boundary_content = boundary_page["content"].as_str().unwrap();
        assert_eq!(
            boundary_content,
            &srt[boundary_offset..boundary_offset + boundary_content.len()]
        );
        assert!(boundary_content.starts_with('好'));

        let large = "a".repeat(70 * 1024);
        write_text(&srt_path, &large);
        let capped = env
            .call_tool_ok(
                "read_task_results",
                json!({
                    "task_id": "task-results",
                    "kind": "srt",
                    "byte_offset": 0,
                    "max_bytes": 100_000
                }),
            )
            .await;
        assert_eq!(capped["total_bytes"], large.len());
        assert_eq!(capped["byte_offset"], 0);
        assert_eq!(capped["next_offset"], MAX_SRT_MAX_BYTES);
        assert_eq!(capped["has_more"], true);
        assert_eq!(capped["content"].as_str().unwrap().len(), MAX_SRT_MAX_BYTES);

        let emoji_srt = "\u{1f600}".repeat(5);
        write_text(&srt_path, &emoji_srt);
        for bad_max_bytes in [0usize, 1, 2, 3] {
            let error = env
                .call_tool_rpc_error(
                    "read_task_results",
                    json!({
                        "task_id": "task-results",
                        "kind": "srt",
                        "byte_offset": 0,
                        "max_bytes": bad_max_bytes
                    }),
                )
                .await;
            assert_eq!(
                error["code"], -32602,
                "max_bytes={bad_max_bytes} 应返回参数错误：{error}"
            );
        }

        let mut emoji_offset = 0usize;
        let mut rebuilt_emoji = String::new();
        let mut emoji_pages = 0usize;
        loop {
            let page = env
                .call_tool_ok(
                    "read_task_results",
                    json!({
                        "task_id": "task-results",
                        "kind": "srt",
                        "byte_offset": emoji_offset,
                        "max_bytes": 4
                    }),
                )
                .await;
            assert_eq!(page["byte_offset"], emoji_offset);
            let content = page["content"].as_str().expect("缺少 content");
            assert!(
                content.len() <= 4,
                "max_bytes=4 时返回超过预算：{}",
                content.len()
            );
            assert_eq!(content, "\u{1f600}");
            rebuilt_emoji.push_str(content);
            let next_offset = page["next_offset"].as_u64().unwrap() as usize;
            assert!(emoji_srt.is_char_boundary(next_offset));
            assert!(next_offset > emoji_offset, "分页游标必须推进");
            let has_more = page["has_more"].as_bool().unwrap();
            assert_eq!(has_more, next_offset < emoji_srt.len());
            emoji_offset = next_offset;
            emoji_pages += 1;
            if !has_more {
                break;
            }
            assert!(emoji_pages < 20, "emoji 分页疑似死循环");
        }
        assert_eq!(emoji_pages, 5);
        assert_eq!(emoji_offset, emoji_srt.len());
        assert_eq!(rebuilt_emoji, emoji_srt);

        // 反例 1：文件取长度后被截短，byte_offset 处实际读到 0 字节时绝不返回 has_more=true 零进展页。
        let mut short_cursor = Cursor::new(b"abcd".to_vec());
        let short_page =
            read_srt_page(&mut short_cursor, 8, 4, 4).expect("短读到 0 字节应平稳结束而不报错");
        assert_eq!(short_page.byte_offset, 4);
        assert_eq!(short_page.next_offset, 4);
        assert!(!short_page.has_more);
        assert!(short_page.content.is_empty());

        // 反例 2：`A😀` 截掉末字节保留旧长度，已达 EOF 且末尾为不完整 UTF-8 时必须返回稳定错误。
        let full_emoji = "A\u{1f600}";
        let truncated_bytes = full_emoji.as_bytes()[..full_emoji.len() - 1].to_vec();
        let mut truncated_cursor = Cursor::new(truncated_bytes.clone());
        for max_bytes in [4usize, 8usize] {
            let err = read_srt_page(&mut truncated_cursor, full_emoji.len(), 0, max_bytes)
                .err()
                .expect("EOF 残留不完整 UTF-8 必须返回 InvalidUtf8 错误");
            assert!(matches!(err, SrtReadError::InvalidUtf8));
        }
        fs::write(&srt_path, &truncated_bytes).expect("写入截断 UTF-8 测试文件失败");
        let bad_srt_text = env
            .call_tool_error_result(
                "read_task_results",
                json!({
                    "task_id": "task-results",
                    "kind": "srt",
                    "byte_offset": 0,
                    "max_bytes": 4
                }),
            )
            .await;
        let bad_srt_err: Value =
            serde_json::from_str(&bad_srt_text).expect("截断 UTF-8 错误应返回结构化 JSON");
        assert_eq!(bad_srt_err["error"], "invalid_utf8");

        env.shutdown().await;
    }

    #[tokio::test]
    async fn read_task_results_resource_limits_bounded_srt_window_and_streaming_jsonl() {
        let (root, env) = start_test_server(
            "resource-limits",
            Settings::default(),
            McpAccessMode::ReadOnly,
        )
        .await;
        let large_srt = "你好abc\u{1f600}".repeat(12_000);
        let total_bytes = large_srt.len();
        assert!(total_bytes > 128 * 1024);

        let mut reader = CountingReader {
            inner: Cursor::new(large_srt.as_bytes().to_vec()),
            bytes_read: 0,
        };
        let request_offset = 50_001usize;
        let page = read_srt_page(&mut reader, total_bytes, request_offset, MAX_SRT_MAX_BYTES)
            .expect("大 SRT 有界窗口读取失败");
        assert!(
            reader.bytes_read <= MAX_SRT_MAX_BYTES + MAX_UTF8_LOOKAHEAD_BYTES,
            "读取大文件时越过有界窗口：{} 字节",
            reader.bytes_read
        );
        assert!(page.content.len() <= MAX_SRT_MAX_BYTES);
        assert!(page.byte_offset >= request_offset);
        assert!(page.next_offset > page.byte_offset);
        assert_eq!(
            page.content,
            &large_srt[page.byte_offset..page.next_offset],
            "窗口内容必须与源字幕切片一致"
        );
        assert!(page.has_more);

        let task_dir = root.path().join("tasks/task-limits");
        let srt_path = task_dir.join("output.srt");
        write_text(&srt_path, &large_srt);
        let http_offset = total_bytes / 2;
        let response = env
            .call_tool_ok(
                "read_task_results",
                json!({
                    "task_id": "task-limits",
                    "kind": "srt",
                    "byte_offset": http_offset,
                    "max_bytes": MAX_SRT_MAX_BYTES
                }),
            )
            .await;
        assert_eq!(response["exists"], true);
        assert_eq!(response["total_bytes"], total_bytes);
        let returned_offset = response["byte_offset"].as_u64().unwrap() as usize;
        let next_offset = response["next_offset"].as_u64().unwrap() as usize;
        assert!(returned_offset >= http_offset);
        assert!(next_offset > returned_offset);
        assert!(next_offset - returned_offset <= MAX_SRT_MAX_BYTES);
        assert_eq!(
            response["content"].as_str().unwrap(),
            &large_srt[returned_offset..next_offset]
        );
        assert_eq!(response["has_more"], next_offset < total_bytes);

        let jsonl_task_dir = root.path().join("tasks/task-jsonl-limits");
        let jsonl_path = jsonl_task_dir.join("results.jsonl");
        let first_line = result_line(
            0,
            1,
            1,
            vec![json!({"id": 1, "zh": "成功 1", "en": "ok 1"})],
        );
        let huge_line = format!(
            "{{\"batch_index\":1,\"pad\":\"{}\"}}",
            "x".repeat(MAX_JSONL_LINE_BYTES + 128)
        );
        let last_line = result_line(
            2,
            2,
            2,
            vec![json!({"id": 2, "zh": "成功 2", "en": "ok 2"})],
        );
        write_text(
            &jsonl_path,
            &format!("{first_line}\n{huge_line}\n{last_line}\n"),
        );
        let first_page = env
            .call_tool_ok(
                "read_task_results",
                json!({"task_id": "task-jsonl-limits", "limit": 1}),
            )
            .await;
        assert_eq!(first_page["total_batches"], 2);
        assert_eq!(first_page["total_matched"], 2);
        assert_eq!(first_page["corrupted_lines"], 1);
        assert_eq!(first_page["returned"], 1);
        assert_eq!(first_page["has_more"], true);
        assert_eq!(first_page["next_batch_from"], 1);
        assert_eq!(first_page["batches"][0]["batch_index"], 0);

        let second_page = env
            .call_tool_ok(
                "read_task_results",
                json!({
                    "task_id": "task-jsonl-limits",
                    "batch_from": first_page["next_batch_from"],
                    "limit": 5
                }),
            )
            .await;
        assert_eq!(second_page["total_batches"], 2);
        assert_eq!(second_page["total_matched"], 1);
        assert_eq!(second_page["corrupted_lines"], 1);
        assert_eq!(second_page["returned"], 1);
        assert_eq!(second_page["has_more"], false);
        assert_eq!(second_page["truncated"], false);
        assert_eq!(second_page["batches"][0]["batch_index"], 2);

        // 反例 1：多行有效记录且末条跨过总扫描预算时，跨界记录不聚合且 truncated == true。
        let line0 = result_line(0, 1, 1, vec![json!({"id": 1, "zh": "第一行", "en": "one"})]);
        let line1 = result_line(1, 2, 2, vec![json!({"id": 2, "zh": "第二行", "en": "two"})]);
        let line2 = result_line(
            2,
            3,
            3,
            vec![json!({"id": 3, "zh": "跨预算行内容较长确保超过预算", "en": "three"})],
        );
        let budget_payload = format!("{line0}\n{line1}\n{line2}\n");
        let small_budget = line0.len() + 1 + line1.len() + 1 + 10;
        let budget_params = ReadTaskResultsParams {
            task_id: "task-jsonl-budget".to_string(),
            kind: "results".to_string(),
            region_index: 0,
            only_failed: false,
            batch_from: None,
            batch_to: None,
            limit: 20,
            byte_offset: 0,
            max_bytes: DEFAULT_SRT_MAX_BYTES,
        };
        let mut budget_reader = CountingReader {
            inner: Cursor::new(budget_payload.as_bytes().to_vec()),
            bytes_read: 0,
        };
        let budget_summary = stream_results_records_with_limits(
            BufReader::with_capacity(32, &mut budget_reader),
            &budget_params,
            MAX_JSONL_LINE_BYTES,
            small_budget,
        )
        .expect("低预算流式读取失败");
        assert!(budget_summary.truncated);
        assert_eq!(budget_summary.total_batches, 2);
        assert_eq!(budget_summary.selected.len(), 2);
        assert_eq!(budget_summary.selected[1].batch_index, 1);

        write_text(&jsonl_path, &budget_payload);
        set_test_jsonl_scan_bytes(Some(small_budget));
        let budget_http = env
            .call_tool_ok(
                "read_task_results",
                json!({"task_id": "task-jsonl-limits", "limit": 20}),
            )
            .await;
        set_test_jsonl_scan_bytes(None);
        assert_eq!(budget_http["truncated"], true);
        assert_eq!(budget_http["total_batches"], 2);
        assert_eq!(budget_http["returned"], 2);

        // 反例 2：未换行且长于总预算的合成记录，读取字节受限，绝不为找换行扫至 EOF。
        let no_newline_len = 256 * 1024;
        let no_newline_payload = format!(
            "{{\"batch_index\":0,\"pad\":\"{}\"}}",
            "x".repeat(no_newline_len)
        );
        let tiny_budget = 128usize;
        let mut no_newline_reader = CountingReader {
            inner: Cursor::new(no_newline_payload.as_bytes().to_vec()),
            bytes_read: 0,
        };
        let no_newline_summary = stream_results_records_with_limits(
            BufReader::with_capacity(64, &mut no_newline_reader),
            &budget_params,
            MAX_JSONL_LINE_BYTES,
            tiny_budget,
        )
        .expect("无换行超预算流式读取失败");
        assert!(no_newline_summary.truncated);
        assert_eq!(no_newline_summary.total_batches, 0);
        assert!(
            no_newline_reader.bytes_read <= tiny_budget + 64,
            "无换行超预算记录不得扫描至 EOF：bytes_read={}",
            no_newline_reader.bytes_read
        );

        env.shutdown().await;
    }

    #[tokio::test]
    async fn extract_frame_preview_resizes_task_frame_and_rejects_invalid_requests() {
        let (root, env) = start_test_server(
            "frame-preview",
            Settings::default(),
            McpAccessMode::ReadOnly,
        )
        .await;
        let task_dir = root.path().join("tasks/task-frame");
        let frames_dir = task_dir.join("frames");
        fs::create_dir_all(&frames_dir).expect("创建帧目录失败");
        let image = image::RgbImage::from_fn(1600, 900, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 0x80])
        });
        image
            .save(frames_dir.join("frame-1.png"))
            .expect("保存测试 PNG 失败");
        let unregistered = image::RgbImage::from_pixel(16, 16, image::Rgb([1, 2, 3]));
        unregistered
            .save(frames_dir.join("frame-2.png"))
            .expect("保存未登记测试 PNG 失败");
        write_text(
            &task_dir.join("manifest.json"),
            &json!({
                "frames": [{"id": 1, "image": "frames/frame-1.png"}]
            })
            .to_string(),
        );

        let result = env
            .call_tool_raw(
                "extract_frame_preview",
                json!({"task_id": "task-frame", "frame_id": 1}),
            )
            .await;
        assert_eq!(result["isError"], false, "任务帧预览失败：{result}");
        let content = result["content"].as_array().expect("缺少 content 数组");
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["mimeType"], "image/jpeg");
        let jpeg = base64::engine::general_purpose::STANDARD
            .decode(content[0]["data"].as_str().expect("缺少图片 base64 数据"))
            .expect("图片 base64 解码失败");
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        let decoded = image::load_from_memory(&jpeg).expect("JPEG 解码失败");
        assert_eq!(decoded.width(), 1280);
        assert_eq!(decoded.height(), 720);
        assert_eq!(content[1]["type"], "text");
        let meta: Value =
            serde_json::from_str(content[1]["text"].as_str().expect("缺少预览元数据文本"))
                .expect("预览元数据不是合法 JSON");
        assert_eq!(meta["orig_width"], 1600);
        assert_eq!(meta["orig_height"], 900);
        assert_eq!(meta["width"], 1280);
        assert_eq!(meta["height"], 720);
        assert_eq!(meta["bytes"], jpeg.len());
        assert_eq!(meta["source"], "task_frame");
        assert_eq!(meta["task_id"], "task-frame");
        assert_eq!(meta["frame_id"], 1);
        assert_eq!(meta["region_index"], 0);

        let unregistered_error = env
            .call_tool_error_result(
                "extract_frame_preview",
                json!({"task_id": "task-frame", "frame_id": 2}),
            )
            .await;
        assert!(
            unregistered_error.contains("不存在"),
            "未登记帧应被拒绝：{unregistered_error}"
        );

        let traversal_error = env
            .call_tool_error_result(
                "extract_frame_preview",
                json!({"task_id": "../outside", "frame_id": 1}),
            )
            .await;
        assert!(
            traversal_error.contains("路径安全校验失败"),
            "任务路径穿越应被拒绝：{traversal_error}"
        );

        let media_dir = root.path().join("media");
        let notes_path = media_dir.join("notes.txt");
        write_text(&notes_path, "not a video");
        let bad_ext = env
            .call_tool_error_result(
                "extract_frame_preview",
                json!({
                    "video_path": notes_path.display().to_string(),
                    "timestamp_sec": 1.0
                }),
            )
            .await;
        assert!(
            bad_ext.contains("不支持的扩展名"),
            "非法外部扩展名应被拒绝：{bad_ext}"
        );

        let clip_path = media_dir.join("clip.mp4");
        write_text(&clip_path, "placeholder");
        let negative_ts = env
            .call_tool_rpc_error(
                "extract_frame_preview",
                json!({
                    "video_path": clip_path.display().to_string(),
                    "timestamp_sec": -0.5
                }),
            )
            .await;
        assert_eq!(negative_ts["code"], -32602);

        assert_eq!(env.ctx.heavy_op_semaphore.available_permits(), 2);
        let permit1 = Arc::clone(&env.ctx.heavy_op_semaphore)
            .try_acquire_owned()
            .expect("应能获取第 1 个重型许可");
        let permit2 = Arc::clone(&env.ctx.heavy_op_semaphore)
            .try_acquire_owned()
            .expect("应能获取第 2 个重型许可");
        let busy_text = env
            .call_tool_error_result(
                "extract_frame_preview",
                json!({
                    "video_path": clip_path.display().to_string(),
                    "timestamp_sec": 1.0
                }),
            )
            .await;
        let busy: Value = serde_json::from_str(&busy_text).expect("busy 应返回结构化 JSON");
        assert_eq!(busy["error"], "busy");
        drop((permit1, permit2));
        assert_eq!(env.ctx.heavy_op_semaphore.available_permits(), 2);

        env.shutdown().await;
    }

    #[tokio::test]
    async fn extract_frame_preview_rejects_pixel_bombs_and_scales_tall_images() {
        let (root, env) = start_test_server(
            "frame-preview-bounds",
            Settings::default(),
            McpAccessMode::ReadOnly,
        )
        .await;
        let task_dir = root.path().join("tasks/task-bounds");
        let frames_dir = task_dir.join("frames");
        fs::create_dir_all(&frames_dir).expect("创建帧目录失败");

        let bomb = image::GrayImage::from_pixel(4096, 4096, image::Luma([7]));
        bomb.save(frames_dir.join("bomb.png"))
            .expect("保存像素炸弹 PNG 失败");
        let oversized_dimension = image::GrayImage::from_pixel(9000, 8, image::Luma([9]));
        oversized_dimension
            .save(frames_dir.join("wide.png"))
            .expect("保存超宽 PNG 失败");
        let tall = image::GrayImage::from_pixel(1000, 6000, image::Luma([123]));
        tall.save(frames_dir.join("tall.png"))
            .expect("保存细长 PNG 失败");
        write_text(
            &task_dir.join("manifest.json"),
            &json!({
                "frames": [
                    {"id": 1, "image": "frames/bomb.png"},
                    {"id": 2, "image": "frames/wide.png"},
                    {"id": 3, "image": "frames/tall.png"}
                ]
            })
            .to_string(),
        );

        for (frame_id, label) in [(1u32, "像素炸弹"), (2, "超宽图片")] {
            let raw = env
                .call_tool_raw(
                    "extract_frame_preview",
                    json!({"task_id": "task-bounds", "frame_id": frame_id}),
                )
                .await;
            assert_eq!(raw["isError"], true, "{label} 必须被拒绝：{raw}");
            let content = raw["content"].as_array().expect("缺少 content 数组");
            assert_eq!(content.len(), 1, "{label} 不应返回图片块：{raw}");
            assert_ne!(content[0]["type"], "image", "{label} 不应返回图片块：{raw}");
            let text = content[0]["text"].as_str().expect("错误结果缺少文本");
            let error: Value = serde_json::from_str(text).expect("解码错误结果不是结构化 JSON");
            assert_eq!(error["error"], "image_decode_failed");
            assert!(!text.contains("frames/"), "错误响应泄露了内部路径：{text}");
            assert!(
                !text.contains(&root.path().display().to_string()),
                "错误响应泄露了本机绝对路径：{text}"
            );
        }

        let tall_raw = env
            .call_tool_raw(
                "extract_frame_preview",
                json!({"task_id": "task-bounds", "frame_id": 3, "max_width": 1280}),
            )
            .await;
        assert_eq!(tall_raw["isError"], false, "细长图缩放失败：{tall_raw}");
        let content = tall_raw["content"].as_array().expect("缺少 content 数组");
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["mimeType"], "image/jpeg");
        let jpeg = base64::engine::general_purpose::STANDARD
            .decode(content[0]["data"].as_str().expect("缺少图片 base64 数据"))
            .expect("图片 base64 解码失败");
        let decoded = image::load_from_memory(&jpeg).expect("JPEG 解码失败");
        let meta: Value =
            serde_json::from_str(content[1]["text"].as_str().expect("缺少预览元数据"))
                .expect("预览元数据不是合法 JSON");
        assert_eq!(meta["orig_width"], 1000);
        assert_eq!(meta["orig_height"], 6000);
        assert_eq!(meta["height"], MAX_PREVIEW_HEIGHT);
        assert_eq!(meta["width"], 213);
        assert_eq!(decoded.width(), 213);
        assert_eq!(decoded.height(), MAX_PREVIEW_HEIGHT);
        assert!(decoded.height() <= MAX_PREVIEW_HEIGHT);

        env.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn extract_frame_preview_external_scale_args_and_media_error_redaction() {
        let tool_root = TempRoot::new("frame-preview-external-tools");
        let jpeg_path = tool_root.path().join("tiny.jpg");
        write_test_jpeg(&jpeg_path, 64, 32);
        let args_log = tool_root.path().join("ffmpeg-args.log");
        let ffmpeg_script = tool_root.path().join("ffmpeg");
        let ffprobe_script = tool_root.path().join("ffprobe");
        let secret = "sk-redact-frame-preview-987654";
        write_executable_script(
            &ffmpeg_script,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\ncat {}\n",
                shell_quote(&args_log),
                shell_quote(&jpeg_path)
            ),
        );
        write_executable_script(
            &ffprobe_script,
            &format!("#!/bin/sh\necho \"ffprobe failure {secret} $*\" >&2\nexit 1\n"),
        );

        let settings = Settings {
            ffmpeg_path: Some(ffmpeg_script.display().to_string()),
            ffprobe_path: Some(ffprobe_script.display().to_string()),
            ..Default::default()
        };
        let (root, env) =
            start_test_server("frame-preview-external", settings, McpAccessMode::ReadOnly).await;
        let media_dir = root.path().join("media");
        fs::create_dir_all(&media_dir).expect("创建媒体目录失败");
        let clip_path = media_dir.join("clip.mp4");
        write_text(&clip_path, "placeholder");
        let clip = clip_path.display().to_string();

        let result = env
            .call_tool_raw(
                "extract_frame_preview",
                json!({
                    "video_path": clip,
                    "timestamp_sec": 1.25,
                    "max_width": 640
                }),
            )
            .await;
        assert_eq!(result["isError"], false, "外部视频抽帧失败：{result}");
        let content = result["content"].as_array().expect("缺少 content 数组");
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["mimeType"], "image/jpeg");
        let jpeg = base64::engine::general_purpose::STANDARD
            .decode(content[0]["data"].as_str().expect("缺少图片 base64 数据"))
            .expect("图片 base64 解码失败");
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        let meta: Value =
            serde_json::from_str(content[1]["text"].as_str().expect("缺少预览元数据"))
                .expect("预览元数据不是合法 JSON");
        assert_eq!(meta["source"], "external_video");
        assert_eq!(meta["video_path"], clip);
        assert_eq!(meta["timestamp_sec"], 1.25);
        assert_eq!(meta["orig_width"], 64);
        assert_eq!(meta["orig_height"], 32);
        assert_eq!(meta["width"], 64);
        assert_eq!(meta["height"], 32);

        let logged = fs::read_to_string(&args_log).expect("读取 ffmpeg 参数日志失败");
        let args: Vec<&str> = logged.lines().collect();
        let expected_filter =
            "scale='min(640,iw)':'min(1280,ih)':force_original_aspect_ratio=decrease,format=rgb24";
        assert!(
            args.contains(&expected_filter),
            "ffmpeg 参数缺少预缩放表达式：{logged}"
        );
        assert!(
            args.contains(&"1.250"),
            "ffmpeg 参数缺少规范化时间戳：{logged}"
        );
        assert!(
            args.contains(&"-nostdin"),
            "ffmpeg 参数缺少 -nostdin：{logged}"
        );

        write_executable_script(
            &ffmpeg_script,
            &format!("#!/bin/sh\necho \"ffmpeg failure {secret} $*\" >&2\nexit 1\n"),
        );
        let ffmpeg_error_text = env
            .call_tool_error_result(
                "extract_frame_preview",
                json!({"video_path": clip, "timestamp_sec": 1.0}),
            )
            .await;
        let ffmpeg_error: Value =
            serde_json::from_str(&ffmpeg_error_text).expect("ffmpeg 错误不是结构化 JSON");
        assert_eq!(ffmpeg_error["error"], "ffmpeg_failed");
        assert!(ffmpeg_error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("外部视频抽帧失败"));
        assert!(!ffmpeg_error_text.contains(secret));
        assert!(!ffmpeg_error_text.contains(&root.path().display().to_string()));
        assert!(!ffmpeg_error_text.contains("stderr"));

        let probe_error_text = env
            .call_tool_error_result("probe_video", json!({"video_path": clip}))
            .await;
        let probe_error: Value =
            serde_json::from_str(&probe_error_text).expect("ffprobe 错误不是结构化 JSON");
        assert_eq!(probe_error["error"], "probe_failed");
        assert!(probe_error["message"]
            .as_str()
            .unwrap_or_default()
            .contains("视频探测失败"));
        assert!(!probe_error_text.contains(secret));
        assert!(!probe_error_text.contains(&root.path().display().to_string()));
        assert!(!probe_error_text.contains("stderr"));

        env.shutdown().await;
    }

    #[cfg(unix)]
    #[test]
    fn heavy_op_does_not_block_single_worker_and_recovers_permits_after_timeout() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("创建单 worker 测试运行时失败");
        runtime.block_on(async {
            let tool_root = TempRoot::new("heavy-op-tools");
            let jpeg_path = tool_root.path().join("tiny.jpg");
            write_test_jpeg(&jpeg_path, 32, 24);
            let ffmpeg_script = tool_root.path().join("ffmpeg");
            let ffprobe_script = tool_root.path().join("ffprobe");
            write_executable_script(&ffprobe_script, "#!/bin/sh\nexit 0\n");
            let started = tool_root.path().join("started");
            let release = tool_root.path().join("release");
            write_executable_script(
                &ffmpeg_script,
                &format!(
                    "#!/bin/sh\ntouch {}\nwhile [ ! -f {} ]; do sleep 0.02; done\ncat {}\n",
                    shell_quote(&started),
                    shell_quote(&release),
                    shell_quote(&jpeg_path)
                ),
            );
            let settings = Settings {
                ffmpeg_path: Some(ffmpeg_script.display().to_string()),
                ffprobe_path: Some(ffprobe_script.display().to_string()),
                ..Default::default()
            };
            let (root, env) = start_test_server(
                "heavy-op",
                settings,
                McpAccessMode::ReadOnly,
            )
            .await;
            let media_dir = root.path().join("media");
            fs::create_dir_all(&media_dir).expect("创建媒体目录失败");
            let clip_path = media_dir.join("clip.mp4");
            write_text(&clip_path, "placeholder");
            let clip = clip_path.display().to_string();

            let call_fut = env.call_tool_raw(
                "extract_frame_preview",
                json!({"video_path": clip, "timestamp_sec": 1.0}),
            );
            let probe_fut = async {
                let wait_started = async {
                    loop {
                        if started.exists() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(5), wait_started)
                    .await
                    .expect("fake ffmpeg 未在超时内启动");
                let health = tokio::time::timeout(
                    Duration::from_secs(3),
                    env.client
                        .get(format!("{}/health", env.base_url))
                        .send(),
                )
                .await
                .expect("单 worker 运行时中 /health 被重型操作阻塞")
                .expect("GET /health 失败");
                assert_eq!(health.status(), reqwest::StatusCode::OK);
                let ping = tokio::time::timeout(
                    Duration::from_secs(3),
                    env.post_json(json!({"jsonrpc": "2.0", "id": 77, "method": "ping"})),
                )
                .await
                .expect("单 worker 运行时中 JSON-RPC ping 被重型操作阻塞");
                assert_eq!(ping["result"], json!({}));
                fs::write(&release, b"go").expect("释放 fake ffmpeg 失败");
            };
            let (call_result, ()) = tokio::join!(call_fut, probe_fut);
            assert_eq!(call_result["isError"], false, "抽帧被阻塞或失败：{call_result}");
            assert_eq!(call_result["content"][0]["type"], "image");
            assert_eq!(count_available_permits(&env.ctx), 2);

            set_test_heavy_permit_timeout(Some(Duration::from_millis(30)));
            let permit1 = Arc::clone(&env.ctx.heavy_op_semaphore)
                .try_acquire_owned()
                .expect("应能获取第 1 个重型许可");
            let permit2 = Arc::clone(&env.ctx.heavy_op_semaphore)
                .try_acquire_owned()
                .expect("应能获取第 2 个重型许可");
            let busy_extract = env
                .call_tool_error_result(
                    "extract_frame_preview",
                    json!({"video_path": clip, "timestamp_sec": 1.0}),
                )
                .await;
            let busy_probe = env
                .call_tool_error_result("probe_video", json!({"video_path": clip}))
                .await;
            let busy_spellcheck = env
                .call_tool_error_result(
                    "spellcheck_subtitles",
                    json!({
                        "language": "en_US",
                        "cues": [{"index": 1, "text": "hello"}]
                    }),
                )
                .await;
            drop((permit1, permit2));
            set_test_heavy_permit_timeout(None);
            for (label, text) in [
                ("extract_frame_preview", busy_extract),
                ("probe_video", busy_probe),
                ("spellcheck_subtitles", busy_spellcheck),
            ] {
                let busy: Value = serde_json::from_str(&text)
                    .unwrap_or_else(|err| panic!("{label} busy 结果不是 JSON：{err}; text={text}"));
                assert_eq!(busy["error"], "busy", "{label} 应返回 busy：{text}");
            }
            assert_eq!(count_available_permits(&env.ctx), 2);

            let pid_file = tool_root.path().join("timeout.pid");
            let _ = fs::remove_file(&pid_file);
            write_executable_script(
                &ffmpeg_script,
                &format!(
                    "#!/bin/sh\necho $$ > {}\nexec sleep 30\n",
                    shell_quote(&pid_file)
                ),
            );
            set_test_media_op_timeout(Some(Duration::from_millis(500)));
            let timeout_text = env
                .call_tool_error_result(
                    "extract_frame_preview",
                    json!({"video_path": clip, "timestamp_sec": 1.0}),
                )
                .await;
            set_test_media_op_timeout(None);
            let timeout: Value =
                serde_json::from_str(&timeout_text).expect("超时错误不是结构化 JSON");
            assert_eq!(timeout["error"], "timeout", "超时应返回 timeout：{timeout_text}");
            let pid_raw = fs::read_to_string(&pid_file).expect("fake ffmpeg 未写入 PID");
            let pid: u32 = pid_raw.trim().parse().expect("fake ffmpeg 写入的 PID 非法");
            let proc_path = PathBuf::from(format!("/proc/{pid}"));
            let mut gone = false;
            for _ in 0..100 {
                if !proc_path.exists() {
                    gone = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(gone, "超时子进程 {pid} 未被终止回收");
            assert_eq!(
                count_available_permits(&env.ctx),
                2,
                "超时回收后必须归还重型许可"
            );

            write_executable_script(
                &ffmpeg_script,
                &format!("#!/bin/sh\ncat {}\n", shell_quote(&jpeg_path)),
            );
            let fast_result = env
                .call_tool_raw(
                    "extract_frame_preview",
                    json!({"video_path": clip, "timestamp_sec": 0.5}),
                )
                .await;
            assert_eq!(
                fast_result["isError"], false,
                "超时恢复后的快速 ffmpeg 调用应成功：{fast_result}"
            );
            assert_eq!(fast_result["content"][0]["type"], "image");
            assert_eq!(count_available_permits(&env.ctx), 2);

            // 反例 1（#3）：get_app_status `-version` 替身为可控慢进程，并发请求超许可数。
            let version_pids_file = tool_root.path().join("version.pids");
            let version_started_dir = tool_root.path().join("version-started");
            let version_release_file = tool_root.path().join("version.release");
            fs::create_dir_all(&version_started_dir).expect("创建版本探测标记目录失败");
            write_executable_script(
                &ffmpeg_script,
                &format!(
                    "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then\n  echo $$ >> {}\n  touch {}/$$\n  while [ ! -f {} ]; do sleep 0.02; done\n  echo 'ffmpeg version slow-controlled'\n  exit 0\nfi\ncat {}\n",
                    shell_quote(&version_pids_file),
                    version_started_dir.display(),
                    shell_quote(&version_release_file),
                    shell_quote(&jpeg_path)
                ),
            );
            set_test_heavy_permit_timeout(Some(Duration::from_millis(2000)));
            crate::mcp::tools_read::set_test_version_probe_timeout(Some(Duration::from_millis(450)));

            let status_calls = async {
                let f1 = env.call_tool_ok("get_app_status", json!({}));
                let f2 = env.call_tool_ok("get_app_status", json!({}));
                let f3 = env.call_tool_ok("get_app_status", json!({}));
                let f4 = env.call_tool_ok("get_app_status", json!({}));
                let (r1, r2, r3, r4) = tokio::join!(f1, f2, f3, f4);
                vec![r1, r2, r3, r4]
            };
            let version_monitor = async {
                let wait_two = async {
                    loop {
                        let count = fs::read_dir(&version_started_dir)
                            .map(|entries| entries.count())
                            .unwrap_or(0);
                        if count >= 2 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(3), wait_two)
                    .await
                    .expect("慢 -version 进程未并发启动");

                let health = tokio::time::timeout(
                    Duration::from_secs(2),
                    env.client
                        .get(format!("{}/health", env.base_url))
                        .send(),
                )
                .await
                .expect("并发慢 -version 探测阻塞了 /health")
                .expect("GET /health 失败");
                assert_eq!(health.status(), reqwest::StatusCode::OK);

                // 受控信号断言：/health 返回 200 时，仅前 2 个慢探测运行中，排队第 3/4 个尚未启动子进程。
                let started_count = fs::read_dir(&version_started_dir)
                    .map(|entries| entries.count())
                    .unwrap_or(0);
                assert_eq!(
                    started_count, 2,
                    "/health 200 时排队的第 3/4 个请求不应提前启动 -version 子进程：{started_count}"
                );
                let recorded = fs::read_to_string(&version_pids_file).unwrap_or_default();
                let running_pids: Vec<u32> = recorded
                    .lines()
                    .filter_map(|line| line.trim().parse::<u32>().ok())
                    .collect();
                assert_eq!(running_pids.len(), 2);
                for pid in running_pids {
                    assert!(
                        PathBuf::from(format!("/proc/{pid}")).exists(),
                        "前 2 个慢 -version 子进程 {pid} 在放行/超时前应仍在运行"
                    );
                }
            };
            let (status_results, ()) = tokio::join!(status_calls, version_monitor);
            crate::mcp::tools_read::set_test_version_probe_timeout(None);
            set_test_heavy_permit_timeout(None);
            for status in &status_results {
                assert_eq!(status["ffmpeg_available"], true);
                assert_eq!(status["ffmpeg_version"], Value::Null);
            }
            let recorded_pids = fs::read_to_string(&version_pids_file).unwrap_or_default();
            for pid_line in recorded_pids.lines() {
                if let Ok(pid) = pid_line.trim().parse::<u32>() {
                    let proc_path = PathBuf::from(format!("/proc/{pid}"));
                    let mut gone = false;
                    for _ in 0..100 {
                        if !proc_path.exists() {
                            gone = true;
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    assert!(gone, "超时 -version 子进程 {pid} 未被终止回收");
                }
            }
            assert_eq!(count_available_permits(&env.ctx), 2);

            // 反例 2（#3）：取消已启动的抽帧 future，断言旧子进程确认回收前新重型操作拿不到许可。
            struct HookResetGuard;
            impl Drop for HookResetGuard {
                fn drop(&mut self) {
                    set_test_child_reap_hook(None);
                    set_test_heavy_permit_timeout(None);
                }
            }
            let _hook_guard = HookResetGuard;

            let cancel_pid_file = tool_root.path().join("cancel.pid");
            let cancel_started_file = tool_root.path().join("cancel.started");
            let _ = fs::remove_file(&cancel_pid_file);
            let _ = fs::remove_file(&cancel_started_file);
            write_executable_script(
                &ffmpeg_script,
                &format!(
                    "#!/bin/sh\necho $$ > {}\ntouch {}\nexec sleep 30\n",
                    shell_quote(&cancel_pid_file),
                    shell_quote(&cancel_started_file)
                ),
            );
            write_executable_script(
                &ffprobe_script,
                "#!/bin/sh\necho '{\"streams\":[{\"codec_type\":\"video\",\"width\":64,\"height\":64,\"avg_frame_rate\":\"30/1\"}],\"format\":{\"duration\":\"1.0\"}}'\n",
            );

            // 预先占用 1 个许可，仅留 1 个许可给被取消的抽帧操作。
            let held_permit = Arc::clone(&env.ctx.heavy_op_semaphore)
                .try_acquire_owned()
                .expect("应能占用 1 个重型许可");
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
            let release_notify = Arc::new(tokio::sync::Notify::new());
            let released = Arc::new(AtomicBool::new(false));
            let events = Arc::new(std::sync::Mutex::new(Vec::new()));
            set_test_child_reap_hook(Some(TestChildReapHook {
                entered_tx: Some(entered_tx),
                release_notify: Arc::clone(&release_notify),
                released: Arc::clone(&released),
                fail_wait_attempts: std::sync::atomic::AtomicUsize::new(0),
                wait_failed_tx: None,
                retry_release_notify: None,
                retry_released: None,
                events: Arc::clone(&events),
            }));

            let auth = env.ctx.current_auth();
            let mut extract_fut = Box::pin(env.ctx.tool_dispatcher.call_tool(
                &env.ctx,
                &auth,
                "extract_frame_preview",
                json!({"video_path": clip, "timestamp_sec": 1.0}),
            ));
            let wait_started = async {
                loop {
                    if cancel_started_file.exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                _ = &mut extract_fut => panic!("慢抽帧不应在测试释放前完成"),
                _ = tokio::time::timeout(Duration::from_secs(5), wait_started) => {}
            }
            assert!(
                cancel_started_file.exists(),
                "被取消的 fake ffmpeg 未启动"
            );
            let cancel_pid: u32 = fs::read_to_string(&cancel_pid_file)
                .expect("未写入被取消子进程 PID")
                .trim()
                .parse()
                .expect("被取消子进程 PID 非法");

            // Drop 抽帧 future 触发取消通知，托管任务开始回收但暂卡在放行门前。
            drop(extract_fut);
            tokio::time::timeout(Duration::from_secs(3), entered_rx)
                .await
                .expect("托管任务未进入子进程回收流程")
                .expect("回收进入通知通道异常关闭");

            // 在旧子进程确认回收前：旧进程仍在，且新的重型操作拿不到许可（busy）。
            assert!(
                PathBuf::from(format!("/proc/{cancel_pid}")).exists(),
                "放行门前旧子进程应尚未被回收"
            );
            assert_eq!(count_available_permits(&env.ctx), 0);
            set_test_heavy_permit_timeout(Some(Duration::from_millis(40)));
            let blocked_probe = env
                .call_tool_error_result("probe_video", json!({"video_path": clip}))
                .await;
            let blocked_probe_json: Value =
                serde_json::from_str(&blocked_probe).expect("busy 响应应为 JSON");
            assert_eq!(blocked_probe_json["error"], "busy");

            // 放行子进程回收，等待许可归还后再发起新重型操作。
            released.store(true, Ordering::SeqCst);
            release_notify.notify_waiters();
            set_test_heavy_permit_timeout(Some(Duration::from_millis(2000)));
            let probe_after_reap = env
                .call_tool_ok("probe_video", json!({"video_path": clip}))
                .await;
            assert_eq!(probe_after_reap["width"], 64);

            let recorded_events = events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            assert_eq!(
                recorded_events,
                vec!["child_reaped", "permit_released"],
                "必须先完成 child.wait() 回收子进程再 drop(permit)"
            );
            assert!(
                !PathBuf::from(format!("/proc/{cancel_pid}")).exists(),
                "旧子进程 {cancel_pid} 必须已被完全回收"
            );
            drop(held_permit);
            assert_eq!(count_available_permits(&env.ctx), 2);

            // 反例 3（#3）：取消抽帧且首次 child.wait() 返回 Err 时，新探测仍返 busy，确认 Ok 回收后才释放许可。
            let _ = fs::remove_file(&cancel_pid_file);
            let _ = fs::remove_file(&cancel_started_file);
            let held_permit_2 = Arc::clone(&env.ctx.heavy_op_semaphore)
                .try_acquire_owned()
                .expect("应能占用 1 个重型许可");
            let (wait_failed_tx, wait_failed_rx) = tokio::sync::oneshot::channel::<()>();
            let retry_release_notify = Arc::new(tokio::sync::Notify::new());
            let retry_released = Arc::new(AtomicBool::new(false));
            let retry_events = Arc::new(std::sync::Mutex::new(Vec::new()));
            set_test_child_reap_hook(Some(TestChildReapHook {
                entered_tx: None,
                release_notify: Arc::new(tokio::sync::Notify::new()),
                released: Arc::new(AtomicBool::new(true)),
                fail_wait_attempts: std::sync::atomic::AtomicUsize::new(1),
                wait_failed_tx: Some(wait_failed_tx),
                retry_release_notify: Some(Arc::clone(&retry_release_notify)),
                retry_released: Some(Arc::clone(&retry_released)),
                events: Arc::clone(&retry_events),
            }));

            let mut extract_fut_2 = Box::pin(env.ctx.tool_dispatcher.call_tool(
                &env.ctx,
                &auth,
                "extract_frame_preview",
                json!({"video_path": clip, "timestamp_sec": 1.0}),
            ));
            let wait_started_2 = async {
                loop {
                    if cancel_started_file.exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                _ = &mut extract_fut_2 => panic!("慢抽帧不应在取消前完成"),
                _ = tokio::time::timeout(Duration::from_secs(5), wait_started_2) => {}
            }
            drop(extract_fut_2);
            tokio::time::timeout(Duration::from_secs(3), wait_failed_rx)
                .await
                .expect("首次 wait() 失败钩子未触发")
                .expect("wait_failed 通知通道异常关闭");

            // 首次 wait() 返回 Err 时不得记录 child_reaped，也不得释放许可。
            assert!(
                retry_events
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_empty(),
                "wait() 失败时不得记录 child_reaped 或 permit_released"
            );
            assert_eq!(count_available_permits(&env.ctx), 0);
            set_test_heavy_permit_timeout(Some(Duration::from_millis(40)));
            let busy_during_retry = env
                .call_tool_error_result("probe_video", json!({"video_path": clip}))
                .await;
            let busy_json: Value = serde_json::from_str(&busy_during_retry).unwrap();
            assert_eq!(busy_json["error"], "busy");

            // 放行重试 wait() 确认 Ok 后，才完成 child_reaped 并归还许可。
            retry_released.store(true, Ordering::SeqCst);
            retry_release_notify.notify_waiters();
            set_test_heavy_permit_timeout(Some(Duration::from_millis(2000)));
            let probe_after_retry = env
                .call_tool_ok("probe_video", json!({"video_path": clip}))
                .await;
            assert_eq!(probe_after_retry["width"], 64);
            assert_eq!(
                retry_events
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone(),
                vec!["child_reaped", "permit_released"]
            );
            drop(held_permit_2);
            assert_eq!(count_available_permits(&env.ctx), 2);

            env.shutdown().await;
        });
    }

    #[tokio::test]
    async fn load_subtitle_file_paginates_srt_with_sha256_revision_and_rejects_bad_paths() {
        let (root, env) = start_test_server(
            "subtitle-load",
            Settings::default(),
            McpAccessMode::ReadOnly,
        )
        .await;
        let subtitle_path = root.path().join("media/episode.srt");
        let srt = "\u{feff}1\r\n00:00:00,000 --> 00:00:01,000\r\n你好 Hello\r\n\r\n2\r\n00:00:01,000 --> 00:00:02,000\r\n世界 World\r\n\r\n3\r\n00:00:02,000 --> 00:00:03,000\r\n第一行\r\n第二行\r\n\r\n4\r\n00:00:03,000 --> 00:00:04,000\r\n最终字幕 Final\r\n";
        write_text(&subtitle_path, srt);
        let path_text = subtitle_path.display().to_string();

        let page1 = env
            .call_tool_ok(
                "load_subtitle_file",
                json!({"path": path_text, "offset": 0, "limit": 2}),
            )
            .await;
        assert_eq!(page1["path"], path_text);
        assert_eq!(page1["format"], "srt");
        assert_eq!(page1["total_cues"], 4);
        assert_eq!(page1["offset"], 0);
        assert_eq!(page1["limit"], 2);
        assert_eq!(page1["has_more"], true);
        let revision = page1["revision"].as_str().expect("缺少 revision");
        assert_eq!(revision.len(), 64);
        assert!(revision
            .chars()
            .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch)));
        assert_eq!(revision, sha256_hex(srt.as_bytes()));

        let cues1 = page1["cues"].as_array().expect("缺少 cues 数组");
        assert_eq!(cues1.len(), 2);
        assert_eq!(cues1[0]["index"], 1);
        assert_eq!(cues1[0]["start_ms"], 0);
        assert_eq!(cues1[0]["end_ms"], 1000);
        assert_eq!(cues1[0]["text"], "你好 Hello");
        assert_eq!(cues1[1]["index"], 2);
        assert_eq!(cues1[1]["text"], "世界 World");

        let page2 = env
            .call_tool_ok(
                "load_subtitle_file",
                json!({"path": path_text, "offset": 2, "limit": 2}),
            )
            .await;
        assert_eq!(page2["has_more"], false);
        assert_eq!(page2["revision"], revision);
        let cues2 = page2["cues"].as_array().expect("缺少 cues 数组");
        assert_eq!(cues2.len(), 2);
        assert_eq!(cues2[0]["index"], 3);
        assert_eq!(cues2[0]["text"], "第一行\n第二行");
        assert_eq!(cues2[1]["index"], 4);
        assert_eq!(cues2[1]["text"], "最终字幕 Final");

        let clamped = env
            .call_tool_ok(
                "load_subtitle_file",
                json!({"path": path_text, "limit": 999}),
            )
            .await;
        assert_eq!(clamped["limit"], MAX_SUBTITLE_LIMIT);
        assert_eq!(clamped["cues"].as_array().unwrap().len(), 4);

        let notes_path = root.path().join("media/notes.txt");
        write_text(&notes_path, "plain text");
        let bad_ext = env
            .call_tool_error_result(
                "load_subtitle_file",
                json!({"path": notes_path.display().to_string()}),
            )
            .await;
        assert!(
            bad_ext.contains("不支持的扩展名"),
            "非法字幕扩展名应被拒绝：{bad_ext}"
        );

        let ssh_path = root.path().join(".ssh/secret.srt");
        write_text(&ssh_path, "1\n00:00:00,000 --> 00:00:01,000\nsecret\n");
        let forbidden = env
            .call_tool_error_result(
                "load_subtitle_file",
                json!({"path": ssh_path.display().to_string()}),
            )
            .await;
        assert!(
            forbidden.contains(".ssh") && forbidden.contains("路径安全校验失败"),
            "黑名单目录应被拒绝：{forbidden}"
        );
        let etc_path = env
            .call_tool_error_result("load_subtitle_file", json!({"path": "/etc/secret.srt"}))
            .await;
        assert!(
            etc_path.contains("路径安全校验失败"),
            "/etc 黑名单路径应被拒绝：{etc_path}"
        );

        env.shutdown().await;
    }

    #[tokio::test]
    async fn spellcheck_subtitles_uses_local_dictionary_and_reports_missing_dictionary() {
        let (root, env) =
            start_test_server("spellcheck", Settings::default(), McpAccessMode::ReadOnly).await;
        let dictionary_dir = root.path().join("dictionaries");
        write_text(
            &dictionary_dir.join("en_US.dic"),
            "3\nhello\nworld\nsubtitle\n",
        );

        let result = env
            .call_tool_ok(
                "spellcheck_subtitles",
                json!({
                    "language": "en_US",
                    "cues": [
                        {"index": 1, "text": "hello subtitlee world"},
                        {"index": 2, "text": "world"}
                    ]
                }),
            )
            .await;
        assert_eq!(result["language"], "en_US");
        assert_eq!(result["cue_count"], 2);
        assert_eq!(result["issue_count"], 1);
        let issues = result["issues"].as_array().expect("缺少 issues 数组");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0]["cue_index"], 1);
        assert_eq!(issues[0]["word"], "subtitlee");
        assert_eq!(issues[0]["start_char"], 6);
        assert_eq!(issues[0]["end_char"], 15);
        assert!(issues[0]["suggestions"]
            .as_array()
            .unwrap()
            .contains(&json!("subtitle")));

        let missing_text = env
            .call_tool_error_result(
                "spellcheck_subtitles",
                json!({
                    "language": "fr_FR",
                    "cues": [{"index": 1, "text": "bonjour"}]
                }),
            )
            .await;
        let missing: Value =
            serde_json::from_str(&missing_text).expect("词典缺失错误应为结构化 JSON");
        assert_eq!(missing["error"], "dictionary_missing");
        assert_eq!(missing["language"], "fr_FR");
        assert!(missing["message"].as_str().unwrap().contains("fr_FR"));
        assert!(!missing["hint"].as_str().unwrap_or_default().is_empty());

        let too_many: Vec<Value> = (1..=501)
            .map(|index| json!({"index": index, "text": "hello"}))
            .collect();
        let too_many_error = env
            .call_tool_rpc_error(
                "spellcheck_subtitles",
                json!({"language": "en_US", "cues": too_many}),
            )
            .await;
        assert_eq!(too_many_error["code"], -32602);

        let too_long_text = "a".repeat(MAX_SPELLCHECK_CUE_CHARS + 1);
        let too_long_error = env
            .call_tool_rpc_error(
                "spellcheck_subtitles",
                json!({
                    "language": "en_US",
                    "cues": [{"index": 1, "text": too_long_text}]
                }),
            )
            .await;
        assert_eq!(too_long_error["code"], -32602);

        let bad_language_error = env
            .call_tool_rpc_error(
                "spellcheck_subtitles",
                json!({
                    "language": "../en_US",
                    "cues": [{"index": 1, "text": "hello"}]
                }),
            )
            .await;
        assert_eq!(bad_language_error["code"], -32602);

        env.shutdown().await;
    }

    #[tokio::test]
    async fn spellcheck_subtitles_caps_issues_and_honors_stop_flag() {
        let (root, env) = start_test_server(
            "spellcheck-limits",
            Settings::default(),
            McpAccessMode::ReadOnly,
        )
        .await;
        let dictionary_dir = root.path().join("dictionaries");
        write_text(&dictionary_dir.join("en_US.dic"), "1\nhello\n");

        let unknown_cue = "zzzz ".repeat(399);
        let mut cues = Vec::new();
        for index in 1..=4 {
            cues.push(json!({"index": index, "text": unknown_cue}));
        }
        let result = env
            .call_tool_ok(
                "spellcheck_subtitles",
                json!({"language": "en_US", "cues": cues}),
            )
            .await;
        assert_eq!(result["language"], "en_US");
        assert_eq!(result["cue_count"], 4);
        assert_eq!(result["issue_count"], MAX_SPELLCHECK_ISSUES);
        assert_eq!(
            result["issues"].as_array().unwrap().len(),
            MAX_SPELLCHECK_ISSUES
        );
        assert_eq!(result["truncated"], true);
        assert_eq!(result["stopped"], false);

        let stop = Arc::new(AtomicBool::new(true));
        let stopped = spellcheck_blocking(
            "missing".to_string(),
            vec![(1, "zzzz".to_string())],
            root.path().join("no-such-dictionary"),
            stop,
        )
        .expect("停止标记置位时应立即结束");
        assert_eq!(stopped["stopped"], true);
        assert_eq!(stopped["issue_count"], 0);
        assert_eq!(stopped["truncated"], false);

        env.shutdown().await;
    }

    #[tokio::test]
    async fn probe_video_rejects_bad_extension_and_forbidden_paths() {
        let (root, env) =
            start_test_server("probe-video", Settings::default(), McpAccessMode::ReadOnly).await;
        let media_dir = root.path().join("media");
        let notes_path = media_dir.join("notes.txt");
        write_text(&notes_path, "not a video");

        let bad_ext = env
            .call_tool_error_result(
                "probe_video",
                json!({"video_path": notes_path.display().to_string()}),
            )
            .await;
        assert!(
            bad_ext.contains("不支持的扩展名"),
            "非媒体扩展名应被拒绝：{bad_ext}"
        );

        let ssh_path = root.path().join(".ssh/secret.mp4");
        let forbidden = env
            .call_tool_error_result(
                "probe_video",
                json!({"video_path": ssh_path.display().to_string()}),
            )
            .await;
        assert!(
            forbidden.contains(".ssh") && forbidden.contains("路径安全校验失败"),
            "黑名单媒体路径应被拒绝：{forbidden}"
        );

        let etc_path = env
            .call_tool_error_result("probe_video", json!({"video_path": "/etc/secret.mp4"}))
            .await;
        assert!(
            etc_path.contains("路径安全校验失败"),
            "/etc 越权媒体路径应被拒绝：{etc_path}"
        );

        env.shutdown().await;
    }
}
