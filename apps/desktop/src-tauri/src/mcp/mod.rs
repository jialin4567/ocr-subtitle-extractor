//! 桌面端内嵌 MCP（Model Context Protocol `2025-06-18`）服务模块。
//!
//! 本切片（3.1）只提供传输层、鉴权与 JSON-RPC 2.0 协议骨架，以及供后续
//! 切片 3.2 / 4 注册工具用的清晰接口；具体业务诊断与控制工具在后续切片实现。

pub mod auth;
pub mod manager;
pub mod network;
pub mod protocol;
pub mod server;
pub mod token_store;
pub mod tools_control;
pub mod tools_media_sub;
pub mod tools_read;
pub mod tools_vision;

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use tokio::sync::Semaphore;

use serde::{Deserialize, Serialize};

use crate::mcp_path_policy::McpPathPolicy;
use crate::state::AppState;
use crate::task_service::TaskService;

pub use auth::{authorize_mcp_request, constant_time_eq, default_allowed_hosts, AuthRejection};
pub use protocol::{
    handle_jsonrpc_message, JsonRpcError, JsonRpcRequest, JsonRpcResponse, McpContentBlock,
    McpToolAnnotations, McpToolCallResult, McpToolDefinition, ProtocolOutcome,
};
pub use server::{build_router, RunningMcpHttpServer, MAX_MCP_BODY_BYTES};

/// MCP 服务的访问权限模式，支持运行时热切换而无需重启监听。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum McpAccessMode {
    /// 仅允许只读诊断工具。
    #[default]
    ReadOnly,
    /// 允许诊断与控制/写入工具。
    ReadWrite,
}

/// 外层共享的可原子替换鉴权快照句柄。
///
/// 每次请求只在该锁的极短临界区内克隆内部 `Arc`，随后即释放锁；
/// 更新 Token / 权限模式只需原子替换 `Arc<McpAuthSnapshot>`。
pub type McpAuthHandle = Arc<RwLock<Arc<McpAuthSnapshot>>>;

/// 不可变鉴权快照：请求处理期间始终使用同一份快照。
#[derive(Clone, PartialEq, Eq)]
pub struct McpAuthSnapshot {
    pub token: String,
    pub access_mode: McpAccessMode,
    /// 必须匹配的 `Host` header 白名单（ASCII 忽略大小写）。
    pub allowed_hosts: Vec<String>,
    /// 存在 `Origin` header 时必须命中的来源白名单（默认空表示一律拒绝浏览器来源）。
    pub allowed_origins: Vec<String>,
    /// 单调递增的鉴权快照代次；请求在提交工具前必须复核当前代次未变化。
    pub generation: u64,
}

impl fmt::Debug for McpAuthSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpAuthSnapshot")
            .field("token", &"<redacted>")
            .field("access_mode", &self.access_mode)
            .field("allowed_hosts", &self.allowed_hosts)
            .field("allowed_origins", &self.allowed_origins)
            .field("generation", &self.generation)
            .finish()
    }
}

impl McpAuthSnapshot {
    pub fn new(
        token: impl Into<String>,
        access_mode: McpAccessMode,
        allowed_hosts: Vec<String>,
        allowed_origins: Vec<String>,
    ) -> Self {
        Self {
            token: token.into(),
            access_mode,
            allowed_hosts,
            allowed_origins,
            generation: 1,
        }
    }

    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation.max(1);
        self
    }
}

/// 工具分发错误：协议层据此映射 JSON-RPC 错误或结构化工具错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpToolDispatchError {
    NotFound,
    InvalidParams(String),
    PermissionDenied(String),
    Internal(String),
}

impl fmt::Display for McpToolDispatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "tool not found"),
            Self::InvalidParams(msg) => write!(f, "invalid params: {msg}"),
            Self::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
            Self::Internal(_) => write!(f, "internal error"),
        }
    }
}

impl std::error::Error for McpToolDispatchError {}

/// 工具调用异步 Future：不允许在 Tokio worker 上同步阻塞等待工具完成。
pub type McpToolFuture<'a> =
    Pin<Box<dyn Future<Output = Result<McpToolCallResult, McpToolDispatchError>> + Send + 'a>>;

