//! 任务执行器：对接 `ocr_core::pipeline::run_with`，负责进度节流、日志、状态落库。

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ocr_core::config::RunConfig;
use ocr_core::pipeline::{PipelineHooks, PipelineStage, ProgressEvent};
use ocr_core::store::TaskStore;
use tauri::{AppHandle, Emitter};

use crate::dto::{
    IpcError, LogPayload, OutputPolicy, PipelineReportDto, ProgressPayload, ResumableTaskDto,
    Settings, TaskDto, TaskProgress, TaskStatus,
};
use crate::state::AppState;

pub const EVENT_PROGRESS: &str = "task://progress";
pub const EVENT_LOG: &str = "task://log";
pub const EVENT_STATE: &str = "task://state";

const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "task".to_string()
    } else {
        trimmed.chars().take(80).collect()
    }
}

/// 新任务目录：`<root>/<视频名>-<毫秒时间戳>`。
pub fn task_dir_for(root: &Path, input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "task".into());
    root.join(format!("{}-{}", sanitize(&stem), now_ms()))
}

pub fn task_name(input: &Path) -> String {
    input
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "未命名".into())
}

/// 由设置 + 单任务参数构造 core 配置。
#[allow(clippy::too_many_arguments)]
pub fn build_run_config(
    input: Option<PathBuf>,
    roi: Option<ocr_core::types::Roi>,
    run: &crate::dto::RunSettings,
    export: &crate::dto::ExportSettings,
    api: &crate::dto::ApiSettings,
    task_dir: Option<PathBuf>,
    resume_dir: Option<PathBuf>,
    output: Option<PathBuf>,
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
) -> RunConfig {
    RunConfig {
        input,
        roi,
        mode: run.mode,
        fps: run.fps,
        dedup_mode: run.dedup_mode,
        dedup_iou_threshold: Some(run.iou_threshold),
        dedup_mad_threshold: Some(run.mad_threshold),
        stitch_width: run.stitch_width,
        batch_size: run.batch_size,
        export: export.mode,
        encoding: export.encoding,
        output,
        resume_dir,
        task_dir,
        api: api.to_api_config(),
        ffmpeg_path: ffmpeg,
        ffprobe_path: ffprobe,
        dry_run: false,
    }
}

pub fn report_to_dto(report: &ocr_core::pipeline::PipelineReport) -> PipelineReportDto {
    PipelineReportDto {
        total_ms: report.total.as_millis() as u64,
        probe_ms: report.stages.probe.as_millis() as u64,
        extract_ms: report.stages.extract.as_millis() as u64,
        recognize_ms: report.stages.recognize.as_millis() as u64,
        export_ms: report.stages.export.as_millis() as u64,
        frames_extracted: report.frames_extracted,
        frames_kept: report.frames_kept,
        batches_total: report.batches_total,
        batches_skipped: report.batches_skipped,
        batches_run: report.batches_run,
        requests: report.requests,
        prompt_tokens: report.usage.prompt_tokens,
        completion_tokens: report.usage.completion_tokens,
        total_tokens: report.usage.total_tokens,
        failed_rows: report.failed_rows,
        items_parsed: report.items_parsed,
        segments_exported: report.segments_exported,
        output: report.output.as_ref().map(|p| p.display().to_string()),
        task_dir: report.task_dir.display().to_string(),
        cancelled: report.cancelled,
        batch_errors: report.batch_errors,
    }
}

fn status_for_stage(stage: PipelineStage) -> TaskStatus {
    match stage {
        PipelineStage::Probe => TaskStatus::Probing,
        PipelineStage::Extract => TaskStatus::Extracting,
        PipelineStage::Recognize | PipelineStage::Export => TaskStatus::Recognizing,
        PipelineStage::Done => TaskStatus::Done,
    }
}

/// 进度节流：阶段变化或距上次 ≥200ms 才推送；首事件必定推送。
#[derive(Debug, Default)]
struct Throttle {
    first: bool,
    last: Option<Instant>,
    stage: Option<String>,
}

