//! 全局应用状态：设置、任务表、日志环形缓冲、串行队列信号量。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::sync::{Mutex as AsyncMutex, Notify, Semaphore};

use crate::dto::{
    IpcError, IpcResult, LogPayload, PipelineReportDto, Settings, TaskDto, TaskProgress, TaskStatus,
};
use crate::logging::{
    LogPipeline, PersistedLogRecord, SecretRegistry, DEFAULT_MAX_BACKUPS, DEFAULT_MAX_FILE_BYTES,
};
use crate::mcp::manager::McpRevocationGuard;
use crate::media_server::MediaServer;

#[cfg(test)]
std::thread_local! {
    static APPLY_SETTINGS_BEFORE_LOCK_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static APPLY_SETTINGS_AFTER_PUBLISH_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

pub const LOG_CAPACITY: usize = 2000;
pub const WAIT_INACTIVE_TIMEOUT: Duration = Duration::from_secs(15);

/// 便携模式标记文件（放在可执行文件同目录）。
pub const PORTABLE_MARKER: &str = "portable";

/// 任务缓存根目录解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheRoot {
    pub path: PathBuf,
    pub is_portable: bool,
    pub is_custom: bool,
}

/// 规范化目录路径（尽量解析符号链接/相对段），用于 `cleaning_dirs` 精确匹配。
pub fn normalize_dir_path(path: &Path) -> PathBuf {
    if let Ok(canon) = path.canonicalize() {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(canon_parent) = parent.canonicalize() {
            return canon_parent.join(name);
        }
    }
    path.to_path_buf()
}

/// 系统安装目录不启用便携模式，避免把数据写进只读或受保护位置。
pub fn is_system_install_dir(dir: &Path) -> bool {
    #[cfg(windows)]
    {
        let lower = dir.to_string_lossy().to_ascii_lowercase();
        if lower.contains("program files") {
            return true;
        }
    }
    #[cfg(unix)]
    {
        if dir == Path::new("/usr") || dir.starts_with("/usr") {
            return true;
        }
        if dir == Path::new("/opt") || dir.starts_with("/opt") {
            return true;
        }
    }
    false
}

fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(
        ".ocr-write-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 便携模式：非系统安装目录，且存在 `portable` 标记或目录可写。
pub fn is_portable_install(exe_dir: &Path) -> bool {
    if is_system_install_dir(exe_dir) {
        return false;
    }
    exe_dir.join(PORTABLE_MARKER).is_file() || dir_is_writable(exe_dir)
}

/// 解析任务缓存根目录：自定义目录优先，其次便携模式，最后系统应用数据目录。
///
/// `allow_portable` 在 `cargo test` 下由调用方传 false，防止污染项目目录。
pub fn resolve_cache_root(
    settings: &Settings,
    exe_dir: &Path,
    default_root: &Path,
    allow_portable: bool,
) -> CacheRoot {
    if let Some(custom) = settings
        .custom_cache_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return CacheRoot {
            path: PathBuf::from(custom),
            is_portable: false,
            is_custom: true,
        };
    }
    if allow_portable && is_portable_install(exe_dir) {
        return CacheRoot {
            path: exe_dir.join("data").join("tasks"),
            is_portable: true,
            is_custom: false,
        };
    }
    CacheRoot {
        path: default_root.to_path_buf(),
        is_portable: false,
        is_custom: false,
    }
}

/// 解析持久化日志目录：便携模式为 `<exe_dir>/data/logs`，否则为
/// `<default_tasks_root 父目录>/logs`。
pub fn resolve_log_dir(exe_dir: &Path, default_tasks_root: &Path) -> PathBuf {
    resolve_log_dir_inner(exe_dir, default_tasks_root, is_portable_install(exe_dir))
}

fn resolve_log_dir_inner(exe_dir: &Path, default_tasks_root: &Path, portable: bool) -> PathBuf {
    if portable {
        exe_dir.join("data").join("logs")
    } else {
        default_tasks_root
            .parent()
            .map(|parent| parent.join("logs"))
            .unwrap_or_else(|| default_tasks_root.join("logs"))
    }
}

#[cfg(not(test))]
fn resolve_log_dir_for_state(exe_dir: &Path, default_tasks_root: &Path) -> PathBuf {
    let portable = is_portable_install(exe_dir);
    resolve_log_dir_inner(exe_dir, default_tasks_root, portable)
}

/// 集中收集设置中的非空敏感串（顶层 API、全部供应商/审阅配置档）。
pub fn collect_settings_secrets(settings: &Settings) -> Vec<String> {
    let mut secrets = Vec::new();
    let mut push_non_empty = |key: &str| {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            secrets.push(trimmed.to_string());
        }
    };
    push_non_empty(&settings.api.api_key);
    for profile in &settings.profiles {
        push_non_empty(&profile.api.api_key);
    }
    secrets
}

/// 任务控制意图：后台执行者持有 `active` 槽位期间记录用户发出的控制请求，
/// 用于阻止迟到的完成/失败事件覆盖暂停或取消决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelIntent {
    None,
    Pause,
    Cancel,
    Remove,
}

pub struct TaskEntry {
    pub info: TaskDto,
    pub cancel: Arc<AtomicBool>,
    /// 每次插入/继续都会分配新的执行序号；旧执行器收尾时据此忽略覆写。
    pub run_id: u64,
    /// 当前待后台执行者响应的控制意图；无待处理控制请求时为 `None`。
    pub intent: CancelIntent,
    /// 已完成提交点已建立（正在写 `.completed`/清帧），此后不可再取消或暂停。
    pub finalizing: bool,
    /// 已原子登记移除，禁止重新认领/恢复，防止删目录与执行并发。
    pub removing: bool,
}

/// `begin_remove_task` 原子登记结果：任务快照与需等待退出的活跃执行序号。
#[derive(Debug, Clone)]
pub struct RemoveTaskTicket {
    pub task: TaskDto,
    pub active_run_id: Option<u64>,
}

/// 中断/异常路径的统一裁决结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptedFinish {
    Cancelled,
    Paused,
}

#[derive(Debug)]
pub struct LogBuffer {
    entries: VecDeque<LogPayload>,
    capacity: usize,
}

impl LogBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(capacity.min(256)),
            capacity: capacity.max(1),
        }
    }

    pub fn push(&mut self, entry: LogPayload) {
        while self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn snapshot(
        &self,
        limit: Option<usize>,
        level: Option<&str>,
        task_id: Option<&str>,
    ) -> Vec<LogPayload> {
        let filtered = self.entries.iter().filter(|e| {
            level
                .map(|l| e.level.eq_ignore_ascii_case(l))
                .unwrap_or(true)
                && task_id
                    .map(|t| e.task_id.as_deref() == Some(t))
                    .unwrap_or(true)
        });
        let mut out: Vec<LogPayload> = filtered.cloned().collect();
        if let Some(limit) = limit {
            if out.len() > limit {
                out = out.split_off(out.len() - limit);
            }
        }
        out
    }

    /// 导出用纯文本（时间为 Unix 毫秒）。
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for e in &self.entries {
            out.push_str(&format!("{} [{}]", e.ts, e.level));
            if let Some(task) = &e.task_id {
                out.push_str(&format!(" [{task}]"));
            }
            if let Some(stage) = &e.stage {
                out.push_str(&format!(" ({stage})"));
            }
            out.push(' ');
            out.push_str(&e.text);
            out.push('\n');
        }
        out
    }
}

/// 播放会话状态：`epoch` 由 `prepare`/无参 `stop` 递增，用于让尚未提交的旧准备失效；
/// `active_id` 为当前受保护的媒体会话。两者必须在同一把锁临界区内读写。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaybackSessionState {
    pub epoch: u64,
    pub active_id: Option<String>,
}

#[cfg(test)]
type AsyncTestHook =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

pub struct AppState {
    pub settings: RwLock<Settings>,
    pub tasks: Mutex<HashMap<String, TaskEntry>>,
    pub logs: Mutex<LogBuffer>,
    /// 持久化日志管线（后台写盘 + 事件 ID 分配）。
    pub log_pipeline: Arc<LogPipeline>,
    /// 动态脱敏密钥快照；日志热路径只读此快照，不反向锁 `settings`。
    pub secret_registry: Arc<SecretRegistry>,
    pub config_path: PathBuf,
    /// 系统应用数据目录下的默认任务根目录。
    pub default_tasks_root: PathBuf,
    /// 可执行文件所在目录，用于便携模式判定。
    pub exe_dir: PathBuf,
    /// 单任务/批量统一串行执行。
    pub queue: Arc<Semaphore>,
    /// 当前正在执行的任务与执行序号；`None` 表示空闲，可调度下一条等待任务。
    pub active: Mutex<Option<(String, u64)>>,
    /// 用户手动暂停后置为 false，阻止队列自动推进；继续/新任务开始时恢复。
    pub auto_advance: AtomicBool,
    /// 串行化 `save_settings` 的磁盘写入与内存更新，避免并发乱序。
    pub settings_save_lock: AsyncMutex<()>,
    /// MCP 撤权守护记录内存镜像；普通设置保存据此钳制 MCP 配置。
    pub mcp_revocation_guard: RwLock<McpRevocationGuard>,
    /// 当前任务结束（`active` 清空）时通知删除等待者。
    pub inactive: Notify,
    /// 正在执行缓存清理的任务目录集合（锁顺序始终位于 `active`、`tasks` 之后）。
    cleaning_dirs: Mutex<HashSet<PathBuf>>,
    /// 正在执行删除（含排队等待退出及 `remove_dir_all` 全程）的任务目录集合（锁顺序位于 `cleaning_dirs` 之后）。
    removing_dirs: Mutex<HashSet<PathBuf>>,
    run_seq: AtomicU64,
    /// 本地回环媒体服务：按需启动，避免测试/未播放时多占端口，可并发安全共享。
    pub media_server: Arc<tokio::sync::OnceCell<MediaServer>>,
    /// 播放会话的单一受锁状态：epoch 失效控制与当前受保护媒体 id。
    pub playback_session: Arc<Mutex<PlaybackSessionState>>,
    #[cfg(test)]
    pub(crate) list_resumable_after_scan_hook: Mutex<Option<AsyncTestHook>>,
    #[cfg(test)]
    pub(crate) before_remove_dir_hook: Mutex<Option<AsyncTestHook>>,
    #[cfg(test)]
    pub(crate) blocking_remove_dir_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl AppState {
    pub fn new(
        settings: Settings,
        config_path: PathBuf,
        default_tasks_root: PathBuf,
        exe_dir: PathBuf,
    ) -> Self {
        let secret_registry = Arc::new(SecretRegistry::new());
        secret_registry.update_settings_secrets(collect_settings_secrets(&settings));
        #[cfg(test)]
        let log_pipeline = Arc::new(LogPipeline::noop(Arc::clone(&secret_registry)));
        #[cfg(not(test))]
        let log_pipeline = {
            let log_dir = resolve_log_dir_for_state(&exe_dir, &default_tasks_root);
            Arc::new(LogPipeline::start(
                log_dir,
                DEFAULT_MAX_FILE_BYTES,
                DEFAULT_MAX_BACKUPS,
                Arc::clone(&secret_registry),
            ))
        };
        Self::from_parts(
            settings,
            config_path,
            default_tasks_root,
            exe_dir,
            secret_registry,
            log_pipeline,
        )
    }

    /// 显式指定日志目录构造（供需要真实落盘日志的场景/单测使用）。
    pub fn new_with_log_dir(
        settings: Settings,
        config_path: PathBuf,
        default_tasks_root: PathBuf,
        exe_dir: PathBuf,
        log_dir: PathBuf,
    ) -> Self {
        let secret_registry = Arc::new(SecretRegistry::new());
        secret_registry.update_settings_secrets(collect_settings_secrets(&settings));
        let log_pipeline = Arc::new(LogPipeline::start(
            log_dir,
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_BACKUPS,
            Arc::clone(&secret_registry),
        ));
        Self::from_parts(
            settings,
            config_path,
            default_tasks_root,
            exe_dir,
            secret_registry,
            log_pipeline,
        )
    }

    pub(crate) fn from_parts(
        settings: Settings,
        config_path: PathBuf,
        default_tasks_root: PathBuf,
        exe_dir: PathBuf,
        secret_registry: Arc<SecretRegistry>,
        log_pipeline: Arc<LogPipeline>,
    ) -> Self {
        Self {
            settings: RwLock::new(settings),
            tasks: Mutex::new(HashMap::new()),
            logs: Mutex::new(LogBuffer::new(LOG_CAPACITY)),
            log_pipeline,
            secret_registry,
            config_path,
            default_tasks_root,
            exe_dir,
            queue: Arc::new(Semaphore::new(1)),
            active: Mutex::new(None),
            auto_advance: AtomicBool::new(true),
            settings_save_lock: AsyncMutex::new(()),
            mcp_revocation_guard: RwLock::new(McpRevocationGuard::default()),
            inactive: Notify::new(),
            cleaning_dirs: Mutex::new(HashSet::new()),
            removing_dirs: Mutex::new(HashSet::new()),
            run_seq: AtomicU64::new(1),
            media_server: Arc::new(tokio::sync::OnceCell::new()),
            playback_session: Arc::new(Mutex::new(PlaybackSessionState::default())),
            #[cfg(test)]
            list_resumable_after_scan_hook: Mutex::new(None),
            #[cfg(test)]
            before_remove_dir_hook: Mutex::new(None),
            #[cfg(test)]
            blocking_remove_dir_hook: Mutex::new(None),
        }
    }

    pub fn log_dir(&self) -> PathBuf {
        self.log_pipeline.stats().log_dir
    }

    /// 原子发布新设置：在同一设置写锁临界区内先发布脱敏密钥快照，再提交新设置。
    /// 锁序严格为 `settings -> secret_registry`，保证读到新设置的读者必然命中已发布密钥快照。
    pub fn apply_settings(&self, settings: Settings) {
        #[cfg(test)]
        {
            let hook = APPLY_SETTINGS_BEFORE_LOCK_HOOK.with(|slot| slot.borrow_mut().take());
            if let Some(hook) = hook {
                hook();
            }
        }
        let mut guard = self
            .settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.secret_registry
            .update_settings_secrets(collect_settings_secrets(&settings));
        #[cfg(test)]
        {
            let hook = APPLY_SETTINGS_AFTER_PUBLISH_HOOK.with(|slot| slot.borrow_mut().take());
            if let Some(hook) = hook {
                hook();
            }
        }
        *guard = settings;
    }

    /// 设置外部额外敏感串（如 MCP Token），由 `SecretRegistry` 内部写锁串行发布。
    pub fn set_extra_secrets(&self, secrets: Vec<String>) {
        self.secret_registry.update_extra_secrets(secrets);
    }

    /// 当前设置下解析出的缓存根目录（含便携/自定义标记）。
    pub fn cache_root(&self) -> CacheRoot {
        let settings = self.settings_snapshot();
        resolve_cache_root(
            &settings,
            &self.exe_dir,
            &self.default_tasks_root,
            cfg!(not(test)),
        )
    }

    /// 当前任务缓存根目录路径。任务目录在入队时固化，修改设置只影响新任务。
    pub fn tasks_root(&self) -> PathBuf {
        self.cache_root().path
    }

    fn next_run_id(&self) -> u64 {
        self.run_seq.fetch_add(1, Ordering::SeqCst)
    }

    pub fn active_task(&self) -> Option<String> {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .map(|(task_id, _)| task_id.clone())
    }

    /// 指定任务是否仍被后台执行者持有 `active` 槽位。
    pub fn is_task_active(&self, task_id: &str) -> bool {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(id, _)| id == task_id)
    }