/// 工具处理函数：由切片 3.2 / 4 注册实现。
pub type McpToolHandler = Arc<
    dyn for<'a> Fn(&'a McpContext, serde_json::Value) -> McpToolFuture<'a> + Send + Sync + 'static,
>;

/// 临时适配层：将同步遗留工具处理函数包装为异步 Future，后续由 Fix-B 深度改造。
pub fn sync_tool_handler<F>(
    handler: F,
) -> impl for<'a> Fn(&'a McpContext, serde_json::Value) -> McpToolFuture<'a> + Send + Sync + 'static
where
    F: Fn(&McpContext, serde_json::Value) -> Result<McpToolCallResult, McpToolDispatchError>
        + Send
        + Sync
        + 'static,
{
    let handler = Arc::new(handler);
    move |ctx: &McpContext, args: serde_json::Value| -> McpToolFuture<'_> {
        let handler = Arc::clone(&handler);
        Box::pin(async move { handler(ctx, args) })
    }
}

/// MCP 工具分发器接口：`tools/list` 与 `tools/call` 通过此接口路由。
pub trait McpToolDispatcher: Send + Sync + 'static {
    /// 返回已注册工具的 MCP 定义列表（供 `tools/list`）。
    fn list_tools(&self) -> Vec<McpToolDefinition>;

    /// 返回指定工具所需的最低权限；`None` 表示工具不存在。
    fn required_access(&self, tool_name: &str) -> Option<McpAccessMode>;

    /// 异步调用指定工具；权限门禁由协议层先行完成，分发器可再次防御性校验。
    fn call_tool<'a>(
        &self,
        ctx: &'a McpContext,
        auth: &'a McpAuthSnapshot,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> McpToolFuture<'a>;
}

struct RegisteredTool {
    definition: McpToolDefinition,
    required_access: McpAccessMode,
    handler: McpToolHandler,
}

/// 重型媒体操作默认并发许可数（供外部抽帧与后续切片 4 重操作限流）。
pub const DEFAULT_HEAVY_OP_PERMITS: usize = 2;

/// 默认工具注册表：注册切片 3.2 的只读诊断工具与后续切片 4 控制工具。
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, RegisteredTool>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一个工具定义与异步处理函数；同名工具后注册者覆盖前者。
    pub fn register<F>(
        &mut self,
        definition: McpToolDefinition,
        required_access: McpAccessMode,
        handler: F,
    ) where
        F: for<'a> Fn(&'a McpContext, serde_json::Value) -> McpToolFuture<'a>
            + Send
            + Sync
            + 'static,
    {
        self.tools.insert(
            definition.name.clone(),
            RegisteredTool {
                definition,
                required_access,
                handler: Arc::new(handler),
            },
        );
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

/// 构造包含切片 3.2 全部只读诊断工具的默认注册表。
pub fn build_default_tool_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    tools_read::register_read_tools(&mut registry);
    tools_media_sub::register_media_sub_tools(&mut registry);
    tools_control::register_control_tools(&mut registry);
    tools_vision::register_vision_tools(&mut registry);
    registry
}

impl McpToolDispatcher for ToolRegistry {
    fn list_tools(&self) -> Vec<McpToolDefinition> {
        self.tools
            .values()
            .map(|tool| tool.definition.clone())
            .collect()
    }

    fn required_access(&self, tool_name: &str) -> Option<McpAccessMode> {
        self.tools.get(tool_name).map(|tool| tool.required_access)
    }

    fn call_tool<'a>(
        &self,
        ctx: &'a McpContext,
        auth: &'a McpAuthSnapshot,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> McpToolFuture<'a> {
        let Some(tool) = self.tools.get(tool_name) else {
            return Box::pin(async { Err(McpToolDispatchError::NotFound) });
        };
        let handler = Arc::clone(&tool.handler);
        let denied = tool.required_access == McpAccessMode::ReadWrite
            && auth.access_mode == McpAccessMode::ReadOnly;
        Box::pin(async move {
            if denied {
                return Err(McpToolDispatchError::PermissionDenied(
                    "当前 MCP 服务为只读模式，禁止调用写入/控制类工具。".into(),
                ));
            }
            handler(ctx, arguments).await
        })
    }
}

