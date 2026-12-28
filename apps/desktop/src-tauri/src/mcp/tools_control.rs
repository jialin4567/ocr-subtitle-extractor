//! MCP 业务控制与写入工具（切片 4.1）。
//!
//! 提供 4 个要求 `ReadWrite` 权限的异步工具：
//! - `start_task`：校验媒体路径后立即入队（支持有界内存幂等键）；
//! - `control_task`：经 `TaskService` 原子状态机执行 pause / resume / cancel；
//! - `save_subtitle_file`：原子保存字幕并执行 SHA-256 乐观锁校验；
//! - `export_text_subtitle`：限流导出内封文本字幕轨到白名单字幕文件。
//!
//! 所有错误只返回稳定错误类别与安全中文提示，不泄露绝对路径、子进程 stderr
//! 或 `JoinError` panic 原文；阻塞 I/O 与同步服务调用统一放入 `spawn_blocking`。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use ocr_core::types::{
    normalize_region_name, normalize_style_rule, SubtitleAlignment, SubtitleWrap,
    MAX_REGION_NAME_CHARS,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::dto::{
    EnqueueTasksRequest, ExportSettings, IpcError, RoiDto, RunSettings, SubtitleRegionDto, TaskDto,
};
use crate::mcp::tools_media_sub::{
    acquire_heavy_permit, run_bounded_child_with_permit, ChildRunError, MAX_CHILD_STDERR_BYTES,
};
use crate::mcp::{
    McpAccessMode, McpContext, McpToolAnnotations, McpToolCallResult, McpToolDefinition,
    McpToolFuture, ToolRegistry,
};
use crate::mcp_path_policy::{compute_file_revision, McpPathPolicy, PathPolicyError};

use super::tools_read::{error_tool_result, json_tool_result};

const MAX_IDEMPOTENCY_ENTRIES: usize = 200;
const MAX_IDEMPOTENCY_KEY_CHARS: usize = 128;
const MAX_START_TASK_VIDEOS: usize = 50;
const MAX_SUBTITLE_BYTES: usize = 10 * 1024 * 1024;
const EXPORT_TIMEOUT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// 幂等键有界存储（最近 200 条 FIFO）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum IdempotencyState {
    InFlight {
        fingerprint: String,
    },
    Completed {
        fingerprint: String,
        response_json: String,
    },
}

#[derive(Debug)]
struct IdempotencyEntry {
    key: String,
    state: IdempotencyState,
}

/// 占用幂等键的凭证；完成时提交缓存结果，失败时移除占位。
#[derive(Debug, Clone)]
pub struct IdempotencyTicket {
    key: String,
    fingerprint: String,
}

/// 幂等键开始处理结果。
#[derive(Debug)]
pub enum IdempotencyBegin {
    /// 已完成且参数指纹一致：返回缓存响应 JSON。
    Replay(String),
    /// 同键同指纹的请求仍在处理中。
    InFlight,
    /// 同键但参数指纹不同。
    Conflict,
    /// 存储容量已满且全部条目仍在处理中，拒绝新键以避免淘汰 InFlight 条目。
    Busy,
    /// 已占位，调用方必须在结束/失败时 `complete` 或 `abort`。
    Acquired(IdempotencyTicket),
}

/// 线程安全有界幂等键表，按插入顺序 FIFO 淘汰。
#[derive(Debug)]
pub struct IdempotencyStore {
    capacity: usize,
    entries: Mutex<VecDeque<IdempotencyEntry>>,
}

impl Default for IdempotencyStore {
    fn default() -> Self {
        Self::new(MAX_IDEMPOTENCY_ENTRIES)
    }
}

impl IdempotencyStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: Mutex::new(VecDeque::new()),
        }
    }

    pub fn begin(&self, key: &str, fingerprint: &str) -> IdempotencyBegin {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = entries.iter().find(|entry| entry.key == key) {
            return match &entry.state {
                IdempotencyState::Completed {
                    fingerprint: stored,
                    response_json,
                } if stored == fingerprint => IdempotencyBegin::Replay(response_json.clone()),
                IdempotencyState::Completed { .. } => IdempotencyBegin::Conflict,
                IdempotencyState::InFlight {
                    fingerprint: stored,
                } if stored == fingerprint => IdempotencyBegin::InFlight,
                IdempotencyState::InFlight { .. } => IdempotencyBegin::Conflict,
            };
        }
        while entries.len() >= self.capacity {
            let Some(evict_index) = entries
                .iter()
                .position(|entry| matches!(&entry.state, IdempotencyState::Completed { .. }))
            else {
                // 全部条目仍在处理中，绝不淘汰 InFlight 条目，拒绝新键。
                return IdempotencyBegin::Busy;
            };
            entries.remove(evict_index);
        }
        entries.push_back(IdempotencyEntry {
            key: key.to_string(),
            state: IdempotencyState::InFlight {
                fingerprint: fingerprint.to_string(),
            },
        });
        IdempotencyBegin::Acquired(IdempotencyTicket {
            key: key.to_string(),
            fingerprint: fingerprint.to_string(),
        })
    }

    pub fn complete(&self, ticket: &IdempotencyTicket, response_json: String) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = entries.iter_mut().find(|entry| entry.key == ticket.key) {
            if matches!(
                &entry.state,
                IdempotencyState::InFlight { fingerprint } if fingerprint == &ticket.fingerprint
            ) {
                entry.state = IdempotencyState::Completed {
                    fingerprint: ticket.fingerprint.clone(),
                    response_json,
                };
            }
        }
    }

    pub fn abort(&self, ticket: &IdempotencyTicket) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let should_remove = entries.iter().position(|entry| {
            entry.key == ticket.key
                && matches!(
                    &entry.state,
                    IdempotencyState::InFlight { fingerprint } if fingerprint == &ticket.fingerprint
                )
        });
        if let Some(index) = should_remove {
            entries.remove(index);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

// ---------------------------------------------------------------------------
// 工具注册与定义
// ---------------------------------------------------------------------------

fn control_annotations(destructive_hint: bool) -> McpToolAnnotations {
    McpToolAnnotations {
        read_only_hint: false,
        destructive_hint,
    }
}

fn tool_def(
    name: &str,
    description: &str,
    input_schema: Value,
    destructive_hint: bool,
) -> McpToolDefinition {
    McpToolDefinition {
        name: name.to_string(),
        description: description.to_string(),
        input_schema,
        annotations: control_annotations(destructive_hint),
    }
}

fn handler_start_task<'a>(ctx: &'a McpContext, args: Value) -> McpToolFuture<'a> {
    Box::pin(async move { Ok(handle_start_task(ctx, args).await) })
}

fn handler_control_task<'a>(ctx: &'a McpContext, args: Value) -> McpToolFuture<'a> {
    Box::pin(async move { Ok(handle_control_task(ctx, args).await) })
}

fn handler_save_subtitle_file<'a>(ctx: &'a McpContext, args: Value) -> McpToolFuture<'a> {
    Box::pin(async move { Ok(handle_save_subtitle_file(ctx, args).await) })
}

fn handler_export_text_subtitle<'a>(ctx: &'a McpContext, args: Value) -> McpToolFuture<'a> {
    Box::pin(async move { Ok(handle_export_text_subtitle(ctx, args).await) })
}

/// 注册切片 4.1 的 4 个业务控制/写入工具（全部要求 `ReadWrite`）。
pub fn register_control_tools(registry: &mut ToolRegistry) {
    let anchor_schema = json!({
        "type": "object",
        "description": "可选工字字幕锚点行；dedup_expand_x/dedup_expand_y 缺省时逐轴回退全局拓展系数，显式 null 被拒绝",
        "properties": {
            "id": {
                "type": "integer",
                "minimum": 0,
                "maximum": u32::MAX,
                "description": "1-based 锚点序号"
            },
            "cx": {
                "type": "number",
                "description": "归一化水平中心点 [0, 1]"
            },
            "cy": {
                "type": "number",
                "description": "归一化行中心纵坐标 [0, 1]"
            },
            "height": {
                "type": "number",
                "description": "归一化字幕行高 (0, 1]"
            },
            "language": {
                "type": ["string", "null"],
                "description": "可选语种标签"
            },
            "dedup_expand_x": {
                "type": "number",
                "description": "缺省回退全局横向拓展系数；不可显式传 null"
            },
            "dedup_expand_y": {
                "type": "number",
                "description": "缺省回退全局纵向拓展系数；不可显式传 null"
            },
            "vlm_safe_roi": {
                "type": ["object", "null"],
                "properties": {
                    "x": { "type": "number", "minimum": 0, "maximum": 1 },
                    "y": { "type": "number", "minimum": 0, "maximum": 1 },
                    "w": { "type": "number", "minimum": 0, "maximum": 1 },
                    "h": { "type": "number", "minimum": 0, "maximum": 1 }
                },
                "required": ["x", "y", "w", "h"]
            }
        }
    });
    registry.register(
        tool_def(
            "start_task",
            "校验视频路径后立即创建任务并入队（不等待整片完成）；支持 idempotency_key 幂等重放，入队会开启全局 auto_advance。PGS 模式（设置 pgs_subtitle_index）不支持视觉样式规则。",
            json!({
                "type": "object",
                "description": "PGS 模式（设置 pgs_subtitle_index）不支持任何视觉样式规则（顶层 style_rule 或 regions[].style_rule）。",
                "properties": {
                    "videos": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_START_TASK_VIDEOS,
                        "items": { "type": "string" },
                        "description": "视频绝对路径列表，1~50 项（仅白名单媒体扩展名）"
                    },
                    "roi": {
                        "type": "object",
                        "description": "主字幕区域相对比例 {x,y,w,h}"
                    },
                    "style_rule": {
                        "type": "string",
                        "description": "可选：兼容旧单框 roi 入口的视觉样式筛选规则（最多 500 字符）；提供非空 regions 时不得同时传入，且需要配合 roi、PGS 任务不支持"
                    },
                    "primary_alignment": {
                        "type": "string",
                        "enum": ["an1", "an2", "an3", "an4", "an5", "an6", "an7", "an8", "an9"],
                        "description": "主框区字幕位置标签，默认 an2"
                    },
                    "secondary_roi": {
                        "type": "object",
                        "description": "副框区相对比例 {x,y,w,h}"
                    },
                    "secondary_alignment": {
                        "type": "string",
                        "enum": ["an1", "an2", "an3", "an4", "an5", "an6", "an7", "an8", "an9"],
                        "description": "副框区字幕位置标签，默认 an8"
                    },
                    "primary_wrap": {
                        "type": "object",
                        "description": "主框区首尾包装 {prefix,suffix}"
                    },
                    "secondary_wrap": {
                        "type": "object",
                        "description": "副框区首尾包装 {prefix,suffix}"
                    },
                    "regions": {
                        "type": "array",
                        "maxItems": 6,
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {
                                    "type": "string",
                                    "description": "稳定区域 ID（可选）"
                                },
                                "slot": {
                                    "type": "integer",
                                    "minimum": 1,
                                    "maximum": 6,
                                    "description": "1-based 槽位序号，缺省 1"
                                },
                                "roi": {
                                    "type": "object",
                                    "properties": {
                                        "x": { "type": "number", "minimum": 0, "maximum": 1 },
                                        "y": { "type": "number", "minimum": 0, "maximum": 1 },
                                        "w": { "type": "number", "minimum": 0, "maximum": 1 },
                                        "h": { "type": "number", "minimum": 0, "maximum": 1 }
                                    },
                                    "required": ["x", "y", "w", "h"]
                                },
                                "language": {
                                    "type": "string",
                                    "description": "框体语言：auto / zh / zh-tw / en / ja / ko"
                                },
                                "detectedLanguage": {
                                    "type": "string",
                                    "description": "自动框选检测到的语言（仅展示记录）"
                                },
                                "alignment": {
                                    "type": "string",
                                    "enum": ["an1", "an2", "an3", "an4", "an5", "an6", "an7", "an8", "an9"]
                                },
                                "wrap": {
                                    "type": "object",
                                    "properties": {
                                        "prefix": { "type": "string" },
                                        "suffix": { "type": "string" }
                                    }
                                },
                                "origin": {
                                    "type": "string",
                                    "description": "区域来源：manual / auto / preset / legacy"
                                },
                                "role": {
                                    "type": "string",
                                    "enum": ["general", "dialogue", "note", "ost"],
                                    "description": "区域语义角色：general / dialogue / note / ost（缺省 general）"
                                },
                                "name": {
                                    "type": "string",
                                    "description": "区域自定义显示名称（可选，最多 32 字符）"
                                },
                                "anchor": anchor_schema,
                                "style_rule": {
                                    "type": "string",
                                    "description": "可选：本区域视觉样式筛选规则（最多 500 字符；PGS 模式不支持）"
                                }
                            },
                            "required": ["roi"]
                        },
                        "description": "多字幕框区域配置，最多 6 个"
                    },
                    "pgs_subtitle_index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "内封 PGS 字幕轨序号（0-based）；PGS 模式不支持任何视觉样式规则"
                    },
                    "run": {
                        "type": "object",
                        "description": "识别运行参数（fps/batch_size/mode 等安全字段）"
                    },
                    "export": {
                        "type": "object",
                        "description": "导出设置（mode/encoding）"
                    },
                    "idempotency_key": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_IDEMPOTENCY_KEY_CHARS,
                        "description": "可选幂等键（1~128 字符）；同键同参重放原结果，同键异参拒绝"
                    }
                },
                "required": ["videos"],
                "additionalProperties": false
            }),
            false,
        ),
        McpAccessMode::ReadWrite,
        handler_start_task,
    );

    registry.register(
        tool_def(
            "control_task",
            "对已入队任务执行 pause / resume / cancel 原子状态机操作，并返回最新任务摘要与全局队列状态。",
            json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "目标任务 ID" },
                    "action": {
                        "type": "string",
                        "enum": ["pause", "resume", "cancel"],
                        "description": "控制动作：pause / resume / cancel"
                    }
                },
                "required": ["task_id", "action"],
                "additionalProperties": false
            }),
            true,
        ),
        McpAccessMode::ReadWrite,
        handler_control_task,
    );

    registry.register(
        tool_def(
            "save_subtitle_file",
            "原子保存校对后的 .srt/.ass/.vtt 字幕文件；覆写已有文件必须提供与当前内容匹配的 expected_revision。",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "字幕文件绝对路径（仅 .srt/.ass/.vtt）" },
                    "content": {
                        "type": "string",
                        "description": "完整字幕文本，UTF-8 字节上限 10 MiB"
                    },
                    "expected_revision": {
                        "type": "string",
                        "description": "覆写已有文件时必填：load_subtitle_file 返回的 SHA-256 revision"
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
            true,
        ),
        McpAccessMode::ReadWrite,
        handler_save_subtitle_file,
    );

    registry.register(
        tool_def(
            "export_text_subtitle",
            "将视频内封文本字幕轨导出为 .srt/.ass/.vtt 文件；默认禁止覆盖已有文件，写入前执行路径安全校验。",
            json!({
                "type": "object",
                "properties": {
                    "video_path": { "type": "string", "description": "合法视频绝对路径（白名单媒体扩展名）" },
                    "stream_index": { "type": "integer", "minimum": 0, "description": "内封字幕流索引" },
                    "output_path": { "type": "string", "description": "输出字幕绝对路径（仅 .srt/.ass/.vtt）" },
                    "overwrite": { "type": "boolean", "description": "是否允许覆盖已有文件，默认 false" }
                },
                "required": ["video_path", "stream_index", "output_path"],
                "additionalProperties": false
            }),
            true,
        ),
        McpAccessMode::ReadWrite,
        handler_export_text_subtitle,
    );
}

