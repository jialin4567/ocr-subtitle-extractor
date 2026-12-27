//! MCP 服务生命周期管理器：串行变更、热切换鉴权快照与优雅停服。
//!
//! 所有变更（启动、应用配置、Token 轮换、停服）在同一把 `op_lock` 下串行执行；
//! 状态与 Token 分别放在短读锁中，`get_status` / `get_token` 零阻塞读取。
//! 每个运行实例独立拥有自己的 `RunningMcpHttpServer` 与 `Arc<McpContext>`，
//! 切换监听地址/端口时新建上下文以避免新旧 listener 共享 `allowed_hosts`。

#[cfg(test)]
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(test)]
use std::sync::Mutex;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config_store;
use crate::dto::{IpcError, IpcResult, McpServerState, McpSettings, McpStatusDto, McpTokenDto};
use crate::event_sink::EventSink;
use crate::mcp::auth::default_allowed_hosts;
use crate::mcp::server::RunningMcpHttpServer;
use crate::mcp::token_store;
use crate::mcp::{build_default_tool_registry, McpAccessMode, McpAuthSnapshot, McpContext};
use crate::mcp_path_policy::McpPathPolicy;
use crate::state::AppState;
use crate::task_service::TaskService;

/// 停服与切换时的固定优雅等待上限（绝不取消 OCR 任务）。
pub const MCP_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// 跨重启撤权守护记录文件名（位于应用配置目录下）。
pub const MCP_REVOCATION_GUARD_FILE: &str = "mcp_revocation_guard.json";

static GUARD_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 跨重启撤权守护记录：写盘失败时保守阻止旧权限/旧 Token/旧监听在重启后恢复。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpRevocationGuard {
    pub disable_on_startup: bool,
    pub force_read_only: bool,
    pub token_revoked_unpersisted: bool,
}

impl McpRevocationGuard {
    fn conservative() -> Self {
        Self {
            disable_on_startup: true,
            force_read_only: true,
            token_revoked_unpersisted: true,
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.disable_on_startup |= other.disable_on_startup;
        self.force_read_only |= other.force_read_only;
        self.token_revoked_unpersisted |= other.token_revoked_unpersisted;
    }
}

pub fn revocation_guard_path(config_dir: &Path) -> PathBuf {
    config_dir.join(MCP_REVOCATION_GUARD_FILE)
}

/// 读取守护记录；文件缺失视为空记录，损坏/读取失败按最保守全开处理。
pub fn load_revocation_guard(config_dir: &Path) -> McpRevocationGuard {
    let path = revocation_guard_path(config_dir);
    match std::fs::read(&path) {
        Ok(raw) => match serde_json::from_slice::<McpRevocationGuard>(&raw) {
            Ok(guard) => guard,
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "读取 MCP 撤权守护记录失败，按保守模式禁止自动恢复"
                );
                McpRevocationGuard::conservative()
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => McpRevocationGuard::default(),
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "读取 MCP 撤权守护记录失败，按保守模式禁止自动恢复"
            );
            McpRevocationGuard::conservative()
        }
    }
}

/// 原子保存撤权守护记录（同目录临时文件 + fsync + rename + 目录 fsync）。
pub fn save_revocation_guard(config_dir: &Path, guard: &McpRevocationGuard) -> IpcResult<()> {
    save_revocation_guard_with(config_dir, guard, token_store::sync_directory)
}