impl Throttle {
    fn new() -> Self {
        Self {
            first: true,
            last: None,
            stage: None,
        }
    }

    fn check(&mut self, stage: &str) -> bool {
        let now = Instant::now();
        let stage_changed = self.stage.as_deref() != Some(stage);
        let elapsed = self
            .last
            .map(|last| now.duration_since(last) >= PROGRESS_INTERVAL)
            .unwrap_or(true);
        if self.first || stage_changed || elapsed {
            self.first = false;
            self.last = Some(now);
            self.stage = Some(stage.to_string());
            true
        } else {
            false
        }
    }
}

/// 扫描任务根目录，读取 manifest + results 还原已暂停/部分失败任务的批进度。
pub fn read_resumable(tasks_root: &Path) -> Vec<ResumableTaskDto> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(tasks_root) else {
        return out;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(store) = TaskStore::open(&dir) else {
            continue;
        };
        if !store.has_manifest() {
            continue;
        }
        let Ok(manifest) = store.load_manifest() else {
            continue;
        };
        let records = store.load_results().map(|(r, _)| r).unwrap_or_default();
        let batch_size = manifest.batch_size.max(1) as usize;
        let frames = manifest.frames.len();
        let batches_total = frames.div_ceil(batch_size);
        let mut done: Vec<u32> = records
            .iter()
            .map(|r| r.batch_index)
            .filter(|i| (*i as usize) < batches_total)
            .collect();
        done.sort_unstable();
        done.dedup();
        let batches_done = done.len();
        if frames == 0 || batches_done >= batches_total {
            continue;
        }
        let name = manifest
            .video
            .path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| {
                dir.file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default()
            });
        out.push(ResumableTaskDto {
            task_id: dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            task_dir: dir.display().to_string(),
            video_path: manifest.video.path.display().to_string(),
            name,
            mode: manifest.mode,
            batches_done,
            batches_total,
            frames_kept: frames,
            status: TaskStatus::Paused,
        });
    }
    out.sort_by(|a, b| a.task_dir.cmp(&b.task_dir));
    out
}

/// 队列调度：空闲且允许自动推进时，串行启动下一条等待任务。
/// 任务结束（完成/失败/暂停）后由 `run_task` 再次调用，实现自动推进。
pub fn pump(app: &AppHandle, state: &Arc<AppState>) {
    let Some(task) = state.claim_next_waiting() else {
        return;
    };
    let settings = state.settings_snapshot();
    let cfg = cfg_from_task(&task, &settings, false);
    let app2 = app.clone();
    let state2 = state.clone();
    let id = task.task_id.clone();
    tauri::async_runtime::spawn(async move {
        run_task(app2, state2, id, cfg).await;
    });
}

/// 在后台任务中执行一次流水线，结束后清空 active 并推进队列。
pub async fn run_task(app: AppHandle, state: Arc<AppState>, task_id: String, cfg: RunConfig) {
    run_task_inner(&app, &state, &task_id, cfg).await;
    state.clear_active(&task_id);
    pump(&app, &state);
}