// ---------------------------------------------------------------------------
// 公共错误与参数辅助
// ---------------------------------------------------------------------------

fn tool_error(code: &str, message: &str) -> McpToolCallResult {
    error_tool_result(json!({ "error": code, "message": message }).to_string())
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
        "MCP 控制/写入工具路径安全校验失败"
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
            "覆写已有字幕文件必须提供有效的 expected_revision",
        ),
        PathPolicyError::RevisionConflict(_) => tool_error(
            "revision_conflict",
            "字幕文件内容已变化，请重新读取并使用最新 revision 重试",
        ),
        PathPolicyError::Io(_) => tool_error(
            "io_error",
            "文件系统操作失败，请检查文件权限或磁盘空间后重试",
        ),
    }
}

fn service_error_result(operation: &'static str, err: &IpcError) -> McpToolCallResult {
    tracing::warn!(operation, ipc_code = %err.code, "MCP 任务服务操作失败");
    let (code, message) = match err.code.as_str() {
        "config" => {
            if err.message.contains("不存在") {
                ("not_found", "目标任务不存在")
            } else {
                ("invalid_params", "任务参数或配置校验失败")
            }
        }
        "timeout" => ("timeout", "任务操作等待超时，请稍后重试"),
        "io" => ("io_error", "任务目录读写失败，请检查权限后重试"),
        _ => ("internal", "任务操作失败，请稍后重试"),
    };
    tool_error(code, message)
}

fn control_service_error_result(err: &IpcError) -> McpToolCallResult {
    tracing::warn!(ipc_code = %err.code, "MCP 任务控制操作失败");
    let (code, message) = match err.code.as_str() {
        "config" => {
            if err.message.contains("不存在") {
                ("not_found", "目标任务不存在")
            } else {
                ("invalid_state", "任务当前状态不允许该控制操作")
            }
        }
        "timeout" => ("timeout", "控制操作等待超时，请稍后重试"),
        "io" => ("io_error", "任务目录读写失败，请检查权限后重试"),
        _ => ("internal", "任务控制操作失败，请稍后重试"),
    };
    tool_error(code, message)
}

fn task_summary(task: &TaskDto) -> Value {
    json!({
        "task_id": task.task_id,
        "name": task.name,
        "status": task.status,
        "cancelling": task.cancelling,
        "resumable": task.resumable,
        "progress": {
            "frames_extracted": task.progress.frames_extracted,
            "frames_kept": task.progress.frames_kept,
            "batches_done": task.progress.batches_done,
            "batches_total": task.progress.batches_total,
            "failed_batches": task.progress.failed_batches,
            "tokens": task.progress.tokens,
        },
        "failed_rows": task.failed_rows,
        "batch_errors": task.batch_errors,
        "subtitle_count": task.subtitle_count,
        "pgs_subtitle_index": task.pgs_subtitle_index,
    })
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

// ---------------------------------------------------------------------------
// start_task
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartTaskArgs {
    videos: Vec<String>,
    #[serde(default)]
    roi: Option<RoiDto>,
    #[serde(default)]
    style_rule: Option<String>,
    #[serde(default)]
    primary_alignment: SubtitleAlignment,
    #[serde(default)]
    secondary_roi: Option<RoiDto>,
    #[serde(default = "crate::dto::default_secondary_alignment")]
    secondary_alignment: SubtitleAlignment,
    #[serde(default)]
    primary_wrap: SubtitleWrap,
    #[serde(default)]
    secondary_wrap: SubtitleWrap,
    #[serde(default)]
    regions: Vec<SubtitleRegionDto>,
    #[serde(default)]
    pgs_subtitle_index: Option<usize>,
    #[serde(default)]
    run: RunSettings,
    #[serde(default)]
    export: ExportSettings,
    #[serde(default)]
    idempotency_key: Option<String>,
}

#[derive(Serialize)]
struct StartTaskFingerprint<'a> {
    videos: &'a [String],
    roi: &'a Option<RoiDto>,
    style_rule: &'a Option<String>,
    primary_alignment: &'a SubtitleAlignment,
    secondary_roi: &'a Option<RoiDto>,
    secondary_alignment: &'a SubtitleAlignment,
    primary_wrap: &'a SubtitleWrap,
    secondary_wrap: &'a SubtitleWrap,
    regions: &'a [SubtitleRegionDto],
    pgs_subtitle_index: &'a Option<usize>,
    run: &'a RunSettings,
    export: &'a ExportSettings,
}

fn start_request_fingerprint(args: &StartTaskArgs, videos: &[String]) -> String {
    let canonical = StartTaskFingerprint {
        videos,
        roi: &args.roi,
        style_rule: &args.style_rule,
        primary_alignment: &args.primary_alignment,
        secondary_roi: &args.secondary_roi,
        secondary_alignment: &args.secondary_alignment,
        primary_wrap: &args.primary_wrap,
        secondary_wrap: &args.secondary_wrap,
        regions: &args.regions,
        pgs_subtitle_index: &args.pgs_subtitle_index,
        run: &args.run,
        export: &args.export,
    };
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    sha256_hex(&bytes)
}

fn normalize_idempotency_key(raw: Option<String>) -> Result<Option<String>, McpToolCallResult> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    let char_count = trimmed.chars().count();
    if char_count == 0 || char_count > MAX_IDEMPOTENCY_KEY_CHARS {
        return Err(tool_error(
            "invalid_params",
            "idempotency_key 必须为 1~128 个非空字符",
        ));
    }
    Ok(Some(trimmed.to_string()))
}

fn replay_result(response_json: &str) -> McpToolCallResult {
    match serde_json::from_str::<Value>(response_json) {
        Ok(mut value) => {
            if let Some(object) = value.as_object_mut() {
                object.insert("idempotent_replay".into(), Value::Bool(true));
            }
            json_tool_result(&value)
        }
        Err(_) => {
            tracing::warn!(
                category = "idempotency_cache_corrupt",
                "幂等缓存响应解析失败"
            );
            tool_error("internal", "幂等缓存响应异常，请稍后重试")
        }
    }
}

type QueueSnapshot = (Option<String>, bool);
type StartTaskOutcome = (Vec<TaskDto>, QueueSnapshot);

enum StartTaskBlockingError {
    Path(PathPolicyError),
    Service(IpcError),
}

fn normalize_start_task_regions(args: &mut StartTaskArgs) -> Result<(), McpToolCallResult> {
    for (index, region) in args.regions.iter_mut().enumerate() {
        let normalized = normalize_region_name(region.name.as_deref());
        if let Some(name) = normalized.as_deref() {
            let count = name.chars().count();
            if count > MAX_REGION_NAME_CHARS {
                return Err(tool_error(
                    "invalid_params",
                    &format!(
                        "第 {} 个字幕区域名称过长：{count} 个 Unicode 字符，上限为 {MAX_REGION_NAME_CHARS}",
                        index + 1
                    ),
                ));
            }
        }
        region.name = normalized;
    }
    Ok(())
}

fn normalize_start_task_style_rules(args: &mut StartTaskArgs) -> Result<(), McpToolCallResult> {
    let top_level_style_rule = normalize_style_rule(args.style_rule.as_deref())
        .map_err(|err| tool_error("invalid_params", &format!("顶层 style_rule 不合法：{err}")))?;
    for (index, region) in args.regions.iter_mut().enumerate() {
        let normalized = normalize_style_rule(region.style_rule.as_deref()).map_err(|err| {
            tool_error(
                "invalid_params",
                &format!("第 {} 个字幕区域 style_rule 不合法：{err}", index + 1),
            )
        })?;
        region.style_rule = normalized;
    }
    if args.pgs_subtitle_index.is_some() {
        if let Some(index) = args
            .regions
            .iter()
            .position(|region| region.style_rule.is_some())
        {
            return Err(tool_error(
                "invalid_params",
                &format!(
                    "PGS 任务不支持第 {} 个字幕区域的 style_rule 视觉样式筛选规则",
                    index + 1
                ),
            ));
        }
    }
    if !args.regions.is_empty() && top_level_style_rule.is_some() {
        return Err(tool_error(
            "invalid_params",
            "已提供 regions 时不得同时设置顶层 style_rule（请写入对应字幕区域）",
        ));
    }
    if top_level_style_rule.is_some() && args.roi.is_none() {
        return Err(tool_error(
            "invalid_params",
            "顶层 style_rule 需要配合 roi（主字幕区域）使用，缺少可应用的旧主 ROI",
        ));
    }
    if top_level_style_rule.is_some() && args.pgs_subtitle_index.is_some() {
        return Err(tool_error(
            "invalid_params",
            "PGS 任务不支持顶层 style_rule 视觉样式筛选规则",
        ));
    }
    args.style_rule = top_level_style_rule;
    Ok(())
}

async fn handle_start_task(ctx: &McpContext, args: Value) -> McpToolCallResult {
    if let Err(result) = ensure_read_write(ctx) {
        return result;
    }
    let mut parsed: StartTaskArgs = match parse_tool_args(args) {
        Ok(value) => value,
        Err(result) => return result,
    };
    if parsed.videos.is_empty() || parsed.videos.len() > MAX_START_TASK_VIDEOS {
        return tool_error("invalid_params", "videos 必须包含 1~50 个视频路径");
    }
    let mut videos = Vec::with_capacity(parsed.videos.len());
    for raw in parsed.videos.drain(..) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return tool_error("invalid_params", "videos 中不能包含空路径");
        }
        if trimmed.contains('\0') {
            return tool_error("invalid_params", "videos 中包含非法路径字符");
        }
        videos.push(trimmed.to_string());
    }
    if let Err(result) = normalize_start_task_regions(&mut parsed) {
        return result;
    }
    if let Err(result) = normalize_start_task_style_rules(&mut parsed) {
        return result;
    }
    let idempotency_key = match normalize_idempotency_key(parsed.idempotency_key.take()) {
        Ok(key) => key,
        Err(result) => return result,
    };
    let fingerprint = start_request_fingerprint(&parsed, &videos);
    let ticket = match &idempotency_key {
        Some(key) => match ctx.idempotency.begin(key, &fingerprint) {
            IdempotencyBegin::Replay(response_json) => {
                return replay_result(&response_json);
            }
            IdempotencyBegin::InFlight => {
                return tool_error(
                    "idempotency_in_flight",
                    "同一幂等键的请求正在处理中，请稍后重试或查询任务状态",
                );
            }
            IdempotencyBegin::Conflict => {
                return tool_error(
                    "idempotency_conflict",
                    "幂等键已用于不同的请求参数，请更换 idempotency_key",
                );
            }
            IdempotencyBegin::Busy => {
                return tool_error("idempotency_busy", "幂等键并发处理已满，请稍后重试");
            }
            IdempotencyBegin::Acquired(ticket) => Some(ticket),
        },
        None => None,
    };

    let request = EnqueueTasksRequest {
        paths: videos.iter().map(PathBuf::from).collect(),
        roi: parsed.roi,
        primary_alignment: parsed.primary_alignment,
        secondary_roi: parsed.secondary_roi,
        secondary_alignment: parsed.secondary_alignment,
        primary_wrap: parsed.primary_wrap,
        secondary_wrap: parsed.secondary_wrap,
        regions: parsed.regions,
        style_rule: parsed.style_rule,
        pgs_subtitle_index: parsed.pgs_subtitle_index,
        run: parsed.run,
        export: parsed.export,
    };
    let policy = ctx.path_policy.clone();
    let task_service = ctx.task_service.clone();
    let join = tokio::task::spawn_blocking(
        move || -> Result<StartTaskOutcome, StartTaskBlockingError> {
            let mut canonical_paths = Vec::with_capacity(request.paths.len());
            for path in &request.paths {
                let canonical = policy
                    .validate_external_read_media(path)
                    .map_err(StartTaskBlockingError::Path)?;
                canonical_paths.push(canonical);
            }
            let request = EnqueueTasksRequest {
                paths: canonical_paths,
                ..request
            };
            let tasks = task_service
                .start_task(request)
                .map_err(StartTaskBlockingError::Service)?;
            let queue = task_service.queue_snapshot();
            Ok((tasks, queue))
        },
    )
    .await;

    match join {
        Ok(Ok((tasks, queue))) => {
            let task_ids: Vec<String> = tasks.iter().map(|task| task.task_id.clone()).collect();
            let summaries: Vec<Value> = tasks.iter().map(task_summary).collect();
            let payload = json!({
                "task_ids": task_ids,
                "tasks": summaries,
                "idempotent_replay": false,
                "queue": {
                    "active_task_id": queue.0,
                    "auto_advance": queue.1,
                },
                "queue_side_effect": "enqueuing enables global auto_advance",
            });
            let response_json = payload.to_string();
            if let Some(ticket) = &ticket {
                ctx.idempotency.complete(ticket, response_json);
            }
            json_tool_result(&payload)
        }
        Ok(Err(StartTaskBlockingError::Path(err))) => {
            if let Some(ticket) = &ticket {
                ctx.idempotency.abort(ticket);
            }
            path_error_result(&err)
        }
        Ok(Err(StartTaskBlockingError::Service(err))) => {
            if let Some(ticket) = &ticket {
                ctx.idempotency.abort(ticket);
            }
            service_error_result("start_task", &err)
        }
        Err(err) => {
            if let Some(ticket) = &ticket {
                ctx.idempotency.abort(ticket);
            }
            tracing::warn!(
                kind = join_error_kind(&err),
                operation = "start_task",
                "MCP 入队后台任务异常终止"
            );
            tool_error("internal", "后台入队任务异常终止，请稍后重试")
        }
    }
}