/// 单次 MCP 请求处理上下文：状态、任务服务、路径策略、鉴权快照与工具分发器。
pub struct McpContext {
    pub state: Arc<AppState>,
    pub task_service: TaskService,
    pub path_policy: McpPathPolicy,
    pub auth: McpAuthHandle,
    pub tool_dispatcher: Arc<dyn McpToolDispatcher>,
    /// 重型媒体操作并发限流（默认 2 路并行）。
    pub heavy_op_semaphore: Arc<Semaphore>,
    /// 业务写入工具幂等键有界存储（最近 200 条 FIFO）。
    pub idempotency: Arc<tools_control::IdempotencyStore>,
    /// 是否仍接纳新的业务请求；停用/退役/退出时先关闭再 drain。
    accepting: AtomicBool,
    /// 测试用：请求体读取完成、分发前暂停屏障。
    #[cfg(test)]
    pub(crate) before_dispatch_hook:
        std::sync::Mutex<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>,
}

impl McpContext {
    pub fn new(
        state: Arc<AppState>,
        task_service: TaskService,
        path_policy: McpPathPolicy,
        auth: McpAuthHandle,
        tool_dispatcher: Arc<dyn McpToolDispatcher>,
    ) -> Self {
        Self {
            state,
            task_service,
            path_policy,
            auth,
            tool_dispatcher,
            heavy_op_semaphore: Arc::new(Semaphore::new(DEFAULT_HEAVY_OP_PERMITS)),
            idempotency: Arc::new(tools_control::IdempotencyStore::default()),
            accepting: AtomicBool::new(true),
            #[cfg(test)]
            before_dispatch_hook: std::sync::Mutex::new(None),
        }
    }

    /// 关闭新业务接纳；已在 drain 中的请求在提交工具前会被拒绝。
    pub fn stop_accepting(&self) {
        self.accepting.store(false, Ordering::SeqCst);
    }

    pub fn is_accepting(&self) -> bool {
        self.accepting.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn set_before_dispatch_hook<F>(&self, hook: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        *self
            .before_dispatch_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Box::pin(hook));
    }

    #[cfg(test)]
    pub(crate) async fn run_before_dispatch_hook(&self) {
        let hook = self
            .before_dispatch_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(hook) = hook {
            hook.await;
        }
    }

    /// 每次请求读取当前鉴权快照：仅在极短读写锁内克隆内部 `Arc`。
    pub fn current_auth(&self) -> Arc<McpAuthSnapshot> {
        self.auth
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 原子热替换鉴权快照（Token 轮换、权限升/降级立即生效，无需重启监听）。
    /// 若调用方未显式推进代次，也会自动递增 `generation`，保证旧请求无法通过复核。
    pub fn replace_auth(&self, snapshot: Arc<McpAuthSnapshot>) {
        let mut guard = self
            .auth
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current_generation = guard.generation;
        if snapshot.generation <= current_generation {
            let mut next = (*snapshot).clone();
            next.generation = current_generation.saturating_add(1).max(1);
            *guard = Arc::new(next);
        } else {
            *guard = snapshot;
        }
    }

    /// 便捷构造并原子热替换鉴权快照。
    pub fn replace_auth_snapshot(&self, snapshot: McpAuthSnapshot) {
        self.replace_auth(Arc::new(snapshot));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_mode_serde_is_snake_case() {
        assert_eq!(
            serde_json::to_string(&McpAccessMode::ReadOnly).unwrap(),
            "\"read_only\""
        );
        assert_eq!(
            serde_json::to_string(&McpAccessMode::ReadWrite).unwrap(),
            "\"read_write\""
        );
        let parsed: McpAccessMode = serde_json::from_str("\"read_write\"").unwrap();
        assert_eq!(parsed, McpAccessMode::ReadWrite);
        assert_eq!(McpAccessMode::default(), McpAccessMode::ReadOnly);
    }

    #[test]
    fn auth_snapshot_debug_redacts_token() {
        let snapshot = McpAuthSnapshot::new(
            "super-secret-token",
            McpAccessMode::ReadOnly,
            vec!["127.0.0.1:37421".into()],
            Vec::new(),
        );
        let rendered = format!("{snapshot:?}");
        assert!(!rendered.contains("super-secret-token"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn empty_tool_registry_is_empty() {
        let registry = ToolRegistry::new();
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);
        assert!(registry.list_tools().is_empty());
    }
}