    /// 带超时等待指定任务从 `active` 中清除；返回 `true` 表示已退出，`false` 表示超时仍活跃。
    pub async fn wait_inactive_timeout(&self, task_id: &str, timeout: Duration) -> bool {
        let wait = async {
            loop {
                let notified = self.inactive.notified();
                tokio::pin!(notified);
                // 先注册 waiter 再读 active 状态，避免 clear_active 在两者之间触发导致丢唤醒。
                notified.as_mut().enable();
                if self.active_task().as_deref() != Some(task_id) {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(timeout, wait).await.is_ok()
    }

    /// 等待指定任务从 `active` 中清除（默认超时 15 秒）；调用方应已请求取消。
    pub async fn wait_inactive(&self, task_id: &str) -> IpcResult<()> {
        if self
            .wait_inactive_timeout(task_id, WAIT_INACTIVE_TIMEOUT)
            .await
        {
            Ok(())
        } else {
            Err(IpcError::new(
                "timeout",
                "等待后台任务退出超时（15 秒），已中止操作，请稍后重试",
            ))
        }
    }

    pub fn auto_advance(&self) -> bool {
        self.auto_advance.load(Ordering::SeqCst)
    }

    pub fn set_auto_advance(&self, on: bool) {
        self.auto_advance.store(on, Ordering::SeqCst);
    }

    /// 标记当前执行任务结束；只有仍在执行该任务时才清空。
    pub fn clear_active(&self, task_id: &str) {
        let cleared = {
            let mut active = self.active.lock().unwrap();
            if active.as_ref().map(|(id, _)| id.as_str()) == Some(task_id) {
                *active = None;
                true
            } else {
                false
            }
        };
        if cleared {
            self.inactive.notify_waiters();
        }
    }

    /// 仅当 `active` 仍由同一次执行（`task_id` + `run_id`）持有时才清空，
    /// 避免旧执行器收尾时清掉新执行器的认领，导致队列重复调度或卡死。
    pub fn clear_active_if(&self, task_id: &str, run_id: u64) -> bool {
        let cleared = {
            let mut active = self.active.lock().unwrap();
            if active
                .as_ref()
                .map(|(id, active_run)| id == task_id && *active_run == run_id)
                == Some(true)
            {
                *active = None;
                true
            } else {
                false
            }
        };
        if cleared {
            self.inactive.notify_waiters();
        }
        cleared
    }

    /// 队列调度：在允许自动推进且空闲时，单临界区认领下一条等待任务。
    ///
    /// 跳过正处于缓存清理保护中的目录，避免认领到正在删除的任务目录。
    /// 返回 `(任务快照, run_id)`；`run_id` 用于丢弃旧执行器迟到的状态/进度写入。
    pub fn claim_next_waiting(&self) -> Option<(TaskDto, u64)> {
        if !self.auto_advance() {
            return None;
        }
        let mut active = self.active.lock().unwrap();
        if active.is_some() {
            return None;
        }
        let mut tasks = self.tasks.lock().unwrap();
        let cleaning = self.cleaning_dirs.lock().unwrap();
        let removing = self.removing_dirs.lock().unwrap();
        let task_id = tasks
            .values()
            .filter(|e| {
                let norm = normalize_dir_path(Path::new(&e.info.task_dir));
                e.info.status == TaskStatus::Waiting
                    && !e.info.cancelling
                    && !e.finalizing
                    && !e.removing
                    && e.intent == CancelIntent::None
                    && !e.cancel.load(Ordering::SeqCst)
                    && !cleaning.contains(&norm)
                    && !removing.contains(&norm)
            })
            .map(|e| e.info.task_id.clone())
            .min()?;
        let entry = tasks.get_mut(&task_id)?;
        // 认领即标记为运行态，避免同一任务被重复调度。
        entry.info.status = TaskStatus::Probing;
        entry.info.cancelling = false;
        entry.intent = CancelIntent::None;
        Self::bump_state_seq(entry);
        let task = entry.info.clone();
        let run_id = entry.run_id;
        *active = Some((task_id, run_id));
        Some((task, run_id))
    }

    pub fn is_cleaning_dir(&self, dir: &Path) -> bool {
        let norm = normalize_dir_path(dir);
        self.cleaning_dirs.lock().unwrap().contains(&norm)
    }

    pub fn is_removing_dir(&self, dir: &Path) -> bool {
        let norm = normalize_dir_path(dir);
        self.removing_dirs.lock().unwrap().contains(&norm)
    }

    /// 构造目录删除保护 RAII 守卫：可移入阻塞删除线程，离开作用域时自动释放 `removing_dirs` 占位。
    pub fn removing_dir_guard(self: &Arc<Self>, dir: &Path) -> RemoveDirGuard {
        RemoveDirGuard {
            state: Arc::clone(self),
            norm_dir: normalize_dir_path(dir),
        }
    }

    pub fn release_removing_dir(&self, dir: &Path) {
        let norm = normalize_dir_path(dir);
        self.removing_dirs.lock().unwrap().remove(&norm);
    }

    #[cfg(test)]
    pub(crate) async fn run_list_resumable_after_scan_hook(&self) {
        let hook = self.list_resumable_after_scan_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn run_before_remove_dir_hook(&self) {
        let hook = self.before_remove_dir_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn run_blocking_remove_dir_hook(&self) {
        let hook = self.blocking_remove_dir_hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// 原子登记待清理目录：在状态锁内排除 `waiting`/运行中/暂停中/部分失败/出错及 `active` 任务的目录，
    /// 并将其余候选目录加入 `cleaning_dirs`（返回 RAII 守卫，结束或异常时自动移除）。
    pub fn begin_cache_cleanup(&self, candidates: Vec<PathBuf>) -> CacheCleanupGuard<'_> {
        let active = self.active.lock().unwrap();
        let tasks = self.tasks.lock().unwrap();
        let mut cleaning = self.cleaning_dirs.lock().unwrap();
        let removing = self.removing_dirs.lock().unwrap();

        let mut protected: HashSet<PathBuf> = tasks
            .values()
            .filter(|e| e.info.status != TaskStatus::Done)
            .map(|e| normalize_dir_path(Path::new(&e.info.task_dir)))
            .collect();
        if let Some((active_id, _)) = active.as_ref() {
            if let Some(entry) = tasks.get(active_id) {
                protected.insert(normalize_dir_path(Path::new(&entry.info.task_dir)));
            }
        }

        let mut claimed = Vec::new();
        for dir in candidates {
            let norm = normalize_dir_path(&dir);
            if protected.contains(&norm) || cleaning.contains(&norm) || removing.contains(&norm) {
                continue;
            }
            cleaning.insert(norm.clone());
            claimed.push((dir, norm));
        }

        CacheCleanupGuard {
            state: self,
            claimed,
        }
    }

    pub fn finish_cache_cleanup(&self, norms: &[PathBuf]) {
        if norms.is_empty() {
            return;
        }
        let mut cleaning = self.cleaning_dirs.lock().unwrap();
        for norm in norms {
            cleaning.remove(norm);
        }
    }

    pub fn settings_snapshot(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }

    pub fn task(&self, task_id: &str) -> Option<TaskDto> {
        self.tasks
            .lock()
            .unwrap()
            .get(task_id)
            .map(|t| t.info.clone())
    }

    pub fn tasks_snapshot(&self) -> Vec<TaskDto> {
        let mut out: Vec<TaskDto> = self
            .tasks
            .lock()
            .unwrap()
            .values()
            .map(|t| t.info.clone())
            .collect();
        out.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        out
    }

    fn bump_state_seq(entry: &mut TaskEntry) {
        entry.info.state_seq = entry.info.state_seq.saturating_add(1).max(1);
    }

    fn is_resumable_dir_valid(dir: &Path) -> bool {
        dir.is_dir()
            && !dir.join(crate::runner::CANCELLED_MARKER).is_file()
            && !dir.join(crate::runner::COMPLETED_MARKER).is_file()
            && dir.join(ocr_core::MANIFEST_FILE).is_file()
    }

    pub fn insert_task(&self, mut info: TaskDto, cancel: Arc<AtomicBool>) {
        info.state_seq = info.state_seq.max(1);
        let run_id = self.next_run_id();
        self.tasks.lock().unwrap().insert(
            info.task_id.clone(),
            TaskEntry {
                info,
                cancel,
                run_id,
                intent: CancelIntent::None,
                finalizing: false,
                removing: false,
            },
        );
    }

    /// 原子校验 `cleaning_dirs` / `removing_dirs`（及可续跑磁盘标记）并插入新任务；
    /// 若目录正在清理缓存/移除或可续跑断点已失效则拒绝。
    pub fn try_insert_task(
        &self,
        mut info: TaskDto,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), IpcError> {
        let dir = Path::new(&info.task_dir);
        let norm = normalize_dir_path(dir);
        let mut tasks = self.tasks.lock().unwrap();
        let cleaning = self.cleaning_dirs.lock().unwrap();
        let removing = self.removing_dirs.lock().unwrap();
        if cleaning.contains(&norm) {
            return Err(IpcError::new("config", "任务目录正在清理缓存，请稍后再试"));
        }
        if removing.contains(&norm) {
            return Err(IpcError::new("config", "任务目录正在移除，请稍后再试"));
        }
        if info.resumable && !Self::is_resumable_dir_valid(dir) {
            return Err(IpcError::new(
                "config",
                "任务断点目录不存在或已取消/完成，无法恢复",
            ));
        }
        if tasks
            .get(&info.task_id)
            .is_some_and(|e| e.removing || e.info.status == TaskStatus::Cancelled)
        {
            return Err(IpcError::new("config", "任务正在移除或已取消，无法入队"));
        }
        info.state_seq = info.state_seq.max(1);
        let run_id = self.next_run_id();
        tasks.insert(
            info.task_id.clone(),
            TaskEntry {
                info,
                cancel,
                run_id,
                intent: CancelIntent::None,
                finalizing: false,
                removing: false,
            },
        );
        Ok(())
    }

    /// 锁内原子复核磁盘恢复扫描候选：确认目录不在 `removing_dirs` / `cleaning_dirs` 且
    /// `.cancelled`/`.completed`/目录仍有效后提交入表；返回 `true` 表示该候选仍有效。
    pub fn reconcile_resumable_task(&self, mut info: TaskDto) -> bool {
        let dir = Path::new(&info.task_dir);
        let norm = normalize_dir_path(dir);
        let mut tasks = self.tasks.lock().unwrap();
        let cleaning = self.cleaning_dirs.lock().unwrap();
        let removing = self.removing_dirs.lock().unwrap();
        if cleaning.contains(&norm) || removing.contains(&norm) {
            return false;
        }
        if !Self::is_resumable_dir_valid(dir) {
            return false;
        }
        if let Some(existing) = tasks.get(&info.task_id) {
            return !existing.removing && existing.info.status != TaskStatus::Cancelled;
        }
        info.state_seq = info.state_seq.max(1);
        let run_id = self.next_run_id();
        tasks.insert(
            info.task_id.clone(),
            TaskEntry {
                info,
                cancel: Arc::new(AtomicBool::new(false)),
                run_id,
                intent: CancelIntent::None,
                finalizing: false,
                removing: false,
            },
        );
        true
    }

    /// 原子校验运行态、`active` 槽位、`cancelling` 意图与 `cleaning_dirs`/`removing_dirs` 后，
    /// 把任务重新置为 `Waiting` 并分配新 `run_id`。
    ///
    /// `Cancelled` 任务不可恢复；后台执行者尚未释放 `active` 或仍在停止中时拒绝恢复，
    /// 消除暂停后立刻恢复导致同一任务被双跑认领的竞态。
    pub fn try_resume_task(&self, task_id: &str) -> Result<TaskDto, IpcError> {
        let active = self.active.lock().unwrap();
        let mut tasks = self.tasks.lock().unwrap();
        let cleaning = self.cleaning_dirs.lock().unwrap();
        let removing = self.removing_dirs.lock().unwrap();
        let entry = tasks
            .get_mut(task_id)
            .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
        if entry.removing {
            return Err(IpcError::new("config", "任务正在移除，无法恢复"));
        }
        if entry.finalizing {
            return Err(IpcError::new("config", "任务正在完成收尾，无法恢复"));
        }
        if entry.info.status == TaskStatus::Cancelled {
            return Err(IpcError::new("config", "任务已取消，无法恢复"));
        }
        let active_here = active.as_ref().is_some_and(|(id, _)| id == task_id);
        if active_here || entry.info.cancelling {
            return Err(IpcError::new(
                "config",
                "任务正在停止中，等待后台执行者退出后再恢复",
            ));
        }
        if entry.info.status.is_running() {
            return Err(IpcError::new("config", "任务仍在运行"));
        }
        let norm = normalize_dir_path(Path::new(&entry.info.task_dir));
        if cleaning.contains(&norm) {
            return Err(IpcError::new("config", "任务目录正在清理缓存，请稍后再试"));
        }
        if removing.contains(&norm) {
            return Err(IpcError::new("config", "任务目录正在移除，请稍后再试"));
        }
        // 进入 Waiting 前校验旧式 ROI、区域槽位与可选锚点；校验失败保持原状态。
        entry.info.validate_regions()?;
        entry.info.status = TaskStatus::Waiting;
        entry.info.cancelling = false;
        entry.info.error = None;
        entry.info.resumable = false;
        entry.intent = CancelIntent::None;
        entry.cancel = Arc::new(AtomicBool::new(false));
        entry.run_id = self.next_run_id();
        Self::bump_state_seq(entry);
        Ok(entry.info.clone())
    }

    pub fn run_id(&self, task_id: &str) -> Option<u64> {
        self.tasks.lock().unwrap().get(task_id).map(|t| t.run_id)
    }

    /// 仅当 `run_id` 仍为当前执行器时允许更新任务。
    pub fn update_task_if<F: FnOnce(&mut TaskDto)>(
        &self,
        task_id: &str,
        run_id: u64,
        f: F,
    ) -> bool {
        let mut tasks = self.tasks.lock().unwrap();
        match tasks.get_mut(task_id) {
            Some(entry) if entry.run_id == run_id => {
                let prev_status = entry.info.status;
                let prev_cancelling = entry.info.cancelling;
                f(&mut entry.info);
                if entry.info.status != prev_status || entry.info.cancelling != prev_cancelling {
                    Self::bump_state_seq(entry);
                }
                true
            }
            _ => false,
        }
    }

    pub fn cancel_flag(&self, task_id: &str) -> Option<Arc<AtomicBool>> {
        self.tasks
            .lock()
            .unwrap()
            .get(task_id)
            .map(|t| t.cancel.clone())
    }

    pub fn request_cancel(&self, task_id: &str) -> bool {
        match self.cancel_flag(task_id) {
            Some(flag) => {
                flag.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    /// 请求暂停任务。
    ///
    /// - 终态（`Done` / `Partial` / `Error` / `Cancelled` / `finalizing`）：先于 `active` 判定直接拒绝；
    /// - 已是 `Paused`：幂等成功；
    /// - 运行中（或仍被 `active` 持有）：置取消信号、`Pause` 意图与 `cancelling = true`，
    ///   保留当前状态直到后台执行者退出后落为 `Paused`；
    /// - `Waiting`：直接置为 `Paused` 且 `cancelling = false`，不产生待收尾意图。
    pub fn request_pause(&self, task_id: &str) -> IpcResult<TaskDto> {
        let active = self.active.lock().unwrap();
        let mut tasks = self.tasks.lock().unwrap();
        let entry = tasks
            .get_mut(task_id)
            .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
        if entry.finalizing {
            return Err(IpcError::new("config", "任务正在完成收尾，无法暂停"));
        }
        if entry.removing {
            return Err(IpcError::new("config", "任务正在移除，无法暂停"));
        }
        if entry.info.status == TaskStatus::Cancelled || entry.intent == CancelIntent::Cancel {
            return Err(IpcError::new("config", "任务已取消，无法暂停"));
        }
        match entry.info.status {
            TaskStatus::Done | TaskStatus::Partial | TaskStatus::Error => {
                return Err(IpcError::new(
                    "config",
                    format!("任务当前状态（{:?}）不可暂停", entry.info.status),
                ));
            }
            TaskStatus::Paused => return Ok(entry.info.clone()),
            _ => {}
        }
        let active_here = active.as_ref().is_some_and(|(id, _)| id == task_id);
        if active_here || entry.info.status.is_running() {
            entry.cancel.store(true, Ordering::SeqCst);
            entry.intent = CancelIntent::Pause;
            entry.info.cancelling = true;
            Self::bump_state_seq(entry);
            self.set_auto_advance(false);
            return Ok(entry.info.clone());
        }
        entry.info.status = TaskStatus::Paused;
        entry.info.cancelling = false;
        entry.intent = CancelIntent::None;
        Self::bump_state_seq(entry);
        self.set_auto_advance(false);
        Ok(entry.info.clone())
    }

    /// 请求取消并进入取消终态。
    ///
    /// - 终态（`Done` / `Partial` / `Error` / `finalizing`）：先于 `active` 判定直接拒绝；
    /// - 已是 `Cancelled`：若磁盘 `.cancelled` 标记未落盘或曾写失败，尝试补写并清除错误；否则幂等成功；
    /// - `Waiting` / `Paused`：若任务目录存在，先持久化 `.cancelled`，成功后再提交 `Cancelled`；
    /// - 运行中（或仍被 `active` 持有）：置取消信号、`Cancel` 意图与 `cancelling = true`，
    ///   保留当前状态直到执行者收尾落为 `Cancelled`。
    pub fn request_cancel_terminal(&self, task_id: &str) -> IpcResult<TaskDto> {
        let active = self.active.lock().unwrap();
        let mut tasks = self.tasks.lock().unwrap();
        let entry = tasks
            .get_mut(task_id)
            .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
        if entry.finalizing {
            return Err(IpcError::new("config", "任务正在完成收尾，无法取消"));
        }
        if entry.removing {
            return Err(IpcError::new("config", "任务正在移除，无法取消"));
        }
        if entry.info.status == TaskStatus::Cancelled {
            let task_dir = Path::new(&entry.info.task_dir);
            let dir_exists = match crate::runner::probe_cancelled_dir(task_dir) {
                Ok(exists) => exists,
                Err(err) => {
                    let ipc =
                        IpcError::new("io", format!("探测任务目录失败，请检查权限后重试：{err}"));
                    entry.info.error = Some(ipc.clone());
                    entry.info.cancelling = false;
                    Self::bump_state_seq(entry);
                    return Err(ipc);
                }
            };
            let needs_marker_retry = if dir_exists {
                entry.info.error.is_some()
                    || match std::fs::metadata(task_dir.join(crate::runner::CANCELLED_MARKER)) {
                        Ok(meta) => !meta.is_file(),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                        Err(_) => true,
                    }
            } else {
                false
            };
            if needs_marker_retry {
                if let Err(err) = crate::runner::write_cancelled_marker(task_dir) {
                    let ipc =
                        IpcError::new("io", format!("写入取消标记失败，请检查权限后重试：{err}"));
                    entry.info.error = Some(ipc.clone());
                    entry.info.cancelling = false;
                    Self::bump_state_seq(entry);
                    return Err(ipc);
                }
                entry.info.error = None;
                entry.info.cancelling = false;
                Self::bump_state_seq(entry);
                return Ok(entry.info.clone());
            }
            entry.info.cancelling = false;
            return Ok(entry.info.clone());
        }
        if matches!(
            entry.info.status,
            TaskStatus::Done | TaskStatus::Partial | TaskStatus::Error
        ) {
            return Err(IpcError::new(
                "config",
                format!("任务已结束（{:?}），无法取消", entry.info.status),
            ));
        }
        let active_here = active.as_ref().is_some_and(|(id, _)| id == task_id);
        if active_here || entry.info.status.is_running() {
            entry.cancel.store(true, Ordering::SeqCst);
            entry.intent = CancelIntent::Cancel;
            entry.info.cancelling = true;
            Self::bump_state_seq(entry);
            return Ok(entry.info.clone());
        }
        // Waiting / Paused：若磁盘目录已存在，必须先持久化 .cancelled 成功再提交 Cancelled。
        if let Err(err) = crate::runner::write_cancelled_marker(Path::new(&entry.info.task_dir)) {
            return Err(IpcError::new(
                "io",
                format!("写入取消标记失败，无法完成取消：{err}"),
            ));
        }
        entry.cancel.store(true, Ordering::SeqCst);
        entry.intent = CancelIntent::Cancel;
        entry.info.status = TaskStatus::Cancelled;
        entry.info.cancelling = false;
        entry.info.error = None;
        entry.info.resumable = false;
        Self::bump_state_seq(entry);
        Ok(entry.info.clone())
    }

    /// 原子建立完成终结提交点：仅当当前 run 且无任何取消/暂停/移除意图时成功。
    /// 成功后 `finalizing = true`，随后取消/暂停都必须被拒绝；副作用完成后再落终态。
    pub fn try_begin_completion_if(&self, task_id: &str, run_id: u64) -> bool {
        let mut tasks = self.tasks.lock().unwrap();
        let Some(entry) = tasks.get_mut(task_id) else {
            return false;
        };
        if entry.run_id != run_id || entry.finalizing {
            return false;
        }
        if entry.removing
            || entry.intent != CancelIntent::None
            || entry.info.cancelling
            || entry.cancel.load(Ordering::SeqCst)
            || entry.info.status == TaskStatus::Cancelled
        {
            return false;
        }
        entry.finalizing = true;
        true
    }

    /// 统一中断/异常收尾裁决：同一 `tasks` 锁内按当前意图落态并清理收尾标记。
    pub fn finish_interrupted_if(&self, task_id: &str, run_id: u64) -> Option<InterruptedFinish> {
        let mut tasks = self.tasks.lock().unwrap();
        let entry = match tasks.get_mut(task_id) {
            Some(entry) if entry.run_id == run_id => entry,
            _ => return None,
        };
        let intent = std::mem::replace(&mut entry.intent, CancelIntent::None);
        let cancel_flag = entry.cancel.load(Ordering::SeqCst);
        match intent {
            CancelIntent::Cancel | CancelIntent::Remove => {
                entry.intent = CancelIntent::Cancel;
                entry.info.status = TaskStatus::Cancelled;
                entry.info.cancelling = false;
                entry.finalizing = false;
                entry.info.error = None;
                entry.info.resumable = false;
                Self::mark_cancelled_dir(&mut entry.info);
                Self::bump_state_seq(entry);
                Some(InterruptedFinish::Cancelled)
            }
            CancelIntent::Pause => {
                entry.info.status = TaskStatus::Paused;
                entry.info.cancelling = false;
                entry.finalizing = false;
                entry.info.error = None;
                entry.info.resumable = true;
                Self::bump_state_seq(entry);
                Some(InterruptedFinish::Paused)
            }
            CancelIntent::None if cancel_flag => {
                entry.info.status = TaskStatus::Cancelled;
                entry.info.cancelling = false;
                entry.finalizing = false;
                entry.info.error = None;
                entry.info.resumable = false;
                Self::mark_cancelled_dir(&mut entry.info);
                Self::bump_state_seq(entry);
                Some(InterruptedFinish::Cancelled)
            }
            CancelIntent::None => None,
        }
    }

    /// 读取并清空当前待后台执行者响应的控制意图。
    pub fn take_cancel_intent(&self, task_id: &str) -> CancelIntent {
        let mut tasks = self.tasks.lock().unwrap();
        match tasks.get_mut(task_id) {
            Some(entry) => std::mem::replace(&mut entry.intent, CancelIntent::None),
            None => CancelIntent::None,
        }
    }

    pub fn update_task<F: FnOnce(&mut TaskDto)>(&self, task_id: &str, f: F) {
        if let Some(entry) = self.tasks.lock().unwrap().get_mut(task_id) {
            let prev_status = entry.info.status;
            let prev_cancelling = entry.info.cancelling;
            f(&mut entry.info);
            if entry.info.status != prev_status || entry.info.cancelling != prev_cancelling {
                Self::bump_state_seq(entry);
            }
        }
    }

    pub fn update_progress(&self, task_id: &str, progress: TaskProgress) {
        self.update_task(task_id, |t| {
            t.progress = progress;
            if t.status == TaskStatus::Waiting {
                t.status = TaskStatus::Probing;
            }
        });
    }

    pub fn update_progress_if(&self, task_id: &str, run_id: u64, progress: TaskProgress) -> bool {
        let mut tasks = self.tasks.lock().unwrap();
        match tasks.get_mut(task_id) {
            Some(entry) if entry.run_id == run_id => {
                let prev_status = entry.info.status;
                if entry.info.status == TaskStatus::Waiting {
                    entry.info.status = TaskStatus::Probing;
                }
                entry.info.progress = progress;
                if entry.info.status != prev_status {
                    Self::bump_state_seq(entry);
                }
                true
            }
            _ => false,
        }
    }

    pub fn set_status(&self, task_id: &str, status: TaskStatus) {
        self.update_task(task_id, |t| t.status = status);
    }

    pub fn set_status_if(&self, task_id: &str, run_id: u64, status: TaskStatus) -> bool {
        let mut tasks = self.tasks.lock().unwrap();
        match tasks.get_mut(task_id) {
            Some(entry) if entry.run_id == run_id => {
                if entry.info.status != status {
                    entry.info.status = status;
                    Self::bump_state_seq(entry);
                }
                true
            }
            _ => false,
        }
    }

    pub fn finish_with_report(&self, task_id: &str, report: PipelineReportDto) {
        let mut tasks = self.tasks.lock().unwrap();
        if let Some(entry) = tasks.get_mut(task_id) {
            Self::apply_report_entry(entry, report);
        }
    }

    pub fn finish_with_report_if(
        &self,
        task_id: &str,
        run_id: u64,
        report: PipelineReportDto,
    ) -> bool {
        let mut tasks = self.tasks.lock().unwrap();
        match tasks.get_mut(task_id) {
            Some(entry) if entry.run_id == run_id => {
                Self::apply_report_entry(entry, report);
                true
            }
            _ => false,
        }
    }

    /// 迟到的完成报告必须优先遵循 `TaskEntry.intent`：`Cancel` / `Remove` 强制落为
    /// `Cancelled`，`Pause` 强制落为 `Paused`，均不得被 `Done` / `Partial` 覆盖。
    fn apply_report_entry(entry: &mut TaskEntry, report: PipelineReportDto) {
        let forced_status = match entry.intent {
            CancelIntent::Cancel | CancelIntent::Remove => Some(TaskStatus::Cancelled),
            CancelIntent::Pause => Some(TaskStatus::Paused),
            CancelIntent::None => None,
        };
        Self::apply_report(&mut entry.info, report);
        entry.info.cancelling = false;
        entry.finalizing = false;
        if let Some(status) = forced_status {
            entry.info.status = status;
            entry.info.error = None;
            entry.info.resumable = status == TaskStatus::Paused;
            if status == TaskStatus::Cancelled {
                Self::mark_cancelled_dir(&mut entry.info);
            }
        }
        Self::bump_state_seq(entry);
    }

    fn apply_report(t: &mut TaskDto, report: PipelineReportDto) {
        t.status = if report.cancelled {
            TaskStatus::Paused
        } else if report.batch_errors > 0 {
            TaskStatus::Partial
        } else {
            TaskStatus::Done
        };
        t.progress = TaskProgress {
            frames_extracted: report.frames_extracted,
            frames_kept: report.frames_kept,
            batches_done: report.batches_done(),
            batches_total: report.batches_total,
            tokens: report.total_tokens,
            prompt_tokens: report.prompt_tokens,
            completion_tokens: report.completion_tokens,
            resumed_from: t.progress.resumed_from,
            failed_batches: report.batch_errors,
            failed_batch_indices: report.failed_batch_indices.clone(),
            model: t.progress.model.clone(),
            decoder: t.progress.decoder.clone(),
        };
        t.srt_path = report.output.clone();
        t.subtitle_count = Some(report.segments_exported);
        t.failed_rows = Some(report.failed_rows);
        t.batch_errors = Some(report.batch_errors);
        t.resumable = report.cancelled || report.batch_errors > 0;
        t.error = None;
        t.task_dir = report.task_dir.clone();
    }

    /// 强制把当前执行者对应任务收尾为 `Cancelled`（按 `run_id` 防止旧执行器误写）。
    pub fn finish_cancelled_if(&self, task_id: &str, run_id: u64) -> bool {
        let mut tasks = self.tasks.lock().unwrap();
        match tasks.get_mut(task_id) {
            Some(entry) if entry.run_id == run_id => {
                entry.intent = CancelIntent::Cancel;
                entry.info.status = TaskStatus::Cancelled;
                entry.info.cancelling = false;
                entry.finalizing = false;
                entry.info.error = None;
                entry.info.resumable = false;
                Self::mark_cancelled_dir(&mut entry.info);
                Self::bump_state_seq(entry);
                true
            }
            _ => false,
        }
    }

    /// 仅在任务目录真实存在时写入 `.cancelled` 标记；写入失败时把错误写入 `TaskDto.error`，
    /// 供日志上报与再次调用 `cancel_task` 补写重试。
    fn mark_cancelled_dir(info: &mut TaskDto) {
        if let Err(err) = crate::runner::write_cancelled_marker(Path::new(&info.task_dir)) {
            info.error = Some(IpcError::new(
                "io",
                format!("任务已取消，但写入取消标记失败（可再次取消补写）：{err}"),
            ));
        }
    }

    pub fn finish_with_error(&self, task_id: &str, error: IpcError) {
        let mut tasks = self.tasks.lock().unwrap();
        if let Some(entry) = tasks.get_mut(task_id) {
            Self::apply_error_entry(entry, error);
        }
    }

    pub fn finish_with_error_if(&self, task_id: &str, run_id: u64, error: IpcError) -> bool {
        let mut tasks = self.tasks.lock().unwrap();
        match tasks.get_mut(task_id) {
            Some(entry) if entry.run_id == run_id => {
                Self::apply_error_entry(entry, error);
                true
            }
            _ => false,
        }
    }

    /// 迟到的失败事件同样不得覆盖 `Pause` / `Cancel` 意图。
    fn apply_error_entry(entry: &mut TaskEntry, error: IpcError) {
        entry.info.cancelling = false;
        entry.finalizing = false;
        match entry.intent {
            CancelIntent::Cancel | CancelIntent::Remove => {
                entry.info.status = TaskStatus::Cancelled;
                entry.info.error = None;
                entry.info.resumable = false;
                Self::mark_cancelled_dir(&mut entry.info);
            }
            CancelIntent::Pause => {
                entry.info.status = TaskStatus::Paused;
                entry.info.error = None;
                entry.info.resumable = true;
            }
            CancelIntent::None => {
                if entry.info.status == TaskStatus::Cancelled {
                    entry.info.error = None;
                    entry.info.resumable = false;
                    Self::mark_cancelled_dir(&mut entry.info);
                    Self::bump_state_seq(entry);
                    return;
                }
                Self::apply_error(&mut entry.info, error);
            }
        }
        Self::bump_state_seq(entry);
    }

    fn apply_error(t: &mut TaskDto, error: IpcError) {
        t.status = TaskStatus::Error;
        t.error = Some(error);
        t.resumable = true;
    }

    /// 原子登记任务移除：同一 `active` + `tasks` + `removing_dirs` 锁边界内置 `removing = true`、
    /// `Remove` 意图并登记规范化 `task_dir`；若任务正在运行则同时置取消信号并返回当前活跃 `run_id`。
    pub fn begin_remove_task(&self, task_id: &str) -> IpcResult<RemoveTaskTicket> {
        let active = self.active.lock().unwrap();
        let mut tasks = self.tasks.lock().unwrap();
        let mut removing = self.removing_dirs.lock().unwrap();
        let entry = tasks
            .get_mut(task_id)
            .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
        if entry.finalizing {
            return Err(IpcError::new("config", "任务正在完成收尾，无法移除"));
        }
        if entry.removing {
            return Err(IpcError::new("config", "任务正在移除中，请勿重复操作"));
        }
        entry.removing = true;
        entry.intent = CancelIntent::Remove;
        let norm_dir = normalize_dir_path(Path::new(&entry.info.task_dir));
        removing.insert(norm_dir);
        let active_run_id = active
            .as_ref()
            .filter(|(id, _)| id == task_id)
            .map(|(_, run_id)| *run_id);
        if active_run_id.is_some() || entry.info.status.is_running() {
            entry.cancel.store(true, Ordering::SeqCst);
            entry.info.cancelling = true;
        }
        Self::bump_state_seq(entry);
        Ok(RemoveTaskTicket {
            task: entry.info.clone(),
            active_run_id,
        })
    }

    /// 移除等待超时或前置校验失败：撤销 `removing` 保护并移出 `removing_dirs`，保留已发出的取消信号，允许后续重试。
    pub fn abort_remove_task(&self, task_id: &str) {
        let mut tasks = self.tasks.lock().unwrap();
        let mut removing = self.removing_dirs.lock().unwrap();
        if let Some(entry) = tasks.get_mut(task_id) {
            entry.removing = false;
            Self::bump_state_seq(entry);
            let norm_dir = normalize_dir_path(Path::new(&entry.info.task_dir));
            removing.remove(&norm_dir);
        }
    }

    /// 等待活跃执行者退出后，再次原子核验无活跃 `run_id` 并移除任务记录；
    /// 保持 `removing_dirs` 占位直到外层异步 `remove_dir_all` 结束并由 `RemoveDirGuard` 释放。
    pub fn finalize_remove_task(&self, task_id: &str) -> IpcResult<TaskDto> {
        let active = self.active.lock().unwrap();
        if active.as_ref().is_some_and(|(id, _)| id == task_id) {
            return Err(IpcError::new("config", "任务仍在运行，无法移除"));
        }
        let mut tasks = self.tasks.lock().unwrap();
        let entry = tasks
            .get(task_id)
            .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
        if !entry.removing {
            return Err(IpcError::new("config", "任务未登记移除"));
        }
        let removed = tasks.remove(task_id).expect("task existence checked above");
        removed.cancel.store(true, Ordering::SeqCst);
        Ok(removed.info)
    }

    pub fn remove_task(&self, task_id: &str) -> Option<TaskDto> {
        if let Some(flag) = self.cancel_flag(task_id) {
            flag.store(true, Ordering::SeqCst);
        }
        self.tasks.lock().unwrap().remove(task_id).map(|t| t.info)
    }

    pub fn push_log(&self, entry: LogPayload) {
        self.logs.lock().unwrap().push(entry);
    }

    /// 将 tracing 重要事件（WARN/ERROR）写入内存缓冲；只拿 `logs` 锁，绝不触碰设置锁。
    pub fn push_persisted_log(&self, record: &PersistedLogRecord) {
        let entry = LogPayload {
            id: record.id,
            ts: record.ts_ms,
            level: record.level.to_ascii_lowercase(),
            task_id: record.task_id.clone(),
            stage: None,
            text: record.message.clone(),
            source: record.source.clone(),
        };
        self.logs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(entry);
    }

    pub fn logs_snapshot(
        &self,
        limit: Option<usize>,
        level: Option<&str>,
        task_id: Option<&str>,
    ) -> Vec<LogPayload> {
        self.logs.lock().unwrap().snapshot(limit, level, task_id)
    }

    pub fn clear_logs(&self) {
        self.logs.lock().unwrap().clear();
    }
}

/// 目录删除 RAII 守卫：持有 `Arc<AppState>` 以便移入阻塞删除线程，保持 `removing_dirs` 占位直到 `remove_dir_all` 彻底完成或回滚。
pub struct RemoveDirGuard {
    state: Arc<AppState>,
    norm_dir: PathBuf,
}

impl Drop for RemoveDirGuard {
    fn drop(&mut self) {
        self.state.release_removing_dir(&self.norm_dir);
    }
}

/// 缓存清理 RAII 守卫：持有已登记的待清理目录，离开作用域时无论成功/失败/panic 均移出 `cleaning_dirs`。
pub struct CacheCleanupGuard<'a> {
    state: &'a AppState,
    claimed: Vec<(PathBuf, PathBuf)>,
}

impl CacheCleanupGuard<'_> {
    pub fn dirs(&self) -> impl Iterator<Item = &Path> {
        self.claimed.iter().map(|(raw, _)| raw.as_path())
    }
}

impl Drop for CacheCleanupGuard<'_> {
    fn drop(&mut self) {
        let norms: Vec<PathBuf> = self.claimed.iter().map(|(_, norm)| norm.clone()).collect();
        self.state.finish_cache_cleanup(&norms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{ExportSettings, RunSettings};

    fn payload(i: usize, level: &str, task: Option<&str>) -> LogPayload {
        LogPayload {
            id: i as u64,
            ts: i as u64,
            level: level.into(),
            task_id: task.map(str::to_string),
            stage: None,
            text: format!("line {i}"),
            source: "app".into(),
        }
    }

    fn state() -> AppState {
        AppState::new(
            Settings::default(),
            PathBuf::from("/tmp/settings.json"),
            PathBuf::from("/tmp/tasks"),
            PathBuf::from("/tmp/ocr-exe"),
        )
    }

    fn task(id: &str) -> TaskDto {
        TaskDto {
            task_id: id.into(),
            path: "/v/a.mp4".into(),
            name: "a".into(),
            status: TaskStatus::Waiting,
            task_dir: format!("/tmp/tasks/{id}"),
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

    #[test]
    fn log_buffer_is_ring_and_filterable() {
        let mut buf = LogBuffer::new(3);
        for i in 0..5 {
            buf.push(payload(i, if i % 2 == 0 { "info" } else { "warn" }, None));
        }
        assert_eq!(buf.len(), 3);
        assert_eq!(buf.snapshot(None, None, None)[0].ts, 2);

        buf.push(payload(9, "info", Some("t1")));
        let t1 = buf.snapshot(None, None, Some("t1"));
        assert_eq!(t1.len(), 1);
        assert_eq!(t1[0].ts, 9);
        let warns = buf.snapshot(None, Some("warn"), None);
        assert!(warns.iter().all(|e| e.level == "warn"));
        assert_eq!(buf.snapshot(Some(2), None, None).last().unwrap().ts, 9);
        assert!(buf.to_text().contains("line 9"));
    }

    #[test]
    fn progress_keeps_resume_count_and_does_not_override_pause() {
        let st = state();
        for id in ["waiting", "paused"] {
            st.insert_task(task(id), Arc::new(AtomicBool::new(false)));
        }
        st.set_status("paused", TaskStatus::Paused);
        let progress = TaskProgress {
            batches_done: 12,
            batches_total: 30,
            ..Default::default()
        };
        // 等待任务被认领后允许提升为运行态。
        st.update_progress("waiting", progress.clone());
        assert_eq!(st.task("waiting").unwrap().status, TaskStatus::Probing);
        // 已暂停任务的在途进度不能把状态改回运行态。
        st.update_progress("paused", progress);
        let t = st.task("paused").unwrap();
        assert_eq!(t.status, TaskStatus::Paused);
        assert_eq!(t.progress.batches_done, 12);
    }

    #[test]
    fn cancel_sets_atomic_flag() {
        let st = state();
        let flag = Arc::new(AtomicBool::new(false));
        st.insert_task(task("t1"), flag.clone());
        assert!(st.request_cancel("t1"));
        assert!(flag.load(Ordering::SeqCst));
        assert!(!st.request_cancel("nope"));
    }

    #[test]
    fn cancel_waiting_and_paused_transitions_immediately_and_is_idempotent() {
        let st = state();
        st.insert_task(task("waiting"), Arc::new(AtomicBool::new(false)));
        let cancelled = st
            .request_cancel_terminal("waiting")
            .expect("取消等待任务应成功");
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        assert!(!cancelled.cancelling);
        assert!(cancelled.error.is_none());
        assert!(!cancelled.resumable);
        assert_eq!(st.take_cancel_intent("waiting"), CancelIntent::Cancel);

        // 已取消任务重复取消必须幂等成功。
        let again = st
            .request_cancel_terminal("waiting")
            .expect("重复取消应幂等成功");
        assert_eq!(again.status, TaskStatus::Cancelled);
        assert!(!again.cancelling);
        assert_eq!(st.take_cancel_intent("waiting"), CancelIntent::None);

        st.insert_task(task("paused"), Arc::new(AtomicBool::new(false)));
        st.set_status("paused", TaskStatus::Paused);
        let cancelled = st
            .request_cancel_terminal("paused")
            .expect("取消暂停任务应成功");
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        assert!(!cancelled.cancelling);
        assert!(cancelled.error.is_none());
        assert!(!cancelled.resumable);
        assert_eq!(st.task("paused").unwrap().status, TaskStatus::Cancelled);

        assert!(st.request_cancel_terminal("missing").is_err());
    }

    #[test]
    fn finished_or_failed_tasks_reject_cancel() {
        let st = state();
        for (id, status) in [
            ("done", TaskStatus::Done),
            ("partial", TaskStatus::Partial),
            ("error", TaskStatus::Error),
        ] {
            st.insert_task(task(id), Arc::new(AtomicBool::new(false)));
            st.set_status(id, status);
            let err = st
                .request_cancel_terminal(id)
                .expect_err("已结束任务不可取消");
            assert_eq!(err.code, "config");
            assert!(err.message.contains("无法取消"), "{err}");
            assert_eq!(st.task(id).unwrap().status, status);
        }
    }

    #[test]
    fn cancel_running_defers_until_executor_finishes_and_blocks_resume_and_claim() {
        let st = state();
        st.insert_task(task("t1"), Arc::new(AtomicBool::new(false)));
        let (_, run_id) = st.claim_next_waiting().expect("应认领任务");
        assert!(st.is_task_active("t1"));

        let snapshot = st
            .request_cancel_terminal("t1")
            .expect("取消运行任务应进入停止中");
        assert!(snapshot.status.is_running());
        assert!(snapshot.cancelling);
        assert!(st.cancel_flag("t1").unwrap().load(Ordering::SeqCst));

        // 执行者未释放 active 前：禁止恢复与重新认领（即使状态被改成 Waiting 也不得认领）。
        let err = st.try_resume_task("t1").unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("停止"), "{err}");
        assert!(st.claim_next_waiting().is_none());
        st.update_task("t1", |t| t.status = TaskStatus::Waiting);
        assert!(st.claim_next_waiting().is_none());

        // 迟到完成不得覆盖 Cancel 意图。
        st.update_task("t1", |t| t.status = TaskStatus::Recognizing);
        assert!(st.finish_with_report_if("t1", run_id, report(0, 1, 3)));
        let info = st.task("t1").unwrap();
        assert_eq!(info.status, TaskStatus::Cancelled);
        assert!(!info.cancelling);
        assert!(info.error.is_none());
        assert!(!info.resumable);
        assert_eq!(st.take_cancel_intent("t1"), CancelIntent::Cancel);
        // 即使 active 槽位尚未释放，Cancelled 也绝不可恢复。
        assert!(st.is_task_active("t1"));
        assert!(st.try_resume_task("t1").is_err());
        assert!(st.clear_active_if("t1", run_id));
        assert!(!st.is_task_active("t1"));
        assert!(st.try_resume_task("t1").is_err());
    }

    #[test]
    fn cancel_running_late_failure_is_forced_to_cancelled() {
        let st = state();
        st.insert_task(task("t1"), Arc::new(AtomicBool::new(false)));
        let (_, run_id) = st.claim_next_waiting().expect("应认领任务");
        st.request_cancel_terminal("t1").expect("取消运行任务");
        assert!(st.finish_with_error_if("t1", run_id, IpcError::new("api", "迟到的失败")));
        let info = st.task("t1").unwrap();
        assert_eq!(info.status, TaskStatus::Cancelled);
        assert!(!info.cancelling);
        assert!(info.error.is_none());
        assert!(!info.resumable);
        assert_eq!(st.take_cancel_intent("t1"), CancelIntent::Cancel);
        assert!(st.clear_active_if("t1", run_id));
    }

    #[test]
    fn finish_cancelled_if_only_updates_matching_run() {
        let st = state();
        st.insert_task(task("t1"), Arc::new(AtomicBool::new(false)));
        let (_, run_id) = st.claim_next_waiting().expect("应认领任务");
        assert!(!st.finish_cancelled_if("t1", run_id + 100));
        assert!(st.finish_cancelled_if("t1", run_id));
        let info = st.task("t1").unwrap();
        assert_eq!(info.status, TaskStatus::Cancelled);
        assert!(!info.cancelling);
        assert!(info.error.is_none());
        assert!(!info.resumable);
        assert!(st.clear_active_if("t1", run_id));
    }

    #[test]
    fn pause_waiting_immediately_and_running_defers_until_executor_finishes() {
        let st = state();
        st.insert_task(task("waiting"), Arc::new(AtomicBool::new(false)));
        let paused = st.request_pause("waiting").expect("暂停等待任务应成功");
        assert_eq!(paused.status, TaskStatus::Paused);
        assert!(!paused.cancelling);
        assert!(!st.auto_advance());
        assert_eq!(st.take_cancel_intent("waiting"), CancelIntent::None);

        st.set_auto_advance(true);
        st.insert_task(task("running"), Arc::new(AtomicBool::new(false)));
        let (_, run_id) = st.claim_next_waiting().expect("应认领 running");
        let snapshot = st.request_pause("running").expect("暂停运行任务应成功");
        assert!(snapshot.status.is_running());
        assert!(snapshot.cancelling);
        assert!(st.cancel_flag("running").unwrap().load(Ordering::SeqCst));
        assert!(!st.auto_advance());
        assert!(st.is_task_active("running"));

        // 执行者未释放 active 前禁止恢复/重新认领。
        let err = st.try_resume_task("running").unwrap_err();
        assert!(err.message.contains("停止"), "{err}");
        assert!(st.claim_next_waiting().is_none());

        // 迟到完成不得覆盖 Pause 意图，必须落为 Paused。
        assert!(st.finish_with_report_if("running", run_id, report(0, 1, 3)));
        let info = st.task("running").unwrap();
        assert_eq!(info.status, TaskStatus::Paused);
        assert!(!info.cancelling);
        assert!(info.error.is_none());
        assert!(info.resumable);
        assert_eq!(st.take_cancel_intent("running"), CancelIntent::Pause);
        assert!(st.clear_active_if("running", run_id));
    }

    #[test]
    fn pause_running_late_failure_is_forced_to_paused() {
        let st = state();
        st.insert_task(task("t1"), Arc::new(AtomicBool::new(false)));
        let (_, run_id) = st.claim_next_waiting().expect("应认领任务");
        st.request_pause("t1").expect("暂停运行任务应成功");
        assert!(st.finish_with_error_if("t1", run_id, IpcError::new("api", "迟到的失败")));
        let info = st.task("t1").unwrap();
        assert_eq!(info.status, TaskStatus::Paused);
        assert!(!info.cancelling);
        assert!(info.error.is_none());
        assert!(info.resumable);
        assert_eq!(st.take_cancel_intent("t1"), CancelIntent::Pause);
        assert!(st.clear_active_if("t1", run_id));
    }

    #[test]
    fn cancelled_status_and_cancelling_field_are_serde_compatible() {
        assert_eq!(
            serde_json::to_value(TaskStatus::Cancelled).unwrap(),
            serde_json::json!("cancelled")
        );
        let mut legacy = serde_json::to_value(task("legacy")).unwrap();
        legacy.as_object_mut().unwrap().remove("cancelling");
        let decoded: TaskDto = serde_json::from_value(legacy).unwrap();
        assert!(!decoded.cancelling);

        let mut current = task("cancelled");
        current.status = TaskStatus::Cancelled;
        current.cancelling = true;
        let value = serde_json::to_value(&current).unwrap();
        assert_eq!(value["status"], "cancelled");
        assert_eq!(value["cancelling"], true);
    }

    #[test]
    fn cancelling_or_pending_intent_task_is_not_claimable_or_resumable() {
        let st = state();
        st.insert_task(task("t1"), Arc::new(AtomicBool::new(false)));
        let (_, run_id) = st.claim_next_waiting().expect("应认领任务");
        st.request_pause("t1").expect("暂停运行任务应成功");
        // 模拟执行者尚未退出但状态被回写为 Waiting 的竞态窗口。
        st.update_task("t1", |t| t.status = TaskStatus::Waiting);
        assert!(st.claim_next_waiting().is_none());
        assert!(st.try_resume_task("t1").is_err());
        assert!(st.clear_active_if("t1", run_id));
        // active 已释放但 cancelling 仍为 true：认领与恢复都必须继续拒绝。
        assert!(!st.is_task_active("t1"));
        assert!(st.claim_next_waiting().is_none());
        let err = st.try_resume_task("t1").unwrap_err();
        assert!(err.message.contains("停止"), "{err}");

        let st2 = state();
        st2.insert_task(task("cancelled"), Arc::new(AtomicBool::new(false)));
        st2.request_cancel_terminal("cancelled")
            .expect("取消等待任务应成功");
        assert!(st2.claim_next_waiting().is_none());
        assert!(st2.try_resume_task("cancelled").is_err());
    }

    #[test]
    fn scheduler_claims_one_waiting_task_and_respects_pause() {
        let st = state();
        for id in ["t1", "t2"] {
            st.insert_task(task(id), Arc::new(AtomicBool::new(false)));
        }
        let (first, first_run) = st.claim_next_waiting().expect("应认领第一条等待任务");
        assert_eq!(first.task_id, "t1");
        assert_eq!(st.run_id("t1"), Some(first_run));
        // 已有执行中的任务，不能重复认领。
        assert!(st.claim_next_waiting().is_none());
        st.clear_active("t1");
        let (second, _) = st.claim_next_waiting().expect("结束后应认领下一条");
        assert_eq!(second.task_id, "t2");
        st.clear_active("t2");

        // 手动暂停后不再自动推进。
        st.set_auto_advance(false);
        assert!(st.claim_next_waiting().is_none());
        st.set_auto_advance(true);
        assert!(st.auto_advance());
    }

    #[test]
    fn stale_run_cannot_clear_newer_active_claim() {
        let st = state();
        st.insert_task(task("t1"), Arc::new(AtomicBool::new(false)));
        let (_, run1) = st.claim_next_waiting().expect("首次认领");
        // 正常收尾：旧执行器释放自己的认领。
        assert!(st.clear_active_if("t1", run1));
        assert!(st.active_task().is_none());

        // 模拟暂停后继续：重新插入并认领，产生新的 run_id。
        let mut resumed = st.task("t1").unwrap();
        resumed.status = TaskStatus::Waiting;
        st.insert_task(resumed, Arc::new(AtomicBool::new(false)));
        let (_, run2) = st.claim_next_waiting().expect("继续后重新认领");
        assert_ne!(run1, run2);

        // 旧执行器迟到收尾不得清掉新认领。
        assert!(!st.clear_active_if("t1", run1));
        assert_eq!(st.active_task().as_deref(), Some("t1"));
        assert!(st.clear_active_if("t1", run2));
    }

    #[test]
    fn report_maps_to_paused_partial_or_done() {
        let st = state();
        for id in ["p", "part", "done"] {
            st.insert_task(task(id), Arc::new(AtomicBool::new(false)));
        }
        let base = PipelineReportDto {
            total_ms: 1,
            probe_ms: 0,
            extract_ms: 0,
            recognize_ms: 0,
            export_ms: 0,
            frames_extracted: 10,
            frames_kept: 8,
            batches_total: 4,
            batches_skipped: 1,
            batches_run: 3,
            requests: 3,
            prompt_tokens: 1,
            completion_tokens: 1,
            total_tokens: 2,
            failed_rows: 0,
            items_parsed: 8,
            segments_exported: 5,
            output: Some("/x.srt".into()),
            task_dir: "/tmp/tasks/p".into(),
            cancelled: true,
            batch_errors: 0,
            failed_batch_indices: Vec::new(),
            regions: Vec::new(),
        };
        st.finish_with_report("p", base.clone());
        assert_eq!(st.task("p").unwrap().status, TaskStatus::Paused);

        let mut partial = base.clone();
        partial.cancelled = false;
        partial.batch_errors = 2;
        st.finish_with_report("part", partial);
        assert_eq!(st.task("part").unwrap().status, TaskStatus::Partial);

        let mut done = base;
        done.cancelled = false;
        st.finish_with_report("done", done);
        let info = st.task("done").unwrap();
        assert_eq!(info.status, TaskStatus::Done);
        assert_eq!(info.progress.batches_done, 4);
        assert_eq!(info.subtitle_count, Some(5));
    }

    fn report(skipped: usize, run: usize, total: usize) -> PipelineReportDto {
        PipelineReportDto {
            batches_total: total,
            batches_skipped: skipped,
            batches_run: run,
            ..Default::default()
        }
    }

    #[test]
    fn batches_done_counts_skipped_plus_run_for_all_end_states() {
        let st = state();
        for id in ["paused", "done", "partial"] {
            st.insert_task(task(id), Arc::new(AtomicBool::new(false)));
        }

        // 新跑中途暂停：skipped=0, run=2, total=10 → 2（不是 10）。
        let mut paused = report(0, 2, 10);
        paused.cancelled = true;
        st.finish_with_report("paused", paused);
        assert_eq!(st.task("paused").unwrap().progress.batches_done, 2);

        // 续跑完成：skipped=6, run=4, total=10 → 10（不是 4）。
        st.finish_with_report("done", report(6, 4, 10));
        assert_eq!(st.task("done").unwrap().progress.batches_done, 10);

        // 部分失败：skipped=0, run=8, total=10 → 8（不是 10）。
        let mut partial = report(0, 8, 10);
        partial.batch_errors = 2;
        st.finish_with_report("partial", partial);
        assert_eq!(st.task("partial").unwrap().progress.batches_done, 8);

        // 上限保护：统计异常也不越界。
        assert_eq!(report(8, 5, 10).batches_done(), 10);
    }

    #[test]
    fn stale_run_cannot_overwrite_newer_run() {
        let st = state();
        st.insert_task(task("t1"), Arc::new(AtomicBool::new(false)));
        let (_, old_run) = st.claim_next_waiting().expect("认领任务");

        // 模拟暂停后继续：重新插入任务会分配新的 run_id。
        st.insert_task(task("t1"), Arc::new(AtomicBool::new(false)));
        let new_run = st.run_id("t1").expect("新 run_id");
        assert_ne!(old_run, new_run);

        // 旧执行器迟到的完成/失败/进度写入必须全部被丢弃。
        assert!(!st.finish_with_report_if("t1", old_run, report(0, 1, 3)));
        assert!(!st.finish_with_error_if("t1", old_run, IpcError::new("io", "old")));
        assert!(!st.set_status_if("t1", old_run, TaskStatus::Paused));
        assert!(!st.update_progress_if(
            "t1",
            old_run,
            TaskProgress {
                batches_done: 99,
                ..Default::default()
            }
        ));
        let info = st.task("t1").unwrap();
        assert_eq!(info.status, TaskStatus::Waiting);
        assert_eq!(info.progress.batches_done, 0);

        // 当前 run 可以正常写入。
        assert!(st.finish_with_report_if("t1", new_run, report(1, 2, 3)));
        assert_eq!(st.task("t1").unwrap().status, TaskStatus::Done);
    }

    fn cache_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-state-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn portable_detection_uses_marker_or_writable_non_system_dir() {
        let dir = cache_temp_dir("portable");
        assert!(is_portable_install(&dir), "可写的普通目录应视为便携");
        std::fs::write(dir.join(PORTABLE_MARKER), b"").unwrap();
        assert!(is_portable_install(&dir));
        // 系统安装目录一律不启用便携模式。
        assert!(!is_system_install_dir(&dir));
        #[cfg(unix)]
        {
            assert!(is_system_install_dir(Path::new("/usr")));
            assert!(is_system_install_dir(Path::new("/usr/bin")));
            assert!(is_system_install_dir(Path::new("/opt/app")));
            assert!(!is_portable_install(Path::new("/usr")));
        }
        #[cfg(windows)]
        {
            assert!(is_system_install_dir(Path::new(r"C:\Program Files\OcrApp")));
            assert!(is_system_install_dir(Path::new(
                r"C:\Program Files (x86)\OcrApp"
            )));
            assert!(!is_portable_install(Path::new(r"C:\Program Files\OcrApp")));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_root_prefers_custom_then_portable_then_default() {
        let exe = cache_temp_dir("exe");
        std::fs::write(exe.join(PORTABLE_MARKER), b"").unwrap();
        let default = PathBuf::from("/default/tasks");

        let mut settings = Settings::default();
        let root = resolve_cache_root(&settings, &exe, &default, true);
        assert!(root.is_portable);
        assert!(!root.is_custom);
        assert_eq!(root.path, exe.join("data").join("tasks"));

        settings.custom_cache_dir = Some("  /my/cache  ".into());
        let root = resolve_cache_root(&settings, &exe, &default, true);
        assert!(root.is_custom);
        assert!(!root.is_portable);
        assert_eq!(root.path, PathBuf::from("/my/cache"));

        // 测试模式禁止便携探测，必须回退默认目录。
        settings.custom_cache_dir = None;
        let root = resolve_cache_root(&settings, &exe, &default, false);
        assert!(!root.is_portable);
        assert_eq!(root.path, default);
        let _ = std::fs::remove_dir_all(&exe);
    }

    #[test]
    fn report_carries_failed_batch_indices_into_progress() {
        let st = state();
        st.insert_task(task("t1"), Arc::new(AtomicBool::new(false)));
        let mut report = report(0, 8, 10);
        report.batch_errors = 2;
        report.failed_batch_indices = vec![3, 7];
        st.finish_with_report("t1", report);
        let info = st.task("t1").unwrap();
        assert_eq!(info.progress.failed_batches, 2);
        assert_eq!(info.progress.failed_batch_indices, vec![3, 7]);
        assert_eq!(info.status, TaskStatus::Partial);
    }

    #[test]
    fn cache_cleanup_protects_non_done_tasks_and_blocks_start_resume_claim() {
        let root = cache_temp_dir("cleanup-lock");
        let dir_done = root.join("done");
        let dir_wait = root.join("waiting");
        let dir_run = root.join("running");
        let dir_pause = root.join("paused");
        for d in [&dir_done, &dir_wait, &dir_run, &dir_pause] {
            std::fs::create_dir_all(d).unwrap();
        }

        let st = state();
        let make_task = |id: &str, dir: &Path, status: TaskStatus| TaskDto {
            task_id: id.into(),
            status,
            task_dir: dir.display().to_string(),
            ..task(id)
        };
        st.insert_task(
            make_task("done", &dir_done, TaskStatus::Done),
            Arc::new(AtomicBool::new(false)),
        );
        st.insert_task(
            make_task("wait", &dir_wait, TaskStatus::Waiting),
            Arc::new(AtomicBool::new(false)),
        );
        st.insert_task(
            make_task("run", &dir_run, TaskStatus::Recognizing),
            Arc::new(AtomicBool::new(false)),
        );
        st.insert_task(
            make_task("pause", &dir_pause, TaskStatus::Paused),
            Arc::new(AtomicBool::new(false)),
        );

        {
            let guard = st.begin_cache_cleanup(vec![
                dir_done.clone(),
                dir_wait.clone(),
                dir_run.clone(),
                dir_pause.clone(),
            ]);
            let claimed: Vec<PathBuf> = guard.dirs().map(|p| p.to_path_buf()).collect();
            assert_eq!(claimed, vec![dir_done.clone()]);

            // 清理期间：`done` 目录已被登记为 cleaning_dirs，禁止启动/续跑/认领。
            assert!(st.is_cleaning_dir(&dir_done));
            assert!(!st.is_cleaning_dir(&dir_wait));
            assert!(st.try_resume_task("done").is_err());

            let conflict = make_task("new-on-cleaning", &dir_done, TaskStatus::Waiting);
            assert!(st
                .try_insert_task(conflict, Arc::new(AtomicBool::new(false)))
                .is_err());

            // 若某个 Waiting 任务恰好指向正清理目录，claim_next_waiting 也不得认领它。
            st.update_task("done", |t| t.status = TaskStatus::Waiting);
            let (claimed_task, _) = st
                .claim_next_waiting()
                .expect("应跳过 cleaning 目录并认领 wait");
            assert_eq!(claimed_task.task_id, "wait");
            st.clear_active("wait");
        }

        // 离开作用域（Guard Drop）后，cleaning_dirs 自动清空，允许后续操作。
        assert!(!st.is_cleaning_dir(&dir_done));
        assert!(st.try_resume_task("done").is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn wait_inactive_timeout_returns_false_when_stuck_and_true_after_clear() {
        let st = Arc::new(state());
        st.insert_task(task("t1"), Arc::new(AtomicBool::new(false)));
        let (_, run_id) = st.claim_next_waiting().expect("应认领任务");
        assert_eq!(st.active_task().as_deref(), Some("t1"));

        // 后台任务卡死未清除 active：必须在超时后返回 false，不得永久挂起。
        assert!(
            !st.wait_inactive_timeout("t1", Duration::from_millis(40))
                .await
        );
        assert_eq!(st.active_task().as_deref(), Some("t1"));

        // 模拟后台任务在超时窗口内退出：wait_inactive_timeout 立即唤醒并返回 true。
        let st2 = st.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            assert!(st2.clear_active_if("t1", run_id));
        });
        assert!(st.wait_inactive_timeout("t1", Duration::from_secs(2)).await);
        assert!(st.active_task().is_none());
    }

    fn unique_test_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ocr-state-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn resolve_log_dir_uses_portable_or_default_parent() {
        let root = unique_test_root("log-dir");
        let exe = root.join("exe");
        std::fs::create_dir_all(&exe).unwrap();
        assert_eq!(
            resolve_log_dir(&exe, &root.join("data").join("tasks")),
            exe.join("data").join("logs")
        );
        #[cfg(unix)]
        assert_eq!(
            resolve_log_dir(Path::new("/usr/bin"), &root.join("data").join("tasks")),
            root.join("data").join("logs")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refresh_secrets_tracks_profiles_extra_and_retains_previous_keys() {
        use crate::dto::{ApiSettings, ProviderProfileDto};

        let profile = |id: &str, key: &str| ProviderProfileDto {
            id: id.to_string(),
            name: id.to_string(),
            api: ApiSettings {
                api_key: key.to_string(),
                ..Default::default()
            },
            input_cost_per_million: None,
            output_cost_per_million: None,
            currency: "CNY".to_string(),
        };

        let root = unique_test_root("refresh-secrets");
        let mut settings = Settings::default();
        settings.api.api_key = "sk-root-old-1111".into();
        settings
            .profiles
            .push(profile("ocr", "sk-profile-old-2222"));
        settings
            .profiles
            .push(profile("review", "sk-review-old-3333"));
        assert_eq!(
            collect_settings_secrets(&settings),
            vec![
                "sk-root-old-1111".to_string(),
                "sk-profile-old-2222".to_string(),
                "sk-review-old-3333".to_string()
            ]
        );

        let state = AppState::new_with_log_dir(
            settings,
            root.join("settings.json"),
            root.join("tasks"),
            root.join("exe"),
            root.join("logs"),
        );
        assert_eq!(state.log_dir(), root.join("logs"));
        assert_eq!(
            state
                .secret_registry
                .redact("a sk-root-old-1111 b sk-profile-old-2222 c sk-review-old-3333"),
            "a [REDACTED] b [REDACTED] c [REDACTED]"
        );

        state.set_extra_secrets(vec!["mcp-extra-token-4444".into()]);
        let mut next = Settings::default();
        next.api.api_key = "sk-root-new-5555".into();
        next.profiles.push(profile("ocr", "sk-profile-new-6666"));
        state.apply_settings(next);

        assert_eq!(
            state.secret_registry.redact(
                "sk-root-old-1111 sk-profile-old-2222 sk-review-old-3333 \
                 mcp-extra-token-4444 sk-root-new-5555 sk-profile-new-6666"
            ),
            "[REDACTED] [REDACTED] [REDACTED] [REDACTED] [REDACTED] [REDACTED]"
        );
        let record = state
            .log_pipeline
            .record_app_log("warn", None, "failed with sk-root-new-5555")
            .expect("app log record");
        assert!(!record.message.contains("sk-root-new-5555"));
        assert!(record.message.contains("[REDACTED]"));

        assert!(state
            .log_pipeline
            .flush_and_shutdown(Duration::from_secs(2)));
        drop(state);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn important_tracing_event_callback_writes_memory_without_settings_lock() {
        use crate::logging::{FileLogQuery, ImportantLogCallback, TracingLogLayer};
        use tracing_subscriber::prelude::*;

        let root = unique_test_root("tracing-important");
        let mut settings = Settings::default();
        settings.api.api_key = "secret-key-9999".into();
        let state = Arc::new(AppState::new_with_log_dir(
            settings,
            root.join("settings.json"),
            root.join("tasks"),
            root.join("exe"),
            root.join("logs"),
        ));
        let callback_state = Arc::clone(&state);
        let callback: ImportantLogCallback = Arc::new(move |record| {
            callback_state.push_persisted_log(record);
        });
        let layer = TracingLogLayer::new((*state.log_pipeline).clone(), Some(callback));

        let settings_guard = state.settings.write().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let subscriber = tracing_subscriber::registry().with(layer);
            tracing::subscriber::with_default(subscriber, || {
                tracing::warn!(
                    task_id = "tracing-task",
                    api_key = "raw-field-key",
                    "warning Authorization: Bearer bearer-secret secret-key-9999"
                );
                tracing::info!(task_id = "tracing-task", "info not important");
            });
            let _ = done_tx.send(());
        });
        let completed = done_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        drop(settings_guard);
        handle.join().expect("tracing 线程不应 panic");
        assert!(completed, "重要事件回调不得在持有 settings 锁时死锁");

        let logs = state.logs_snapshot(None, None, None);
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].level, "warn");
        assert_eq!(logs[0].source, "tracing");
        assert_eq!(logs[0].task_id.as_deref(), Some("tracing-task"));
        assert!(logs[0].id >= 1);
        assert!(logs[0].text.contains("[REDACTED]"));
        assert!(!logs[0].text.contains("bearer-secret"));
        assert!(!logs[0].text.contains("secret-key-9999"));
        assert!(!logs[0].text.contains("raw-field-key"));

        assert!(state
            .log_pipeline
            .flush_and_shutdown(Duration::from_secs(2)));
        let file_records = state.log_pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(file_records.len(), 2);
        let warn_record = file_records
            .iter()
            .find(|record| record.level == "WARN")
            .expect("WARN 事件应落盘");
        assert_eq!(warn_record.id, logs[0].id);
        assert_eq!(warn_record.source, "tracing");
        drop(state);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_settings_publishes_secrets_before_settings_visible_under_concurrency() {
        use crate::dto::{ApiSettings, ProviderProfileDto};
        use crate::logging::FileLogQuery;
        use std::sync::Barrier;

        fn profile(key: &str) -> ProviderProfileDto {
            ProviderProfileDto {
                id: "ocr".into(),
                name: "ocr".into(),
                api: ApiSettings {
                    api_key: key.into(),
                    ..Default::default()
                },
                input_cost_per_million: None,
                output_cost_per_million: None,
                currency: "CNY".into(),
            }
        }

        fn settings_with_profile_key(key: &str) -> Settings {
            let mut settings = Settings::default();
            settings.profiles.push(profile(key));
            settings
        }

        let root = unique_test_root("apply-settings-race");
        let state = Arc::new(AppState::new_with_log_dir(
            Settings::default(),
            root.join("settings.json"),
            root.join("tasks"),
            root.join("exe"),
            root.join("logs"),
        ));
        let extra_anchor = "mcp-extra-anchor-7777".to_string();
        state.set_extra_secrets(vec![extra_anchor.clone()]);

        let rounds = 48usize;
        let settings_keys: Arc<Vec<String>> = Arc::new(
            (0..rounds)
                .map(|index| format!("sk-race-profile-key-{index:04}-padding"))
                .collect(),
        );
        let extra_keys: Arc<Vec<String>> = Arc::new(
            (0..rounds)
                .map(|index| format!("mcp-race-extra-token-{index:04}-padding"))
                .collect(),
        );
        let barrier = Arc::new(Barrier::new(3));
        type ObservedRecords = Arc<Mutex<Vec<(Vec<String>, String)>>>;
        let observed: ObservedRecords = Arc::new(Mutex::new(Vec::new()));
        let latest_extra: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let settings_writer = {
            let state = Arc::clone(&state);
            let keys = Arc::clone(&settings_keys);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                for key in keys.iter() {
                    barrier.wait();
                    state.apply_settings(settings_with_profile_key(key));
                }
            })
        };

        let extra_writer = {
            let state = Arc::clone(&state);
            let keys = Arc::clone(&extra_keys);
            let barrier = Arc::clone(&barrier);
            let latest_extra = Arc::clone(&latest_extra);
            let anchor = extra_anchor.clone();
            std::thread::spawn(move || {
                for key in keys.iter() {
                    barrier.wait();
                    state.set_extra_secrets(vec![anchor.clone(), key.clone()]);
                    *latest_extra.lock().unwrap() = Some(key.clone());
                }
            })
        };

        let logger = {
            let state = Arc::clone(&state);
            let barrier = Arc::clone(&barrier);
            let observed = Arc::clone(&observed);
            let latest_extra = Arc::clone(&latest_extra);
            let anchor = extra_anchor.clone();
            std::thread::spawn(move || {
                for _ in 0..rounds {
                    barrier.wait();
                    let settings = state.settings_snapshot();
                    let profile_keys = collect_settings_secrets(&settings);
                    let extra_key = latest_extra.lock().unwrap().clone();
                    let mut must_redact = profile_keys.clone();
                    if let Some(key) = &extra_key {
                        must_redact.push(key.clone());
                    }
                    must_redact.push(anchor.clone());
                    must_redact.sort();
                    must_redact.dedup();
                    let message = format!(
                        "observed settings={} extra={} anchor={anchor}",
                        profile_keys.join(","),
                        extra_key.as_deref().unwrap_or("<none>")
                    );
                    let record = state
                        .log_pipeline
                        .record_app_log("warn", None, &message)
                        .expect("app log record");
                    observed.lock().unwrap().push((must_redact, record.message));
                }
            })
        };

        settings_writer.join().expect("settings writer 不应 panic");
        extra_writer.join().expect("extra writer 不应 panic");
        logger.join().expect("logger 不应 panic");

        let mut saw_profile_key = false;
        let mut saw_extra_key = false;
        {
            let observed = observed.lock().unwrap();
            assert_eq!(observed.len(), rounds);
            for (captured, message) in observed.iter() {
                assert!(
                    message.contains("[REDACTED]"),
                    "已登记密钥必须被脱敏：{message}"
                );
                assert!(
                    !message.contains(&extra_anchor),
                    "额外密钥不得泄露：{message}"
                );
                for secret in captured {
                    assert!(!message.contains(secret), "密钥泄露：{secret} in {message}");
                    if secret.starts_with("sk-race-profile-key-") {
                        saw_profile_key = true;
                    }
                    if secret.starts_with("mcp-race-extra-token-") {
                        saw_extra_key = true;
                    }
                }
            }
        }
        assert!(saw_profile_key, "并发读取线程应实际观察到新 profile 密钥");
        assert!(saw_extra_key, "并发读取线程应实际观察到新额外密钥");

        let final_profile_key = "sk-final-profile-key-9999-abcdef";
        let final_extra_key = "mcp-final-extra-token-8888-abcdef";
        state.apply_settings(settings_with_profile_key(final_profile_key));
        state.set_extra_secrets(vec![extra_anchor.clone(), final_extra_key.to_string()]);
        let final_record = state
            .log_pipeline
            .record_app_log(
                "warn",
                None,
                &format!(
                    "final profile={final_profile_key} extra={final_extra_key} anchor={extra_anchor}"
                ),
            )
            .expect("final app log record");
        for secret in [final_profile_key, final_extra_key, extra_anchor.as_str()] {
            assert!(
                !final_record.message.contains(secret),
                "两类密钥均须脱敏，泄露 {secret}: {}",
                final_record.message
            );
        }
        assert!(final_record.message.contains("[REDACTED]"));

        assert!(state
            .log_pipeline
            .flush_and_shutdown(Duration::from_secs(2)));
        let persisted = state.log_pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(persisted.len(), rounds + 1);
        for record in &persisted {
            for secret in [final_profile_key, final_extra_key, extra_anchor.as_str()] {
                assert!(!record.message.contains(secret));
            }
        }
        drop(state);
        let _ = std::fs::remove_dir_all(&root);

        struct LastWriterPause {
            paused_tx: std::sync::mpsc::Sender<()>,
            resume_rx: std::sync::mpsc::Receiver<()>,
            pre_last_probe_tx: std::sync::mpsc::Sender<()>,
        }

        fn join_all_handles(
            handles: Vec<std::thread::JoinHandle<()>>,
            label: &str,
        ) -> Result<(), String> {
            let mut errors = Vec::new();
            for (index, handle) in handles.into_iter().enumerate() {
                if handle.join().is_err() {
                    errors.push(format!("{label} #{index} panic"));
                }
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        }

        struct BoundaryCleanup {
            root: PathBuf,
            release_tx: Option<std::sync::mpsc::Sender<()>>,
            writers_gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
            writer_a: Option<std::thread::JoinHandle<()>>,
            competing_writers: Vec<std::thread::JoinHandle<()>>,
        }

        impl BoundaryCleanup {
            fn release_a(&mut self) {
                if let Some(tx) = self.release_tx.take() {
                    let _ = tx.send(());
                }
            }

            fn release_writers(&self) {
                let (lock, cv) = &*self.writers_gate;
                *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
                cv.notify_all();
            }
        }

        impl Drop for BoundaryCleanup {
            fn drop(&mut self) {
                self.release_a();
                self.release_writers();
                if let Some(handle) = self.writer_a.take() {
                    let _ = handle.join();
                }
                let handles = std::mem::take(&mut self.competing_writers);
                for handle in handles {
                    let _ = handle.join();
                }
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        fn run_boundary_probe(
            a_holds_lock: bool,
            mut last_writer_pause: Option<LastWriterPause>,
            a_released_flag: Option<Arc<AtomicBool>>,
        ) -> Result<(), String> {
            let boundary_root = unique_test_root("apply-settings-boundary");
            let boundary_state = Arc::new(AppState::new_with_log_dir(
                Settings::default(),
                boundary_root.join("settings.json"),
                boundary_root.join("tasks"),
                boundary_root.join("exe"),
                boundary_root.join("logs"),
            ));
            let key_a = "sk-boundary-profile-key-A-0001".to_string();
            let keys_bcd: Vec<String> = (0..3)
                .map(|index| {
                    format!(
                        "sk-boundary-profile-key-{}-000{}",
                        (b'B' + index) as char,
                        index + 1
                    )
                })
                .collect();
            let (published_tx, published_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let (a_gate_tx, a_gate_rx) = std::sync::mpsc::channel::<Result<(), String>>();
            let writers_gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            let mut cleanup = BoundaryCleanup {
                root: boundary_root,
                release_tx: Some(release_tx),
                writers_gate: Arc::clone(&writers_gate),
                writer_a: None,
                competing_writers: Vec::new(),
            };

            let writer_a_state = Arc::clone(&boundary_state);
            let key_a_for_writer = key_a.clone();
            cleanup.writer_a = Some(std::thread::spawn(move || {
                let hook_body = move || {
                    let _ = published_tx.send(());
                    let wait_res = release_rx
                        .recv_timeout(Duration::from_secs(5))
                        .map_err(|err| format!("写者 A 等待释放门闩失败: {err}"));
                    let _ = a_gate_tx.send(wait_res);
                };
                if a_holds_lock {
                    APPLY_SETTINGS_AFTER_PUBLISH_HOOK.with(|slot| {
                        *slot.borrow_mut() = Some(Box::new(hook_body));
                    });
                } else {
                    APPLY_SETTINGS_BEFORE_LOCK_HOOK.with(|slot| {
                        *slot.borrow_mut() = Some(Box::new(hook_body));
                    });
                }
                writer_a_state.apply_settings(settings_with_profile_key(&key_a_for_writer));
            }));
            published_rx
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| "写者 A 未在有界时间内到达同步点".to_string())?;

            let pre_last_probe_tx = last_writer_pause
                .as_ref()
                .map(|pause| pause.pre_last_probe_tx.clone());
            let (probe_tx, probe_rx) = std::sync::mpsc::channel::<Result<(), String>>();
            let (writer_gate_tx, writer_gate_rx) = std::sync::mpsc::channel::<Result<(), String>>();
            for (index, key) in keys_bcd.iter().enumerate() {
                let key = key.clone();
                let state = Arc::clone(&boundary_state);
                let gate = Arc::clone(&writers_gate);
                let probe_tx = probe_tx.clone();
                let writer_gate_tx = writer_gate_tx.clone();
                let pause = if index + 1 == keys_bcd.len() {
                    last_writer_pause.take()
                } else {
                    None
                };
                cleanup.competing_writers.push(std::thread::spawn(move || {
                    let probe_state = Arc::clone(&state);
                    let mut pause = pause;
                    APPLY_SETTINGS_BEFORE_LOCK_HOOK.with(|slot| {
                        *slot.borrow_mut() = Some(Box::new(move || {
                            let mut gate_error: Option<String> = None;
                            if let Some(pause) = pause.take() {
                                let _ = pause.paused_tx.send(());
                                if let Err(err) =
                                    pause.resume_rx.recv_timeout(Duration::from_secs(5))
                                {
                                    gate_error = Some(format!("最后写者等待恢复门闩失败: {err}"));
                                }
                            }
                            let probe_res = match probe_state.settings.try_write() {
                                Err(std::sync::TryLockError::WouldBlock) => Ok(()),
                                Ok(guard) => {
                                    drop(guard);
                                    Err(format!(
                                        "写者 {index} 探测到设置写锁未被持有 (try_write 成功)"
                                    ))
                                }
                                Err(std::sync::TryLockError::Poisoned(_)) => {
                                    Err(format!("写者 {index} 探测时设置写锁已中毒"))
                                }
                            };
                            let _ = probe_tx.send(probe_res);
                            let (lock, cv) = &*gate;
                            let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                            let (guard, wait_res) = cv
                                .wait_timeout_while(guard, Duration::from_secs(5), |released| {
                                    !*released
                                })
                                .unwrap_or_else(|p| p.into_inner());
                            if wait_res.timed_out() {
                                gate_error.get_or_insert_with(|| {
                                    format!("写者 {index} 等待退出门闩超时")
                                });
                            }
                            drop(guard);
                            let _ = writer_gate_tx.send(match gate_error {
                                Some(err) => Err(err),
                                None => Ok(()),
                            });
                        }));
                    });
                    state.apply_settings(settings_with_profile_key(&key));
                }));
            }

            let mut probe_errors = Vec::new();
            for index in 0..keys_bcd.len() {
                if index + 1 == keys_bcd.len() {
                    if let Some(tx) = &pre_last_probe_tx {
                        let _ = tx.send(());
                    }
                }
                match probe_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => probe_errors.push(err),
                    Err(err) => {
                        return Err(format!("等待竞争写者完成锁探测超时: {err}"));
                    }
                }
            }
            if let Some(first_err) = probe_errors.into_iter().next() {
                return Err(first_err);
            }

            let blocked_snapshot = boundary_state.secret_registry.snapshot();
            assert!(
                blocked_snapshot
                    .secrets
                    .iter()
                    .any(|secret| secret == &key_a),
                "并发写者不得越过 A 的发布边界淘汰 A 的密钥"
            );
            for key in &keys_bcd {
                assert!(
                    !blocked_snapshot.secrets.iter().any(|secret| secret == key),
                    "并发写者不得在 A 提交前发布后续密钥: {key}"
                );
            }
            assert_eq!(
                boundary_state
                    .secret_registry
                    .redact(&format!("key={key_a}")),
                "key=[REDACTED]"
            );

            if let Some(flag) = &a_released_flag {
                flag.store(true, Ordering::SeqCst);
            }
            cleanup.release_a();
            if let Some(handle) = cleanup.writer_a.take() {
                join_all_handles(vec![handle], "writer A")?;
            }
            match a_gate_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(())) => {}
                Ok(Err(err)) => return Err(err),
                Err(err) => return Err(format!("读取写者 A 门闩结果失败: {err}")),
            }

            let visible_settings = boundary_state.settings_snapshot();
            assert_eq!(
                collect_settings_secrets(&visible_settings),
                vec![key_a.clone()]
            );
            let visible_record = boundary_state
                .log_pipeline
                .record_app_log("warn", None, &format!("visible profile key={key_a}"))
                .expect("visible record");
            assert!(!visible_record.message.contains(&key_a));
            assert!(visible_record.message.contains("[REDACTED]"));

            cleanup.release_writers();
            let competing = std::mem::take(&mut cleanup.competing_writers);
            join_all_handles(competing, "并发写者")?;
            for _ in 0..keys_bcd.len() {
                match writer_gate_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => return Err(err),
                    Err(err) => return Err(format!("读取竞争写者门闩结果失败: {err}")),
                }
            }

            let final_settings = boundary_state.settings_snapshot();
            let final_keys = collect_settings_secrets(&final_settings);
            assert_eq!(final_keys.len(), 1);
            assert!(keys_bcd.contains(&final_keys[0]));
            let final_boundary_record = boundary_state
                .log_pipeline
                .record_app_log(
                    "warn",
                    None,
                    &format!("final profile key={}", final_keys[0]),
                )
                .expect("final boundary record");
            assert!(!final_boundary_record.message.contains(&final_keys[0]));
            assert!(boundary_state
                .log_pipeline
                .flush_and_shutdown(Duration::from_secs(2)));
            let boundary_persisted = boundary_state
                .log_pipeline
                .query_file_logs(&FileLogQuery::default());
            assert_eq!(boundary_persisted.len(), 2);
            for record in &boundary_persisted {
                assert!(!record.message.contains(&key_a));
                for key in &keys_bcd {
                    assert!(!record.message.contains(key));
                }
            }
            Ok(())
        }

        run_boundary_probe(true, None, None).expect("A 持锁并发边界检查应通过");

        // 边界反例 1：在最后一个竞争写者探测前暂停它，用显式通道握手确认前两份结果已收到且最后写者
        // 停在探测前，断言主线程未提前释放 A；恢复后探测结果为 WouldBlock，测试有界结束并回收线程。
        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let (pre_last_probe_tx, pre_last_probe_rx) = std::sync::mpsc::channel();
        let a_released = Arc::new(AtomicBool::new(false));
        let a_released_check = Arc::clone(&a_released);
        let pause_handle = std::thread::spawn(move || {
            run_boundary_probe(
                true,
                Some(LastWriterPause {
                    paused_tx,
                    resume_rx,
                    pre_last_probe_tx,
                }),
                Some(a_released_check),
            )
        });
        struct PauseJoinGuard {
            resume_tx: Option<std::sync::mpsc::Sender<()>>,
            handle: Option<std::thread::JoinHandle<Result<(), String>>>,
        }
        impl Drop for PauseJoinGuard {
            fn drop(&mut self) {
                if let Some(tx) = self.resume_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
            }
        }
        let mut pause_guard = PauseJoinGuard {
            resume_tx: Some(resume_tx),
            handle: Some(pause_handle),
        };
        paused_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("最后一个竞争写者应在探测前暂停");
        pre_last_probe_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("主线程应已收齐前两份探测结果并停在等待最后写者探测处");
        assert!(
            !a_released.load(Ordering::SeqCst),
            "最后一个竞争写者完成锁探测前，主线程不得提前释放写者 A"
        );
        pause_guard
            .resume_tx
            .take()
            .expect("resume_tx")
            .send(())
            .expect("恢复最后一个竞争写者");
        let pause_result = pause_guard
            .handle
            .take()
            .expect("pause_handle")
            .join()
            .expect("协调线程不应 panic");
        assert_eq!(pause_result, Ok(()));

        // 边界反例 2：写者 A 在同步点未持有写锁时，测试应明确失败而非卡在屏障，
        // 且所有线程必须在有界时间内释放并回收。
        let started = std::time::Instant::now();
        let unlocked_err = run_boundary_probe(false, None, None)
            .expect_err("写者 A 在同步点未持写锁时应明确失败而非卡死");
        assert!(
            unlocked_err.contains("未被持有"),
            "未持锁反例返回了意外错误: {unlocked_err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "未持锁反例必须在有界时间内结束"
        );
    }

    #[test]
    fn app_state_logging_isolation() {
        use crate::logging::FileLogQuery;
        use std::sync::Barrier;

        let parent = unique_test_root("logging-isolation");
        let fixture_a = parent.join("fixture-a");
        let fixture_b = parent.join("fixture-b");
        std::fs::create_dir_all(&fixture_a).unwrap();
        std::fs::create_dir_all(&fixture_b).unwrap();

        let marker_a = "isolation-marker-A";
        let marker_b = "isolation-marker-B";
        let barrier = Arc::new(Barrier::new(2));

        let build_fixture = |fixture: PathBuf, marker: &'static str, barrier: Arc<Barrier>| {
            std::thread::spawn(move || {
                // 非日志单测路径：test 下默认构造不得创建任何 logs 目录或后台写盘线程。
                let noop_state = AppState::new(
                    Settings::default(),
                    fixture.join("config"),
                    fixture.clone(),
                    fixture.join("exe"),
                );
                assert!(noop_state.log_dir().as_os_str().is_empty());
                assert!(noop_state
                    .log_pipeline
                    .query_file_logs(&FileLogQuery::default())
                    .is_empty());

                barrier.wait();
                let state = AppState::new_with_log_dir(
                    Settings::default(),
                    fixture.join("config"),
                    fixture.join("tasks"),
                    fixture.join("exe"),
                    fixture.join("logs"),
                );
                let record = state
                    .log_pipeline
                    .record_app_log("info", None, marker)
                    .expect("isolation record");
                assert_eq!(record.message, marker);
                let log_dir = state.log_dir();
                let flush_ok = state
                    .log_pipeline
                    .flush_and_shutdown(Duration::from_secs(2));
                let persisted = state.log_pipeline.query_file_logs(&FileLogQuery::default());
                drop(state);
                (log_dir, flush_ok, persisted)
            })
        };

        let handle_a = build_fixture(fixture_a.clone(), marker_a, Arc::clone(&barrier));
        let handle_b = build_fixture(fixture_b.clone(), marker_b, Arc::clone(&barrier));
        let (log_dir_a, flush_a, persisted_a) = handle_a.join().expect("fixture a 不应 panic");
        let (log_dir_b, flush_b, persisted_b) = handle_b.join().expect("fixture b 不应 panic");

        assert!(flush_a && flush_b);
        assert_eq!(log_dir_a, fixture_a.join("logs"));
        assert_eq!(log_dir_b, fixture_b.join("logs"));
        assert_ne!(log_dir_a, log_dir_b);
        assert_eq!(persisted_a.len(), 1);
        assert_eq!(persisted_b.len(), 1);
        assert_eq!(persisted_a[0].message, marker_a);
        assert_eq!(persisted_b[0].message, marker_b);
        assert!(!persisted_a[0].message.contains(marker_b));
        assert!(!persisted_b[0].message.contains(marker_a));
        assert!(
            !parent.join("logs").exists(),
            "夹具父目录不得被默认构造新增 logs"
        );

        let _ = std::fs::remove_dir_all(&fixture_a);
        let _ = std::fs::remove_dir_all(&fixture_b);
        assert!(!fixture_a.exists());
        assert!(!fixture_b.exists());
        assert!(!parent.join("logs").exists());
        let _ = std::fs::remove_dir_all(&parent);
    }
}