// ---------------------------------------------------------------------------
// control_task
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlTaskArgs {
    task_id: String,
    action: String,
}

async fn handle_control_task(ctx: &McpContext, args: Value) -> McpToolCallResult {
    if let Err(result) = ensure_read_write(ctx) {
        return result;
    }
    let parsed: ControlTaskArgs = match parse_tool_args(args) {
        Ok(value) => value,
        Err(result) => return result,
    };
    let task_id = parsed.task_id.trim();
    if task_id.is_empty() {
        return tool_error("invalid_params", "task_id 必须是非空字符串");
    }
    let action = match parsed.action.trim() {
        "pause" => "pause",
        "resume" => "resume",
        "cancel" => "cancel",
        _ => {
            return tool_error("invalid_params", "action 必须是 pause、resume 或 cancel");
        }
    };
    let task_id = task_id.to_string();
    let service = ctx.task_service.clone();
    let join =
        tokio::task::spawn_blocking(move || -> Result<(TaskDto, QueueSnapshot), IpcError> {
            let task = match action {
                "pause" => service.pause_task(&task_id)?,
                "resume" => service.resume_task(&task_id)?,
                _ => service.cancel_task(&task_id)?,
            };
            let queue = service.queue_snapshot();
            Ok((task, queue))
        })
        .await;
    match join {
        Ok(Ok((task, queue))) => json_tool_result(&json!({
            "task": task_summary(&task),
            "queue": {
                "active_task_id": queue.0,
                "auto_advance": queue.1,
            },
        })),
        Ok(Err(err)) => control_service_error_result(&err),
        Err(err) => {
            tracing::warn!(
                kind = join_error_kind(&err),
                operation = "control_task",
                "MCP 任务控制后台任务异常终止"
            );
            tool_error("internal", "任务控制操作异常终止，请稍后重试")
        }
    }
}

// ---------------------------------------------------------------------------
// save_subtitle_file
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveSubtitleArgs {
    path: String,
    content: String,
    #[serde(default)]
    expected_revision: Option<String>,
}

async fn handle_save_subtitle_file(ctx: &McpContext, args: Value) -> McpToolCallResult {
    if let Err(result) = ensure_read_write(ctx) {
        return result;
    }
    let parsed: SaveSubtitleArgs = match parse_tool_args(args) {
        Ok(value) => value,
        Err(result) => return result,
    };
    let path = parsed.path.trim();
    if path.is_empty() {
        return tool_error("invalid_params", "path 必须是非空字符串");
    }
    if path.contains('\0') {
        return tool_error("invalid_params", "path 包含非法字符");
    }
    if parsed.content.len() > MAX_SUBTITLE_BYTES {
        return tool_error("invalid_params", "字幕内容超过 10 MiB 上限");
    }
    let expected_revision = parsed
        .expected_revision
        .as_deref()
        .map(str::trim)
        .filter(|revision| !revision.is_empty())
        .map(str::to_string);
    let path_buf = PathBuf::from(path);
    let policy = ctx.path_policy.clone();
    let content = parsed.content;
    let content_bytes = content.len();
    let join = tokio::task::spawn_blocking(move || {
        policy
            .atomic_write_subtitle_with_revision(&path_buf, &content, expected_revision.as_deref())
            .map(|revision| (revision, content_bytes))
    })
    .await;
    match join {
        Ok(Ok((revision, bytes))) => json_tool_result(&json!({
            "revision": revision,
            "bytes": bytes,
        })),
        Ok(Err(err)) => path_error_result(&err),
        Err(err) => {
            tracing::warn!(
                kind = join_error_kind(&err),
                operation = "save_subtitle_file",
                "MCP 字幕写入后台任务异常终止"
            );
            tool_error("internal", "字幕保存任务异常终止，请稍后重试")
        }
    }
}

// ---------------------------------------------------------------------------
// export_text_subtitle
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportSubtitleArgs {
    video_path: String,
    stream_index: usize,
    output_path: String,
    #[serde(default)]
    overwrite: bool,
}

struct PreparedExport {
    canonical_video: PathBuf,
    canonical_output: PathBuf,
    ffmpeg: PathBuf,
    output_format: &'static str,
    codec_muxer: &'static str,
}

enum ExportPrepareError {
    Path(PathPolicyError),
    FfmpegUnavailable,
}

enum ExportCommitError {
    AlreadyExists,
    Path(PathPolicyError),
}

fn export_format_for(path: &Path) -> Result<(&'static str, &'static str), PathPolicyError> {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());
    match ext.as_deref() {
        Some("srt") => Ok(("srt", "srt")),
        Some("ass") => Ok(("ass", "ass")),
        Some("vtt") => Ok(("vtt", "webvtt")),
        _ => Err(PathPolicyError::UnsupportedExtension(
            "仅支持 .srt、.ass、.vtt".to_string(),
        )),
    }
}

fn resolve_ffmpeg(configured: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(path) = configured {
        return Some(path);
    }
    match ocr_core::ffmpeg::FfmpegTools::detect_with(None, None) {
        Ok(tools) => Some(tools.ffmpeg),
        Err(_) => Some(PathBuf::from(if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        })),
    }
}

fn commit_export_content(
    policy: &McpPathPolicy,
    target: &Path,
    content: &str,
    overwrite: bool,
) -> Result<String, ExportCommitError> {
    if !overwrite {
        return match policy.atomic_write_subtitle_with_revision(target, content, None) {
            Ok(revision) => Ok(revision),
            Err(PathPolicyError::AlreadyExists(_))
            | Err(PathPolicyError::RevisionRequired(_))
            | Err(PathPolicyError::RevisionConflict(_)) => Err(ExportCommitError::AlreadyExists),
            Err(err) => Err(ExportCommitError::Path(err)),
        };
    }

    let mut last_error: Option<PathPolicyError> = None;
    for _ in 0..3 {
        let expected_revision = match compute_file_revision(target) {
            Ok(revision) => Some(revision),
            Err(PathPolicyError::NotFound(_)) => None,
            Err(err) => return Err(ExportCommitError::Path(err)),
        };
        match policy.atomic_write_subtitle_with_revision(
            target,
            content,
            expected_revision.as_deref(),
        ) {
            Ok(revision) => return Ok(revision),
            Err(err @ PathPolicyError::AlreadyExists(_))
            | Err(err @ PathPolicyError::RevisionConflict(_))
            | Err(err @ PathPolicyError::RevisionRequired(_)) => {
                last_error = Some(err);
            }
            Err(err) => return Err(ExportCommitError::Path(err)),
        }
    }
    Err(ExportCommitError::Path(last_error.unwrap_or_else(|| {
        PathPolicyError::RevisionConflict("导出提交时目标持续变化".to_string())
    })))
}

