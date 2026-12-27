//! 任务生命周期服务：统一承载入队、暂停、恢复、取消与移除，
//! 供 Tauri IPC 与后续内嵌 MCP 共同调用，避免控制逻辑分散在命令层。

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use crate::dto::{
    EnqueueTasksRequest, IpcError, IpcResult, RemoveTaskRequest, TaskDto, TaskProgress, TaskStatus,
};
use crate::event_sink::EventSink;
use crate::runner;
use crate::state::{AppState, WAIT_INACTIVE_TIMEOUT};

/// 任务生命周期统一封装：持有状态机与事件出口，保证状态检查与迁移原子化。
#[derive(Clone)]
pub struct TaskService {
    state: Arc<AppState>,
    events: Arc<dyn EventSink>,
}

impl TaskService {
    pub fn new(state: Arc<AppState>, events: Arc<dyn EventSink>) -> Self {
        Self { state, events }
    }

    /// 校验并批量入队任务，恢复自动推进并启动队列调度。
    ///
    /// 保持与既有 `commands::start_task` 一致：整批校验失败时不插入任何任务；
    /// 返回入队后（含已被 `pump` 认领切到运行态）的最新快照。
    pub fn start_task(&self, req: EnqueueTasksRequest) -> IpcResult<Vec<TaskDto>> {
        let created = enqueue_tasks(&self.state, &req)?;
        // 用户主动开始提取时恢复自动推进，任务按队列串行执行。
        self.state.set_auto_advance(true);
        runner::pump(&self.events, &self.state);
        Ok(created
            .iter()
            .map(|t| self.state.task(&t.task_id).unwrap_or_else(|| t.clone()))
            .collect())
    }

    /// 请求暂停任务：关闭自动推进，按状态机落入 `Paused` 或等待执行者收尾。
    pub fn pause_task(&self, task_id: &str) -> IpcResult<TaskDto> {
        let task = self.state.request_pause(task_id)?;
        self.state.set_auto_advance(false);
        let message = if task.cancelling {
            "已请求暂停，当前批次完成后保留进度"
        } else {
            "任务已暂停，保留断点"
        };
        runner::log(
            &self.events,
            &self.state,
            "info",
            Some(task_id),
            Some("task"),
            message,
        );
        runner::emit_state(&self.events, &self.state, task_id);
        Ok(self.state.task(task_id).unwrap_or(task))
    }

    /// 恢复暂停任务：状态机校验通过后重新开启自动推进并调度队列。
    pub fn resume_task(&self, task_id: &str) -> IpcResult<TaskDto> {
        let task = begin_resume_task(&self.state, task_id)?;
        runner::log(
            &self.events,
            &self.state,
            "info",
            Some(task_id),
            Some("task"),
            "继续任务（读取任务目录断点）",
        );
        runner::emit_state(&self.events, &self.state, task_id);
        runner::pump(&self.events, &self.state);
        // pump 可能已把任务认领为 probing；返回最新快照避免前端回写成 waiting。
        Ok(self.state.task(task_id).unwrap_or(task))
    }

    /// 取消任务：`Waiting` / `Paused` 立即落为 `Cancelled`；运行中等待执行者收尾；
    /// 已取消幂等成功（若存在未落盘 `.cancelled` 标记则补写并清除持久化错误）；
    /// 已完成 / 失败返回明确错误。保留任务记录与磁盘产物。
    pub fn cancel_task(&self, task_id: &str) -> IpcResult<TaskDto> {
        let task = match self.state.request_cancel_terminal(task_id) {
            Ok(task) => task,
            Err(err) => {
                if err.code == "io" {
                    runner::log(
                        &self.events,
                        &self.state,
                        "error",
                        Some(task_id),
                        Some("task"),
                        &format!("写入取消标记失败：{err}"),
                    );
                    runner::emit_state(&self.events, &self.state, task_id);
                }
                return Err(err);
            }
        };
        let message = if task.status == TaskStatus::Cancelled {
            "任务已取消：保留任务记录与磁盘产物供诊断追溯"
        } else {
            "已请求取消：等待后台执行者收尾后落为已取消，保留任务记录与磁盘产物"
        };
        runner::log(
            &self.events,
            &self.state,
            "info",
            Some(task_id),
            Some("task"),
            message,
        );
        runner::emit_state(&self.events, &self.state, task_id);
        Ok(self.state.task(task_id).unwrap_or(task))
    }

