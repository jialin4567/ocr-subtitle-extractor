//! 事件输出抽象：把任务状态、进度与日志从业务状态机解耦到 Tauri 事件或测试记录器。

use tauri::{AppHandle, Emitter};

use crate::dto::{LogPayload, McpStatusDto, ProgressPayload, TaskStatePayload};
use crate::runner::{EVENT_LOG, EVENT_PROGRESS, EVENT_STATE};

/// MCP 服务生命周期状态事件名。
pub const EVENT_MCP_STATUS: &str = "mcp://status";

/// 任务事件输出口。生产环境转发到 Tauri 事件，单测可替换为内存记录或无操作实现。
pub trait EventSink: Send + Sync + 'static {
    fn emit_state(&self, payload: &TaskStatePayload);
    fn emit_progress(&self, payload: &ProgressPayload);
    fn emit_log(&self, entry: &LogPayload);
    fn emit_mcp_status(&self, status: &McpStatusDto);
}

/// Tauri 生产实现：分别转发到现有 `task://state` / `task://progress` / `task://log` 事件。
#[derive(Clone)]
pub struct TauriEventSink(pub AppHandle);

impl TauriEventSink {
    pub fn new(app: AppHandle) -> Self {
        Self(app)
    }

    pub fn app_handle(&self) -> &AppHandle {
        &self.0
    }
}

impl EventSink for TauriEventSink {
    fn emit_state(&self, payload: &TaskStatePayload) {
        let _ = self.0.emit(EVENT_STATE, payload);
    }

    fn emit_progress(&self, payload: &ProgressPayload) {
        let _ = self.0.emit(EVENT_PROGRESS, payload);
    }

    fn emit_log(&self, entry: &LogPayload) {
        let _ = self.0.emit(EVENT_LOG, entry);
    }

    fn emit_mcp_status(&self, status: &McpStatusDto) {
        let _ = self.0.emit(EVENT_MCP_STATUS, status);
    }
}

/// 无事件输出的空实现（无 GUI 场景或只关心状态迁移的调用方）。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopEventSink;

impl EventSink for NoopEventSink {
    fn emit_state(&self, _payload: &TaskStatePayload) {}
    fn emit_progress(&self, _payload: &ProgressPayload) {}
    fn emit_log(&self, _entry: &LogPayload) {}
    fn emit_mcp_status(&self, _status: &McpStatusDto) {}
}

/// 测试用内存事件记录器：记录每次发出的状态快照、进度与日志供断言。
#[cfg(test)]
#[derive(Debug, Default)]
pub struct MemoryEventSink {
    pub states: std::sync::Mutex<Vec<TaskStatePayload>>,
    pub progress: std::sync::Mutex<Vec<ProgressPayload>>,
    pub logs: std::sync::Mutex<Vec<LogPayload>>,
    pub mcp_statuses: std::sync::Mutex<Vec<McpStatusDto>>,
}

#[cfg(test)]
impl MemoryEventSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn states_snapshot(&self) -> Vec<TaskStatePayload> {
        self.states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn progress_snapshot(&self) -> Vec<ProgressPayload> {
        self.progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn logs_snapshot(&self) -> Vec<LogPayload> {
        self.logs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn mcp_statuses_snapshot(&self) -> Vec<McpStatusDto> {
        self.mcp_statuses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[cfg(test)]
impl EventSink for MemoryEventSink {
    fn emit_state(&self, payload: &TaskStatePayload) {
        self.states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(payload.clone());
    }

    fn emit_progress(&self, payload: &ProgressPayload) {
        self.progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(payload.clone());
    }

    fn emit_log(&self, entry: &LogPayload) {
        self.logs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(entry.clone());
    }

    fn emit_mcp_status(&self, status: &McpStatusDto) {
        self.mcp_statuses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(status.clone());
    }
}
