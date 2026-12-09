//! 全局应用状态：设置、任务表、日志环形缓冲、串行队列信号量。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::{Mutex as AsyncMutex, Notify, Semaphore};

use crate::dto::{
    IpcError, LogPayload, PipelineReportDto, Settings, TaskDto, TaskProgress, TaskStatus,
};

pub const LOG_CAPACITY: usize = 2000;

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

pub struct AppState {
    pub settings: RwLock<Settings>,
    pub tasks: Mutex<HashMap<String, TaskEntry>>,
    pub logs: Mutex<LogBuffer>,
    pub config_path: PathBuf,
    pub tasks_root: PathBuf,
    /// 单任务/批量统一串行执行。
    pub queue: Arc<Semaphore>,
    /// 当前正在执行的任务；`None` 表示空闲，可调度下一条等待任务。
    pub active: Mutex<Option<String>>,
    /// 用户手动暂停后置为 false，阻止队列自动推进；继续/新任务开始时恢复。
    pub auto_advance: AtomicBool,
    /// 串行化 `save_settings` 的磁盘写入与内存更新，避免并发乱序。
    pub settings_save_lock: AsyncMutex<()>,
    /// 当前任务结束（`active` 清空）时通知删除等待者。
    pub inactive: Notify,
    run_seq: AtomicU64,
}

impl AppState {
    pub fn new(settings: Settings, config_path: PathBuf, tasks_root: PathBuf) -> Self {
        Self {
            settings: RwLock::new(settings),
            tasks: Mutex::new(HashMap::new()),
            logs: Mutex::new(LogBuffer::new(LOG_CAPACITY)),
            config_path,
            tasks_root,
            queue: Arc::new(Semaphore::new(1)),
            active: Mutex::new(None),
            auto_advance: AtomicBool::new(true),
            settings_save_lock: AsyncMutex::new(()),
            inactive: Notify::new(),
            run_seq: AtomicU64::new(1),
        }
    }

    fn next_run_id(&self) -> u64 {
        self.run_seq.fetch_add(1, Ordering::SeqCst)
    }

    pub fn active_task(&self) -> Option<String> {
        self.active.lock().unwrap().clone()
    }

    /// 等待指定任务从 `active` 中清除；调用方应已请求取消。
    pub async fn wait_inactive(&self, task_id: &str) {
        loop {
            let notified = self.inactive.notified();
            if self.active_task().as_deref() != Some(task_id) {
                return;
            }
            notified.await;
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
            if active.as_deref() == Some(task_id) {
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

    /// 队列调度：在允许自动推进且空闲时，单临界区认领下一条等待任务。
    ///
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
        let task_id = tasks
            .values()
            .filter(|e| e.info.status == TaskStatus::Waiting)
            .map(|e| e.info.task_id.clone())
            .min()?;
        let entry = tasks.get_mut(&task_id)?;
        // 认领即标记为运行态，避免同一任务被重复调度。
        entry.info.status = TaskStatus::Probing;
        let task = entry.info.clone();
        let run_id = entry.run_id;
        *active = Some(task_id);
        Some((task, run_id))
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
            resumed_from: t.progress.resumed_from,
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
}