async fn handle_export_text_subtitle(ctx: &McpContext, args: Value) -> McpToolCallResult {
    if let Err(result) = ensure_read_write(ctx) {
        return result;
    }
    let parsed: ExportSubtitleArgs = match parse_tool_args(args) {
        Ok(value) => value,
        Err(result) => return result,
    };
    let video_path = parsed.video_path.trim();
    if video_path.is_empty() {
        return tool_error("invalid_params", "video_path 必须是非空字符串");
    }
    if video_path.contains('\0') {
        return tool_error("invalid_params", "video_path 包含非法字符");
    }
    let output_path = parsed.output_path.trim();
    if output_path.is_empty() {
        return tool_error("invalid_params", "output_path 必须是非空字符串");
    }
    if output_path.contains('\0') {
        return tool_error("invalid_params", "output_path 包含非法字符");
    }
    let overwrite = parsed.overwrite;
    let stream_index = parsed.stream_index;
    let ffmpeg_setting = ctx.state.settings_snapshot().ffmpeg_pathbuf();
    let policy = ctx.path_policy.clone();
    let video_path_owned = video_path.to_string();
    let output_path_owned = output_path.to_string();
    let prepare_policy = policy.clone();
    let prepared =
        tokio::task::spawn_blocking(move || -> Result<PreparedExport, ExportPrepareError> {
            let canonical_video = prepare_policy
                .validate_external_read_media(Path::new(&video_path_owned))
                .map_err(ExportPrepareError::Path)?;
            let canonical_output = prepare_policy
                .validate_external_write_subtitle(Path::new(&output_path_owned), overwrite)
                .map_err(ExportPrepareError::Path)?;
            let (output_format, codec_muxer) =
                export_format_for(&canonical_output).map_err(ExportPrepareError::Path)?;
            let ffmpeg =
                resolve_ffmpeg(ffmpeg_setting).ok_or(ExportPrepareError::FfmpegUnavailable)?;
            Ok(PreparedExport {
                canonical_video,
                canonical_output,
                ffmpeg,
                output_format,
                codec_muxer,
            })
        })
        .await;
    let prepared = match prepared {
        Ok(Ok(value)) => value,
        Ok(Err(ExportPrepareError::Path(err))) => return path_error_result(&err),
        Ok(Err(ExportPrepareError::FfmpegUnavailable)) => {
            return tool_error(
                "ffmpeg_failed",
                "未检测到可用的 FFmpeg，请检查设置中的 FFmpeg 配置",
            );
        }
        Err(err) => {
            tracing::warn!(
                kind = join_error_kind(&err),
                operation = "export_text_subtitle",
                "MCP 字幕导出准备任务异常终止"
            );
            return tool_error("internal", "字幕导出准备任务异常终止，请稍后重试");
        }
    };

    let permit = match acquire_heavy_permit(ctx).await {
        Ok(permit) => permit,
        Err(result) => return result,
    };
    let mut command = tokio::process::Command::new(&prepared.ffmpeg);
    command
        .args(["-nostdin", "-y", "-loglevel", "error", "-i"])
        .arg(&prepared.canonical_video)
        .args(["-map"])
        .arg(format!("0:{}", stream_index))
        .args(["-vn", "-an", "-dn", "-c:s", prepared.codec_muxer])
        .args(["-f", prepared.codec_muxer, "pipe:1"]);
    let (output, permit) = match run_bounded_child_with_permit(
        command,
        permit,
        EXPORT_TIMEOUT,
        MAX_SUBTITLE_BYTES,
        MAX_CHILD_STDERR_BYTES,
    )
    .await
    {
        (Ok(output), Some(permit)) => (output, permit),
        (Ok(_), None) => {
            return tool_error("internal", "字幕导出子进程异常终止，请稍后重试");
        }
        (Err(ChildRunError::Timeout), _) => {
            tracing::warn!(category = "timeout", "字幕轨导出超时，已终止并回收子进程");
            return tool_error("timeout", "字幕轨导出超时，已终止子进程");
        }
        (Err(ChildRunError::Cancelled), _) => {
            tracing::warn!(
                category = "cancelled",
                "字幕轨导出被取消，已终止并回收子进程"
            );
            return tool_error("ffmpeg_failed", "字幕轨导出失败，请稍后重试");
        }
        (Err(ChildRunError::TooLarge(stream)), _) => {
            if stream == "stdout" {
                tracing::warn!(
                    category = "output_too_large",
                    stream,
                    "字幕轨导出内容超过 10 MiB 上限"
                );
                return tool_error("invalid_params", "导出字幕内容超过 10 MiB 上限");
            }
            tracing::warn!(
                category = "output_too_large",
                stream,
                "字幕轨导出子进程 stderr 超过字节上限"
            );
            return tool_error("ffmpeg_failed", "字幕轨导出失败，请稍后重试");
        }
        (Err(ChildRunError::Spawn(kind)), _) => {
            tracing::warn!(category = "spawn_failed", error_kind = ?kind, "启动 ffmpeg 导出字幕失败");
            return tool_error("ffmpeg_failed", "字幕轨导出失败，请检查 FFmpeg 配置后重试");
        }
        (Err(ChildRunError::Io(kind)), _) => {
            tracing::warn!(category = "io_error", error_kind = ?kind, "字幕轨导出子进程通信失败");
            return tool_error("ffmpeg_failed", "字幕轨导出失败，请稍后重试");
        }
    };
    if !output.success {
        tracing::warn!(
            category = "ffmpeg_failed",
            exit_code = ?output.exit_code,
            stderr_bytes = output.stderr.len(),
            "字幕轨导出 ffmpeg 返回失败"
        );
        return tool_error(
            "ffmpeg_failed",
            "字幕轨导出失败，请确认视频包含指定的内封文本字幕轨后重试",
        );
    }
    if output.stdout.is_empty() {
        return tool_error(
            "ffmpeg_failed",
            "字幕轨导出内容为空，请确认视频包含指定的内封文本字幕轨后重试",
        );
    }
    let content = match String::from_utf8(output.stdout) {
        Ok(text) => text,
        Err(_) => {
            return tool_error("ffmpeg_failed", "导出的字幕内容不是有效 UTF-8 文本");
        }
    };
    let bytes = content.len();

    let target = prepared.canonical_output;
    let output_format = prepared.output_format;
    let commit_policy = policy;
    let join = tokio::task::spawn_blocking(move || -> Result<String, ExportCommitError> {
        let _permit = permit;
        commit_export_content(&commit_policy, &target, &content, overwrite)
    })
    .await;
    match join {
        Ok(Ok(revision)) => json_tool_result(&json!({
            "output_format": output_format,
            "bytes": bytes,
            "revision": revision,
        })),
        Ok(Err(ExportCommitError::AlreadyExists)) => tool_error(
            "already_exists",
            "目标字幕文件已存在；如需覆盖请显式设置 overwrite=true",
        ),
        Ok(Err(ExportCommitError::Path(err))) => path_error_result(&err),
        Err(err) => {
            tracing::warn!(
                kind = join_error_kind(&err),
                operation = "export_text_subtitle",
                "MCP 字幕导出提交任务异常终止"
            );
            tool_error("internal", "字幕导出提交任务异常终止，请稍后重试")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, RwLock};

    use crate::dto::{Settings, TaskProgress, TaskStatus};
    use crate::event_sink::{EventSink, NoopEventSink};
    use crate::mcp::auth::default_allowed_hosts;
    use crate::mcp::{
        build_default_tool_registry, McpAuthSnapshot, McpToolDispatcher, RunningMcpHttpServer,
        DEFAULT_HEAVY_OP_PERMITS,
    };
    use crate::mcp_path_policy::{compute_bytes_revision, McpPathPolicy};
    use crate::state::AppState;
    use crate::task_service::TaskService;

    const TEST_TOKEN: &str = "test-token-0123456789";
    const BLOCKER_TASK_ID: &str = "0000000000000-blocker";

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(name: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = PathBuf::from(format!(
                "/tmp/opencode/mcp-4-1-{name}-{}-{seq}",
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

        async fn call_tool_error_json(&self, name: &str, arguments: Value) -> Value {
            let text = self.call_tool_error_result(name, arguments).await;
            serde_json::from_str(&text).unwrap_or_else(|err| {
                panic!("工具 {name} 错误文本不是合法 JSON：{err}; text={text}")
            })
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

    async fn start_test_server_in_root(
        root: &TempRoot,
        settings: Settings,
        access_mode: McpAccessMode,
    ) -> TestServer {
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
        TestServer {
            ctx,
            server,
            client,
            base_url,
            token: TEST_TOKEN.to_string(),
        }
    }

    async fn start_test_server(
        name: &str,
        settings: Settings,
        access_mode: McpAccessMode,
    ) -> (TempRoot, TestServer) {
        let root = TempRoot::new(name);
        let server = start_test_server_in_root(&root, settings, access_mode).await;
        (root, server)
    }

    fn write_text(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("创建父目录失败");
        }
        fs::write(path, text).expect("写入测试文件失败");
    }

    #[cfg(unix)]
    fn write_executable_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        write_text(path, body);
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .expect("设置测试脚本可执行权限失败");
    }

    fn make_task_dto(task_id: &str, status: TaskStatus, task_dir: &Path, path: &Path) -> TaskDto {
        serde_json::from_value(json!({
            "task_id": task_id,
            "path": path.display().to_string(),
            "name": path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("test.mp4"),
            "status": status,
            "task_dir": task_dir.display().to_string(),
            "run": RunSettings::default(),
            "export": ExportSettings::default(),
            "progress": TaskProgress::default(),
        }))
        .expect("构造测试任务 DTO 失败")
    }

    fn seed_task(env: &TestServer, root: &Path, task_id: &str, status: TaskStatus) -> PathBuf {
        let task_dir = root.join("tasks").join(task_id);
        fs::create_dir_all(&task_dir).expect("创建任务目录失败");
        let task = make_task_dto(
            task_id,
            status,
            &task_dir,
            &root.join(format!("{task_id}.mp4")),
        );
        env.ctx
            .state
            .insert_task(task, Arc::new(AtomicBool::new(false)));
        task_dir
    }

    fn install_active_blocker(env: &TestServer, root: &Path) -> PathBuf {
        let blocker_dir = root.join("tasks").join("blocker-task");
        fs::create_dir_all(&blocker_dir).expect("创建阻塞任务目录失败");
        let task = make_task_dto(
            BLOCKER_TASK_ID,
            TaskStatus::Waiting,
            &blocker_dir,
            &root.join("blocker.mp4"),
        );
        env.ctx
            .state
            .insert_task(task, Arc::new(AtomicBool::new(false)));
        env.ctx.state.set_auto_advance(true);
        let (claimed, _run_id) = env
            .ctx
            .state
            .claim_next_waiting()
            .expect("应认领阻塞任务占住 active");
        assert_eq!(claimed.task_id, BLOCKER_TASK_ID);
        blocker_dir
    }

    fn acquire_ticket(store: &IdempotencyStore, key: &str, fingerprint: &str) -> IdempotencyTicket {
        match store.begin(key, fingerprint) {
            IdempotencyBegin::Acquired(ticket) => ticket,
            other => panic!("期望取得幂等占位，实际为 {other:?}"),
        }
    }

    fn assert_tool_error_code(text: &str, expected: &str) {
        let value: Value = serde_json::from_str(text)
            .unwrap_or_else(|err| panic!("错误文本不是合法 JSON：{err}; text={text}"));
        assert_eq!(value["error"], expected, "错误类别不符：{value}");
        let message = value["message"].as_str().unwrap_or_default();
        assert!(!message.is_empty(), "错误缺少安全中文提示：{value}");
    }

    fn count_tasks(env: &TestServer) -> usize {
        env.ctx.state.tasks_snapshot().len()
    }

    #[cfg(unix)]
    fn assert_no_export_temp_files(dir: &Path) {
        let leftovers: Vec<String> = fs::read_dir(dir)
            .expect("读取输出目录失败")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".mcp-export-") && name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "残留导出临时文件：{leftovers:?}");
    }

    #[test]
    fn idempotency_store_handles_replay_conflict_inflight_abort_and_fifo() {
        let store = IdempotencyStore::new(2);
        assert_eq!(store.len(), 0);

        let ticket = acquire_ticket(&store, "key-a", "fp-a");
        assert_eq!(store.len(), 1);
        assert!(matches!(
            store.begin("key-a", "fp-a"),
            IdempotencyBegin::InFlight
        ));
        assert!(matches!(
            store.begin("key-a", "fp-other"),
            IdempotencyBegin::Conflict
        ));

        store.abort(&ticket);
        assert_eq!(store.len(), 0);
        let retry = acquire_ticket(&store, "key-a", "fp-a");
        store.complete(&retry, r#"{"ok":true}"#.to_string());
        match store.begin("key-a", "fp-a") {
            IdempotencyBegin::Replay(response) => assert_eq!(response, r#"{"ok":true}"#),
            other => panic!("期望命中幂等重放，实际为 {other:?}"),
        }
        assert!(matches!(
            store.begin("key-a", "fp-changed"),
            IdempotencyBegin::Conflict
        ));

        let ticket_b = acquire_ticket(&store, "key-b", "fp-b");
        store.complete(&ticket_b, "{}".to_string());
        assert_eq!(store.len(), 2);

        let ticket_c = acquire_ticket(&store, "key-c", "fp-c");
        store.complete(&ticket_c, "{}".to_string());
        assert_eq!(store.len(), 2, "超过容量应淘汰最旧条目");
        match store.begin("key-a", "fp-a") {
            IdempotencyBegin::Acquired(fresh) => store.abort(&fresh),
            other => panic!("最旧条目应已被 FIFO 淘汰，实际为 {other:?}"),
        }
        match store.begin("key-c", "fp-c") {
            IdempotencyBegin::Replay(_) => {}
            other => panic!("较新条目应仍在缓存中，实际为 {other:?}"),
        }

        assert_eq!(MAX_IDEMPOTENCY_ENTRIES, 200);
        let default_store = IdempotencyStore::default();
        for index in 0..250 {
            let key = format!("bulk-{index:03}");
            let ticket = acquire_ticket(&default_store, &key, "fp");
            default_store.complete(&ticket, format!("{{\"index\":{index}}}"));
        }
        assert_eq!(default_store.len(), 200);
        assert!(matches!(
            default_store.begin("bulk-000", "fp"),
            IdempotencyBegin::Acquired(_)
        ));
        match default_store.begin("bulk-249", "fp") {
            IdempotencyBegin::Replay(response) => {
                assert!(response.contains("\"index\":249"));
            }
            other => panic!("最新条目应可重放，实际为 {other:?}"),
        }
    }

    #[test]
    fn idempotency_store_never_evicts_inflight_entries() {
        let store = IdempotencyStore::default();
        let inflight = acquire_ticket(&store, "key-inflight", "fp-inflight");
        for index in 0..250 {
            let key = format!("bulk-other-{index:03}");
            let ticket = acquire_ticket(&store, &key, "fp-other");
            store.complete(&ticket, format!("{{\"index\":{index}}}"));
        }
        assert_eq!(store.len(), MAX_IDEMPOTENCY_ENTRIES);
        assert!(matches!(
            store.begin("key-inflight", "fp-inflight"),
            IdempotencyBegin::InFlight
        ));
        assert!(matches!(
            store.begin("key-inflight", "fp-different"),
            IdempotencyBegin::Conflict
        ));
        store.abort(&inflight);

        let small = IdempotencyStore::new(2);
        let first = acquire_ticket(&small, "small-a", "fp");
        let second = acquire_ticket(&small, "small-b", "fp");
        assert!(matches!(
            small.begin("small-c", "fp"),
            IdempotencyBegin::Busy
        ));
        assert_eq!(small.len(), 2, "全部 InFlight 时不得超容量或误删");
        assert!(matches!(
            small.begin("small-a", "fp"),
            IdempotencyBegin::InFlight
        ));
        small.abort(&first);
        let third = acquire_ticket(&small, "small-c", "fp");
        small.abort(&second);
        small.abort(&third);
        assert_eq!(small.len(), 0);
    }

    #[tokio::test]
    async fn readonly_mode_blocks_all_control_tools_without_side_effects() {
        let (root, env) =
            start_test_server("readonly", Settings::default(), McpAccessMode::ReadOnly).await;
        let video = root.path().join("media/readonly.mp4");
        write_text(&video, "fake video");
        let save_path = root.path().join("readonly-out/save.srt");
        let export_path = root.path().join("readonly-out/export.srt");
        let task_dir = seed_task(&env, root.path(), "task-readonly", TaskStatus::Waiting);

        let start_error = env
            .call_tool_error_result(
                "start_task",
                json!({"videos": [video.display().to_string()]}),
            )
            .await;
        assert!(
            start_error.contains("权限不足"),
            "ReadOnly 应拒绝 start_task：{start_error}"
        );

        let control_error = env
            .call_tool_error_result(
                "control_task",
                json!({"task_id": "task-readonly", "action": "pause"}),
            )
            .await;
        assert!(
            control_error.contains("权限不足"),
            "ReadOnly 应拒绝 control_task：{control_error}"
        );

        let save_error = env
            .call_tool_error_result(
                "save_subtitle_file",
                json!({"path": save_path.display().to_string(), "content": "1\n"}),
            )
            .await;
        assert!(
            save_error.contains("权限不足"),
            "ReadOnly 应拒绝 save_subtitle_file：{save_error}"
        );

        let export_error = env
            .call_tool_error_result(
                "export_text_subtitle",
                json!({
                    "video_path": video.display().to_string(),
                    "stream_index": 0,
                    "output_path": export_path.display().to_string(),
                }),
            )
            .await;
        assert!(
            export_error.contains("权限不足"),
            "ReadOnly 应拒绝 export_text_subtitle：{export_error}"
        );

        assert_eq!(count_tasks(&env), 1);
        let stored = env.ctx.state.task("task-readonly").expect("应保留种子任务");
        assert_eq!(stored.status, TaskStatus::Waiting);
        assert!(!task_dir.join(".cancelled").exists());
        assert!(!save_path.exists());
        assert!(!export_path.exists());
        assert_eq!(env.ctx.idempotency.len(), 0);
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS
        );

        env.shutdown().await;
    }

    #[tokio::test]
    async fn start_task_enqueues_safe_summary_and_replays_idempotently() {
        let (root, env) =
            start_test_server("start-task", Settings::default(), McpAccessMode::ReadWrite).await;
        let root_path = root.path();
        install_active_blocker(&env, root_path);
        let clip = root_path.join("media/clip1.mp4");
        write_text(&clip, "fake video");

        let mut run_value = serde_json::to_value(RunSettings::default()).unwrap();
        run_value["fps"] = json!(3.0);
        let export_value = serde_json::to_value(ExportSettings::default()).unwrap();
        let args = json!({
            "videos": [clip.display().to_string()],
            "roi": {"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3},
            "primary_alignment": "an8",
            "secondary_roi": {"x": 0.1, "y": 0.6, "w": 0.5, "h": 0.3},
            "secondary_alignment": "an2",
            "pgs_subtitle_index": 1,
            "run": run_value,
            "export": export_value,
            "idempotency_key": "start-key-1",
        });

        let result = env.call_tool_ok("start_task", args.clone()).await;
        assert_eq!(result["idempotent_replay"], false);
        assert_eq!(
            result["queue_side_effect"],
            "enqueuing enables global auto_advance"
        );
        assert_eq!(result["queue"]["active_task_id"], BLOCKER_TASK_ID);
        assert_eq!(result["queue"]["auto_advance"], true);
        let task_ids = result["task_ids"].as_array().expect("task_ids 应为数组");
        assert_eq!(task_ids.len(), 1);
        let task_id = task_ids[0].as_str().expect("task_id 应为字符串");
        let tasks = result["tasks"].as_array().expect("tasks 应为数组");
        assert_eq!(tasks.len(), 1);
        let summary = &tasks[0];
        assert_eq!(summary["task_id"], task_id);
        assert_eq!(summary["name"], "clip1.mp4");
        assert_eq!(summary["status"], "waiting");
        assert!(summary.get("path").is_none(), "摘要不得暴露绝对路径");
        assert!(
            !result
                .to_string()
                .contains(&root_path.display().to_string()),
            "响应不得泄露测试绝对路径：{result}"
        );
        assert_eq!(count_tasks(&env), 2, "应新增一个排队任务");

        let stored = env.ctx.state.task(task_id).expect("任务应写入状态表");
        assert_eq!(stored.status, TaskStatus::Waiting);
        assert_eq!(stored.run.fps, 3.0);
        assert_eq!(stored.primary_alignment, SubtitleAlignment::An8);
        assert_eq!(stored.secondary_alignment, SubtitleAlignment::An2);
        assert_eq!(stored.pgs_subtitle_index, Some(1));
        assert_eq!(stored.roi.as_ref().map(|roi| roi.x), Some(0.1));
        assert!(stored.secondary_roi.is_some());

        let replay = env.call_tool_ok("start_task", args.clone()).await;
        assert_eq!(replay["idempotent_replay"], true);
        assert_eq!(replay["task_ids"], result["task_ids"]);
        assert_eq!(replay["tasks"], result["tasks"]);
        assert_eq!(count_tasks(&env), 2, "幂等重放不得重复入队");

        let mut conflict_args = args;
        conflict_args["roi"]["x"] = json!(0.2);
        let conflict = env.call_tool_error_json("start_task", conflict_args).await;
        assert_eq!(conflict["error"], "idempotency_conflict");
        assert_eq!(count_tasks(&env), 2, "幂等冲突不得产生副作用");

        env.shutdown().await;
    }

    /// 测试用最小 JSON Schema 校验器：覆盖 start_task schema 实际使用的关键字，
    /// 用于对照 schema 声明与服务端反序列化结果是否一致。
    fn schema_accepts(schema: &Value, value: &Value) -> bool {
        if let Some(expected_type) = schema.get("type") {
            let matches_type = |name: &str| match name {
                "object" => value.is_object(),
                "array" => value.is_array(),
                "string" => value.is_string(),
                "number" => value.is_number(),
                "integer" => value.is_i64() || value.is_u64(),
                "boolean" => value.is_boolean(),
                "null" => value.is_null(),
                _ => false,
            };
            let type_ok = match expected_type {
                Value::String(name) => matches_type(name),
                Value::Array(names) => names.iter().filter_map(Value::as_str).any(matches_type),
                _ => false,
            };
            if !type_ok {
                return false;
            }
        }
        if let Some(enum_values) = schema.get("enum").and_then(Value::as_array) {
            if !enum_values.contains(value) {
                return false;
            }
        }
        if let Some(number) = value.as_f64() {
            if let Some(minimum) = schema.get("minimum").and_then(Value::as_f64) {
                if number < minimum {
                    return false;
                }
            }
            if let Some(maximum) = schema.get("maximum").and_then(Value::as_f64) {
                if number > maximum {
                    return false;
                }
            }
        }
        if let (Some(required), Some(object)) = (
            schema.get("required").and_then(Value::as_array),
            value.as_object(),
        ) {
            for key in required {
                let Some(key) = key.as_str() else {
                    return false;
                };
                if !object.contains_key(key) {
                    return false;
                }
            }
        }
        if let Some(object) = value.as_object() {
            let properties = schema.get("properties").and_then(Value::as_object);
            for (key, property_value) in object {
                if let Some(property_schema) = properties.and_then(|props| props.get(key)) {
                    if !schema_accepts(property_schema, property_value) {
                        return false;
                    }
                } else if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
                    return false;
                }
            }
        }
        if let (Some(items_schema), Some(array)) = (schema.get("items"), value.as_array()) {
            if let Some(min_items) = schema.get("minItems").and_then(Value::as_u64) {
                if array.len() < min_items as usize {
                    return false;
                }
            }
            if let Some(max_items) = schema.get("maxItems").and_then(Value::as_u64) {
                if array.len() > max_items as usize {
                    return false;
                }
            }
            if !array.iter().all(|item| schema_accepts(items_schema, item)) {
                return false;
            }
        }
        true
    }

    #[test]
    fn start_task_schema_exposes_region_and_top_level_style_rule() {
        let registry = build_default_tool_registry();
        let tools = registry.list_tools();
        let start = tools
            .iter()
            .find(|tool| tool.name == "start_task")
            .expect("缺少 start_task 工具");
        let schema = &start.input_schema;
        assert_eq!(schema["additionalProperties"], false);
        let top_props = schema["properties"]
            .as_object()
            .expect("start_task properties 必须是对象");
        assert!(top_props.contains_key("style_rule"));
        assert!(
            !top_props.contains_key("styleRule"),
            "start_task schema 不应声明未支持的 camelCase styleRule 别名"
        );
        assert_eq!(top_props["style_rule"]["type"], "string");
        assert!(
            schema["description"]
                .as_str()
                .unwrap_or_default()
                .contains("PGS"),
            "start_task schema 描述应写明 PGS 模式不支持视觉样式规则"
        );
        let region_item = &schema["properties"]["regions"]["items"];
        let region_props = region_item["properties"]
            .as_object()
            .expect("start_task regions.items.properties 必须是对象");
        for key in [
            "id",
            "slot",
            "roi",
            "language",
            "detectedLanguage",
            "alignment",
            "wrap",
            "origin",
            "role",
            "name",
            "anchor",
            "style_rule",
        ] {
            assert!(
                region_props.contains_key(key),
                "start_task regions.items schema 缺少字段 {key}"
            );
        }
        assert_eq!(region_props["role"]["type"], "string");
        assert_eq!(
            region_props["role"]["enum"],
            json!(["general", "dialogue", "note", "ost"])
        );
        assert_eq!(region_props["name"]["type"], "string");
        assert_eq!(region_props["style_rule"]["type"], "string");
        assert_eq!(region_item["required"], json!(["roi"]));
        let anchor = &region_props["anchor"];
        assert_eq!(anchor["type"], "object");
        let anchor_props = anchor["properties"]
            .as_object()
            .expect("start_task regions.items.anchor.properties 必须是对象");
        for (key, expected_type) in [
            ("id", json!("integer")),
            ("cx", json!("number")),
            ("cy", json!("number")),
            ("height", json!("number")),
            ("language", json!(["string", "null"])),
            ("dedup_expand_x", json!("number")),
            ("dedup_expand_y", json!("number")),
            ("vlm_safe_roi", json!(["object", "null"])),
        ] {
            assert!(
                anchor_props.contains_key(key),
                "start_task anchor schema 缺少字段 {key}"
            );
            assert_eq!(
                anchor_props[key]["type"], expected_type,
                "start_task anchor 字段 {key} 类型不符"
            );
        }
        assert_eq!(
            anchor_props["id"]["minimum"],
            json!(0),
            "start_task anchor.id 下界应为 0"
        );
        assert_eq!(
            anchor_props["id"]["maximum"],
            json!(u32::MAX),
            "start_task anchor.id 上界应为 u32::MAX"
        );

        let base_roi = json!({"x": 0.1, "y": 0.2, "w": 0.5, "h": 0.3});
        let valid_style_rule_args = json!({
            "videos": ["/tmp/opencode/valid.mp4"],
            "roi": base_roi.clone(),
            "style_rule": "忽略花体"
        });
        assert!(
            schema_accepts(schema, &valid_style_rule_args),
            "合法顶层 style_rule 应通过 schema"
        );
        serde_json::from_value::<StartTaskArgs>(valid_style_rule_args)
            .expect("合法顶层 style_rule 应通过反序列化");

        // 反例①：顶层 styleRule 未在 schema 声明，两侧均应拒绝。
        let camel_case_style_rule = json!({
            "videos": ["/tmp/opencode/valid.mp4"],
            "roi": base_roi.clone(),
            "styleRule": "忽略花体"
        });
        assert!(
            !schema_accepts(schema, &camel_case_style_rule),
            "schema 应拒绝未声明的顶层 styleRule"
        );
        assert!(
            serde_json::from_value::<StartTaskArgs>(camel_case_style_rule).is_err(),
            "反序列化应拒绝未声明的顶层 styleRule"
        );

        // 可空可选字段：language / vlm_safe_roi 显式 null 应两侧通过。
        let nullable_anchor = json!({
            "videos": ["/tmp/opencode/valid.mp4"],
            "regions": [{
                "slot": 1,
                "roi": base_roi.clone(),
                "anchor": {"language": null, "vlm_safe_roi": null}
            }]
        });
        assert!(
            schema_accepts(schema, &nullable_anchor),
            "schema 应接受 anchor.language/vlm_safe_roi 显式 null"
        );
        let parsed = serde_json::from_value::<StartTaskArgs>(nullable_anchor)
            .expect("anchor.language/vlm_safe_roi 显式 null 应通过反序列化");
        let anchor = parsed.regions[0]
            .anchor
            .as_ref()
            .expect("反序列化后应保留 anchor");
        assert!(anchor.language.is_none());
        assert!(anchor.vlm_safe_roi.is_none());

        // 反例③：anchor.id 超出 u32 上界应被两侧拒绝。
        let overflow_id_anchor = json!({
            "videos": ["/tmp/opencode/valid.mp4"],
            "regions": [{
                "slot": 1,
                "roi": base_roi.clone(),
                "anchor": {"id": 4294967296u64}
            }]
        });
        assert!(
            !schema_accepts(schema, &overflow_id_anchor),
            "schema 应拒绝超出 u32::MAX 的 anchor.id"
        );
        assert!(
            serde_json::from_value::<StartTaskArgs>(overflow_id_anchor).is_err(),
            "反序列化应拒绝超出 u32::MAX 的 anchor.id"
        );

        // 反例②：逐轴参数化覆盖 dedup_expand_x / dedup_expand_y 显式 null 拒绝与省略通过。
        for null_axis in ["dedup_expand_x", "dedup_expand_y"] {
            let other_axis = if null_axis == "dedup_expand_x" {
                "dedup_expand_y"
            } else {
                "dedup_expand_x"
            };
            let mut explicit_null = serde_json::Map::new();
            explicit_null.insert(null_axis.to_string(), Value::Null);
            let explicit_null_anchor = json!({
                "videos": ["/tmp/opencode/valid.mp4"],
                "regions": [{
                    "slot": 1,
                    "roi": base_roi.clone(),
                    "anchor": Value::Object(explicit_null)
                }]
            });
            assert!(
                !schema_accepts(schema, &explicit_null_anchor),
                "schema 应拒绝 anchor.{null_axis} 显式 null"
            );
            assert!(
                serde_json::from_value::<StartTaskArgs>(explicit_null_anchor).is_err(),
                "反序列化应拒绝 anchor.{null_axis} 显式 null"
            );

            let mut omitted_anchor = serde_json::Map::new();
            omitted_anchor.insert("id".into(), json!(1));
            omitted_anchor.insert("cx".into(), json!(0.5));
            omitted_anchor.insert("cy".into(), json!(0.8));
            omitted_anchor.insert("height".into(), json!(0.1));
            omitted_anchor.insert(other_axis.into(), json!(1.25));
            let omitted_axis_anchor = json!({
                "videos": ["/tmp/opencode/valid.mp4"],
                "regions": [{
                    "slot": 1,
                    "roi": base_roi.clone(),
                    "anchor": Value::Object(omitted_anchor)
                }]
            });
            assert!(
                schema_accepts(schema, &omitted_axis_anchor),
                "schema 应接受省略 {null_axis} 的 anchor"
            );
            let parsed = serde_json::from_value::<StartTaskArgs>(omitted_axis_anchor)
                .unwrap_or_else(|err| panic!("省略 {null_axis} 的 anchor 应通过反序列化：{err}"));
            let anchor = parsed.regions[0]
                .anchor
                .as_ref()
                .expect("反序列化后应保留 anchor");
            if null_axis == "dedup_expand_x" {
                assert!(anchor.dedup_expand_x.is_none());
                assert_eq!(anchor.dedup_expand_y, Some(1.25));
            } else {
                assert_eq!(anchor.dedup_expand_x, Some(1.25));
                assert!(anchor.dedup_expand_y.is_none());
            }
        }
    }

    #[tokio::test]
    async fn start_task_normalizes_style_rules_and_fingerprints_them() {
        let (root, env) =
            start_test_server("start-style", Settings::default(), McpAccessMode::ReadWrite).await;
        let root_path = root.path();
        install_active_blocker(&env, root_path);
        let clip = root_path.join("media/style.mp4");
        write_text(&clip, "fake video");
        let clip_string = clip.display().to_string();
        let roi = json!({"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1});

        let args = json!({
            "videos": [clip_string],
            "regions": [{
                "slot": 1,
                "roi": roi,
                "style_rule": "  忽略连笔花体  \r\n第二行  "
            }],
            "idempotency_key": "style-key-1"
        });
        let result = env.call_tool_ok("start_task", args.clone()).await;
        assert_eq!(result["idempotent_replay"], false);
        let task_id = result["task_ids"][0]
            .as_str()
            .expect("task_id 应为字符串")
            .to_string();
        let stored = env.ctx.state.task(&task_id).expect("任务应写入状态表");
        assert_eq!(stored.regions.len(), 1);
        assert_eq!(
            stored.regions[0].style_rule.as_deref(),
            Some("忽略连笔花体\n第二行"),
            "入队任务应保留归一化后的区域 style_rule"
        );
        assert_eq!(stored.style_rule, None);
        assert_eq!(count_tasks(&env), 2);

        // 等价空白/换行规则归一化后指纹一致，应命中幂等重放。
        let replay_args = json!({
            "videos": [clip_string],
            "regions": [{
                "slot": 1,
                "roi": roi,
                "style_rule": "忽略连笔花体\r\n第二行  \r"
            }],
            "idempotency_key": "style-key-1"
        });
        let replay = env.call_tool_ok("start_task", replay_args).await;
        assert_eq!(replay["idempotent_replay"], true);
        assert_eq!(replay["task_ids"], result["task_ids"]);
        assert_eq!(count_tasks(&env), 2, "等价规则重放不得重复入队");

        // 仅修改 style_rule 也必须触发幂等冲突。
        let mut conflict_args = args;
        conflict_args["regions"][0]["style_rule"] = json!("仅保留印刷体");
        let conflict = env.call_tool_error_json("start_task", conflict_args).await;
        assert_eq!(conflict["error"], "idempotency_conflict");
        assert_eq!(count_tasks(&env), 2, "幂等冲突不得产生副作用");

        // 旧单框 roi 顶层 style_rule 归一化并写入任务。
        let top_result = env
            .call_tool_ok(
                "start_task",
                json!({
                    "videos": [clip_string],
                    "roi": roi,
                    "style_rule": "  仅保留花体  \r\n第二行  "
                }),
            )
            .await;
        let top_task_id = top_result["task_ids"][0]
            .as_str()
            .expect("task_id 应为字符串")
            .to_string();
        let top_stored = env
            .ctx
            .state
            .task(&top_task_id)
            .expect("顶层规则任务应写入状态表");
        assert_eq!(top_stored.style_rule.as_deref(), Some("仅保留花体\n第二行"));
        assert!(top_stored.regions.is_empty());
        assert_eq!(count_tasks(&env), 3);

        let before_tasks = count_tasks(&env);
        let before_idempotency = env.ctx.idempotency.len();
        let invalid_cases = vec![
            json!({
                "videos": [clip_string],
                "regions": [{
                    "slot": 1,
                    "roi": roi,
                    "style_rule": "花体\u{0007}"
                }],
                "idempotency_key": "invalid-style-key"
            }),
            json!({
                "videos": [clip_string],
                "regions": [{
                    "slot": 1,
                    "roi": roi,
                    "style_rule": "花".repeat(501)
                }]
            }),
            json!({
                "videos": [clip_string],
                "roi": roi,
                "style_rule": "花体\u{0007}"
            }),
            json!({
                "videos": [clip_string],
                "roi": roi,
                "style_rule": "花".repeat(501)
            }),
            json!({
                "videos": [clip_string],
                "regions": [{
                    "slot": 1,
                    "roi": roi,
                    "style_rule": "忽略花体"
                }],
                "style_rule": "忽略花体"
            }),
            json!({
                "videos": [clip_string],
                "style_rule": "忽略花体"
            }),
            json!({
                "videos": [clip_string],
                "roi": roi,
                "pgs_subtitle_index": 0,
                "style_rule": "忽略花体"
            }),
        ];
        for args in invalid_cases {
            let error = env.call_tool_error_json("start_task", args).await;
            assert_eq!(
                error["error"], "invalid_params",
                "非法或冲突 style_rule 应返回 invalid_params：{error}"
            );
        }
        assert_eq!(count_tasks(&env), before_tasks, "非法规则不得入队");
        assert_eq!(
            env.ctx.idempotency.len(),
            before_idempotency,
            "非法规则应在占用幂等键之前被拒绝"
        );

        // regions 非空时顶层纯空白规则归一化为 None，不构成冲突。
        let blank_top = env
            .call_tool_ok(
                "start_task",
                json!({
                    "videos": [clip_string],
                    "regions": [{
                        "slot": 1,
                        "roi": roi
                    }],
                    "style_rule": " \r\n "
                }),
            )
            .await;
        assert_eq!(blank_top["idempotent_replay"], false);
        assert_eq!(count_tasks(&env), before_tasks + 1);

        // PGS 区域级非空 style_rule：必须在占用幂等键前拒绝且不入队。
        let pgs_before_tasks = count_tasks(&env);
        let pgs_before_idempotency = env.ctx.idempotency.len();
        let second_roi = json!({"x": 0.1, "y": 0.1, "w": 0.8, "h": 0.1});
        let pgs_style_rule_args = json!({
            "videos": [clip_string],
            "pgs_subtitle_index": 0,
            "regions": [
                {"slot": 1, "roi": roi},
                {
                    "slot": 2,
                    "roi": second_roi.clone(),
                    "style_rule": "忽略花体"
                }
            ],
            "idempotency_key": "pgs-region-style-key"
        });
        let pgs_error = env
            .call_tool_error_json("start_task", pgs_style_rule_args)
            .await;
        assert_eq!(
            pgs_error["error"], "invalid_params",
            "PGS 区域非空 style_rule 应被拒绝：{pgs_error}"
        );
        assert_eq!(
            count_tasks(&env),
            pgs_before_tasks,
            "PGS 区域非空 style_rule 不得入队"
        );
        assert_eq!(
            env.ctx.idempotency.len(),
            pgs_before_idempotency,
            "PGS 区域非空 style_rule 应在占用幂等键之前被拒绝"
        );

        // 同一请求仅将规则改为纯空白：归一化为 None 后允许入队，且同幂等键未被占用。
        let pgs_blank_args = json!({
            "videos": [clip_string],
            "pgs_subtitle_index": 0,
            "regions": [
                {"slot": 1, "roi": roi},
                {
                    "slot": 2,
                    "roi": second_roi,
                    "style_rule": " \r\n "
                }
            ],
            "idempotency_key": "pgs-region-style-key"
        });
        let pgs_blank = env.call_tool_ok("start_task", pgs_blank_args).await;
        assert_eq!(pgs_blank["idempotent_replay"], false);
        let pgs_task_id = pgs_blank["task_ids"][0]
            .as_str()
            .expect("task_id 应为字符串")
            .to_string();
        let pgs_stored = env
            .ctx
            .state
            .task(&pgs_task_id)
            .expect("PGS 任务应写入状态表");
        assert_eq!(pgs_stored.regions.len(), 2);
        assert_eq!(
            pgs_stored.regions[1].style_rule, None,
            "PGS 区域纯空白规则应归一化为 None"
        );
        assert_eq!(count_tasks(&env), pgs_before_tasks + 1);

        env.shutdown().await;
    }

    #[tokio::test]
    async fn start_task_fingerprints_region_role_and_name() {
        let (root, env) = start_test_server(
            "start-region-role-name",
            Settings::default(),
            McpAccessMode::ReadWrite,
        )
        .await;
        let root_path = root.path();
        install_active_blocker(&env, root_path);
        let clip = root_path.join("media/role.mp4");
        write_text(&clip, "fake video");
        let clip_string = clip.display().to_string();
        let roi = json!({"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1});
        let args = json!({
            "videos": [clip_string],
            "regions": [{
                "slot": 1,
                "roi": roi,
                "role": "note",
                "name": "  注释区  "
            }],
            "idempotency_key": "role-name-key"
        });
        let result = env.call_tool_ok("start_task", args.clone()).await;
        assert_eq!(result["idempotent_replay"], false);
        let task_id = result["task_ids"][0]
            .as_str()
            .expect("task_id 应为字符串")
            .to_string();
        let stored = env.ctx.state.task(&task_id).expect("任务应写入状态表");
        assert_eq!(stored.regions.len(), 1);
        assert_eq!(stored.regions[0].role, ocr_core::types::RegionRole::Note);
        assert_eq!(
            stored.regions[0].name.as_deref(),
            Some("注释区"),
            "入队任务应收到归一化后的区域名称"
        );
        let after_first = count_tasks(&env);

        // 只差首尾空白的等价名称应命中同一幂等键重放。
        let mut normalized_name_replay = args.clone();
        normalized_name_replay["regions"][0]["name"] = json!("注释区");
        let replay = env.call_tool_ok("start_task", normalized_name_replay).await;
        assert_eq!(replay["idempotent_replay"], true);
        assert_eq!(replay["task_ids"], result["task_ids"]);
        assert_eq!(count_tasks(&env), after_first, "幂等重放不得产生副作用");

        // 仅修改 name 必须触发幂等冲突。
        let mut name_conflict = args.clone();
        name_conflict["regions"][0]["name"] = json!("场景注释");
        let err = env.call_tool_error_json("start_task", name_conflict).await;
        assert_eq!(err["error"], "idempotency_conflict");
        assert_eq!(count_tasks(&env), after_first, "幂等冲突不得产生副作用");

        // 仅修改 role 必须触发幂等冲突。
        let mut role_conflict = args;
        role_conflict["regions"][0]["role"] = json!("ost");
        let err = env.call_tool_error_json("start_task", role_conflict).await;
        assert_eq!(err["error"], "idempotency_conflict");
        assert_eq!(count_tasks(&env), after_first, "幂等冲突不得产生副作用");

        // 缺省 name 与纯空白 name 视为等价；缺省 role 等价于 general。
        let blank_key_args = json!({
            "videos": [clip_string],
            "regions": [{
                "slot": 1,
                "roi": roi
            }],
            "idempotency_key": "role-name-blank-key"
        });
        let blank_result = env.call_tool_ok("start_task", blank_key_args.clone()).await;
        assert_eq!(blank_result["idempotent_replay"], false);
        let blank_task_id = blank_result["task_ids"][0]
            .as_str()
            .expect("task_id 应为字符串")
            .to_string();
        let blank_stored = env
            .ctx
            .state
            .task(&blank_task_id)
            .expect("任务应写入状态表");
        assert_eq!(
            blank_stored.regions[0].role,
            ocr_core::types::RegionRole::General
        );
        assert_eq!(blank_stored.regions[0].name, None);
        let after_blank = count_tasks(&env);
        let mut blank_name_replay = blank_key_args;
        blank_name_replay["regions"][0]["name"] = json!("  \r\n ");
        let replay = env.call_tool_ok("start_task", blank_name_replay).await;
        assert_eq!(replay["idempotent_replay"], true);
        assert_eq!(replay["task_ids"], blank_result["task_ids"]);
        assert_eq!(count_tasks(&env), after_blank, "幂等重放不得产生副作用");

        // 区域名称仍须遵守 32 个 Unicode 字符上限，且拒绝时不产生副作用。
        let overlong = env
            .call_tool_error_json(
                "start_task",
                json!({
                    "videos": [clip_string],
                    "regions": [{
                        "slot": 1,
                        "roi": roi,
                        "name": "字".repeat(MAX_REGION_NAME_CHARS + 1)
                    }],
                    "idempotency_key": "role-name-overlong-key"
                }),
            )
            .await;
        assert_eq!(overlong["error"], "invalid_params");
        assert!(
            overlong["message"]
                .as_str()
                .is_some_and(|message| message.contains("区域名称过长")),
            "{overlong}"
        );
        assert_eq!(count_tasks(&env), after_blank, "参数被拒后不得入队");

        env.shutdown().await;
    }

    #[tokio::test]
    async fn start_task_rejects_override_fields_invalid_paths_and_bounds() {
        let (root, env) = start_test_server(
            "start-task-invalid",
            Settings::default(),
            McpAccessMode::ReadWrite,
        )
        .await;
        let root_path = root.path();
        install_active_blocker(&env, root_path);
        let clip = root_path.join("media/clip.mp4");
        write_text(&clip, "fake video");
        let clip_string = clip.display().to_string();

        for (field, value) in [
            ("api_key", json!("sk-evil-secret")),
            ("base_url", json!("https://evil.example/v1")),
            ("ffmpeg_path", json!("/tmp/evil-ffmpeg")),
            ("ffprobe_path", json!("/tmp/evil-ffprobe")),
        ] {
            let mut args = json!({"videos": [clip_string]});
            args[field] = value;
            let error = env.call_tool_error_json("start_task", args).await;
            assert_eq!(
                error["error"], "invalid_params",
                "字段 {field} 必须被拒绝：{error}"
            );
        }
        assert_eq!(count_tasks(&env), 1, "越权字段被拒后不得入队");

        let empty = env
            .call_tool_error_json("start_task", json!({"videos": []}))
            .await;
        assert_eq!(empty["error"], "invalid_params");
        let too_many = env
            .call_tool_error_json(
                "start_task",
                json!({"videos": vec![clip_string.clone(); MAX_START_TASK_VIDEOS + 1]}),
            )
            .await;
        assert_eq!(too_many["error"], "invalid_params");
        let empty_item = env
            .call_tool_error_json("start_task", json!({"videos": ["   "]}))
            .await;
        assert_eq!(empty_item["error"], "invalid_params");

        let forbidden_etc = env
            .call_tool_error_json("start_task", json!({"videos": ["/etc/secret.mp4"]}))
            .await;
        assert_eq!(forbidden_etc["error"], "forbidden_path");
        let config_video = root_path.join("config/private.mp4");
        write_text(&config_video, "fake video");
        let forbidden_config = env
            .call_tool_error_json(
                "start_task",
                json!({"videos": [config_video.display().to_string()]}),
            )
            .await;
        assert_eq!(forbidden_config["error"], "forbidden_path");

        let notes = root_path.join("media/notes.txt");
        write_text(&notes, "not media");
        let bad_ext = env
            .call_tool_error_json(
                "start_task",
                json!({"videos": [notes.display().to_string()]}),
            )
            .await;
        assert_eq!(bad_ext["error"], "unsupported_extension");
        let relative = env
            .call_tool_error_json("start_task", json!({"videos": ["relative/clip.mp4"]}))
            .await;
        assert_eq!(relative["error"], "invalid_path");
        assert_eq!(count_tasks(&env), 1, "非法路径不得入队");

        let retry_key = "retry-after-fail";
        let failed = env
            .call_tool_error_json(
                "start_task",
                json!({
                    "videos": [notes.display().to_string()],
                    "idempotency_key": retry_key,
                }),
            )
            .await;
        assert_eq!(failed["error"], "unsupported_extension");
        let retry = env
            .call_tool_ok(
                "start_task",
                json!({
                    "videos": [clip_string],
                    "idempotency_key": retry_key,
                }),
            )
            .await;
        assert_eq!(retry["idempotent_replay"], false);
        assert_eq!(count_tasks(&env), 2, "失败后同键重试应正常入队");
        let replay = env
            .call_tool_ok(
                "start_task",
                json!({
                    "videos": [clip.display().to_string()],
                    "idempotency_key": retry_key,
                }),
            )
            .await;
        assert_eq!(replay["idempotent_replay"], true);
        assert_eq!(count_tasks(&env), 2);

        env.shutdown().await;
    }

    #[tokio::test]
    async fn control_task_pauses_resumes_cancels_and_rejects_invalid_actions() {
        let (root, env) = start_test_server(
            "control-task",
            Settings::default(),
            McpAccessMode::ReadWrite,
        )
        .await;
        let root_path = root.path();
        install_active_blocker(&env, root_path);
        seed_task(&env, root_path, "task-pause", TaskStatus::Waiting);
        seed_task(&env, root_path, "task-resume", TaskStatus::Paused);
        let cancel_dir = seed_task(&env, root_path, "task-cancel", TaskStatus::Waiting);

        let paused = env
            .call_tool_ok(
                "control_task",
                json!({"task_id": "task-pause", "action": "pause"}),
            )
            .await;
        assert_eq!(paused["task"]["task_id"], "task-pause");
        assert_eq!(paused["task"]["status"], "paused");
        assert_eq!(paused["queue"]["active_task_id"], BLOCKER_TASK_ID);
        assert_eq!(paused["queue"]["auto_advance"], false);
        assert_eq!(
            env.ctx.state.task("task-pause").unwrap().status,
            TaskStatus::Paused
        );

        let resumed = env
            .call_tool_ok(
                "control_task",
                json!({"task_id": "task-resume", "action": "resume"}),
            )
            .await;
        assert_eq!(resumed["task"]["task_id"], "task-resume");
        assert_eq!(resumed["task"]["status"], "waiting");
        assert_eq!(resumed["queue"]["active_task_id"], BLOCKER_TASK_ID);
        assert_eq!(resumed["queue"]["auto_advance"], true);
        assert_eq!(
            env.ctx.state.task("task-resume").unwrap().status,
            TaskStatus::Waiting
        );

        let cancelled = env
            .call_tool_ok(
                "control_task",
                json!({"task_id": "task-cancel", "action": "cancel"}),
            )
            .await;
        assert_eq!(cancelled["task"]["task_id"], "task-cancel");
        assert_eq!(cancelled["task"]["status"], "cancelled");
        assert_eq!(cancelled["queue"]["active_task_id"], BLOCKER_TASK_ID);
        assert_eq!(cancelled["queue"]["auto_advance"], true);
        assert_eq!(
            env.ctx.state.task("task-cancel").unwrap().status,
            TaskStatus::Cancelled
        );
        assert!(
            cancel_dir.join(".cancelled").is_file(),
            "等待任务取消应持久化 .cancelled 标记"
        );
        assert!(
            env.ctx.state.task("task-cancel").is_some(),
            "取消应保留任务记录"
        );

        let illegal_action = env
            .call_tool_error_json(
                "control_task",
                json!({"task_id": "task-pause", "action": "remove"}),
            )
            .await;
        assert_eq!(illegal_action["error"], "invalid_params");
        assert_eq!(
            env.ctx.state.task("task-pause").unwrap().status,
            TaskStatus::Paused,
            "非法 action 不得修改任务状态"
        );
        let missing = env
            .call_tool_error_json(
                "control_task",
                json!({"task_id": "missing-task", "action": "pause"}),
            )
            .await;
        assert_eq!(missing["error"], "not_found");
        let invalid_transition = env
            .call_tool_error_json(
                "control_task",
                json!({"task_id": "task-cancel", "action": "resume"}),
            )
            .await;
        assert_eq!(invalid_transition["error"], "invalid_state");

        env.shutdown().await;
    }

    #[tokio::test]
    async fn save_subtitle_file_enforces_revision_lock_and_path_policy() {
        let (root, env) = start_test_server(
            "save-subtitle",
            Settings::default(),
            McpAccessMode::ReadWrite,
        )
        .await;
        let root_path = root.path();
        let out_dir = root_path.join("out");
        let target = out_dir.join("new.srt");
        let first_content = "1\n00:00:01,000 --> 00:00:02,000\nhello\n";
        let first_revision = compute_bytes_revision(first_content.as_bytes());

        let created = env
            .call_tool_ok(
                "save_subtitle_file",
                json!({"path": target.display().to_string(), "content": first_content}),
            )
            .await;
        assert_eq!(created["revision"], first_revision);
        assert_eq!(created["bytes"], first_content.len());
        assert_eq!(fs::read_to_string(&target).unwrap(), first_content);
        assert_eq!(
            compute_file_revision(&target).unwrap(),
            first_revision,
            "写后文件摘要应与返回 revision 一致"
        );

        let second_content = "1\n00:00:01,000 --> 00:00:02,000\nupdated\n";
        let missing_revision = env
            .call_tool_error_json(
                "save_subtitle_file",
                json!({"path": target.display().to_string(), "content": second_content}),
            )
            .await;
        assert_eq!(missing_revision["error"], "revision_required");
        assert_eq!(fs::read_to_string(&target).unwrap(), first_content);

        let empty_revision = env
            .call_tool_error_json(
                "save_subtitle_file",
                json!({
                    "path": target.display().to_string(),
                    "content": second_content,
                    "expected_revision": "   ",
                }),
            )
            .await;
        assert_eq!(empty_revision["error"], "revision_required");

        let wrong_revision = env
            .call_tool_error_json(
                "save_subtitle_file",
                json!({
                    "path": target.display().to_string(),
                    "content": second_content,
                    "expected_revision": "0".repeat(64),
                }),
            )
            .await;
        assert_eq!(wrong_revision["error"], "revision_conflict");
        assert_eq!(fs::read_to_string(&target).unwrap(), first_content);

        let updated = env
            .call_tool_ok(
                "save_subtitle_file",
                json!({
                    "path": target.display().to_string(),
                    "content": second_content,
                    "expected_revision": first_revision,
                }),
            )
            .await;
        assert_eq!(
            updated["revision"],
            compute_bytes_revision(second_content.as_bytes())
        );
        assert_eq!(updated["bytes"], second_content.len());
        assert_eq!(fs::read_to_string(&target).unwrap(), second_content);

        let bad_ext = out_dir.join("bad.txt");
        let bad_ext_error = env
            .call_tool_error_json(
                "save_subtitle_file",
                json!({"path": bad_ext.display().to_string(), "content": "text"}),
            )
            .await;
        assert_eq!(bad_ext_error["error"], "unsupported_extension");
        assert!(!bad_ext.exists());

        let etc_error = env
            .call_tool_error_json(
                "save_subtitle_file",
                json!({"path": "/etc/mcp-secret.srt", "content": "text"}),
            )
            .await;
        assert_eq!(etc_error["error"], "forbidden_path");
        let config_error = env
            .call_tool_error_json(
                "save_subtitle_file",
                json!({
                    "path": root_path.join("config/blocked.srt").display().to_string(),
                    "content": "text",
                }),
            )
            .await;
        assert_eq!(config_error["error"], "forbidden_path");
        assert!(!root_path.join("config/blocked.srt").exists());

        let relative_error = env
            .call_tool_error_json(
                "save_subtitle_file",
                json!({"path": "relative.srt", "content": "text"}),
            )
            .await;
        assert_eq!(relative_error["error"], "invalid_path");

        let oversized_path = out_dir.join("oversized.srt");
        let oversized_content = "a".repeat(MAX_SUBTITLE_BYTES + 1);
        let oversized_args = json!({
            "path": oversized_path.display().to_string(),
            "content": oversized_content,
        });
        let auth = env.ctx.current_auth();
        let result = env
            .ctx
            .tool_dispatcher
            .call_tool(
                &env.ctx,
                auth.as_ref(),
                "save_subtitle_file",
                oversized_args,
            )
            .await
            .expect("dispatcher 不应返回协议错误");
        let result_value = serde_json::to_value(&result).unwrap();
        assert_eq!(result_value["isError"], true);
        let oversized_text = result_value["content"][0]["text"]
            .as_str()
            .expect("超限错误结果缺少文本");
        assert_tool_error_code(oversized_text, "invalid_params");
        assert!(!oversized_path.exists(), "超限内容不得落盘");

        env.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_text_subtitle_commits_atomically_and_never_leaks_failures() {
        const EXPORTED_CONTENT: &str = "1\n00:00:01,000 --> 00:00:02,000\nEXPORTED_SUBTITLE\n";
        const FFMPEG_SCRIPT: &str = r#"#!/bin/sh
last=""
fail=0
for arg in "$@"; do
  last="$arg"
  case "$arg" in
    *fail_export*) fail=1 ;;
  esac
done
if [ "$last" != "pipe:1" ]; then
  echo "expected pipe:1 output target, got: $last" >&2
  exit 2
fi
if [ "$fail" = "1" ]; then
  echo "SECRET_STDERR_CANARY sk-ffmpeg-secret /etc/shadow" >&2
  exit 1
fi
cat <<'EOF'
1
00:00:01,000 --> 00:00:02,000
EXPORTED_SUBTITLE
EOF
"#;

        let root = TempRoot::new("export-subtitle");
        let root_path = root.path();
        let script = root_path.join("bin/fake-ffmpeg.sh");
        write_executable_script(&script, FFMPEG_SCRIPT);
        let settings = Settings {
            ffmpeg_path: Some(script.display().to_string()),
            ..Settings::default()
        };
        let env = start_test_server_in_root(&root, settings, McpAccessMode::ReadWrite).await;

        let video = root_path.join("media/clip.mp4");
        write_text(&video, "fake video");
        let fail_video = root_path.join("media/fail_export.mp4");
        write_text(&fail_video, "fake video");
        let export_dir = root_path.join("export-out");

        // 成功导出：自动创建父目录、通过 pipe:1 获取字节后原子提交，且不残留临时文件与许可。
        let out_new = export_dir.join("nested/new.srt");
        let created = env
            .call_tool_ok(
                "export_text_subtitle",
                json!({
                    "video_path": video.display().to_string(),
                    "stream_index": 0,
                    "output_path": out_new.display().to_string(),
                }),
            )
            .await;
        assert_eq!(created["output_format"], "srt");
        assert_eq!(created["bytes"], EXPORTED_CONTENT.len());
        assert_eq!(
            created["revision"],
            compute_bytes_revision(EXPORTED_CONTENT.as_bytes())
        );
        assert_eq!(fs::read_to_string(&out_new).unwrap(), EXPORTED_CONTENT);
        assert_no_export_temp_files(out_new.parent().unwrap());
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS
        );

        // 默认 overwrite=false：已有文件必须拒绝且保持原内容。
        let existing = export_dir.join("existing.srt");
        write_text(&existing, "KEEP_EXISTING");
        let exists_error = env
            .call_tool_error_json(
                "export_text_subtitle",
                json!({
                    "video_path": video.display().to_string(),
                    "stream_index": 0,
                    "output_path": existing.display().to_string(),
                }),
            )
            .await;
        assert_eq!(exists_error["error"], "already_exists");
        assert_eq!(fs::read_to_string(&existing).unwrap(), "KEEP_EXISTING");
        assert_no_export_temp_files(&export_dir);
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS
        );

        // 显式 overwrite=true 且校验 revision 后可覆盖。
        let overwritten = env
            .call_tool_ok(
                "export_text_subtitle",
                json!({
                    "video_path": video.display().to_string(),
                    "stream_index": 0,
                    "output_path": existing.display().to_string(),
                    "overwrite": true,
                }),
            )
            .await;
        assert_eq!(
            overwritten["revision"],
            compute_bytes_revision(EXPORTED_CONTENT.as_bytes())
        );
        assert_eq!(fs::read_to_string(&existing).unwrap(), EXPORTED_CONTENT);
        assert_no_export_temp_files(&export_dir);

        // 非法输出扩展名与越权输出路径。
        let bad_output = export_dir.join("bad.txt");
        let bad_ext_error = env
            .call_tool_error_json(
                "export_text_subtitle",
                json!({
                    "video_path": video.display().to_string(),
                    "stream_index": 0,
                    "output_path": bad_output.display().to_string(),
                }),
            )
            .await;
        assert_eq!(bad_ext_error["error"], "unsupported_extension");
        assert!(!bad_output.exists());

        for forbidden_output in [
            PathBuf::from("/etc/paseo-mcp-out.srt"),
            root_path.join("config/blocked-out.srt"),
        ] {
            let error = env
                .call_tool_error_json(
                    "export_text_subtitle",
                    json!({
                        "video_path": video.display().to_string(),
                        "stream_index": 0,
                        "output_path": forbidden_output.display().to_string(),
                    }),
                )
                .await;
            assert_eq!(
                error["error"], "forbidden_path",
                "越权输出路径应被拒绝：{error}"
            );
            assert!(!forbidden_output.exists());
        }

        // 越权或非法扩展名视频路径。
        let notes = root_path.join("media/notes.txt");
        write_text(&notes, "not media");
        let config_video = root_path.join("config/private.mp4");
        write_text(&config_video, "fake video");
        let invalid_output = export_dir.join("invalid-video.srt");
        for (video_path, expected_code) in [
            (notes.display().to_string(), "unsupported_extension"),
            (config_video.display().to_string(), "forbidden_path"),
            ("/etc/secret.mp4".to_string(), "forbidden_path"),
        ] {
            let error = env
                .call_tool_error_json(
                    "export_text_subtitle",
                    json!({
                        "video_path": video_path,
                        "stream_index": 0,
                        "output_path": invalid_output.display().to_string(),
                    }),
                )
                .await;
            assert_eq!(error["error"], expected_code);
            assert!(!invalid_output.exists());
        }
        assert_no_export_temp_files(&export_dir);

        // ffmpeg 失败：响应与日志均不得泄露 stderr 原文、敏感串或绝对路径，且不得创建目标或嵌套父目录。
        let fail_nested_dir = export_dir.join("fail-nested");
        let fail_output = fail_nested_dir.join("failure.srt");
        let fail_error_text = env
            .call_tool_error_result(
                "export_text_subtitle",
                json!({
                    "video_path": fail_video.display().to_string(),
                    "stream_index": 0,
                    "output_path": fail_output.display().to_string(),
                }),
            )
            .await;
        assert_tool_error_code(&fail_error_text, "ffmpeg_failed");
        for forbidden in [
            "SECRET_STDERR_CANARY",
            "sk-ffmpeg-secret",
            "/etc/shadow",
            &script.display().to_string(),
            &root_path.display().to_string(),
        ] {
            assert!(
                !fail_error_text.contains(forbidden),
                "导出错误结果泄露敏感信息 {forbidden}：{fail_error_text}"
            );
        }
        assert!(!fail_output.exists(), "失败导出不得创建目标文件");
        assert!(!fail_nested_dir.exists(), "失败导出不得创建不存在的父目录");
        assert_no_export_temp_files(&export_dir);
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS
        );

        let logs = env
            .call_tool_ok("query_logs", json!({"source": "memory", "limit": 100}))
            .await;
        let logs_text = logs.to_string();
        for forbidden in [
            "SECRET_STDERR_CANARY",
            "sk-ffmpeg-secret",
            "/etc/shadow",
            &script.display().to_string(),
            &root_path.display().to_string(),
        ] {
            assert!(
                !logs_text.contains(forbidden),
                "可查询日志泄露敏感信息 {forbidden}：{logs_text}"
            );
        }

        env.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_text_subtitle_uses_pipe_stdout_and_never_touches_preexisting_collisions() {
        const EXPORTED_CONTENT: &str = "1\n00:00:01,000 --> 00:00:02,000\nEXPORTED_SUBTITLE\n";

        let root = TempRoot::new("export-pipe-collision");
        let root_path = root.path();
        let args_log = root_path.join("ffmpeg-args.log");
        let script = root_path.join("bin/fake-ffmpeg.sh");
        let script_body = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{args_log}"
last=""
for arg in "$@"; do
  last="$arg"
done
if [ "$last" != "pipe:1" ]; then
  echo "expected pipe:1, got $last" >&2
  exit 2
fi
cat <<'EOF'
1
00:00:01,000 --> 00:00:02,000
EXPORTED_SUBTITLE
EOF
"#,
            args_log = args_log.display()
        );
        write_executable_script(&script, &script_body);
        let settings = Settings {
            ffmpeg_path: Some(script.display().to_string()),
            ..Settings::default()
        };
        let env = start_test_server_in_root(&root, settings, McpAccessMode::ReadWrite).await;
        let video = root_path.join("media/clip.mp4");
        write_text(&video, "fake video");
        let sentinel = root_path.join("sentinel-outside.txt");
        write_text(&sentinel, "SENTINEL_UNCHANGED");
        let pid = std::process::id();

        // 父目录预先放置多种同名/历史临时文件、symlink（指向父目录外 sentinel）与子目录，
        // 断言 pipe:1 方案完全不触碰、不跟随、不删除任何预置项。
        let symlink_dir = root_path.join("export-symlink-out");
        fs::create_dir_all(&symlink_dir).expect("创建 symlink 测试目录失败");
        let mut preexisting_symlinks = Vec::new();
        for seq in 0..8u64 {
            for name in [
                format!(".mcp-export-{pid}-{seq}.srt.tmp"),
                format!(".mcp-export-{pid}-{seq}-0000000000000000.srt.tmp"),
                format!(".result.srt.{pid}.{seq}.tmp"),
            ] {
                std::os::unix::fs::symlink(&sentinel, symlink_dir.join(&name))
                    .expect("创建预置 symlink 失败");
                preexisting_symlinks.push(name);
            }
        }
        let extra_dir = symlink_dir.join(".mcp-export-existing-dir.tmp");
        write_text(&extra_dir.join("keep.txt"), "KEEP_SUBDIR");

        let symlink_output = symlink_dir.join("result.srt");
        let created = env
            .call_tool_ok(
                "export_text_subtitle",
                json!({
                    "video_path": video.display().to_string(),
                    "stream_index": 0,
                    "output_path": symlink_output.display().to_string(),
                }),
            )
            .await;
        assert_eq!(
            created["revision"],
            compute_bytes_revision(EXPORTED_CONTENT.as_bytes())
        );
        assert_eq!(
            fs::read_to_string(&symlink_output).unwrap(),
            EXPORTED_CONTENT
        );
        assert_eq!(
            fs::read_to_string(&sentinel).unwrap(),
            "SENTINEL_UNCHANGED",
            "导出不得跟随预置 symlink 改写外部 sentinel"
        );
        assert_eq!(
            fs::read_to_string(extra_dir.join("keep.txt")).unwrap(),
            "KEEP_SUBDIR",
            "预置子目录及内容不得被删除或修改"
        );
        for name in &preexisting_symlinks {
            let meta =
                fs::symlink_metadata(symlink_dir.join(name)).expect("预创建 symlink 不应被删除");
            assert!(
                meta.file_type().is_symlink(),
                "预创建 symlink 不应被替换：{name}"
            );
        }
        let mut symlink_entries: Vec<String> = fs::read_dir(&symlink_dir)
            .expect("读取 symlink 测试目录失败")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        symlink_entries.sort();
        let mut expected_symlink_entries = preexisting_symlinks.clone();
        expected_symlink_entries.push(".mcp-export-existing-dir.tmp".to_string());
        expected_symlink_entries.push("result.srt".to_string());
        expected_symlink_entries.sort();
        assert_eq!(symlink_entries, expected_symlink_entries);

        // 预创建普通文件碰撞项，导出不得覆盖或删除。
        let file_dir = root_path.join("export-file-out");
        fs::create_dir_all(&file_dir).expect("创建普通文件测试目录失败");
        let mut preexisting_files = Vec::new();
        for seq in 0..8u64 {
            for name in [
                format!(".mcp-export-{pid}-{seq}.srt.tmp"),
                format!(".mcp-export-{pid}-{seq}-0000000000000000.srt.tmp"),
                format!(".result.srt.{pid}.{seq}.tmp"),
            ] {
                write_text(&file_dir.join(&name), "PREEXISTING_KEEP");
                preexisting_files.push(name);
            }
        }
        let file_output = file_dir.join("result.srt");
        let created_file = env
            .call_tool_ok(
                "export_text_subtitle",
                json!({
                    "video_path": video.display().to_string(),
                    "stream_index": 0,
                    "output_path": file_output.display().to_string(),
                }),
            )
            .await;
        assert_eq!(
            created_file["revision"],
            compute_bytes_revision(EXPORTED_CONTENT.as_bytes())
        );
        assert_eq!(fs::read_to_string(&file_output).unwrap(), EXPORTED_CONTENT);
        for name in &preexisting_files {
            let path = file_dir.join(name);
            let meta = fs::symlink_metadata(&path).expect("预创建文件不应被删除");
            assert!(meta.is_file() && !meta.file_type().is_symlink());
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                "PREEXISTING_KEEP",
                "预创建文件内容不应被覆盖：{name}"
            );
        }
        let mut file_entries: Vec<String> = fs::read_dir(&file_dir)
            .expect("读取普通文件测试目录失败")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        file_entries.sort();
        let mut expected_file_entries = preexisting_files.clone();
        expected_file_entries.push("result.srt".to_string());
        expected_file_entries.sort();
        assert_eq!(file_entries, expected_file_entries);

        let logged = fs::read_to_string(&args_log).expect("应记录 ffmpeg 调用参数");
        assert!(
            !logged.contains(&symlink_dir.display().to_string())
                && !logged.contains(&file_dir.display().to_string()),
            "ffmpeg 命令行绝不应包含导出目录临时路径：{logged}"
        );
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS
        );

        env.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_text_subtitle_supports_all_formats_and_expected_revision_interoperability() {
        let root = TempRoot::new("export-formats-rev");
        let root_path = root.path();
        let args_log = root_path.join("ffmpeg-formats.log");
        let script = root_path.join("bin/fake-ffmpeg.sh");
        let script_body = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{args_log}"
fmt=""
prev=""
last=""
for arg in "$@"; do
  if [ "$prev" = "-f" ]; then
    fmt="$arg"
  fi
  prev="$arg"
  last="$arg"
done
if [ "$last" != "pipe:1" ]; then
  exit 2
fi
case "$fmt" in
  srt)
    printf '1\n00:00:01,000 --> 00:00:02,000\nSRT_LINE\n'
    ;;
  ass)
    printf '[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,ASS_LINE\n'
    ;;
  webvtt)
    printf 'WEBVTT\n\n00:01.000 --> 00:02.000\nVTT_LINE\n'
    ;;
  *)
    exit 3
    ;;