async fn run_task_inner(app: &AppHandle, state: &Arc<AppState>, task_id: &str, cfg: RunConfig) {
    let Some(cancel) = state.cancel_flag(task_id) else {
        return;
    };
    // 认领后、真正执行前被暂停：直接结束，保留断点。
    if cancel.load(Ordering::SeqCst) {
        return;
    }
    let _permit = match state.queue.clone().acquire_owned().await {
        Ok(permit) => permit,
        Err(_) => return,
    };

    let resume_from = cfg.resume_dir.as_ref().and_then(|dir| {
        TaskStore::open(dir)
            .ok()
            .and_then(|s| s.load_results().ok().map(|(r, _)| r))
            .map(|records| {
                let mut idx: Vec<u32> = records.iter().map(|r| r.batch_index).collect();
                idx.sort_unstable();
                idx.dedup();
                idx.len()
            })
    });
    if let Some(n) = resume_from {
        state.update_task(task_id, |t| t.progress.resumed_from = Some(n));
    }
    let resumed_from = resume_from.unwrap_or(0);
    let resumed_opt = (resumed_from > 0).then_some(resumed_from);

    let throttle = Arc::new(Mutex::new(Throttle::new()));
    let progress_app = app.clone();
    let progress_state = state.clone();
    let progress_task = task_id.to_string();
    let hooks = PipelineHooks {
        progress: Some(Arc::new(move |ev: &ProgressEvent| {
            let stage = ev.stage.as_str();
            progress_state.update_progress(
                &progress_task,
                TaskProgress {
                    frames_extracted: ev.frames_extracted,
                    frames_kept: ev.frames_kept as u64,
                    batches_done: ev.batches_done,
                    batches_total: ev.batches_total,
                    tokens: ev.tokens,
                    resumed_from: resumed_opt,
                },
            );
            if ev.stage != PipelineStage::Done {
                progress_state.set_status(&progress_task, status_for_stage(ev.stage));
            }
            let emit = throttle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .check(stage);
            if emit {
                let payload = ProgressPayload {
                    task_id: progress_task.clone(),
                    stage: stage.to_string(),
                    frames_extracted: ev.frames_extracted,
                    frames_kept: ev.frames_kept as u64,
                    batches_done: ev.batches_done,
                    batches_total: ev.batches_total,
                    tokens: ev.tokens,
                    message: ev.message.clone(),
                };
                let _ = progress_app.emit(EVENT_PROGRESS, &payload);
            }
        })),
        cancel: Some(cancel),
    };

    log(app, state, "info", Some(task_id), Some("task"), "开始执行");
    if resumed_from > 0 {
        log(
            app,
            state,
            "info",
            Some(task_id),
            Some("task"),
            &format!("检测到断点，已从第 {resumed_from} 批之后续接"),
        );
    }

    let result = ocr_core::pipeline::run_with(&cfg, hooks).await;
    match result {
        Ok(report) => {
            let dto = report_to_dto(&report);
            state.finish_with_report(task_id, dto.clone());
            let text = if report.cancelled {
                format!(
                    "已暂停：完成 {}/{} 批，可随时续跑",
                    report.batches_total.saturating_sub(report.batches_skipped),
                    report.batches_total
                )
            } else if report.batch_errors > 0 {
                format!(
                    "完成但有 {} 批失败（可续跑补齐），导出 {} 条字幕",
                    report.batch_errors, report.segments_exported
                )
            } else {
                format!(
                    "完成：{} 条字幕，{} token",
                    report.segments_exported, report.usage.total_tokens
                )
            };
            log(app, state, "info", Some(task_id), Some("task"), &text);
            emit_state(app, state, task_id);
            let _ = app.emit(
                EVENT_PROGRESS,
                &ProgressPayload {
                    task_id: task_id.to_string(),
                    stage: "done".into(),
                    frames_extracted: report.frames_extracted,
                    frames_kept: report.frames_kept,
                    batches_done: report.batches_total.saturating_sub(report.batches_skipped),
                    batches_total: report.batches_total,
                    tokens: report.usage.total_tokens,
                    message: Some(text),
                },
            );
        }
        Err(err) => {
            let ipc = IpcError::from(err);
            log(
                app,
                state,
                "error",
                Some(task_id),
                Some("task"),
                &format!("执行失败：{ipc}"),
            );
            state.finish_with_error(task_id, ipc);
            emit_state(app, state, task_id);
        }
    }
}

pub fn emit_state(app: &AppHandle, state: &AppState, task_id: &str) {
    if let Some(task) = state.task(task_id) {
        let payload = crate::dto::TaskStatePayload {
            task_id: task.task_id,
            status: task.status,
            report: None,
            error: task.error,
        };
        let _ = app.emit(EVENT_STATE, &payload);
    }
}