fn save_revocation_guard_with<S>(
    config_dir: &Path,
    guard: &McpRevocationGuard,
    sync_dir: S,
) -> IpcResult<()>
where
    S: FnOnce(&Path) -> std::io::Result<()>,
{
    std::fs::create_dir_all(config_dir).map_err(|err| {
        IpcError::new(
            "io",
            format!("创建 MCP 配置目录失败（{}）：{err}", config_dir.display()),
        )
    })?;
    let path = revocation_guard_path(config_dir);
    let tmp = config_dir.join(format!(
        ".{MCP_REVOCATION_GUARD_FILE}.{}.{}.tmp",
        std::process::id(),
        GUARD_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let data = serde_json::to_vec_pretty(guard)
        .map_err(|err| IpcError::new("config", format!("序列化 MCP 撤权守护记录失败：{err}")))?;
    let write_result = (|| -> IpcResult<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(|err| {
            IpcError::new(
                "io",
                format!("创建 MCP 撤权守护临时文件失败（尚未替换目标）：{err}"),
            )
        })?;
        use std::io::Write as _;
        file.write_all(&data).map_err(|err| {
            IpcError::new(
                "io",
                format!("写入 MCP 撤权守护记录失败（尚未替换目标）：{err}"),
            )
        })?;
        file.sync_all().map_err(|err| {
            IpcError::new(
                "io",
                format!("同步 MCP 撤权守护临时文件失败（尚未替换目标）：{err}"),
            )
        })?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(IpcError::new(
            "io",
            format!("替换 MCP 撤权守护记录失败（尚未替换目标）：{err}"),
        ));
    }
    sync_dir(config_dir).map_err(|err| {
        IpcError::new(
            "io",
            format!("MCP 撤权守护记录已替换，但目录持久性未确认：{err}"),
        )
    })?;
    Ok(())
}

/// 普通 `save_settings` 写盘前按守护记录钳制 MCP 配置，防止覆盖撤权结果。
pub fn clamp_mcp_settings_for_save(mcp: &mut McpSettings, guard: &McpRevocationGuard) {
    if guard.disable_on_startup {
        mcp.enabled = false;
        mcp.access_mode = McpAccessMode::ReadOnly;
    }
    if guard.force_read_only {
        mcp.access_mode = McpAccessMode::ReadOnly;
    }
}

struct RunningInstance {
    server: Arc<RunningMcpHttpServer>,
    ctx: Arc<McpContext>,
    /// 当前实例实际生效的配置（仅 `access_mode` 会热更新）。
    config: McpSettings,
}

struct PreparedInstance {
    ctx: Arc<McpContext>,
    config: McpSettings,
}

#[cfg(test)]
type AsyncIoHook = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = IpcResult<()>> + Send>> + Send>;
#[cfg(test)]
type SyncDirHook = Box<dyn FnOnce(&Path) -> std::io::Result<()> + Send>;

/// MCP 服务生命周期管理器（作为独立 Tauri managed state 托管）。
pub struct McpServerManager {
    state: Arc<AppState>,
    events: Arc<dyn EventSink>,
    /// 串行化全部生命周期变更。
    op_lock: tokio::sync::Mutex<()>,
    /// 短读锁：状态快照。
    status: RwLock<McpStatusDto>,
    /// 短读锁：当前内存 Token（不落日志）。
    token: RwLock<Option<String>>,
    /// Token 不可用（文件损坏/拒绝符号链接/轮换未持久化）时的可诊断错误。
    token_error: RwLock<Option<IpcError>>,
    /// 运行中实例；短读锁供退出路径快速获取停止句柄。
    running: RwLock<Option<RunningInstance>>,
    /// 退出信号：置位后禁止新 listener 发布，并缩短停服等待预算。
    shutting_down: AtomicBool,
    #[cfg(test)]
    persist_settings_hook: Mutex<Option<AsyncIoHook>>,
    #[cfg(test)]
    write_token_hook: Mutex<Option<AsyncIoHook>>,
    #[cfg(test)]
    guard_sync_dir_hook: Mutex<Option<SyncDirHook>>,
}

impl McpServerManager {
    /// 加载/创建独立 Token 并同步进入全局脱敏注册表，读取初始期望配置与撤权守护。
    /// Token 文件异常不阻断应用启动：错误记入状态，禁用 MCP 并拒绝启用/读取 Token。
    pub fn new(state: Arc<AppState>, events: Arc<dyn EventSink>) -> IpcResult<Self> {
        let disk_guard = load_revocation_guard(&state.config_path);
        let guard = {
            let mut guard = state
                .mcp_revocation_guard
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.merge(&disk_guard);
            guard.clone()
        };
        let desired_config = state.settings_snapshot().mcp;
        let (token, token_error, last_error) = if guard.token_revoked_unpersisted {
            let err = IpcError::new(
                "config",
                "上次 MCP Token 轮换未能持久化，旧 Token 已撤权；请重新轮换 Token 并确认落盘后再启用 MCP。",
            );
            tracing::warn!(
                code = %err.code,
                error = %err.message,
                "MCP Token 轮换未持久化，已禁用 MCP 并要求重新轮换"
            );
            (None, Some(err.clone()), Some(err.message))
        } else {
            match token_store::load_or_create_token(&state.config_path) {
                Ok(token) => {
                    state.set_extra_secrets(vec![token.clone()]);
                    (Some(token), None, None)
                }
                Err(err) => {
                    let err = redact_error_with_state(&state, err);
                    tracing::warn!(
                        code = %err.code,
                        error = %err.message,
                        "加载或创建 MCP Token 失败，已禁用 MCP"
                    );
                    let message = err.message.clone();
                    (None, Some(err), Some(message))
                }
            }
        };
        let token_configured = token.is_some();
        let access_mode = if guard.force_read_only {
            McpAccessMode::ReadOnly
        } else {
            desired_config.access_mode
        };
        let status = McpStatusDto {
            state: McpServerState::Disabled,
            access_mode,
            desired_config,
            effective_config: None,
            effective_listen_addr: None,
            last_error,
            token_configured,
        };
        Ok(Self {
            state,
            events,
            op_lock: tokio::sync::Mutex::new(()),
            status: RwLock::new(status),
            token: RwLock::new(token),
            token_error: RwLock::new(token_error),
            running: RwLock::new(None),
            shutting_down: AtomicBool::new(false),
            #[cfg(test)]
            persist_settings_hook: Mutex::new(None),
            #[cfg(test)]
            write_token_hook: Mutex::new(None),
            #[cfg(test)]
            guard_sync_dir_hook: Mutex::new(None),
        })
    }

    /// 零阻塞读取当前状态快照。
    pub fn get_status(&self) -> McpStatusDto {
        self.status
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 读取当前内存 Token；不可用时返回可诊断错误，严禁写入日志。
    pub fn get_token(&self) -> IpcResult<McpTokenDto> {
        match self.current_token() {
            Some(token) => Ok(McpTokenDto { token }),
            None => Err(self.redact_error(self.current_token_diagnostic())),
        }
    }

    /// 读取当前内存 Token 的克隆。
    fn current_token(&self) -> Option<String> {
        self.token
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_token(&self, token: Option<String>) {
        *self
            .token
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = token;
    }

    fn current_token_diagnostic(&self) -> IpcError {
        self.token_error
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or_else(|| IpcError::new("config", "MCP Token 尚未就绪"))
    }

    fn set_token_error(&self, err: Option<IpcError>) {
        *self
            .token_error
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = err;
    }

    fn guard_snapshot(&self) -> McpRevocationGuard {
        self.state
            .mcp_revocation_guard
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    async fn mutate_guard<F>(&self, mutate: F) -> IpcResult<()>
    where
        F: FnOnce(&mut McpRevocationGuard),
    {
        let updated = {
            let mut guard = self
                .state
                .mcp_revocation_guard
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            mutate(&mut guard);
            guard.clone()
        };
        let dir = self.state.config_path.clone();
        #[cfg(test)]
        let sync_hook = self
            .guard_sync_dir_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(sync_dir) = sync_hook {
                return save_revocation_guard_with(&dir, &updated, sync_dir);
            }
            save_revocation_guard(&dir, &updated)
        })
        .await
        .map_err(|err| IpcError::new("io", format!("保存 MCP 撤权守护任务异常：{err}")))??;
        Ok(())
    }

    async fn clear_config_guard_flags(&self) {
        let changed = {
            let mut guard = self
                .state
                .mcp_revocation_guard
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let changed = guard.disable_on_startup || guard.force_read_only;
            guard.disable_on_startup = false;
            guard.force_read_only = false;
            changed
        };
        if changed {
            let guard = self.guard_snapshot();
            let dir = self.state.config_path.clone();
            if let Err(err) =
                tokio::task::spawn_blocking(move || save_revocation_guard(&dir, &guard))
                    .await
                    .map_err(|err| IpcError::new("io", format!("保存 MCP 撤权守护任务异常：{err}")))
                    .and_then(|result| result)
            {
                tracing::warn!(error = %err.message, "清除 MCP 配置撤权守护记录失败");
            }
        }
    }

    async fn clear_token_revoked_guard_flag(&self) {
        let changed = {
            let mut guard = self
                .state
                .mcp_revocation_guard
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let changed = guard.token_revoked_unpersisted;
            guard.token_revoked_unpersisted = false;
            changed
        };
        if changed {
            let guard = self.guard_snapshot();
            let dir = self.state.config_path.clone();
            if let Err(err) =
                tokio::task::spawn_blocking(move || save_revocation_guard(&dir, &guard))
                    .await
                    .map_err(|err| IpcError::new("io", format!("保存 MCP 撤权守护任务异常：{err}")))
                    .and_then(|result| result)
            {
                tracing::warn!(error = %err.message, "清除 MCP Token 撤权守护记录失败");
            }
        }
    }

    async fn fail_with_revocation_guard<F>(&self, base: IpcError, mutate: F) -> IpcError
    where
        F: FnOnce(&mut McpRevocationGuard),
    {
        let guard_result = self.mutate_guard(mutate).await;
        let base = self.redact_error(base);
        let message = match guard_result {
            Ok(()) => format!(
                "{}；当前进程已立即撤权，并已写入重启撤权守护记录。",
                base.message
            ),
            Err(guard_err) => {
                let guard_err = self.redact_error(guard_err);
                format!(
                    "{}；本进程已立即撤权，但守护记录的磁盘持久性未确认（重启后可能恢复旧配置或旧凭据）：{}",
                    base.message, guard_err.message
                )
            }
        };
        IpcError {
            code: base.code,
            message: self.redacted_message(message),
            hint: base.hint,
        }
    }

    /// 应用配置变更并返回最新状态；任何变更均串行执行。
    pub async fn apply_config(&self, next: McpSettings) -> IpcResult<McpStatusDto> {
        let _op_guard = self.op_lock.lock().await;
        if let Err(err) = next.validate() {
            tracing::warn!(
                code = %err.code,
                error = %self.redacted_message(err.message.clone()),
                "应用 MCP 配置校验失败"
            );
            return Err(err);
        }

        if !next.enabled {
            return self.apply_disabled(next).await;
        }

        if self.shutting_down.load(Ordering::SeqCst) {
            let err = IpcError::new("shutting_down", "应用正在退出，已中止 MCP 配置变更");
            tracing::warn!(code = %err.code, "应用退出中，拒绝应用 MCP 配置");
            return Err(err);
        }

        let Some(token) = self.current_token() else {
            let err = self.redact_error(self.current_token_diagnostic());
            let message = err.message.clone();
            tracing::warn!(
                code = %err.code,
                error = %err.message,
                "MCP Token 不可用，拒绝启用 MCP 配置"
            );
            let has_old = self.has_running();
            self.mutate_status(|status| {
                status.desired_config = next.clone();
                status.last_error = Some(message);
                if !has_old {
                    status.state = McpServerState::Failed;
                    status.effective_config = None;
                    status.effective_listen_addr = None;
                    status.access_mode = next.access_mode;
                    status.token_configured = false;
                }
            });
            return Err(err);
        };

        let bind_addr = next.bind_socket_addr()?;
        let current_config = self.running_config();

        // 已运行且监听地址/端口未变：仅热更新鉴权快照，不重启 listener。
        if let Some(old_config) = current_config.as_ref() {
            if old_config.bind_socket_addr().ok() == Some(bind_addr) {
                return self.apply_hot_access_mode(next).await;
            }
        }

        // 先撤权：旧实例 ReadWrite -> 新配置 ReadOnly 时在切换前立即降权。
        let mut pre_downgraded_old: Option<McpSettings> = None;
        if let Some(old_config) = current_config.as_ref() {
            if old_config.access_mode == McpAccessMode::ReadWrite
                && next.access_mode == McpAccessMode::ReadOnly
            {
                let safe_old = McpSettings {
                    access_mode: McpAccessMode::ReadOnly,
                    ..old_config.clone()
                };
                let mut downgraded = false;
                {
                    let mut running = self
                        .running
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(instance) = running.as_mut() {
                        let current = instance.ctx.current_auth();
                        let snapshot = McpAuthSnapshot::new(
                            token.clone(),
                            McpAccessMode::ReadOnly,
                            current.allowed_hosts.clone(),
                            current.allowed_origins.clone(),
                        )
                        .with_generation(current.generation.saturating_add(1).max(1));
                        instance.ctx.replace_auth_snapshot(snapshot);
                        instance.config.access_mode = McpAccessMode::ReadOnly;
                        downgraded = true;
                    }
                }
                if downgraded {
                    pre_downgraded_old = Some(safe_old);
                    self.mutate_status(|status| {
                        status.access_mode = McpAccessMode::ReadOnly;
                        if let Some(effective) = status.effective_config.as_mut() {
                            effective.access_mode = McpAccessMode::ReadOnly;
                        }
                    });
                }
            }
        }

        let listener = match tokio::net::TcpListener::bind(bind_addr).await {
            Ok(listener) => listener,
            Err(err) => {
                let bind_err = IpcError::new(
                    "mcp_bind",
                    self.redacted_message(format!("绑定 MCP 监听地址 {bind_addr} 失败：{err}")),
                );
                tracing::warn!(
                    code = %bind_err.code,
                    bind_addr = %bind_addr,
                    error = %bind_err.message,
                    "绑定 MCP 监听地址失败"
                );
                if let Some(safe_old) = pre_downgraded_old {
                    // 改址同时降权且预绑定失败：同步将旧地址 + ReadOnly 落盘/进内存，
                    // 避免普通保存或重启把旧 ReadWrite 恢复回来。
                    return match self.persist_mcp_settings(&safe_old).await {
                        Ok(()) => {
                            let message = bind_err.message.clone();
                            let old_addr = safe_old
                                .bind_socket_addr()
                                .ok()
                                .map(|addr| addr.to_string());
                            self.mutate_status(|status| {
                                status.desired_config = next.clone();
                                status.effective_config = Some(safe_old.clone());
                                status.effective_listen_addr = old_addr;
                                status.access_mode = McpAccessMode::ReadOnly;
                                status.last_error = Some(message);
                            });
                            Err(bind_err)
                        }
                        Err(persist_err) => {
                            let guard_err = self
                                .fail_with_revocation_guard(persist_err, |guard| {
                                    guard.force_read_only = true;
                                })
                                .await;
                            let combined = IpcError {
                                code: bind_err.code,
                                message: self.redacted_message(format!(
                                    "{}；{}",
                                    bind_err.message, guard_err.message
                                )),
                                hint: None,
                            };
                            tracing::warn!(
                                code = %combined.code,
                                error = %combined.message,
                                "绑定 MCP 监听地址失败且降权保护持久化失败"
                            );
                            let message = combined.message.clone();
                            let old_addr = safe_old
                                .bind_socket_addr()
                                .ok()
                                .map(|addr| addr.to_string());
                            self.mutate_status(|status| {
                                status.desired_config = next.clone();
                                status.effective_config = Some(safe_old.clone());
                                status.effective_listen_addr = old_addr;
                                status.access_mode = McpAccessMode::ReadOnly;
                                status.last_error = Some(message);
                            });
                            Err(combined)
                        }
                    };
                }
                let message = bind_err.message.clone();
                let has_old = self.has_running();
                self.mutate_status(|status| {
                    status.desired_config = next.clone();
                    status.last_error = Some(message);
                    if !has_old {
                        status.state = McpServerState::Failed;
                        status.effective_config = None;
                        status.effective_listen_addr = None;
                        status.access_mode = next.access_mode;
                    }
                });
                return Err(bind_err);
            }
        };

        if self.shutting_down.load(Ordering::SeqCst) {
            drop(listener);
            let base = IpcError::new("shutting_down", "应用正在退出，已中止 MCP 配置变更");
            tracing::warn!(code = %base.code, "应用退出中，丢弃刚绑定的 MCP 监听");
            if pre_downgraded_old.is_some() {
                return Err(self
                    .fail_with_revocation_guard(base, |guard| guard.force_read_only = true)
                    .await);
            }
            return Err(base);
        }

        let local_addr = match listener.local_addr() {
            Ok(addr) => addr,
            Err(err) => {
                drop(listener);
                let err = IpcError::new("io", format!("读取 MCP 监听地址失败：{err}"));
                tracing::warn!(
                    code = %err.code,
                    error = %self.redacted_message(err.message.clone()),
                    "读取 MCP 监听地址失败"
                );
                let message = err.message.clone();
                let has_old = self.has_running();
                self.mutate_status(|status| {
                    status.desired_config = next.clone();
                    status.last_error = Some(message);
                    if !has_old {
                        status.state = McpServerState::Failed;
                        status.effective_config = None;
                        status.effective_listen_addr = None;
                        status.access_mode = next.access_mode;
                    }
                });
                return Err(err);
            }
        };
        let prepared = self.prepare_instance(local_addr, &next, &token);

        // 仅绑定但尚未启动 accept 循环：先成功持久化 settings.json 与 AppState，
        // 失败直接丢弃 listener，旧实例继续正常服务，状态不报告新地址。
        if let Err(err) = self.persist_mcp_settings(&next).await {
            drop(listener);
            let err = if pre_downgraded_old.is_some() {
                self.fail_with_revocation_guard(err, |guard| {
                    guard.force_read_only = true;
                })
                .await
            } else {
                self.redact_error(err)
            };
            tracing::warn!(
                code = %err.code,
                error = %err.message,
                "持久化 MCP 配置失败，已丢弃新监听"
            );
            let message = err.message.clone();
            let has_old = self.has_running();
            self.mutate_status(|status| {
                status.desired_config = next.clone();
                status.last_error = Some(message);
                if !has_old {
                    status.state = McpServerState::Failed;
                    status.effective_config = None;
                    status.effective_listen_addr = None;
                    status.access_mode = next.access_mode;
                } else if let Some(safe_old) = pre_downgraded_old.as_ref() {
                    status.effective_config = Some(safe_old.clone());
                    status.effective_listen_addr = safe_old
                        .bind_socket_addr()
                        .ok()
                        .map(|addr| addr.to_string());
                    status.access_mode = McpAccessMode::ReadOnly;
                }
            });
            return Err(err);
        }

        if self.shutting_down.load(Ordering::SeqCst) {
            drop(listener);
            let err = IpcError::new("shutting_down", "应用正在退出，已中止 MCP 配置变更");
            tracing::warn!(code = %err.code, "应用退出中，取消启动新的 MCP 实例");
            return Err(err);
        }

        let new_instance = self.start_instance(listener, prepared);
        let published = {
            let mut running = self
                .running
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.shutting_down.load(Ordering::SeqCst) {
                Err(new_instance)
            } else {
                Ok(running.replace(new_instance))
            }
        };
        let old = match published {
            Ok(old) => old,
            Err(new_instance) => {
                drop(new_instance);
                let err = IpcError::new("shutting_down", "应用正在退出，已中止 MCP 配置变更");
                tracing::warn!(code = %err.code, "应用退出中，拒绝发布新的 MCP 实例");
                let message = err.message.clone();
                self.mutate_status(|status| {
                    status.desired_config = next.clone();
                    status.last_error = Some(message);
                });
                return Err(err);
            }
        };

        let status = self.mutate_status(|status| {
            status.state = McpServerState::Running;
            status.desired_config = next.clone();
            status.effective_config = Some(next.clone());
            status.effective_listen_addr = Some(local_addr.to_string());
            status.access_mode = next.access_mode;
            status.last_error = None;
            status.token_configured = true;
        });

        let replaced = old.is_some();
        if let Some(old) = old {
            old.ctx.stop_accepting();
            let _ = old.server.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await;
        }
        self.clear_config_guard_flags().await;
        tracing::info!(
            listen_addr = %local_addr,
            access_mode = ?status.access_mode,
            replaced_old_instance = replaced,
            "MCP 配置已生效"
        );
        Ok(status)
    }

    /// 停用路径：先停止接纳并撤权/收干，再持久化并发布 Disabled。
    async fn apply_disabled(&self, next: McpSettings) -> IpcResult<McpStatusDto> {
        let removed = self.take_running();
        if let Some(instance) = removed {
            instance.ctx.stop_accepting();
            let _ = instance
                .server
                .shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT)
                .await;
        }
        let token_ok = self.current_token().is_some();
        match self.persist_mcp_settings(&next).await {
            Ok(()) => {
                let status = self.mutate_status(|status| {
                    status.state = McpServerState::Disabled;
                    status.desired_config = next.clone();
                    status.effective_config = None;
                    status.effective_listen_addr = None;
                    status.access_mode = next.access_mode;
                    status.last_error = None;
                    status.token_configured = token_ok;
                });
                self.clear_config_guard_flags().await;
                tracing::info!(
                    bind_mode = ?next.bind_mode,
                    port = next.port,
                    "MCP 服务已停用并持久化配置"
                );
                Ok(status)
            }
            Err(err) => {
                let err = self
                    .fail_with_revocation_guard(err, |guard| {
                        guard.disable_on_startup = true;
                    })
                    .await;
                tracing::warn!(
                    code = %err.code,
                    error = %err.message,
                    "停用 MCP 时持久化配置失败"
                );
                let message = err.message.clone();
                self.mutate_status(|status| {
                    status.state = McpServerState::Disabled;
                    status.desired_config = next.clone();
                    status.effective_config = None;
                    status.effective_listen_addr = None;
                    status.access_mode = next.access_mode;
                    status.last_error = Some(message);
                    status.token_configured = token_ok;
                });
                Err(err)
            }
        }
    }

    /// 监听地址/端口不变，热更新权限：升权先落盘再开放，降权先撤权再落盘。
    async fn apply_hot_access_mode(&self, next: McpSettings) -> IpcResult<McpStatusDto> {
        let (ctx, current_config) = {
            let running = self
                .running
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(instance) = running.as_ref() else {
                return Err(IpcError::new("internal", "MCP 运行实例缺失"));
            };
            (Arc::clone(&instance.ctx), instance.config.clone())
        };
        let current_auth = ctx.current_auth();
        let old_access = current_config.access_mode;

        if old_access == McpAccessMode::ReadWrite && next.access_mode == McpAccessMode::ReadOnly {
            // 降权：先立即替换快照撤权，再持久化；失败走跨重启撤权保护。
            let snapshot = McpAuthSnapshot::new(
                current_auth.token.clone(),
                McpAccessMode::ReadOnly,
                current_auth.allowed_hosts.clone(),
                current_auth.allowed_origins.clone(),
            )
            .with_generation(current_auth.generation.saturating_add(1).max(1));
            ctx.replace_auth_snapshot(snapshot);
            {
                let mut running = self
                    .running
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(instance) = running.as_mut() {
                    if Arc::ptr_eq(&instance.ctx, &ctx) {
                        instance.config.access_mode = McpAccessMode::ReadOnly;
                    }
                }
            }
            self.mutate_status(|status| {
                status.access_mode = McpAccessMode::ReadOnly;
                if let Some(effective) = status.effective_config.as_mut() {
                    effective.access_mode = McpAccessMode::ReadOnly;
                }
            });

            if let Err(err) = self.persist_mcp_settings(&next).await {
                let err = self
                    .fail_with_revocation_guard(err, |guard| {
                        guard.force_read_only = true;
                    })
                    .await;
                tracing::warn!(
                    code = %err.code,
                    error = %err.message,
                    "热降权 MCP 配置持久化失败，已进入撤权保护"
                );
                let message = err.message.clone();
                let token_ok = self.current_token().is_some();
                self.mutate_status(|status| {
                    status.state = McpServerState::Running;
                    status.desired_config = next.clone();
                    status.effective_config = Some(next.clone());
                    status.access_mode = McpAccessMode::ReadOnly;
                    status.last_error = Some(message);
                    status.token_configured = token_ok;
                });
                return Err(err);
            }

            let token_ok = self.current_token().is_some();
            let status = self.mutate_status(|status| {
                status.state = McpServerState::Running;
                status.desired_config = next.clone();
                status.effective_config = Some(next.clone());
                status.access_mode = next.access_mode;
                status.last_error = None;
                status.token_configured = token_ok;
            });
            self.clear_config_guard_flags().await;
            tracing::info!(
                access_mode = ?status.access_mode,
                "MCP 访问权限已热更新"
            );
            return Ok(status);
        }

        // 升权/同级：先成功持久化，之后才替换快照开放新权限。
        if let Err(err) = self.persist_mcp_settings(&next).await {
            let err = self.redact_error(err);
            tracing::warn!(
                code = %err.code,
                error = %err.message,
                "热更新 MCP 访问权限持久化失败"
            );
            let message = err.message.clone();
            let token_ok = self.current_token().is_some();
            self.mutate_status(|status| {
                status.state = McpServerState::Running;
                status.desired_config = next.clone();
                status.effective_config = Some(current_config.clone());
                status.access_mode = old_access;
                status.last_error = Some(message);
                status.token_configured = token_ok;
            });
            return Err(err);
        }

        if next.access_mode != old_access {
            let snapshot = McpAuthSnapshot::new(
                current_auth.token.clone(),
                next.access_mode,
                current_auth.allowed_hosts.clone(),
                current_auth.allowed_origins.clone(),
            )
            .with_generation(current_auth.generation.saturating_add(1).max(1));
            ctx.replace_auth_snapshot(snapshot);
            let mut running = self
                .running
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(instance) = running.as_mut() {
                if Arc::ptr_eq(&instance.ctx, &ctx) {
                    instance.config.access_mode = next.access_mode;
                }
            }
        }

        let token_ok = self.current_token().is_some();
        let status = self.mutate_status(|status| {
            status.state = McpServerState::Running;
            status.desired_config = next.clone();
            status.effective_config = Some(next.clone());
            status.access_mode = next.access_mode;
            status.last_error = None;
            status.token_configured = token_ok;
        });
        self.clear_config_guard_flags().await;
        tracing::info!(
            access_mode = ?status.access_mode,
            "MCP 访问权限已热更新"
        );
        Ok(status)
    }

    /// 首次启动时按持久化配置尝试拉起服务；失败仅记录状态，不阻断 App 启动。
    pub async fn start_initial_if_enabled(&self) {
        let _op_guard = self.op_lock.lock().await;
        if self.shutting_down.load(Ordering::SeqCst) {
            tracing::warn!("应用退出中，跳过 MCP 初始启动");
            return;
        }
        let desired = self.get_status().desired_config;
        if !desired.enabled || self.has_running() {
            tracing::warn!(
                enabled = desired.enabled,
                already_running = self.has_running(),
                "跳过 MCP 初始启动"
            );
            return;
        }
        let guard = self.guard_snapshot();
        if guard.token_revoked_unpersisted || guard.disable_on_startup {
            tracing::warn!(
                token_revoked_unpersisted = guard.token_revoked_unpersisted,
                disable_on_startup = guard.disable_on_startup,
                force_read_only = guard.force_read_only,
                "MCP 撤权守护记录阻止自动启动"
            );
            let token_ok = self.current_token().is_some();
            self.mutate_status(|status| {
                status.state = McpServerState::Disabled;
                status.desired_config = desired.clone();
                status.effective_config = None;
                status.effective_listen_addr = None;
                if guard.force_read_only {
                    status.access_mode = McpAccessMode::ReadOnly;
                }
                status.token_configured = token_ok;
            });
            return;
        }
        let Some(token) = self.current_token() else {
            let message = self.redact_error(self.current_token_diagnostic()).message;
            tracing::warn!(
                error = %message,
                "MCP Token 不可用，跳过初始启动"
            );
            self.mutate_status(|status| {
                status.state = McpServerState::Disabled;
                status.desired_config = desired.clone();
                status.effective_config = None;
                status.effective_listen_addr = None;
                status.access_mode = if guard.force_read_only {
                    McpAccessMode::ReadOnly
                } else {
                    desired.access_mode
                };
                status.last_error = Some(message);
                status.token_configured = false;
            });
            return;
        };
        let mut start_config = desired.clone();
        if guard.force_read_only {
            start_config.access_mode = McpAccessMode::ReadOnly;
        }
        let bind_addr = match start_config.bind_socket_addr() {
            Ok(addr) => addr,
            Err(err) => {
                let err = self.redact_error(err);
                tracing::warn!(
                    code = %err.code,
                    error = %err.message,
                    "MCP 初始启动监听地址解析失败"
                );
                let message = err.message;
                self.mutate_status(|status| {
                    status.state = McpServerState::Failed;
                    status.desired_config = desired.clone();
                    status.effective_config = None;
                    status.effective_listen_addr = None;
                    status.access_mode = start_config.access_mode;
                    status.last_error = Some(message);
                });
                return;
            }
        };
        let listener = match tokio::net::TcpListener::bind(bind_addr).await {
            Ok(listener) => listener,
            Err(err) => {
                let message =
                    self.redacted_message(format!("绑定 MCP 监听地址 {bind_addr} 失败：{err}"));
                tracing::warn!(
                    bind_addr = %bind_addr,
                    error = %message,
                    "MCP 初始启动绑定监听地址失败"
                );
                self.mutate_status(|status| {
                    status.state = McpServerState::Failed;
                    status.desired_config = desired.clone();
                    status.effective_config = None;
                    status.effective_listen_addr = None;
                    status.access_mode = start_config.access_mode;
                    status.last_error = Some(message);
                });
                return;
            }
        };
        if self.shutting_down.load(Ordering::SeqCst) {
            drop(listener);
            tracing::warn!("应用退出中，丢弃已绑定的 MCP 初始监听");
            return;
        }
        let local_addr = match listener.local_addr() {
            Ok(addr) => addr,
            Err(err) => {
                drop(listener);
                tracing::warn!(
                    error = %self.redacted_message(err.to_string()),
                    "读取 MCP 初始监听地址失败"
                );
                return;
            }
        };
        let prepared = self.prepare_instance(local_addr, &start_config, &token);
        let instance = self.start_instance(listener, prepared);
        let published = {
            let mut running = self
                .running
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.shutting_down.load(Ordering::SeqCst) {
                Err(instance)
            } else {
                Ok(running.replace(instance))
            }
        };
        if published.is_err() {
            tracing::warn!("应用退出中，拒绝发布 MCP 初始实例");
            return;
        }
        self.mutate_status(|status| {
            status.state = McpServerState::Running;
            status.desired_config = desired.clone();
            status.effective_config = Some(start_config.clone());
            status.effective_listen_addr = Some(local_addr.to_string());
            status.access_mode = start_config.access_mode;
            status.last_error = None;
            status.token_configured = true;
        });
        tracing::info!(
            listen_addr = %local_addr,
            access_mode = ?start_config.access_mode,
            "MCP 服务初始启动成功"
        );
    }

    /// 轮换 Token：先登记新 Token 脱敏，再替换快照使旧 Token 立即失效，最后原子落盘。
    pub async fn rotate_token(&self) -> IpcResult<McpTokenDto> {
        let _op_guard = self.op_lock.lock().await;
        let new_token = match token_store::generate_mcp_token() {
            Ok(token) => token,
            Err(err) => {
                let err = self.redact_error(err);
                tracing::warn!(
                    code = %err.code,
                    error = %err.message,
                    "生成新 MCP Token 失败"
                );
                let message = err.message.clone();
                self.mutate_status(|status| status.last_error = Some(message));
                return Err(err);
            }
        };

        // 先登记新 Token 到全局脱敏注册表，再让新 Token 对外可见。
        self.state.set_extra_secrets(vec![new_token.clone()]);

        // 优先撤权：旧 Token 立即失效，并递增 generation 使在途旧请求复核失败。
        {
            let running = self
                .running
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(instance) = running.as_ref() {
                let current = instance.ctx.current_auth();
                let snapshot = McpAuthSnapshot::new(
                    new_token.clone(),
                    current.access_mode,
                    current.allowed_hosts.clone(),
                    current.allowed_origins.clone(),
                )
                .with_generation(current.generation.saturating_add(1).max(1));
                instance.ctx.replace_auth_snapshot(snapshot);
            }
        }
        self.set_token(Some(new_token.clone()));
        self.set_token_error(None);

        let write_result = match self.run_write_token_hook().await {
            Ok(()) => {
                let dir = self.state.config_path.clone();
                let token = new_token.clone();
                tokio::task::spawn_blocking(move || token_store::write_token_atomic(&dir, &token))
                    .await
                    .map_err(|err| IpcError::new("io", format!("写入 MCP Token 任务异常：{err}")))
                    .and_then(|result| result)
            }
            Err(err) => Err(err),
        };

        if let Err(err) = write_result {
            // 绝不静默恢复旧 Token：保留内存新 Token 与运行实例新快照，
            // 写入跨重启守护记录禁止重启后信任磁盘旧 Token。
            let err = self
                .fail_with_revocation_guard(err, |guard| {
                    guard.token_revoked_unpersisted = true;
                })
                .await;
            tracing::warn!(
                code = %err.code,
                error = %err.message,
                "轮换 MCP Token 持久化失败，已触发撤权保护"
            );
            let message = err.message.clone();
            self.mutate_status(|status| {
                status.last_error = Some(message);
                status.token_configured = true;
            });
            return Err(err);
        }

        self.clear_token_revoked_guard_flag().await;
        self.mutate_status(|status| {
            status.last_error = None;
            status.token_configured = true;
        });
        tracing::info!("MCP Token 轮换成功");
        Ok(McpTokenDto { token: new_token })
    }

    /// 优雅停止运行实例并切回 Disabled；不触碰任何 OCR 任务状态。
    /// 入口立即建立统一 deadline 与退出标志，不等待 `op_lock` 先撤权并发送停服信号。
    pub async fn shutdown_and_wait(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        self.shutting_down.store(true, Ordering::SeqCst);

        // 短读锁快速获取活跃实例停止句柄：无需等待 op_lock 即关闭接纳并发送停服信号。
        let quick = {
            let running = self
                .running
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            running
                .as_ref()
                .map(|instance| (Arc::clone(&instance.ctx), Arc::clone(&instance.server)))
        };
        if let Some((ctx, server)) = quick {
            ctx.stop_accepting();
            server.signal_shutdown();
        }

        let _op_guard = match tokio::time::timeout_at(deadline, self.op_lock.lock()).await {
            Ok(guard) => guard,
            Err(_) => return false,
        };

        let removed = self.take_running();
        let stopped = match removed {
            Some(instance) => {
                instance.ctx.stop_accepting();
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    false
                } else {
                    instance.server.shutdown_and_wait(remaining).await
                }
            }
            None => true,
        };
        self.mutate_status(|status| {
            status.state = McpServerState::Disabled;
            status.effective_config = None;
            status.effective_listen_addr = None;
            status.access_mode = status.desired_config.access_mode;
            status.last_error = None;
        });
        stopped
    }

    fn has_running(&self) -> bool {
        self.running
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    fn running_config(&self) -> Option<McpSettings> {
        self.running
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|instance| instance.config.clone())
    }

    fn take_running(&self) -> Option<RunningInstance> {
        self.running
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    fn prepare_instance(
        &self,
        local_addr: SocketAddr,
        config: &McpSettings,
        token: &str,
    ) -> PreparedInstance {
        let snapshot = McpAuthSnapshot::new(
            token.to_string(),
            config.access_mode,
            default_allowed_hosts(local_addr),
            Vec::new(),
        );
        let auth = Arc::new(RwLock::new(Arc::new(snapshot)));
        let task_service = TaskService::new(Arc::clone(&self.state), Arc::clone(&self.events));
        let path_policy = McpPathPolicy::new(
            self.state.tasks_root(),
            self.state.config_path.clone(),
            self.state.log_dir(),
        );
        let ctx = Arc::new(McpContext::new(
            Arc::clone(&self.state),
            task_service,
            path_policy,
            auth,
            Arc::new(build_default_tool_registry()),
        ));
        PreparedInstance {
            ctx,
            config: config.clone(),
        }
    }

    fn start_instance(
        &self,
        listener: tokio::net::TcpListener,
        prepared: PreparedInstance,
    ) -> RunningInstance {
        let server = Arc::new(RunningMcpHttpServer::start_on_listener(
            listener,
            Arc::clone(&prepared.ctx),
        ));
        RunningInstance {
            server,
            ctx: prepared.ctx,
            config: prepared.config,
        }
    }

    async fn run_persist_settings_hook(&self) -> IpcResult<()> {
        #[cfg(test)]
        {
            let hook = self
                .persist_settings_hook
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(hook) = hook {
                hook().await?;
            }
        }
        Ok(())
    }

    async fn run_write_token_hook(&self) -> IpcResult<()> {
        #[cfg(test)]
        {
            let hook = self
                .write_token_hook
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(hook) = hook {
                hook().await?;
            }
        }
        Ok(())
    }

    async fn persist_mcp_settings(&self, next: &McpSettings) -> IpcResult<()> {
        self.run_persist_settings_hook().await?;
        let _save_guard = self.state.settings_save_lock.lock().await;
        let mut settings = self.state.settings_snapshot();
        settings.mcp = next.clone();
        let dir = self.state.config_path.clone();
        let to_save = settings.clone();
        tokio::task::spawn_blocking(move || config_store::save_to(&dir, &to_save))
            .await
            .map_err(|err| IpcError::new("io", format!("保存 MCP 设置任务异常：{err}")))??;
        self.state.apply_settings(settings);
        Ok(())
    }

    fn redact_error(&self, err: IpcError) -> IpcError {
        IpcError {
            code: err.code,
            message: self.state.secret_registry.redact(&err.message),
            hint: err
                .hint
                .map(|hint| self.state.secret_registry.redact(&hint)),
        }
    }

    fn redacted_message(&self, message: String) -> String {
        self.state.secret_registry.redact(&message)
    }

    fn mutate_status<F: FnOnce(&mut McpStatusDto)>(&self, mutate: F) -> McpStatusDto {
        let snapshot = {
            let mut guard = self
                .status
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            mutate(&mut guard);
            guard.clone()
        };
        self.events.emit_mcp_status(&snapshot);
        snapshot
    }

    #[cfg(test)]
    fn running_ctx(&self) -> Option<Arc<McpContext>> {
        self.running
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|instance| Arc::clone(&instance.ctx))
    }

    #[cfg(test)]
    fn running_ctx_id(&self) -> Option<usize> {
        self.running_ctx().map(|ctx| Arc::as_ptr(&ctx) as usize)
    }
}

fn redact_error_with_state(state: &AppState, err: IpcError) -> IpcError {
    IpcError {
        code: err.code,
        message: state.secret_registry.redact(&err.message),
        hint: err.hint.map(|hint| state.secret_registry.redact(&hint)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{ExportSettings, RunSettings, Settings, TaskDto, TaskProgress, TaskStatus};
    use crate::event_sink::MemoryEventSink;
    use crate::runner;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-mcp-manager-{tag}-{}-{}-{}",
            std::process::id(),
            runner::now_ms(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_state_with_settings(root: &Path, settings: Settings) -> Arc<AppState> {
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        Arc::new(AppState::new(
            settings,
            config_dir,
            root.join("tasks"),
            root.join("exe"),
        ))
    }

    fn make_state(root: &Path) -> Arc<AppState> {
        make_state_with_settings(root, Settings::default())
    }

    fn queued_ocr_task(root: &Path, task_id: &str) -> TaskDto {
        let task_dir = root.join("tasks").join(task_id);
        TaskDto {
            task_id: task_id.into(),
            path: "/videos/a.mp4".into(),
            name: "a.mp4".into(),
            status: TaskStatus::Waiting,
            task_dir: task_dir.display().to_string(),
            roi: None,
            primary_alignment: ocr_core::types::SubtitleAlignment::An2,
            secondary_roi: None,
            secondary_alignment: ocr_core::types::SubtitleAlignment::An8,
            primary_wrap: ocr_core::types::SubtitleWrap::default(),
            secondary_wrap: ocr_core::types::SubtitleWrap::default(),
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

    async fn wait_until<F>(timeout: Duration, mut condition: F) -> bool
    where
        F: FnMut() -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if condition() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn assert_readonly_denied(body: &serde_json::Value) {
        assert_eq!(body["result"]["isError"], true, "{body}");
        let text = body["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(text.contains("只读"), "{body}");
    }

    fn make_events() -> (Arc<MemoryEventSink>, Arc<dyn EventSink>) {
        let events = Arc::new(MemoryEventSink::new());
        let sink: Arc<dyn EventSink> = events.clone();
        (events, sink)
    }

    fn free_loopback_port() -> u16 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port()
    }

    fn enabled_config(port: u16, access_mode: McpAccessMode) -> McpSettings {
        McpSettings {
            enabled: true,
            bind_mode: crate::dto::McpBindMode::LocalOnly,
            port,
            access_mode,
        }
    }

    async fn manager_for(
        root: &Path,
    ) -> (Arc<AppState>, Arc<MemoryEventSink>, Arc<McpServerManager>) {
        let state = make_state(root);
        let (events, sink) = make_events();
        let manager = Arc::new(McpServerManager::new(Arc::clone(&state), sink).unwrap());
        (state, events, manager)
    }

    fn http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap()
    }

    async fn post_mcp(
        client: &reqwest::Client,
        port: u16,
        token: &str,
        payload: serde_json::Value,
    ) -> reqwest::Response {
        client
            .post(format!("http://127.0.0.1:{port}/mcp"))
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(serde_json::to_vec(&payload).unwrap())
            .send()
            .await
            .unwrap()
    }

    async fn call_tool(
        client: &reqwest::Client,
        port: u16,
        token: &str,
        name: &str,
        arguments: serde_json::Value,
    ) -> serde_json::Value {
        let response = post_mcp(
            client,
            port,
            token,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }),
        )
        .await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        response.json().await.unwrap()
    }

    fn assert_statuses_never_contain_token(events: &MemoryEventSink, token: &str) {
        for status in events.mcp_statuses_snapshot() {
            let json = serde_json::to_string(&status).unwrap();
            assert!(!json.contains(token), "status 事件泄露 Token：{json}");
            assert!(
                !format!("{status:?}").contains(token),
                "status Debug 泄露 Token"
            );
        }
    }

    #[test]
    fn new_loads_private_token_registers_secret_and_starts_disabled() {
        let root = temp_root("new");
        let state = make_state(&root);
        let (events, sink) = make_events();
        let manager = McpServerManager::new(Arc::clone(&state), sink).unwrap();

        let status = manager.get_status();
        assert_eq!(status.state, McpServerState::Disabled);
        assert!(!status.desired_config.enabled);
        assert!(status.effective_config.is_none());
        assert!(status.effective_listen_addr.is_none());
        assert!(status.token_configured);

        let token = manager.get_token().unwrap().token;
        assert!(token.len() >= 32);
        assert_eq!(
            token_store::load_or_create_token(&state.config_path).unwrap(),
            token
        );
        let token_path = state.config_path.join(token_store::MCP_TOKEN_FILE);
        assert_eq!(std::fs::read_to_string(token_path).unwrap(), token);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(state.config_path.join(token_store::MCP_TOKEN_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "mode={mode:o}");
        }
        assert!(!state.secret_registry.redact(&token).contains(&token));
        assert_eq!(state.secret_registry.redact(&token), "[REDACTED]");
        assert!(events.mcp_statuses_snapshot().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn apply_enabled_serves_http_and_emits_redacted_status() {
        let root = temp_root("enable");
        let (state, events, manager) = manager_for(&root).await;
        let token = manager.get_token().unwrap().token;
        let port = free_loopback_port();
        let config = enabled_config(port, McpAccessMode::ReadOnly);

        let status = manager.apply_config(config.clone()).await.unwrap();
        assert_eq!(status.state, McpServerState::Running);
        assert_eq!(status.desired_config, config);
        assert_eq!(status.effective_config, Some(config.clone()));
        assert_eq!(
            status.effective_listen_addr.as_deref(),
            Some(format!("127.0.0.1:{port}").as_str())
        );
        assert!(status.last_error.is_none());

        let client = http_client();
        let response = post_mcp(
            &client,
            port,
            &token,
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
        )
        .await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["result"], serde_json::json!({}));

        let unauthorized = client
            .post(format!("http://127.0.0.1:{port}/mcp"))
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);

        assert!(!events.mcp_statuses_snapshot().is_empty());
        let last = events.mcp_statuses_snapshot().pop().unwrap();
        assert_eq!(last.state, McpServerState::Running);
        assert_statuses_never_contain_token(&events, &token);

        let saved = config_store::load_from(&state.config_path).unwrap();
        assert_eq!(saved.mcp, config);

        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn hot_toggle_access_mode_keeps_listener_and_revokes_write() {
        let root = temp_root("hot-toggle");
        let (state, events, manager) = manager_for(&root).await;
        let token = manager.get_token().unwrap().token;
        let port = free_loopback_port();
        let read_only = enabled_config(port, McpAccessMode::ReadOnly);
        let read_write = enabled_config(port, McpAccessMode::ReadWrite);

        manager.apply_config(read_only.clone()).await.unwrap();
        let ctx_id = manager.running_ctx_id().expect("应存在运行实例");
        let client = http_client();

        let blocked = call_tool(
            &client,
            port,
            &token,
            "control_task",
            serde_json::json!({"task_id": "missing", "action": "pause"}),
        )
        .await;
        assert_eq!(blocked["result"]["isError"], true);
        assert!(
            blocked["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("只读"),
            "{blocked}"
        );

        let status = manager.apply_config(read_write.clone()).await.unwrap();
        assert_eq!(status.state, McpServerState::Running);
        assert_eq!(status.effective_config, Some(read_write.clone()));
        assert_eq!(
            status.effective_listen_addr.as_deref(),
            Some(format!("127.0.0.1:{port}").as_str())
        );
        assert_eq!(manager.running_ctx_id(), Some(ctx_id), "热切换不得重建实例");

        let allowed = call_tool(
            &client,
            port,
            &token,
            "control_task",
            serde_json::json!({"task_id": "missing", "action": "pause"}),
        )
        .await;
        assert_eq!(allowed["result"]["isError"], true);
        let allowed_text = allowed["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(!allowed_text.contains("只读"), "{allowed}");
        assert!(
            allowed_text.contains("not_found"),
            "ReadWrite 应通过权限门禁到达业务层：{allowed}"
        );

        // 再次同地址降级为 ReadOnly：实例仍不重启，写入立即被拒。
        let status = manager.apply_config(read_only.clone()).await.unwrap();
        assert_eq!(status.effective_config, Some(read_only.clone()));
        assert_eq!(manager.running_ctx_id(), Some(ctx_id));
        let blocked_again = call_tool(
            &client,
            port,
            &token,
            "control_task",
            serde_json::json!({"task_id": "missing", "action": "pause"}),
        )
        .await;
        assert!(
            blocked_again["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("只读"),
            "{blocked_again}"
        );

        let saved = config_store::load_from(&state.config_path).unwrap();
        assert_eq!(saved.mcp, read_only);
        assert_statuses_never_contain_token(&events, &token);
        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn rotate_token_invalidates_old_immediately_and_redacts_history() {
        let root = temp_root("rotate");
        let (state, events, manager) = manager_for(&root).await;
        let old_token = manager.get_token().unwrap().token;
        let port = free_loopback_port();
        manager
            .apply_config(enabled_config(port, McpAccessMode::ReadOnly))
            .await
            .unwrap();
        let client = http_client();
        let ping = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        assert_eq!(
            post_mcp(&client, port, &old_token, ping.clone())
                .await
                .status(),
            reqwest::StatusCode::OK
        );

        let rotated = manager.rotate_token().await.unwrap();
        let new_token = rotated.token;
        assert_ne!(new_token, old_token);
        assert_eq!(manager.get_token().unwrap().token, new_token);

        assert_eq!(
            post_mcp(&client, port, &old_token, ping.clone())
                .await
                .status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post_mcp(&client, port, &new_token, ping).await.status(),
            reqwest::StatusCode::OK
        );

        let on_disk = token_store::load_or_create_token(&state.config_path).unwrap();
        assert_eq!(on_disk, new_token);
        let redacted = state
            .secret_registry
            .redact(&format!("old={old_token} new={new_token}"));
        assert!(!redacted.contains(&old_token), "{redacted}");
        assert!(!redacted.contains(&new_token), "{redacted}");
        assert!(redacted.contains("[REDACTED]"), "{redacted}");
        assert_statuses_never_contain_token(&events, &new_token);
        assert_statuses_never_contain_token(&events, &old_token);

        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn prebind_failure_reports_error_without_lying_or_overwriting() {
        // 无旧实例：预绑定失败置 Failed 并带脱敏 last_error，不写 settings.json。
        let root = temp_root("bind-fail-fresh");
        let (state, events, manager) = manager_for(&root).await;
        let token = manager.get_token().unwrap().token;
        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();
        let err = manager
            .apply_config(enabled_config(occupied_port, McpAccessMode::ReadOnly))
            .await
            .unwrap_err();
        assert_eq!(err.code, "mcp_bind");
        assert!(!err.message.contains(&token), "{err}");
        let status = manager.get_status();
        assert_eq!(status.state, McpServerState::Failed);
        assert!(status.effective_config.is_none());
        assert!(status.effective_listen_addr.is_none());
        assert!(status.last_error.is_some());
        assert!(!status.last_error.as_deref().unwrap_or("").contains(&token));
        assert!(!config_store::settings_path(&state.config_path).exists());
        assert_eq!(
            events.mcp_statuses_snapshot().last().unwrap().state,
            McpServerState::Failed
        );
        drop(occupied);
        let _ = std::fs::remove_dir_all(&root);

        // 有旧实例：预绑定失败保留旧 Running/effective 且旧服务仍存活。
        let root = temp_root("bind-fail-running");
        let (state, events, manager) = manager_for(&root).await;
        let token = manager.get_token().unwrap().token;
        let old_port = free_loopback_port();
        let old_config = enabled_config(old_port, McpAccessMode::ReadOnly);
        manager.apply_config(old_config.clone()).await.unwrap();

        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();
        let next = enabled_config(occupied_port, McpAccessMode::ReadOnly);
        let err = manager.apply_config(next.clone()).await.unwrap_err();
        assert_eq!(err.code, "mcp_bind");
        assert!(!err.message.contains(&token), "{err}");

        let status = manager.get_status();
        assert_eq!(status.state, McpServerState::Running);
        assert_eq!(status.desired_config, next);
        assert_eq!(status.effective_config, Some(old_config.clone()));
        assert_eq!(
            status.effective_listen_addr.as_deref(),
            Some(format!("127.0.0.1:{old_port}").as_str())
        );
        assert!(status.last_error.is_some());

        let saved = config_store::load_from(&state.config_path).unwrap();
        assert_eq!(saved.mcp, old_config);
        let client = http_client();
        let response = post_mcp(
            &client,
            old_port,
            &token,
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
        )
        .await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            events.mcp_statuses_snapshot().last().unwrap().state,
            McpServerState::Running
        );
        assert_statuses_never_contain_token(&events, &token);

        drop(occupied);
        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn shutdown_stops_http_and_preserves_queued_ocr_tasks() {
        let root = temp_root("shutdown");
        let (state, events, manager) = manager_for(&root).await;
        let port = free_loopback_port();
        manager
            .apply_config(enabled_config(port, McpAccessMode::ReadOnly))
            .await
            .unwrap();
        let token = manager.get_token().unwrap().token;

        let task_dir = root.join("tasks").join("queued-task");
        let task = TaskDto {
            task_id: "queued-task".into(),
            path: "/videos/a.mp4".into(),
            name: "a.mp4".into(),
            status: TaskStatus::Waiting,
            task_dir: task_dir.display().to_string(),
            roi: None,
            primary_alignment: ocr_core::types::SubtitleAlignment::An2,
            secondary_roi: None,
            secondary_alignment: ocr_core::types::SubtitleAlignment::An8,
            primary_wrap: ocr_core::types::SubtitleWrap::default(),
            secondary_wrap: ocr_core::types::SubtitleWrap::default(),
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
        };
        state
            .try_insert_task(task, Arc::new(AtomicBool::new(false)))
            .unwrap();

        let stopped = manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await;
        assert!(stopped, "优雅停服应在超时前完成");
        assert_eq!(manager.get_status().state, McpServerState::Disabled);
        assert_eq!(
            events.mcp_statuses_snapshot().last().unwrap().state,
            McpServerState::Disabled
        );

        let queued = state.task("queued-task").expect("任务记录应保留");
        assert_eq!(queued.status, TaskStatus::Waiting);
        assert!(
            !state
                .cancel_flag("queued-task")
                .unwrap()
                .load(Ordering::SeqCst),
            "停服不得发出取消信号"
        );

        let client = http_client();
        let failed = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await;
        assert!(failed.is_err(), "停服后 HTTP 不应继续监听");
        let rebind = tokio::net::TcpListener::bind(("127.0.0.1", port)).await;
        assert!(rebind.is_ok(), "停服后监听端口应已释放");
        let _ = token;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn revocation_guard_blocks_token_revival_after_rotate_persist_failure() {
        let root = temp_root("high1-rotate-fail");
        let (state, _events, manager) = manager_for(&root).await;
        let token_a = manager.get_token().unwrap().token;
        let port = free_loopback_port();
        let config = enabled_config(port, McpAccessMode::ReadOnly);
        manager.apply_config(config.clone()).await.unwrap();

        *manager.write_token_hook.lock().unwrap() = Some(Box::new(|| {
            Box::pin(async { Err(IpcError::new("io", "模拟轮换 Token 写盘失败")) })
        }));
        let err = manager.rotate_token().await.unwrap_err();
        assert_eq!(err.code, "io");

        // 注入写盘失败时旧 Token 文件保留原样，但内存已切到新 Token 并落下重启撤权守护。
        assert_eq!(
            token_store::load_or_create_token(&state.config_path).unwrap(),
            token_a,
            "写盘失败时旧 Token 文件应保留"
        );
        let token_b = manager.get_token().unwrap().token;
        assert_ne!(token_b, token_a);
        assert!(load_revocation_guard(&state.config_path).token_revoked_unpersisted);
        assert_eq!(
            post_mcp(
                &http_client(),
                port,
                &token_a,
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            )
            .await
            .status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "当前进程旧 Token 应立即失效"
        );
        assert_eq!(
            post_mcp(
                &http_client(),
                port,
                &token_b,
                serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
            )
            .await
            .status(),
            reqwest::StatusCode::OK
        );
        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);

        // 模拟重启：从磁盘重新加载启用配置并重建 AppState / Manager，绝不可恢复信任 Token A。
        let persisted = config_store::load_from(&state.config_path).unwrap();
        assert!(persisted.mcp.enabled);
        let restarted_state = make_state_with_settings(&root, persisted);
        let (_, sink) = make_events();
        let restarted =
            McpServerManager::new(Arc::clone(&restarted_state), sink).expect("重启初始化不应失败");
        assert!(!restarted.get_status().token_configured);
        assert!(restarted.get_token().is_err());
        restarted.start_initial_if_enabled().await;
        let status = restarted.get_status();
        assert_eq!(status.state, McpServerState::Disabled);
        assert!(!status.token_configured);
        assert!(status.effective_config.is_none());
        assert!(status.effective_listen_addr.is_none());
        assert!(
            status.desired_config.enabled,
            "磁盘仍为启用配置，但守护必须禁止自启"
        );
        let rebound = std::net::TcpListener::bind(("127.0.0.1", port));
        assert!(rebound.is_ok(), "重启后不得监听旧配置端口从而接受 Token A");
        drop(rebound);
        let attempted = http_client()
            .post(format!("http://127.0.0.1:{port}/mcp"))
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .header("authorization", format!("Bearer {token_a}"))
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .send()
            .await;
        assert!(
            attempted.is_err() || attempted.unwrap().status() == reqwest::StatusCode::UNAUTHORIZED,
            "重启后绝不重新接受旧 Token A"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn revocation_guard_blocks_disable_revival_after_save_and_restart() {
        let root = temp_root("high1-disable-fail");
        let (state, _events, manager) = manager_for(&root).await;
        let port = free_loopback_port();
        let read_write = enabled_config(port, McpAccessMode::ReadWrite);
        manager.apply_config(read_write.clone()).await.unwrap();

        *manager.persist_settings_hook.lock().unwrap() = Some(Box::new(|| {
            Box::pin(async { Err(IpcError::new("io", "模拟停用写盘失败")) })
        }));
        let disabled = McpSettings {
            enabled: false,
            ..read_write.clone()
        };
        let err = manager.apply_config(disabled).await.unwrap_err();
        assert_eq!(err.code, "io");
        assert!(load_revocation_guard(&state.config_path).disable_on_startup);
        assert_eq!(manager.get_status().state, McpServerState::Disabled);

        // 普通设置保存尝试携带旧 ReadWrite 草稿，仍必须被撤权守护钳制为停用 + ReadOnly。
        let draft = Settings {
            mcp: read_write.clone(),
            ..Settings::default()
        };
        let saved = crate::commands::save_settings_for_state(&state, draft)
            .await
            .unwrap();
        assert!(!saved.mcp.enabled, "停用不得被普通保存撤销");
        assert_eq!(saved.mcp.access_mode, McpAccessMode::ReadOnly);
        let persisted = config_store::load_from(&state.config_path).unwrap();
        assert!(!persisted.mcp.enabled);
        assert_eq!(persisted.mcp.access_mode, McpAccessMode::ReadOnly);

        let restarted_state = make_state_with_settings(&root, persisted);
        let (_, sink) = make_events();
        let restarted = McpServerManager::new(Arc::clone(&restarted_state), sink).unwrap();
        restarted.start_initial_if_enabled().await;
        let status = restarted.get_status();
        assert_eq!(status.state, McpServerState::Disabled);
        assert!(status.effective_config.is_none());
        assert!(status.effective_listen_addr.is_none());
        assert!(
            std::net::TcpListener::bind(("127.0.0.1", port)).is_ok(),
            "重启后停用服务不得重新监听"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn revocation_guard_blocks_hot_downgrade_revival_after_persist_failure() {
        let root = temp_root("high1-hot-downgrade-fail");
        let (state, _events, manager) = manager_for(&root).await;
        let token = manager.get_token().unwrap().token;
        let port = free_loopback_port();
        let read_write = enabled_config(port, McpAccessMode::ReadWrite);
        let read_only = enabled_config(port, McpAccessMode::ReadOnly);
        manager.apply_config(read_write.clone()).await.unwrap();

        *manager.persist_settings_hook.lock().unwrap() = Some(Box::new(|| {
            Box::pin(async { Err(IpcError::new("io", "模拟同地址降权写盘失败")) })
        }));
        let err = manager.apply_config(read_only.clone()).await.unwrap_err();
        assert_eq!(err.code, "io");
        assert!(load_revocation_guard(&state.config_path).force_read_only);
        assert_eq!(manager.get_status().access_mode, McpAccessMode::ReadOnly);
        let blocked = call_tool(
            &http_client(),
            port,
            &token,
            "control_task",
            serde_json::json!({"task_id": "missing", "action": "pause"}),
        )
        .await;
        assert_readonly_denied(&blocked);

        let draft = Settings {
            mcp: read_write.clone(),
            ..Settings::default()
        };
        let saved = crate::commands::save_settings_for_state(&state, draft)
            .await
            .unwrap();
        assert!(saved.mcp.enabled);
        assert_eq!(saved.mcp.access_mode, McpAccessMode::ReadOnly);
        let persisted = config_store::load_from(&state.config_path).unwrap();
        assert_eq!(persisted.mcp.access_mode, McpAccessMode::ReadOnly);
        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);

        let restarted_state = make_state_with_settings(&root, persisted);
        let (_, sink) = make_events();
        let restarted = McpServerManager::new(Arc::clone(&restarted_state), sink).unwrap();
        restarted.start_initial_if_enabled().await;
        let status = restarted.get_status();
        assert_eq!(status.state, McpServerState::Running);
        assert_eq!(
            status.effective_config.as_ref().map(|cfg| cfg.access_mode),
            Some(McpAccessMode::ReadOnly),
            "重启后降权绝不恢复为 ReadWrite"
        );
        let restarted_token = restarted.get_token().unwrap().token;
        let blocked_after = call_tool(
            &http_client(),
            port,
            &restarted_token,
            "control_task",
            serde_json::json!({"task_id": "missing", "action": "pause"}),
        )
        .await;
        assert_readonly_denied(&blocked_after);
        assert!(restarted.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn revocation_guard_blocks_downgrade_after_rebind_prebind_failure() {
        let root = temp_root("high1-rebind-prebind-fail");
        let (state, _events, manager) = manager_for(&root).await;
        let token = manager.get_token().unwrap().token;
        let old_port = free_loopback_port();
        let read_write = enabled_config(old_port, McpAccessMode::ReadWrite);
        let read_only_old = enabled_config(old_port, McpAccessMode::ReadOnly);
        manager.apply_config(read_write.clone()).await.unwrap();

        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();
        let next = enabled_config(occupied_port, McpAccessMode::ReadOnly);
        let err = manager.apply_config(next.clone()).await.unwrap_err();
        assert_eq!(err.code, "mcp_bind");
        let status = manager.get_status();
        assert_eq!(status.effective_config, Some(read_only_old.clone()));
        assert_eq!(status.access_mode, McpAccessMode::ReadOnly);
        let persisted = config_store::load_from(&state.config_path).unwrap();
        assert_eq!(persisted.mcp, read_only_old);
        let blocked = call_tool(
            &http_client(),
            old_port,
            &token,
            "control_task",
            serde_json::json!({"task_id": "missing", "action": "pause"}),
        )
        .await;
        assert_readonly_denied(&blocked);

        let draft = Settings {
            mcp: read_write.clone(),
            ..Settings::default()
        };
        let saved = crate::commands::save_settings_for_state(&state, draft)
            .await
            .unwrap();
        assert_eq!(saved.mcp, read_only_old);
        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        drop(occupied);

        let restarted_state = make_state_with_settings(&root, saved);
        let (_, sink) = make_events();
        let restarted = McpServerManager::new(Arc::clone(&restarted_state), sink).unwrap();
        restarted.start_initial_if_enabled().await;
        let status = restarted.get_status();
        assert_eq!(status.state, McpServerState::Running);
        assert_eq!(status.effective_config, Some(read_only_old.clone()));
        let restarted_token = restarted.get_token().unwrap().token;
        let blocked_after = call_tool(
            &http_client(),
            old_port,
            &restarted_token,
            "control_task",
            serde_json::json!({"task_id": "missing", "action": "pause"}),
        )
        .await;
        assert_readonly_denied(&blocked_after);
        assert!(restarted.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn revocation_guard_save_distinguishes_dir_sync_failure_from_write_and_rename() {
        let root = temp_root("high1-guard-dir-sync");
        let dir = root.join("config");
        std::fs::create_dir_all(&dir).unwrap();
        let guard = McpRevocationGuard {
            disable_on_startup: true,
            force_read_only: true,
            token_revoked_unpersisted: true,
        };

        // 1) 注入父目录 sync_all 失败：必须返回明确“持久性未确认”错误，且不与写入/rename 混淆。
        let dir_sync_err = save_revocation_guard_with(&dir, &guard, |_path| {
            Err(std::io::Error::other(
                "simulated parent dir sync_all failure",
            ))
        })
        .unwrap_err();
        assert_eq!(dir_sync_err.code, "io");
        assert!(
            dir_sync_err.message.contains("已替换")
                && dir_sync_err.message.contains("目录持久性未确认"),
            "unexpected dir sync error: {}",
            dir_sync_err.message
        );
        assert!(
            !dir_sync_err.message.contains("尚未替换目标"),
            "dir sync failure must be distinct from pre-rename failure: {}",
            dir_sync_err.message
        );
        assert_eq!(load_revocation_guard(&dir), guard);
        assert!(!std::fs::read_dir(&dir).unwrap().any(|entry| {
            entry
                .map(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
                .unwrap_or(false)
        }));

        // 2) 若目标路径已是目录导致 rename 失败：必须返回“尚未替换目标”而非“持久性未确认”。
        let rename_root = temp_root("high1-guard-rename-fail");
        let rename_dir = rename_root.join("config");
        std::fs::create_dir_all(revocation_guard_path(&rename_dir)).unwrap();
        let rename_err = save_revocation_guard(&rename_dir, &guard).unwrap_err();
        assert_eq!(rename_err.code, "io");
        assert!(
            rename_err.message.contains("替换 MCP 撤权守护记录失败")
                && rename_err.message.contains("尚未替换目标"),
            "unexpected rename error: {}",
            rename_err.message
        );
        assert!(
            !rename_err.message.contains("目录持久性未确认"),
            "rename error must not look like dir sync failure: {}",
            rename_err.message
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&rename_root);
    }

    #[tokio::test]
    async fn revocation_guard_manager_reports_unconfirmed_persistence_and_keeps_revocation_on_dir_sync_failure(
    ) {
        // 场景 A：Token 轮换写盘失败 + 守护文件 rename 成功但父目录 sync_all 失败。
        let root = temp_root("high1-mgr-rotate-dirsync");
        let (state, _events, manager) = manager_for(&root).await;
        let token_a = manager.get_token().unwrap().token;
        let port = free_loopback_port();
        manager
            .apply_config(enabled_config(port, McpAccessMode::ReadOnly))
            .await
            .unwrap();

        *manager.write_token_hook.lock().unwrap() = Some(Box::new(|| {
            Box::pin(async { Err(IpcError::new("io", "模拟轮换 Token 写盘失败")) })
        }));
        *manager.guard_sync_dir_hook.lock().unwrap() = Some(Box::new(|_dir| {
            Err(std::io::Error::other(
                "simulated parent dir sync_all failure",
            ))
        }));

        let err = manager.rotate_token().await.unwrap_err();
        assert_eq!(err.code, "io");
        assert!(
            !err.message.contains("已写入重启撤权守护记录")
                && !err.message.contains("守护已持久化"),
            "must not claim guard persisted: {}",
            err.message
        );
        assert!(
            err.message.contains("已立即撤权")
                && err.message.contains("持久性未确认")
                && err.message.contains("目录持久性未确认"),
            "must clearly warn unconfirmed disk persistence: {}",
            err.message
        );
        let token_b = manager.get_token().unwrap().token;
        assert_ne!(token_b, token_a);
        assert!(!err.message.contains(&token_a) && !err.message.contains(&token_b));
        assert_eq!(
            manager.get_status().last_error.as_deref(),
            Some(err.message.as_str())
        );
        assert!(
            load_revocation_guard(&state.config_path).token_revoked_unpersisted,
            "rename 成功后磁盘守护文件应已写入"
        );
        assert_eq!(
            post_mcp(
                &http_client(),
                port,
                &token_a,
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            )
            .await
            .status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "即使目录同步失败，本进程旧 Token 仍必须立即撤权"
        );
        assert_eq!(
            post_mcp(
                &http_client(),
                port,
                &token_b,
                serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
            )
            .await
            .status(),
            reqwest::StatusCode::OK
        );
        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        let _ = std::fs::remove_dir_all(&root);

        // 场景 B：同地址热降权落盘失败 + 守护文件 rename 成功但父目录 sync_all 失败。
        let root = temp_root("high1-mgr-downgrade-dirsync");
        let (state, _events, manager) = manager_for(&root).await;
        let token = manager.get_token().unwrap().token;
        let port = free_loopback_port();
        let read_write = enabled_config(port, McpAccessMode::ReadWrite);
        let read_only = enabled_config(port, McpAccessMode::ReadOnly);
        manager.apply_config(read_write.clone()).await.unwrap();

        *manager.persist_settings_hook.lock().unwrap() = Some(Box::new(|| {
            Box::pin(async { Err(IpcError::new("io", "模拟同地址降权写盘失败")) })
        }));
        *manager.guard_sync_dir_hook.lock().unwrap() = Some(Box::new(|_dir| {
            Err(std::io::Error::other(
                "simulated parent dir sync_all failure",
            ))
        }));

        let err = manager.apply_config(read_only).await.unwrap_err();
        assert_eq!(err.code, "io");
        assert!(
            !err.message.contains("已写入重启撤权守护记录")
                && !err.message.contains("守护已持久化"),
            "must not claim guard persisted: {}",
            err.message
        );
        assert!(
            err.message.contains("已立即撤权")
                && err.message.contains("持久性未确认")
                && err.message.contains("目录持久性未确认"),
            "must clearly warn unconfirmed disk persistence: {}",
            err.message
        );
        assert_eq!(manager.get_status().access_mode, McpAccessMode::ReadOnly);
        assert!(load_revocation_guard(&state.config_path).force_read_only);
        let blocked = call_tool(
            &http_client(),
            port,
            &token,
            "control_task",
            serde_json::json!({"task_id": "missing", "action": "pause"}),
        )
        .await;
        assert_readonly_denied(&blocked);
        let saved = crate::commands::save_settings_for_state(
            &state,
            Settings {
                mcp: read_write,
                ..Settings::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(saved.mcp.access_mode, McpAccessMode::ReadOnly);
        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pending_config_persist_failure_keeps_old_listener_and_hides_new_addr() {
        let root = temp_root("high2-pending-config");
        let (state, _events, manager) = manager_for(&root).await;
        let token = manager.get_token().unwrap().token;
        let old_port = free_loopback_port();
        let old_config = enabled_config(old_port, McpAccessMode::ReadOnly);
        manager.apply_config(old_config.clone()).await.unwrap();

        let new_port = free_loopback_port();
        let next = enabled_config(new_port, McpAccessMode::ReadWrite);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *manager.persist_settings_hook.lock().unwrap() = Some(Box::new(move || {
            Box::pin(async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                Err(IpcError::new("io", "模拟新地址配置保存失败"))
            })
        }));
        let apply_manager = Arc::clone(&manager);
        let apply_next = next.clone();
        let apply_task = tokio::spawn(async move { apply_manager.apply_config(apply_next).await });
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .unwrap()
            .unwrap();

        // 提交暂停期间新地址尚未启动 accept 循环：写请求不得进入业务处理。
        let target = root.join("out").join("pending-probe.srt");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let probe_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap();
        let attempt = probe_client
            .post(format!("http://127.0.0.1:{new_port}/mcp"))
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(
                serde_json::to_vec(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "save_subtitle_file",
                        "arguments": {
                            "path": target.display().to_string(),
                            "content": "1\n00:00:01,000 --> 00:00:02,000\nhello\n"
                        }
                    }
                }))
                .unwrap(),
            )
            .send()
            .await;
        assert!(
            attempt.is_err() || !attempt.unwrap().status().is_success(),
            "新地址未提交配置前不得处理请求"
        );
        assert!(!target.exists(), "请求不得进入业务处理写盘");

        // 提交前旧 listener 仍存活且状态未报告新地址。
        let old_ping = post_mcp(
            &http_client(),
            old_port,
            &token,
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
        )
        .await;
        assert_eq!(old_ping.status(), reqwest::StatusCode::OK);
        let during = manager.get_status();
        assert_eq!(during.effective_config, Some(old_config.clone()));
        assert_eq!(
            during.effective_listen_addr.as_deref(),
            Some(format!("127.0.0.1:{old_port}").as_str())
        );

        release_tx.send(()).unwrap();
        let err = apply_task.await.unwrap().unwrap_err();
        assert_eq!(err.code, "io");
        assert!(!target.exists());
        let after = manager.get_status();
        assert_eq!(after.state, McpServerState::Running);
        assert_eq!(after.desired_config, next);
        assert_eq!(after.effective_config, Some(old_config.clone()));
        assert_eq!(
            after.effective_listen_addr.as_deref(),
            Some(format!("127.0.0.1:{old_port}").as_str())
        );
        assert!(after.last_error.is_some());
        let old_alive = post_mcp(
            &http_client(),
            old_port,
            &token,
            serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
        )
        .await;
        assert_eq!(old_alive.status(), reqwest::StatusCode::OK);
        assert!(
            std::net::TcpListener::bind(("127.0.0.1", new_port)).is_ok(),
            "保存失败后新预绑定 listener 必须释放"
        );
        let persisted = config_store::load_from(&state.config_path).unwrap();
        assert_eq!(persisted.mcp, old_config);
        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn same_addr_upgrade_persist_failure_keeps_read_only_before_and_after() {
        let root = temp_root("high2-upgrade-fail");
        let (_state, _events, manager) = manager_for(&root).await;
        let token = manager.get_token().unwrap().token;
        let port = free_loopback_port();
        let read_only = enabled_config(port, McpAccessMode::ReadOnly);
        let read_write = enabled_config(port, McpAccessMode::ReadWrite);
        manager.apply_config(read_only.clone()).await.unwrap();

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *manager.persist_settings_hook.lock().unwrap() = Some(Box::new(move || {
            Box::pin(async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                Err(IpcError::new("io", "模拟同地址升权落盘失败"))
            })
        }));
        let apply_manager = Arc::clone(&manager);
        let apply_config = read_write.clone();
        let apply_task =
            tokio::spawn(async move { apply_manager.apply_config(apply_config).await });
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .unwrap()
            .unwrap();

        let blocked_before = call_tool(
            &http_client(),
            port,
            &token,
            "control_task",
            serde_json::json!({"task_id": "missing", "action": "pause"}),
        )
        .await;
        assert_readonly_denied(&blocked_before);
        assert_eq!(
            manager.get_status().effective_config,
            Some(read_only.clone())
        );
        assert_eq!(manager.get_status().access_mode, McpAccessMode::ReadOnly);

        release_tx.send(()).unwrap();
        let err = apply_task.await.unwrap().unwrap_err();
        assert_eq!(err.code, "io");
        let after = manager.get_status();
        assert_eq!(after.desired_config, read_write);
        assert_eq!(after.effective_config, Some(read_only.clone()));
        assert_eq!(after.access_mode, McpAccessMode::ReadOnly);
        assert!(after.last_error.is_some());

        let blocked_after = call_tool(
            &http_client(),
            port,
            &token,
            "control_task",
            serde_json::json!({"task_id": "missing", "action": "pause"}),
        )
        .await;
        assert_readonly_denied(&blocked_after);
        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn authenticated_request_paused_before_dispatch_cannot_commit_after_revocation() {
        for action in ["downgrade", "rotate", "disable"] {
            let root = temp_root(&format!("high3-dispatch-{action}"));
            let (_state, _events, manager) = manager_for(&root).await;
            let token = manager.get_token().unwrap().token;
            let port = free_loopback_port();
            let read_write = enabled_config(port, McpAccessMode::ReadWrite);
            manager.apply_config(read_write.clone()).await.unwrap();
            let ctx = manager.running_ctx().expect("应存在运行实例");
            let target = root.join("out").join("blocked-dispatch.srt");
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            ctx.set_before_dispatch_hook(async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
            });

            let client = http_client();
            let request_token = token.clone();
            let target_path = target.display().to_string();
            let request = tokio::spawn(async move {
                let response = post_mcp(
                    &client,
                    port,
                    &request_token,
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "tools/call",
                        "params": {
                            "name": "save_subtitle_file",
                            "arguments": {
                                "path": target_path,
                                "content": "1\n00:00:01,000 --> 00:00:02,000\nhello\n"
                            }
                        }
                    }),
                )
                .await;
                response.status()
            });
            tokio::time::timeout(Duration::from_secs(2), entered_rx)
                .await
                .unwrap()
                .unwrap();

            let disable_handle = match action {
                "downgrade" => {
                    manager
                        .apply_config(enabled_config(port, McpAccessMode::ReadOnly))
                        .await
                        .unwrap();
                    None
                }
                "rotate" => {
                    let rotated = manager.rotate_token().await.unwrap().token;
                    assert_ne!(rotated, token);
                    None
                }
                "disable" => {
                    let disabled = McpSettings {
                        enabled: false,
                        ..read_write.clone()
                    };
                    let apply_manager = Arc::clone(&manager);
                    let handle =
                        tokio::spawn(async move { apply_manager.apply_config(disabled).await });
                    let stop_accepting = async {
                        loop {
                            if !ctx.is_accepting() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    };
                    tokio::time::timeout(Duration::from_secs(2), stop_accepting)
                        .await
                        .unwrap();
                    Some(handle)
                }
                _ => unreachable!(),
            };

            release_tx.send(()).unwrap();
            let expected = match action {
                "downgrade" => reqwest::StatusCode::FORBIDDEN,
                "rotate" => reqwest::StatusCode::UNAUTHORIZED,
                "disable" => reqwest::StatusCode::SERVICE_UNAVAILABLE,
                _ => unreachable!(),
            };
            let status = tokio::time::timeout(Duration::from_secs(3), request)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status, expected, "action={action} 旧授权必须被拒绝");
            assert!(!target.exists(), "action={action} 不得提交尚未入队的写操作");

            if let Some(handle) = disable_handle {
                let result = tokio::time::timeout(Duration::from_secs(3), handle)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(result.is_ok(), "action={action} 停用应顺利完成：{result:?}");
                assert_eq!(manager.get_status().state, McpServerState::Disabled);
            } else {
                assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
            }
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[tokio::test]
    async fn shutdown_timeout_releases_listener_and_preserves_queued_ocr_task() {
        let root = temp_root("high3-shutdown-http");
        let (state, _events, manager) = manager_for(&root).await;
        let token = manager.get_token().unwrap().token;
        let port = free_loopback_port();
        manager
            .apply_config(enabled_config(port, McpAccessMode::ReadWrite))
            .await
            .unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        state
            .try_insert_task(
                queued_ocr_task(&root, "queued-ocr-task"),
                Arc::clone(&cancel),
            )
            .unwrap();

        let ctx = manager.running_ctx().expect("应存在运行实例");
        let target = root.join("out").join("blocked-shutdown.srt");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        ctx.set_before_dispatch_hook(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.await;
        });

        let client = http_client();
        let request_token = token.clone();
        let target_path = target.display().to_string();
        let request = tokio::spawn(async move {
            let payload = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "save_subtitle_file",
                    "arguments": {"path": target_path, "content": "1\n00:00:01,000 --> 00:00:02,000\nhello\n"}
                }
            });
            client
                .post(format!("http://127.0.0.1:{port}/mcp"))
                .header("content-type", "application/json")
                .header("accept", "application/json")
                .header("authorization", format!("Bearer {request_token}"))
                .body(serde_json::to_vec(&payload).unwrap())
                .send()
                .await
                .map(|response| response.status().as_u16())
                .map_err(|err| err.to_string())
        });
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .unwrap()
            .unwrap();

        let started = tokio::time::Instant::now();
        let stopped = manager.shutdown_and_wait(Duration::from_millis(200)).await;
        let elapsed = started.elapsed();
        assert!(!stopped, "活跃 HTTP 请求超过停服期限时应返回 false");
        assert!(
            elapsed < Duration::from_millis(1200),
            "停服应在预算附近快速返回：{elapsed:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(150),
            "不得跳过期限立即返回：{elapsed:?}"
        );
        assert!(!ctx.is_accepting(), "旧实例必须已停止接纳新业务");
        let rebound = std::net::TcpListener::bind(("127.0.0.1", port));
        assert!(rebound.is_ok(), "超时停服后 listener 必须释放");
        drop(rebound);

        let _ = release_tx.send(());
        let response = tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .unwrap()
            .unwrap();
        if let Ok(status) = response {
            assert_eq!(status, 503, "被中止前的在途请求只能收到停服拒绝");
        }
        assert!(!target.exists(), "旧实例不得新增业务操作");
        let client = http_client();
        let rejected = client
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await;
        assert!(rejected.is_err(), "旧 listener 释放后不得再服务 HTTP");

        let queued = state.task("queued-ocr-task").expect("任务记录应保留");
        assert_eq!(queued.status, TaskStatus::Waiting);
        assert!(!cancel.load(Ordering::SeqCst), "停服不得取消原 OCR 任务");
        assert!(
            !state
                .cancel_flag("queued-ocr-task")
                .unwrap()
                .load(Ordering::SeqCst),
            "原 OCR 任务取消标记必须保持 false"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn rotate_token_registers_new_secret_before_auth_visibility_in_switch_window() {
        let root = temp_root("high3-rotate-window");
        let (state, _events, manager) = manager_for(&root).await;
        let old_token = manager.get_token().unwrap().token;
        let port = free_loopback_port();
        manager
            .apply_config(enabled_config(port, McpAccessMode::ReadOnly))
            .await
            .unwrap();

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let hook_state = Arc::clone(&state);
        let hook_manager = Arc::clone(&manager);
        let hook_old = old_token.clone();
        *manager.write_token_hook.lock().unwrap() = Some(Box::new(move || {
            Box::pin(async move {
                // 进入切换窗口时新 Token 已对外可见，此时也必须已在 SecretRegistry 登记。
                let new_token = hook_manager.get_token().unwrap().token;
                let redacted = hook_state
                    .secret_registry
                    .redact(&format!("old={hook_old} new={new_token}"));
                assert!(!redacted.contains(&hook_old), "{redacted}");
                assert!(!redacted.contains(&new_token), "{redacted}");
                let _ = entered_tx.send(new_token);
                let _ = release_rx.await;
                Ok(())
            })
        }));
        let rotate_manager = Arc::clone(&manager);
        let rotate_task = tokio::spawn(async move { rotate_manager.rotate_token().await });
        let new_token = tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(new_token, old_token);

        let client = http_client();
        let ping = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        assert_eq!(
            post_mcp(&client, port, &old_token, ping.clone())
                .await
                .status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "切换窗口内旧 Token 应立即失效"
        );
        assert_eq!(
            post_mcp(&client, port, &new_token, ping).await.status(),
            reqwest::StatusCode::OK,
            "切换窗口内新 Token 已对鉴权可见"
        );
        let redacted = state
            .secret_registry
            .redact(&format!("old={old_token} new={new_token}"));
        assert!(!redacted.contains(&old_token), "{redacted}");
        assert!(!redacted.contains(&new_token), "{redacted}");
        assert!(redacted.contains("[REDACTED]"), "{redacted}");

        release_tx.send(()).unwrap();
        let returned = rotate_task.await.unwrap().unwrap();
        assert_eq!(returned.token, new_token);
        assert_eq!(
            token_store::load_or_create_token(&state.config_path).unwrap(),
            new_token
        );
        assert!(manager.shutdown_and_wait(MCP_SHUTDOWN_TIMEOUT).await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn startup_tolerates_empty_and_symlink_token_without_rewriting_files() {
        // 缺省禁用配置 + 空 mcp_token：管理器正常初始化、不监听且不改写原文件。
        let root = temp_root("medium1-empty-token");
        let state = make_state(&root);
        let token_path = state.config_path.join(token_store::MCP_TOKEN_FILE);
        std::fs::write(&token_path, b"").unwrap();
        let (_, sink) = make_events();
        let manager = McpServerManager::new(Arc::clone(&state), sink)
            .expect("空 MCP Token 文件不得阻断初始化");
        let status = manager.get_status();
        assert!(!status.token_configured);
        assert!(status.last_error.is_some());
        assert!(manager.get_token().is_err());
        manager.start_initial_if_enabled().await;
        let status = manager.get_status();
        assert_eq!(status.state, McpServerState::Disabled);
        assert!(!status.token_configured);
        assert!(status.effective_config.is_none());
        assert!(status.effective_listen_addr.is_none());
        assert_eq!(std::fs::read(&token_path).unwrap(), b"");
        assert!(
            std::net::TcpListener::bind(("127.0.0.1", status.desired_config.port)).is_ok(),
            "缺省禁用配置不得监听"
        );
        let _ = std::fs::remove_dir_all(&root);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // 启用配置 + symlink mcp_token：管理器正常初始化、不监听、不触碰链接目标。
            let root = temp_root("medium1-symlink-token");
            let config_dir = root.join("config");
            std::fs::create_dir_all(&config_dir).unwrap();
            let target = root.join("token-target.txt");
            let sentinel = b"sentinel-target-content-must-stay";
            std::fs::write(&target, sentinel).unwrap();
            let token_path = config_dir.join(token_store::MCP_TOKEN_FILE);
            symlink(&target, &token_path).unwrap();
            let port = free_loopback_port();
            let settings = Settings {
                mcp: enabled_config(port, McpAccessMode::ReadOnly),
                ..Settings::default()
            };
            config_store::save_to(&config_dir, &settings).unwrap();
            let persisted = config_store::load_from(&config_dir).unwrap();
            let state = make_state_with_settings(&root, persisted);
            let (_, sink) = make_events();
            let manager = McpServerManager::new(Arc::clone(&state), sink)
                .expect("符号链接 MCP Token 文件不得阻断初始化");
            assert!(!manager.get_status().token_configured);
            assert!(manager.get_status().last_error.is_some());
            assert!(manager.get_token().is_err());
            manager.start_initial_if_enabled().await;
            let status = manager.get_status();
            assert_eq!(status.state, McpServerState::Disabled);
            assert!(!status.token_configured);
            assert!(status.effective_config.is_none());
            assert!(status.effective_listen_addr.is_none());
            let rebound = std::net::TcpListener::bind(("127.0.0.1", port));
            assert!(rebound.is_ok(), "启用配置遇非法 Token 不得监听");
            drop(rebound);
            assert!(
                std::fs::symlink_metadata(&token_path)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "原 symlink 不得被替换"
            );
            assert_eq!(
                std::fs::read(&target).unwrap(),
                sentinel,
                "链接目标不得被改写"
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[tokio::test]
    async fn shutdown_timeout_while_apply_config_locked_prevents_new_listener_and_keeps_cancel_flag(
    ) {
        let root = temp_root("medium2-locked-apply");
        let (state, _events, manager) = manager_for(&root).await;
        let old_port = free_loopback_port();
        let old_config = enabled_config(old_port, McpAccessMode::ReadOnly);
        manager.apply_config(old_config.clone()).await.unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        state
            .try_insert_task(queued_ocr_task(&root, "queued-locked"), Arc::clone(&cancel))
            .unwrap();

        let old_ctx = manager.running_ctx().expect("应存在运行实例");
        let new_port = free_loopback_port();
        let new_config = enabled_config(new_port, McpAccessMode::ReadOnly);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *manager.persist_settings_hook.lock().unwrap() = Some(Box::new(move || {
            Box::pin(async move {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
        }));
        let apply_manager = Arc::clone(&manager);
        let apply_next = new_config.clone();
        let apply_task = tokio::spawn(async move { apply_manager.apply_config(apply_next).await });
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(old_ctx.is_accepting());

        let started = tokio::time::Instant::now();
        let stopped = manager.shutdown_and_wait(Duration::from_millis(200)).await;
        let elapsed = started.elapsed();
        assert!(!stopped, "配置持锁跨过期限时停服应返回 false");
        assert!(
            elapsed < Duration::from_millis(1200),
            "停服必须在预算内快速返回：{elapsed:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(150),
            "不得跳过期限立即返回：{elapsed:?}"
        );
        assert!(
            !old_ctx.is_accepting(),
            "不等 op_lock 也应快速停止旧实例接纳"
        );
        let released = wait_until(Duration::from_secs(1), || {
            std::net::TcpListener::bind(("127.0.0.1", old_port)).is_ok()
        })
        .await;
        assert!(released, "旧 listener 应在停服后释放");

        release_tx.send(()).unwrap();
        let apply_result = tokio::time::timeout(Duration::from_secs(2), apply_task)
            .await
            .unwrap()
            .unwrap();
        let err = apply_result.expect_err("退出过程中配置变更必须被中止");
        assert_eq!(err.code, "shutting_down");
        let rebound_new = std::net::TcpListener::bind(("127.0.0.1", new_port));
        assert!(rebound_new.is_ok(), "晚完成的配置操作绝不安装新 listener");
        drop(rebound_new);
        let failed = http_client()
            .get(format!("http://127.0.0.1:{new_port}/health"))
            .send()
            .await;
        assert!(failed.is_err(), "新地址不得监听或处理业务");

        let queued = state.task("queued-locked").expect("任务记录应保留");
        assert_eq!(queued.status, TaskStatus::Waiting);
        assert!(
            !cancel.load(Ordering::SeqCst),
            "停服不得改动原 OCR 任务取消标记"
        );
        assert!(!state
            .cancel_flag("queued-locked")
            .unwrap()
            .load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&root);
    }
}