    /// 移除任务（可选删除任务目录），保留原有等待后台退出与路径安全校验语义。
    pub async fn remove_task(&self, req: RemoveTaskRequest) -> IpcResult<()> {
        let msg = remove_task_with_timeout(&self.state, &req, WAIT_INACTIVE_TIMEOUT).await?;
        runner::log(&self.events, &self.state, "info", None, Some("task"), msg);
        Ok(())
    }

    /// 当前队列快照：`(active_task_id, auto_advance)`，供状态总览与后续 MCP 使用。
    pub fn queue_snapshot(&self) -> (Option<String>, bool) {
        (self.state.active_task(), self.state.auto_advance())
    }
}

/// 入队前整体校验（运行参数、区域/ROI 与路径），失败时不插入任何任务。
pub(crate) fn validate_enqueue_request(req: &EnqueueTasksRequest) -> IpcResult<()> {
    if req.paths.is_empty() {
        return Err(IpcError::new("config", "没有选择视频文件"));
    }
    req.run.validate()?;
    req.validate_regions()?;
    // 先整体校验，避免部分路径无效时留下已插入但未调度的孤儿任务。
    for path in &req.paths {
        if !path.is_file() {
            return Err(IpcError::new(
                "config",
                format!("视频不存在或不是文件：{}", path.display()),
            ));
        }
    }
    Ok(())
}

/// 入队核心（校验 + 插入 Waiting 队列），失败时不留孤儿任务。
pub(crate) fn enqueue_tasks(
    state: &AppState,
    req: &EnqueueTasksRequest,
) -> IpcResult<Vec<TaskDto>> {
    validate_enqueue_request(req)?;
    let mut created: Vec<TaskDto> = Vec::new();
    for path in &req.paths {
        let task_dir = runner::task_dir_for(&state.tasks_root(), path);
        let task_id = task_dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| runner::now_ms().to_string());
        let info = TaskDto {
            task_id: task_id.clone(),
            path: path.display().to_string(),
            name: runner::task_name(path),
            status: TaskStatus::Waiting,
            task_dir: task_dir.display().to_string(),
            roi: req.roi.clone(),
            primary_alignment: req.primary_alignment,
            secondary_roi: req.secondary_roi.clone(),
            secondary_alignment: req.secondary_alignment,
            primary_wrap: req.primary_wrap.clone(),
            secondary_wrap: req.secondary_wrap.clone(),
            regions: req.regions.clone(),
            style_rule: req.style_rule.clone(),
            pgs_subtitle_index: req.pgs_subtitle_index,
            run: req.run.clone(),
            export: req.export.clone(),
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
        if let Err(err) = state.try_insert_task(info.clone(), Arc::new(AtomicBool::new(false))) {
            for prev in &created {
                let _ = state.remove_task(&prev.task_id);
            }
            return Err(err);
        }
        created.push(info);
    }
    Ok(created)
}

/// 恢复任务入队状态：在 `try_resume_task` 内先校验区域/锚点，失败保持原状态。
pub(crate) fn begin_resume_task(state: &AppState, task_id: &str) -> IpcResult<TaskDto> {
    let task = state.try_resume_task(task_id)?;
    // 继续任务即恢复自动推进。
    state.set_auto_advance(true);
    Ok(task)
}

fn within_root(root: &Path, dir: &Path) -> bool {
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    let Ok(dir) = dir.canonicalize() else {
        return false;
    };
    dir.starts_with(&root) && dir != root
}