pub fn log(
    app: &AppHandle,
    state: &AppState,
    level: &str,
    task_id: Option<&str>,
    stage: Option<&str>,
    text: &str,
) {
    let entry = LogPayload {
        ts: now_ms(),
        level: level.to_string(),
        task_id: task_id.map(str::to_string),
        stage: stage.map(str::to_string),
        text: text.to_string(),
    };
    state.push_log(entry.clone());
    let _ = app.emit(EVENT_LOG, &entry);
}

/// 由任务信息构造新的执行配置（resume 时只带目录与设置）。
pub fn cfg_from_task(task: &TaskDto, settings: &Settings, resume: bool) -> RunConfig {
    let task_dir = PathBuf::from(&task.task_dir);
    let output = match settings.output_policy {
        OutputPolicy::VideoDir => None,
        OutputPolicy::TaskDir => Some(task_dir.join("output.srt")),
    };
    if resume {
        build_run_config(
            None,
            None,
            &task.run,
            &task.export,
            &settings.api,
            None,
            Some(task_dir.clone()),
            output.clone(),
            settings.ffmpeg_pathbuf(),
            settings.ffprobe_pathbuf(),
        )
    } else {
        build_run_config(
            Some(PathBuf::from(&task.path)),
            task.roi.as_ref().map(|r| r.to_roi()),
            &task.run,
            &task.export,
            &settings.api,
            Some(task_dir.clone()),
            None,
            output,
            settings.ffmpeg_pathbuf(),
            settings.ffprobe_pathbuf(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocr_core::types::{FrameEntry, Manifest, OcrMode, Roi, VideoMeta};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-runner-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn throttle_emits_first_stage_change_and_interval() {
        let mut t = Throttle::new();
        assert!(t.check("probe"));
        assert!(!t.check("probe"));
        assert!(t.check("extract"));
        assert!(!t.check("extract"));
        // 手动推进上次时间，模拟 200ms 窗口。
        t.last = Some(Instant::now() - PROGRESS_INTERVAL);
        assert!(t.check("extract"));
    }

    #[test]
    fn task_dir_is_sanitized_and_unique() {
        let root = temp_dir("dirs");
        let a = task_dir_for(&root, Path::new("/videos/第一集:01?.mp4"));
        let name = a.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with("第一集_01_-"), "{name}");
        assert!(!name.contains('/'));
        assert!(a.starts_with(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resumable_scan_reads_manifest_and_results() {
        let root = temp_dir("resume");
        let dir = root.join("ep1-1000");
        std::fs::create_dir_all(&dir).unwrap();
        let store = TaskStore::open(&dir).unwrap();
        let video = VideoMeta {
            path: PathBuf::from("/videos/ep1.mp4"),
            width: 1920,
            height: 1080,
            duration_ms: 60_000,
            fps: 30.0,
            bit_depth: Some(8),
            codec: Some("h264".into()),
            pix_fmt: Some("yuv420p".into()),
        };
        let frames: Vec<FrameEntry> = (1..=40)
            .map(|id| FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: (id as u64 + 1) * 1000,
                image: PathBuf::from(format!("frames/{id:06}.jpg")),
            })
            .collect();
        let manifest = Manifest::new(
            video,
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            ocr_core::types::DedupMode::Iou,
            1280,
            18,
            frames,
        );
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&ocr_core::types::BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 18,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![],
            })
            .unwrap();
        store
            .append_result(&ocr_core::types::BatchRecord {
                batch_index: 1,
                first_id: 19,
                last_id: 36,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![],
            })
            .unwrap();

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1, "{list:?}");
        let item = &list[0];
        assert_eq!(item.batches_done, 2);
        assert_eq!(item.batches_total, 3);
        assert_eq!(item.frames_kept, 40);
        assert_eq!(item.name, "ep1.mp4");
        assert_eq!(item.status, TaskStatus::Paused);

        // 全部批次完成的任务不作为可续跑项。
        store
            .append_result(&ocr_core::types::BatchRecord {
                batch_index: 2,
                first_id: 37,
                last_id: 40,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![],
            })
            .unwrap();
        assert!(read_resumable(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