esac
"#,
            args_log = args_log.display()
        );
        write_executable_script(&script, &script_body);
        let settings = Settings {
            ffmpeg_path: Some(script.display().to_string()),
            ..Settings::default()
        };
        let env = start_test_server_in_root(&root, settings, McpAccessMode::ReadWrite).await;
        let video = root_path.join("media/clip.mp4");
        write_text(&video, "fake video");
        let export_dir = root_path.join("export-formats");

        for (filename, expected_format, expected_muxer, marker) in [
            ("track.srt", "srt", "srt", "SRT_LINE"),
            ("track.ass", "ass", "ass", "ASS_LINE"),
            ("track.vtt", "vtt", "webvtt", "VTT_LINE"),
        ] {
            let output_path = export_dir.join(filename);
            let res = env
                .call_tool_ok(
                    "export_text_subtitle",
                    json!({
                        "video_path": video.display().to_string(),
                        "stream_index": 0,
                        "output_path": output_path.display().to_string(),
                    }),
                )
                .await;
            assert_eq!(res["output_format"], expected_format);
            let disk_text = fs::read_to_string(&output_path).unwrap();
            assert!(disk_text.contains(marker));
            assert_eq!(res["bytes"], disk_text.len());
            assert_eq!(
                res["revision"],
                compute_bytes_revision(disk_text.as_bytes())
            );

            let loaded = env
                .call_tool_ok(
                    "load_subtitle_file",
                    json!({"path": output_path.display().to_string()}),
                )
                .await;
            assert_eq!(loaded["revision"], res["revision"]);

            let logged = fs::read_to_string(&args_log).unwrap();
            assert!(
                logged.contains(&format!("-c:s {expected_muxer} -f {expected_muxer} pipe:1")),
                "应使用 {expected_muxer} pipe:1 导出：{logged}"
            );
        }

        // overwrite=false -> 拒绝并保持 revision；save_subtitle_file 校验 expected_revision；
        // overwrite=true -> 原子覆盖并更新 revision，旧 expected_revision 被拒。
        let srt_path = export_dir.join("track.srt");
        let initial_rev = compute_file_revision(&srt_path).unwrap();
        let blocked = env
            .call_tool_error_json(
                "export_text_subtitle",
                json!({
                    "video_path": video.display().to_string(),
                    "stream_index": 0,
                    "output_path": srt_path.display().to_string(),
                    "overwrite": false,
                }),
            )
            .await;
        assert_eq!(blocked["error"], "already_exists");
        assert_eq!(compute_file_revision(&srt_path).unwrap(), initial_rev);

        let edited_text = "1\n00:00:01,000 --> 00:00:02,000\nEDITED_BY_SAVE\n";
        let saved = env
            .call_tool_ok(
                "save_subtitle_file",
                json!({
                    "path": srt_path.display().to_string(),
                    "content": edited_text,
                    "expected_revision": initial_rev,
                }),
            )
            .await;
        let saved_rev = saved["revision"].as_str().unwrap().to_string();
        assert_ne!(saved_rev, initial_rev);

        let stale_save = env
            .call_tool_error_json(
                "save_subtitle_file",
                json!({
                    "path": srt_path.display().to_string(),
                    "content": "stale",
                    "expected_revision": initial_rev,
                }),
            )
            .await;
        assert_eq!(stale_save["error"], "revision_conflict");

        let re_exported = env
            .call_tool_ok(
                "export_text_subtitle",
                json!({
                    "video_path": video.display().to_string(),
                    "stream_index": 0,
                    "output_path": srt_path.display().to_string(),
                    "overwrite": true,
                }),
            )
            .await;
        assert_eq!(re_exported["revision"], initial_rev);
        let stale_after_export = env
            .call_tool_error_json(
                "save_subtitle_file",
                json!({
                    "path": srt_path.display().to_string(),
                    "content": "stale-after-export",
                    "expected_revision": saved_rev,
                }),
            )
            .await;
        assert_eq!(stale_after_export["error"], "revision_conflict");

        env.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_text_subtitle_rejects_oversized_invalid_utf8_and_empty_with_zero_disk_writes() {
        let root = TempRoot::new("export-bounds");
        let root_path = root.path();
        let script = root_path.join("bin/fake-ffmpeg.sh");
        let script_body = format!(
            r#"#!/bin/sh
mode=""
for arg in "$@"; do
  case "$arg" in
    *oversize*) mode="oversize" ;;
    *badutf8*) mode="badutf8" ;;
    *empty*) mode="empty" ;;
  esac
