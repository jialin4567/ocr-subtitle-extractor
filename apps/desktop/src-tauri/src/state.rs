//! 全局应用状态：设置、任务表、日志环形缓冲、串行队列信号量。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::Semaphore;

use crate::dto::{
    IpcError, LogPayload, PipelineReportDto, Settings, TaskDto, TaskProgress, TaskStatus,
};

pub const LOG_CAPACITY: usize = 2000;

pub struct TaskEntry {
    pub info: TaskDto,
    pub cancel: Arc<AtomicBool>,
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
        let mut active = self.active.lock().unwrap();
        if active.as_deref() == Some(task_id) {
            *active = None;
        }
    }

    /// 队列调度：在允许自动推进且空闲时，原子地认领下一条等待任务。
    pub fn claim_next_waiting(&self) -> Option<TaskDto> {
        if !self.auto_advance() {
            return None;
        }
        let mut active = self.active.lock().unwrap();
        if active.is_some() {
            return None;
        }
        let mut tasks: Vec<TaskDto> = self
            .tasks
            .lock()
            .unwrap()
            .values()
            .map(|t| t.info.clone())
            .collect();
        tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        let mut task = tasks
            .into_iter()
            .find(|t| t.status == TaskStatus::Waiting)?;
        // 认领即标记为运行态，避免同一任务被重复调度。
        task.status = TaskStatus::Probing;
        let task_id = task.task_id.clone();
        if let Some(entry) = self.tasks.lock().unwrap().get_mut(&task_id) {
            entry.info.status = TaskStatus::Probing;
        }
        *active = Some(task_id);
        Some(task)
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
        self.tasks
            .lock()
            .unwrap()
            .insert(info.task_id.clone(), TaskEntry { info, cancel });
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
            if t.status == TaskStatus::Waiting || t.status == TaskStatus::Paused {
                t.status = TaskStatus::Probing;
            }
        });
    }

    pub fn set_status(&self, task_id: &str, status: TaskStatus) {
        self.update_task(task_id, |t| t.status = status);
    }

    pub fn finish_with_report(&self, task_id: &str, report: PipelineReportDto) {
        self.update_task(task_id, |t| {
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
                batches_done: report.batches_total.saturating_sub(report.batches_skipped),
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
        });
    }

    pub fn finish_with_error(&self, task_id: &str, error: IpcError) {
        self.update_task(task_id, |t| {
            t.status = TaskStatus::Error;
            t.error = Some(error);
            t.resumable = true;
        });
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
    fn progress_keeps_resume_count_and_maps_status() {
        let st = state();
        st.insert_task(task("t1"), Arc::new(AtomicBool::new(false)));
        st.set_status("t1", TaskStatus::Paused);
        st.update_progress(
            "t1",
            TaskProgress {
                batches_done: 12,
                batches_total: 30,
                ..Default::default()
            },
        );
        let t = st.task("t1").unwrap();
        assert_eq!(t.status, TaskStatus::Probing);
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
        let first = st.claim_next_waiting().expect("应认领第一条等待任务");
        assert_eq!(first.task_id, "t1");
        // 已有执行中的任务，不能重复认领。
        assert!(st.claim_next_waiting().is_none());
        st.clear_active("t1");
        let second = st.claim_next_waiting().expect("结束后应认领下一条");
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
        assert_eq!(info.progress.batches_done, 3);
        assert_eq!(info.subtitle_count, Some(5));
    }
}
