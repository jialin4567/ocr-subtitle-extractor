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
use crate::media_server::MediaServer;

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

pub struct TaskEntry {
    pub info: TaskDto,
    pub cancel: Arc<AtomicBool>,
    /// 每次插入/继续都会分配新的执行序号；旧执行器收尾时据此忽略覆写。
    pub run_id: u64,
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

pub struct AppState {
    pub settings: RwLock<Settings>,
    pub tasks: Mutex<HashMap<String, TaskEntry>>,
    pub logs: Mutex<LogBuffer>,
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
    /// 当前任务结束（`active` 清空）时通知删除等待者。
    pub inactive: Notify,
    /// 正在执行缓存清理的任务目录集合（锁顺序始终位于 `active`、`tasks` 之后）。
    cleaning_dirs: Mutex<HashSet<PathBuf>>,
    run_seq: AtomicU64,
    /// 本地回环媒体服务：按需启动，避免测试/未播放时多占端口，可并发安全共享。
    pub media_server: Arc<tokio::sync::OnceCell<MediaServer>>,
    /// 播放会话的单一受锁状态：epoch 失效控制与当前受保护媒体 id。
    pub playback_session: Arc<Mutex<PlaybackSessionState>>,
}

impl AppState {
    pub fn new(
        settings: Settings,
        config_path: PathBuf,
        default_tasks_root: PathBuf,
        exe_dir: PathBuf,
    ) -> Self {
        Self {
            settings: RwLock::new(settings),
            tasks: Mutex::new(HashMap::new()),
            logs: Mutex::new(LogBuffer::new(LOG_CAPACITY)),
            config_path,
            default_tasks_root,
            exe_dir,
            queue: Arc::new(Semaphore::new(1)),
            active: Mutex::new(None),
            auto_advance: AtomicBool::new(true),
            settings_save_lock: AsyncMutex::new(()),
            inactive: Notify::new(),
            cleaning_dirs: Mutex::new(HashSet::new()),
            run_seq: AtomicU64::new(1),
            media_server: Arc::new(tokio::sync::OnceCell::new()),
            playback_session: Arc::new(Mutex::new(PlaybackSessionState::default())),
        }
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
        let task_id = tasks
            .values()
            .filter(|e| {
                e.info.status == TaskStatus::Waiting
                    && !cleaning.contains(&normalize_dir_path(Path::new(&e.info.task_dir)))
            })
            .map(|e| e.info.task_id.clone())
            .min()?;
        let entry = tasks.get_mut(&task_id)?;
        // 认领即标记为运行态，避免同一任务被重复调度。
        entry.info.status = TaskStatus::Probing;
        let task = entry.info.clone();
        let run_id = entry.run_id;
        *active = Some((task_id, run_id));
        Some((task, run_id))
    }

    pub fn is_cleaning_dir(&self, dir: &Path) -> bool {
        let norm = normalize_dir_path(dir);
        self.cleaning_dirs.lock().unwrap().contains(&norm)
    }

    /// 原子登记待清理目录：在状态锁内排除 `waiting`/运行中/暂停中/部分失败/出错及 `active` 任务的目录，
    /// 并将其余候选目录加入 `cleaning_dirs`（返回 RAII 守卫，结束或异常时自动移除）。
    pub fn begin_cache_cleanup(&self, candidates: Vec<PathBuf>) -> CacheCleanupGuard<'_> {
        let active = self.active.lock().unwrap();
        let tasks = self.tasks.lock().unwrap();
        let mut cleaning = self.cleaning_dirs.lock().unwrap();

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
            if protected.contains(&norm) || cleaning.contains(&norm) {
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

    pub fn insert_task(&self, info: TaskDto, cancel: Arc<AtomicBool>) {
        let run_id = self.next_run_id();
        self.tasks.lock().unwrap().insert(
            info.task_id.clone(),
            TaskEntry {
                info,
                cancel,
                run_id,
            },
        );
    }

    /// 原子校验 `cleaning_dirs` 并插入新任务；若目录正在清理缓存则拒绝。
    pub fn try_insert_task(&self, info: TaskDto, cancel: Arc<AtomicBool>) -> Result<(), IpcError> {
        let norm = normalize_dir_path(Path::new(&info.task_dir));
        let mut tasks = self.tasks.lock().unwrap();
        let cleaning = self.cleaning_dirs.lock().unwrap();
        if cleaning.contains(&norm) {
            return Err(IpcError::new("config", "任务目录正在清理缓存，请稍后再试"));
        }
        let run_id = self.next_run_id();
        tasks.insert(
            info.task_id.clone(),
            TaskEntry {
                info,
                cancel,
                run_id,
            },
        );
        Ok(())
    }

    /// 原子校验运行态与 `cleaning_dirs` 后把任务重新置为 `Waiting` 并分配新 `run_id`。
    pub fn try_resume_task(&self, task_id: &str) -> Result<TaskDto, IpcError> {
        let mut tasks = self.tasks.lock().unwrap();
        let cleaning = self.cleaning_dirs.lock().unwrap();
        let entry = tasks
            .get_mut(task_id)
            .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
        if entry.info.status.is_running() {
            return Err(IpcError::new("config", "任务仍在运行"));
        }
        let norm = normalize_dir_path(Path::new(&entry.info.task_dir));
        if cleaning.contains(&norm) {
            return Err(IpcError::new("config", "任务目录正在清理缓存，请稍后再试"));
        }
        // 进入 Waiting 前校验旧式 ROI、区域槽位与可选锚点；校验失败保持原状态。
        entry.info.validate_regions()?;
        entry.info.status = TaskStatus::Waiting;
        entry.info.error = None;
        entry.info.resumable = false;
        entry.cancel = Arc::new(AtomicBool::new(false));
        entry.run_id = self.next_run_id();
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
                f(&mut entry.info);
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

    pub fn update_task<F: FnOnce(&mut TaskDto)>(&self, task_id: &str, f: F) {
        if let Some(entry) = self.tasks.lock().unwrap().get_mut(task_id) {
            f(&mut entry.info);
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
        self.update_task_if(task_id, run_id, |t| {
            if t.status == TaskStatus::Waiting {
                t.status = TaskStatus::Probing;
            }
            t.progress = progress;
        })
    }

    pub fn set_status(&self, task_id: &str, status: TaskStatus) {
        self.update_task(task_id, |t| t.status = status);
    }

    pub fn set_status_if(&self, task_id: &str, run_id: u64, status: TaskStatus) -> bool {
        self.update_task_if(task_id, run_id, |t| t.status = status)
    }

    pub fn finish_with_report(&self, task_id: &str, report: PipelineReportDto) {
        self.update_task(task_id, |t| Self::apply_report(t, report));
    }

    pub fn finish_with_report_if(
        &self,
        task_id: &str,
        run_id: u64,
        report: PipelineReportDto,
    ) -> bool {
        self.update_task_if(task_id, run_id, |t| Self::apply_report(t, report))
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

    pub fn finish_with_error(&self, task_id: &str, error: IpcError) {
        self.update_task(task_id, |t| Self::apply_error(t, error));
    }

    pub fn finish_with_error_if(&self, task_id: &str, run_id: u64, error: IpcError) -> bool {
        self.update_task_if(task_id, run_id, |t| Self::apply_error(t, error))
    }

    fn apply_error(t: &mut TaskDto, error: IpcError) {
        t.status = TaskStatus::Error;
        t.error = Some(error);
        t.resumable = true;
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
            ts: i as u64,
            level: level.into(),
            task_id: task.map(str::to_string),
            stage: None,
            text: format!("line {i}"),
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
}