done
case "$mode" in
  oversize)
    dd if=/dev/zero bs=1024 count={oversize_kb} 2>/dev/null | tr '\0' 'a'
    ;;
  badutf8)
    printf '\377\376\375'
    ;;
  empty)
    ;;
esac
"#,
            oversize_kb = (MAX_SUBTITLE_BYTES / 1024) + 2
        );
        write_executable_script(&script, &script_body);
        let settings = Settings {
            ffmpeg_path: Some(script.display().to_string()),
            ..Settings::default()
        };
        let env = start_test_server_in_root(&root, settings, McpAccessMode::ReadWrite).await;

        let oversize_video = root_path.join("media/oversize.mp4");
        let badutf8_video = root_path.join("media/badutf8.mp4");
        let empty_video = root_path.join("media/empty.mp4");
        for path in [&oversize_video, &badutf8_video, &empty_video] {
            write_text(path, "fake video");
        }

        let export_dir = root_path.join("export-bounds");
        let oversize_dir = export_dir.join("oversize-nested");
        let oversize_out = oversize_dir.join("too-big.srt");
        let oversize_err = env
            .call_tool_error_json(
                "export_text_subtitle",
                json!({
                    "video_path": oversize_video.display().to_string(),
                    "stream_index": 0,
                    "output_path": oversize_out.display().to_string(),
                }),
            )
            .await;
        assert_eq!(oversize_err["error"], "invalid_params");
        assert!(!oversize_out.exists(), "超限输出不得落盘");
        assert!(!oversize_dir.exists(), "超限输出不得创建嵌套父目录");

        let badutf8_dir = export_dir.join("badutf8-nested");
        let badutf8_out = badutf8_dir.join("bad.srt");
        let badutf8_err = env
            .call_tool_error_json(
                "export_text_subtitle",
                json!({
                    "video_path": badutf8_video.display().to_string(),
                    "stream_index": 0,
                    "output_path": badutf8_out.display().to_string(),
                }),
            )
            .await;
        assert_eq!(badutf8_err["error"], "ffmpeg_failed");
        assert!(!badutf8_out.exists(), "非法 UTF-8 不得落盘");
        assert!(!badutf8_dir.exists(), "非法 UTF-8 不得创建嵌套父目录");

        let empty_dir = export_dir.join("empty-nested");
        let empty_out = empty_dir.join("empty.srt");
        let empty_err = env
            .call_tool_error_json(
                "export_text_subtitle",
                json!({
                    "video_path": empty_video.display().to_string(),
                    "stream_index": 0,
                    "output_path": empty_out.display().to_string(),
                }),
            )
            .await;
        assert_eq!(empty_err["error"], "ffmpeg_failed");
        assert!(!empty_out.exists(), "空输出不得落盘");
        assert!(!empty_dir.exists(), "空输出不得创建嵌套父目录");

        assert!(
            !export_dir.exists(),
            "所有失败路径均不得在输出根目录创建任何目录或文件"
        );
        assert_eq!(
            env.ctx.heavy_op_semaphore.available_permits(),
            DEFAULT_HEAVY_OP_PERMITS
        );

        env.shutdown().await;
    }
}