/// 移除任务核心：若任务运行中或仍持有 active 槽位，先请求取消并等待执行者退出，
/// 防止后台落盘与目录删除并发冲突；目录删除严格限制在 `tasks_root` 内。
pub(crate) async fn remove_task_with_timeout(
    state: &Arc<AppState>,
    req: &RemoveTaskRequest,
    wait_timeout: Duration,
) -> IpcResult<&'static str> {
    let ticket = state.begin_remove_task(&req.task_id)?;
    let task = ticket.task;
    let mut remove_dir_guard = Some(state.removing_dir_guard(Path::new(&task.task_dir)));
    // 只有存在活跃执行者（或运行态）时才等待其退出；等待完成后再次原子核验无新 run 活跃。
    if let Some(run_id) = ticket.active_run_id {
        let exited = if wait_timeout == WAIT_INACTIVE_TIMEOUT {
            state.wait_inactive(&req.task_id).await.is_ok()
        } else {
            state
                .wait_inactive_timeout(&req.task_id, wait_timeout)
                .await
        };
        if !exited {
            state.abort_remove_task(&req.task_id);
            return Err(IpcError::new(
                "timeout",
                "等待后台任务退出超时，为避免并发冲突已中止删除，请稍后重试",
            ));
        }
        // 等待期间若有新执行者占用 active，必须中止本次删除，绝不可并发删目录。
        if state.is_task_active(&req.task_id) {
            state.abort_remove_task(&req.task_id);
            return Err(IpcError::new(
                "config",
                format!("任务（run_id={run_id}）退出后再次进入运行，已中止移除"),
            ));
        }
    }
    let dir = PathBuf::from(&task.task_dir);
    if req.delete_dir && dir.exists() && !within_root(&state.tasks_root(), &dir) {
        state.abort_remove_task(&req.task_id);
        return Err(IpcError::new(
            "config",
            format!("拒绝删除任务目录之外的路径：{}", dir.display()),
        ));
    }
    if let Err(err) = state.finalize_remove_task(&req.task_id) {
        state.abort_remove_task(&req.task_id);
        return Err(err);
    }
    if req.delete_dir {
        // 目录尚未创建（等待任务）视为无需删除，而不是报错导致前后端失步。
        if !dir.exists() {
            return Ok("任务目录尚未创建，已从队列移除");
        }
        #[cfg(test)]
        state.run_before_remove_dir_hook().await;
        let dir_guard = remove_dir_guard.take();
        #[cfg(test)]
        let state_for_blocking = Arc::clone(state);
        tauri::async_runtime::spawn_blocking(move || {
            let _guard = dir_guard;
            #[cfg(test)]
            state_for_blocking.run_blocking_remove_dir_hook();
            std::fs::remove_dir_all(&dir)
        })
        .await
        .map_err(|e| IpcError::new("io", format!("删除任务目录异常：{e}")))?
        .map_err(|e| IpcError::new("io", format!("删除任务目录失败：{e}")))?;
        Ok("已删除任务及进度目录")
    } else {
        Ok("已从队列移除（保留任务目录）")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{ExportSettings, RunSettings};
    use crate::event_sink::MemoryEventSink;
    use ocr_core::types::{SubtitleAlignment, SubtitleWrap};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-task-service-{tag}-{}-{}-{}",
            std::process::id(),
            runner::now_ms(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn state_for(root: &Path) -> AppState {
        AppState::new(
            crate::dto::Settings::default(),
            root.join("settings.json"),
            root.join("tasks"),
            root.join("exe"),
        )
    }

    fn task(id: &str, dir: &Path, status: TaskStatus) -> TaskDto {
        TaskDto {
            task_id: id.into(),
            path: "/videos/a.mp4".into(),
            name: "a.mp4".into(),
            status,
            task_dir: dir.display().to_string(),
            roi: None,
            primary_alignment: SubtitleAlignment::An2,
            secondary_roi: None,
            secondary_alignment: SubtitleAlignment::An8,
            primary_wrap: SubtitleWrap::default(),
            secondary_wrap: SubtitleWrap::default(),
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
    fn cancel_waiting_and_paused_immediately_keeps_records_and_blocks_resume() {
        let root = temp_root("cancel-terminal");
        let state = Arc::new(state_for(&root));
        let events = Arc::new(MemoryEventSink::new());
        let service = TaskService::new(state.clone(), events.clone());

        for (id, status) in [
            ("waiting", TaskStatus::Waiting),
            ("paused", TaskStatus::Paused),
        ] {
            let task_dir = root.join("tasks").join(id);
            std::fs::create_dir_all(&task_dir).unwrap();
            std::fs::write(task_dir.join("manifest.json"), b"{}").unwrap();
            state.insert_task(
                task(id, &task_dir, status),
                Arc::new(AtomicBool::new(false)),
            );

            let states_before = events.states_snapshot().len();
            let logs_before = events.logs_snapshot().len();
            let cancelled = service.cancel_task(id).expect("取消耗时任务应立即成功");
            assert_eq!(cancelled.status, TaskStatus::Cancelled);
            assert!(!cancelled.cancelling);
            assert!(cancelled.error.is_none());
            assert!(state.task(id).is_some(), "取消必须保留任务记录");
            assert!(task_dir.is_dir(), "取消必须保留磁盘产物目录");
            assert!(task_dir.join("manifest.json").is_file());
            assert!(!task_dir.join(runner::COMPLETED_MARKER).exists());
            assert!(events.states_snapshot().len() > states_before);
            let logs = events.logs_snapshot();
            assert!(logs.len() > logs_before);
            assert!(logs.last().is_some_and(
                |entry| entry.task_id.as_deref() == Some(id) && entry.text.contains("取消")
            ));

            let err = service.resume_task(id).unwrap_err();
            assert_eq!(err.code, "config");
            assert!(err.message.contains("取消"), "{err}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pause_running_rejects_resume_before_executor_releases_active() {
        let root = temp_root("pause-resume-race");
        let state = Arc::new(state_for(&root));
        let events = Arc::new(MemoryEventSink::new());
        let service = TaskService::new(state.clone(), events.clone());
        let task_dir = root.join("tasks").join("running");
        state.insert_task(
            task("running", &task_dir, TaskStatus::Waiting),
            Arc::new(AtomicBool::new(false)),
        );
        let (_, _run_id) = state.claim_next_waiting().expect("应认领任务");

        let paused = service.pause_task("running").expect("暂停运行任务应成功");
        assert!(paused.status.is_running());
        assert!(paused.cancelling);
        assert!(!state.auto_advance());
        assert_eq!(service.queue_snapshot(), (Some("running".into()), false));
        assert!(!events.states_snapshot().is_empty());
        assert!(events
            .logs_snapshot()
            .last()
            .is_some_and(|entry| entry.text.contains("暂停")));

        // 执行者尚未释放 active：立即恢复必须被拒绝。
        let err = service.resume_task("running").unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("停止"), "{err}");
        assert!(state.is_task_active("running"));
        assert_eq!(state.active_task().as_deref(), Some("running"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pause_running_executor_finishes_paused_and_preserves_resume_point() {
        let root = temp_root("pause-finalize");
        let state = Arc::new(state_for(&root));
        let events = Arc::new(MemoryEventSink::new());
        let sink: Arc<dyn EventSink> = events.clone();
        let service = TaskService::new(state.clone(), sink.clone());
        let task_dir = root.join("tasks").join("running");
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("manifest.json"), b"{\"frames\":[]}").unwrap();

        state.insert_task(
            task("running", &task_dir, TaskStatus::Waiting),
            Arc::new(AtomicBool::new(false)),
        );
        let (_, run_id) = state.claim_next_waiting().expect("应认领任务");
        let paused = service.pause_task("running").expect("暂停运行任务应成功");
        assert!(paused.cancelling);

        runner::run_task(
            sink,
            state.clone(),
            "running".into(),
            run_id,
            ocr_core::config::RunConfig::default(),
        )
        .await;

        let final_task = state.task("running").expect("暂停后应保留任务记录");
        assert_eq!(final_task.status, TaskStatus::Paused);
        assert!(!final_task.cancelling);
        assert!(final_task.resumable);
        assert!(task_dir.join("manifest.json").is_file());
        assert!(!task_dir.join(runner::COMPLETED_MARKER).exists());
        assert!(state.active_task().is_none(), "执行者收尾后应释放 active");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cancel_running_then_executor_finishes_cancelled_without_completed_marker() {
        let root = temp_root("cancel-running");
        let state = Arc::new(state_for(&root));
        let events = Arc::new(MemoryEventSink::new());
        let sink: Arc<dyn EventSink> = events.clone();
        let service = TaskService::new(state.clone(), sink.clone());
        let task_dir = root.join("tasks").join("running");
        std::fs::create_dir_all(task_dir.join("frames")).unwrap();
        std::fs::write(task_dir.join("manifest.json"), b"{\"frames\":[]}").unwrap();
        std::fs::write(task_dir.join("results.jsonl"), b"{}\n").unwrap();
        std::fs::write(
            task_dir.join("output.srt"),
            b"1\n00:00:00,000 --> 00:00:01,000\nhello\n",
        )
        .unwrap();
        std::fs::write(task_dir.join("frames").join("000001.jpg"), b"img").unwrap();

        state.insert_task(
            task("running", &task_dir, TaskStatus::Waiting),
            Arc::new(AtomicBool::new(false)),
        );
        let (_, run_id) = state.claim_next_waiting().expect("应认领任务");

        let snapshot = service.cancel_task("running").expect("取消运行任务应成功");
        assert!(snapshot.status.is_running());
        assert!(snapshot.cancelling);
        assert_eq!(
            service.queue_snapshot(),
            (Some("running".into()), state.auto_advance())
        );

        // 模拟后台执行者取消收尾：释放 active 前按 CancelIntent 落为 Cancelled。
        runner::run_task(
            sink,
            state.clone(),
            "running".into(),
            run_id,
            ocr_core::config::RunConfig::default(),
        )
        .await;

        let final_task = state.task("running").expect("取消后应保留任务记录");
        assert_eq!(final_task.status, TaskStatus::Cancelled);
        assert!(!final_task.cancelling);
        assert!(final_task.error.is_none());
        assert!(state.active_task().is_none(), "执行者收尾后应释放 active");
        assert!(
            !task_dir.join(runner::COMPLETED_MARKER).exists(),
            "取消不得写 .completed"
        );
        assert!(task_dir.join("manifest.json").is_file());
        assert!(task_dir.join("results.jsonl").is_file());
        assert!(task_dir.join("output.srt").is_file());
        assert!(task_dir.join("frames").join("000001.jpg").is_file());
        assert!(events
            .states_snapshot()
            .last()
            .is_some_and(|s| s.task_id == "running" && s.status == TaskStatus::Cancelled));
        assert!(events.logs_snapshot().iter().any(|entry| {
            entry.task_id.as_deref() == Some("running") && entry.text.contains("取消")
        }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cancel_rejects_done_and_failed_and_is_idempotent_when_cancelled() {
        let root = temp_root("cancel-idempotent");
        let state = Arc::new(state_for(&root));
        let events = Arc::new(MemoryEventSink::new());
        let service = TaskService::new(state.clone(), events.clone());

        for (id, status) in [("done", TaskStatus::Done), ("failed", TaskStatus::Error)] {
            let task_dir = root.join("tasks").join(id);
            state.insert_task(
                task(id, &task_dir, status),
                Arc::new(AtomicBool::new(false)),
            );
            let err = service.cancel_task(id).unwrap_err();
            assert_eq!(err.code, "config");
            assert!(err.message.contains("无法取消"), "{err}");
            assert_eq!(state.task(id).unwrap().status, status);
        }

        let task_dir = root.join("tasks").join("cancelled");
        std::fs::create_dir_all(&task_dir).unwrap();
        state.insert_task(
            task("cancelled", &task_dir, TaskStatus::Waiting),
            Arc::new(AtomicBool::new(false)),
        );
        let first = service.cancel_task("cancelled").expect("首次取消应成功");
        assert_eq!(first.status, TaskStatus::Cancelled);
        let states_before = events.states_snapshot().len();
        let logs_before = events.logs_snapshot().len();
        let second = service
            .cancel_task("cancelled")
            .expect("重复取消应幂等成功");
        assert_eq!(second.status, TaskStatus::Cancelled);
        assert!(!second.cancelling);
        assert!(state.task("cancelled").is_some());
        assert!(events.states_snapshot().len() > states_before);
        assert!(events.logs_snapshot().len() > logs_before);
        assert!(!task_dir.join(runner::COMPLETED_MARKER).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn enqueue_rejects_top_level_style_rule_without_primary_roi_before_inserting() {
        let root = temp_root("style-rule-no-roi");
        let state = state_for(&root);
        let video = root.join("input.mp4");
        std::fs::write(&video, b"video").unwrap();

        let with_rule: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": [video.display().to_string()],
            "regions": [],
            "style_rule": "  忽略花体  "
        }))
        .unwrap();
        let err = enqueue_tasks(&state, &with_rule).unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("style_rule"), "{}", err.message);
        assert!(state.tasks_snapshot().is_empty(), "校验失败不得插入队列");

        // 仅有副框与 PGS 轨道时依然无处应用顶层规则，必须拒绝。
        let secondary_pgs_with_rule: EnqueueTasksRequest =
            serde_json::from_value(serde_json::json!({
                "paths": [video.display().to_string()],
                "regions": [],
                "secondary_roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1},
                "pgs_subtitle_index": 0,
                "style_rule": "忽略花体"
            }))
            .unwrap();
        let err = enqueue_tasks(&state, &secondary_pgs_with_rule).unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("style_rule"), "{}", err.message);
        assert!(state.tasks_snapshot().is_empty(), "校验失败不得插入队列");

        // 仅删除规则后不应被该校验拒绝；无规则（含纯空白）的合法 PGS 请求保留。
        let without_rule: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": [video.display().to_string()],
            "regions": [],
            "secondary_roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1},
            "pgs_subtitle_index": 0
        }))
        .unwrap();
        assert!(validate_enqueue_request(&without_rule).is_ok());

        let blank_rule: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": [video.display().to_string()],
            "regions": [],
            "style_rule": " \r\n  ",
            "pgs_subtitle_index": 0
        }))
        .unwrap();
        assert!(validate_enqueue_request(&blank_rule).is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_pgs_style_rule_rejected_before_enqueue_even_with_primary_roi() {
        let root = temp_root("legacy-pgs-style-rule");
        let state = state_for(&root);
        let video = root.join("input.mp4");
        std::fs::write(&video, b"video").unwrap();

        let request: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": [video.display().to_string()],
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "regions": [],
            "pgs_subtitle_index": 0,
            "style_rule": "忽略花体"
        }))
        .unwrap();
        let err = enqueue_tasks(&state, &request).unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("style_rule"), "{}", err.message);
        assert!(state.tasks_snapshot().is_empty(), "校验失败不得插入队列");

        let mut without_rule = request;
        without_rule.style_rule = None;
        assert!(validate_enqueue_request(&without_rule).is_ok());
        without_rule.style_rule = Some(" \r\n ".into());
        assert!(validate_enqueue_request(&without_rule).is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }
}
