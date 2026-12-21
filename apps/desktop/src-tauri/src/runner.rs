//! 任务执行器：对接 `ocr_core::pipeline::run_with`，负责进度节流、日志、状态落库。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ocr_core::config::{EndTimeMode, RunConfig};
use ocr_core::error::OcrError;
use ocr_core::pipeline::{count_valid_batches, PipelineHooks, PipelineStage, ProgressEvent};
use ocr_core::store::TaskStore;
use ocr_core::types::Manifest;
use tauri::{AppHandle, Emitter};

use crate::dto::{
    ExportSettings, IpcError, LogPayload, OutputPolicy, PipelineReportDto, ProgressPayload,
    ResumableTaskDto, RunSettings, Settings, TaskDto, TaskProgress, TaskStatus,
};
use crate::state::AppState;

pub const EVENT_PROGRESS: &str = "task://progress";
pub const EVENT_LOG: &str = "task://log";
pub const EVENT_STATE: &str = "task://state";
/// 完整成功导出 SRT 后写入任务目录的白名单标记文件名。
pub const COMPLETED_MARKER: &str = ".completed";
/// 任务创建/启动时固化到任务目录的运行参数快照，重启续跑优先读取它。
pub const TASK_RUN_SETTINGS_FILE: &str = "task_run_settings.json";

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

static TASK_SEQ: AtomicU64 = AtomicU64::new(0);

/// 新任务目录：`<root>/<毫秒时间戳>-<全局序号>-<视频名>`。
///
/// 时间戳在前保证按 `task_id` 字典序即入队顺序；全局序号消除同毫秒冲突。
pub fn task_dir_for(root: &Path, input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "task".into());
    let seq = TASK_SEQ.fetch_add(1, Ordering::Relaxed);
    root.join(format!("{:013}-{seq:06}-{}", now_ms(), sanitize(&stem)))
}

pub fn task_name(input: &Path) -> String {
    input
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "未命名".into())
}

/// 任务运行参数快照路径：`<task_dir>/task_run_settings.json`。
pub fn task_run_settings_path(task_dir: &Path) -> PathBuf {
    task_dir.join(TASK_RUN_SETTINGS_FILE)
}

/// 原子写入任务运行参数快照（临时文件 + fsync + rename）。
pub fn save_task_run_settings(task_dir: &Path, run: &RunSettings) -> Result<(), OcrError> {
    use std::io::Write as _;

    std::fs::create_dir_all(task_dir)
        .map_err(|e| OcrError::Store(format!("无法创建任务目录 {}：{e}", task_dir.display())))?;
    let path = task_run_settings_path(task_dir);
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = std::fs::File::create(&tmp)
            .map_err(|e| OcrError::Store(format!("写入 {} 失败：{e}", tmp.display())))?;
        serde_json::to_writer_pretty(&mut f, run)
            .map_err(|e| OcrError::Store(format!("序列化任务运行参数失败：{e}")))?;
        f.write_all(b"\n")
            .map_err(|e| OcrError::Store(format!("写入 {} 失败：{e}", tmp.display())))?;
        f.sync_all()
            .map_err(|e| OcrError::Store(format!("同步 {} 失败：{e}", tmp.display())))?;
    }
    std::fs::rename(&tmp, &path)
        .map_err(|e| OcrError::Store(format!("替换 {} 失败：{e}", path.display())))?;
    Ok(())
}

/// 读取任务运行参数快照；文件缺失或损坏时返回 `None`，由调用方回退 manifest。
pub fn load_task_run_settings(task_dir: &Path) -> Option<RunSettings> {
    let bytes = std::fs::read(task_run_settings_path(task_dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 旧任务缺少运行参数快照时，从 manifest 已有字段恢复，其余使用默认值。
pub fn run_settings_from_manifest(manifest: &Manifest) -> RunSettings {
    let mut run = RunSettings {
        mode: manifest.mode,
        target_language: manifest.target_language.clone(),
        fps: manifest.fps,
        dedup_mode: manifest.dedup_mode,
        stitch_width: manifest.stitch_width,
        batch_size: manifest.batch_size,
        ..RunSettings::default()
    };
    if let Some(enabled) = manifest.vad_enabled {
        run.vad.enabled = enabled;
    }
    if let Some(thresh) = manifest.pixel_diff_thresh {
        run.pixel_diff_thresh = thresh;
    }
    if let Some(min_duration) = manifest.min_duration_ms {
        run.min_duration_ms = min_duration;
    }
    if let Some(mode) = manifest.end_time_mode.as_deref() {
        run.end_time_mode = match mode {
            "last_frame" => EndTimeMode::LastFrame,
            "next_frame" => EndTimeMode::NextFrame,
            _ => run.end_time_mode,
        };
    }
    run
}

/// 由设置 + 单任务参数构造 core 配置；区域锚点转换失败时向上返回配置错误。
#[allow(clippy::too_many_arguments)]
pub fn build_run_config(
    input: Option<PathBuf>,
    roi: Option<ocr_core::types::Roi>,
    primary_alignment: ocr_core::types::SubtitleAlignment,
    secondary_roi: Option<ocr_core::types::Roi>,
    secondary_alignment: ocr_core::types::SubtitleAlignment,
    primary_wrap: ocr_core::types::SubtitleWrap,
    secondary_wrap: ocr_core::types::SubtitleWrap,
    regions: Vec<crate::dto::SubtitleRegionDto>,
    run: &crate::dto::RunSettings,
    export: &crate::dto::ExportSettings,
    api: &crate::dto::ApiSettings,
    task_dir: Option<PathBuf>,
    resume_dir: Option<PathBuf>,
    output: Option<PathBuf>,
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
    pgs_subtitle_index: Option<usize>,
) -> Result<RunConfig, OcrError> {
    let regions = regions
        .iter()
        .map(|region| {
            region.to_config_with_expand(
                f64::from(run.anchor_expand_x),
                f64::from(run.anchor_expand_y),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RunConfig {
        input,
        roi,
        primary_alignment,
        secondary_roi,
        secondary_alignment,
        primary_wrap,
        secondary_wrap,
        regions,
        mode: run.mode,
        target_language: run.target_language.clone(),
        fps: run.fps,
        text_det_dedup: run.text_det_dedup,
        pixel_diff_thresh: run.pixel_diff_thresh,
        min_duration_ms: run.min_duration_ms,
        end_time_mode: run.end_time_mode,
        min_gap_ms: run.min_gap_ms,
        anchor_expand_x: run.anchor_expand_x,
        anchor_expand_y: run.anchor_expand_y,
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
        proxy_url: api.proxy_url_opt(),
        ffmpeg_path: ffmpeg,
        ffprobe_path: ffprobe,
        pgs_subtitle_index,
        dry_run: false,
        vad: run.vad.clone(),
    })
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
        failed_batch_indices: report.failed_batch_indices.clone(),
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

#[derive(Debug, Clone, Copy)]
struct ResumableProgressSummary {
    batches_done: usize,
    batches_total: usize,
    frames_kept: usize,
    incomplete: bool,
}

fn summarize_resumable_dir(
    dir: &Path,
    manifest: &ocr_core::types::Manifest,
) -> ResumableProgressSummary {
    let Ok(store) = TaskStore::open(dir) else {
        return ResumableProgressSummary {
            batches_done: 0,
            batches_total: 0,
            frames_kept: 0,
            incomplete: false,
        };
    };
    let records = store.load_results().map(|(r, _)| r).unwrap_or_default();
    let batch_size = manifest.batch_size.max(1) as usize;
    let primary_frames = manifest.frames.len();
    let primary_total = primary_frames.div_ceil(batch_size);
    // 与 ocr-core 续跑判定完全一致：模式/items/首尾 id 均匹配才算已完成。
    let primary_done = count_valid_batches(manifest, &records);

    let secondary_dir = dir.join("secondary");
    let has_secondary_manifest = secondary_dir.join(ocr_core::MANIFEST_FILE).is_file();
    let is_dual = manifest.pgs_subtitle_index.is_none()
        && (manifest.secondary_roi.is_some() || has_secondary_manifest);

    if !is_dual {
        return ResumableProgressSummary {
            batches_done: primary_done,
            batches_total: primary_total,
            frames_kept: primary_frames,
            incomplete: primary_frames > 0 && primary_done < primary_total,
        };
    }

    if has_secondary_manifest {
        if let Ok(sec_store) = TaskStore::open(&secondary_dir) {
            if let Ok(sec_manifest) = sec_store.load_manifest() {
                let sec_records = sec_store.load_results().map(|(r, _)| r).unwrap_or_default();
                let sec_batch_size = sec_manifest.batch_size.max(1) as usize;
                let sec_frames = sec_manifest.frames.len();
                let sec_total = sec_frames.div_ceil(sec_batch_size);
                let sec_done = count_valid_batches(&sec_manifest, &sec_records);

                let total_frames = primary_frames + sec_frames;
                let primary_incomplete = primary_frames > 0 && primary_done < primary_total;
                let secondary_incomplete = sec_frames > 0 && sec_done < sec_total;
                return ResumableProgressSummary {
                    batches_done: primary_done + sec_done,
                    batches_total: primary_total + sec_total,
                    frames_kept: total_frames,
                    incomplete: total_frames > 0 && (primary_incomplete || secondary_incomplete),
                };
            }
        }
    }

    // 双框任务但副框尚未写出 manifest.json：副框尚未完成抽帧/识别，仍需出现在可续跑列表中。
    ResumableProgressSummary {
        batches_done: primary_done,
        batches_total: primary_total,
        frames_kept: primary_frames,
        incomplete: true,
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
        if !dir.is_dir() || dir.join(COMPLETED_MARKER).is_file() {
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
        let summary = summarize_resumable_dir(&dir, &manifest);
        if !summary.incomplete {
            continue;
        }
        let secondary_roi = manifest
            .secondary_roi
            .map(crate::dto::RoiDto::from)
            .or_else(|| {
                let sec_dir = dir.join("secondary");
                sec_dir
                    .join(ocr_core::MANIFEST_FILE)
                    .is_file()
                    .then(|| TaskStore::open(&sec_dir).ok())
                    .flatten()
                    .and_then(|s| s.load_manifest().ok())
                    .map(|m| crate::dto::RoiDto::from(m.roi))
            });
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
        // 优先加载任务创建/启动时固化的运行参数快照；旧任务回退 manifest 字段。
        let run =
            load_task_run_settings(&dir).unwrap_or_else(|| run_settings_from_manifest(&manifest));
        out.push(ResumableTaskDto {
            task_id: dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            task_dir: dir.display().to_string(),
            video_path: manifest.video.path.display().to_string(),
            name,
            mode: manifest.mode,
            target_language: manifest.target_language.clone(),
            primary_alignment: manifest.primary_alignment,
            secondary_roi,
            secondary_alignment: manifest.secondary_alignment,
            primary_wrap: manifest.primary_wrap.clone(),
            secondary_wrap: manifest.secondary_wrap.clone(),
            regions: manifest
                .regions
                .iter()
                .map(crate::dto::SubtitleRegionDto::from_config)
                .collect(),
            pgs_subtitle_index: manifest.pgs_subtitle_index,
            run,
            batches_done: summary.batches_done,
            batches_total: summary.batches_total,
            frames_kept: summary.frames_kept,
            status: TaskStatus::Paused,
        });
    }
    out.sort_by(|a, b| a.task_dir.cmp(&b.task_dir));
    out
}

/// 把可续跑扫描结果还原为内存队列任务（`list_resumable_tasks` 与单测共用）。
pub fn task_from_resumable(item: &ResumableTaskDto) -> TaskDto {
    TaskDto {
        task_id: item.task_id.clone(),
        path: item.video_path.clone(),
        name: item.name.clone(),
        status: TaskStatus::Paused,
        task_dir: item.task_dir.clone(),
        roi: None,
        primary_alignment: item.primary_alignment,
        secondary_roi: item.secondary_roi.clone(),
        secondary_alignment: item.secondary_alignment,
        primary_wrap: item.primary_wrap.clone(),
        secondary_wrap: item.secondary_wrap.clone(),
        regions: item.regions.clone(),
        pgs_subtitle_index: item.pgs_subtitle_index,
        run: item.run.clone(),
        export: ExportSettings::default(),
        progress: TaskProgress {
            frames_extracted: 0,
            frames_kept: item.frames_kept as u64,
            batches_done: item.batches_done,
            batches_total: item.batches_total,
            tokens: 0,
            resumed_from: (item.batches_done > 0).then_some(item.batches_done),
            ..Default::default()
        },
        aspect_deviation_percent: None,
        srt_path: None,
        subtitle_count: None,
        failed_rows: None,
        batch_errors: None,
        error: None,
        resumable: true,
    }
}

/// 队列调度：空闲且允许自动推进时，串行启动下一条等待任务。
/// 任务结束（完成/失败/暂停）后由 `run_task` 再次调用，实现自动推进。
pub fn pump(app: &AppHandle, state: &Arc<AppState>) {
    loop {
        let Some((task, run_id)) = state.claim_next_waiting() else {
            return;
        };
        let settings = state.settings_snapshot();
        let prepared = cfg_for_queued_task(&task, &settings).and_then(|cfg| {
            save_task_run_settings(Path::new(&task.task_dir), &task.run)?;
            Ok(cfg)
        });
        let cfg = match prepared {
            Ok(cfg) => cfg,
            Err(err) => {
                let ipc = IpcError::from(err);
                if state.finish_with_error_if(&task.task_id, run_id, ipc.clone()) {
                    log(
                        app,
                        state,
                        "error",
                        Some(&task.task_id),
                        Some("task"),
                        &format!("任务配置无效：{ipc}"),
                    );
                    emit_state(app, state, &task.task_id);
                }
                // 配置失败不得留下卡死的 active：清空后继续调度下一条等待任务。
                if !state.clear_active_if(&task.task_id, run_id) {
                    return;
                }
                continue;
            }
        };
        // 认领即进入 probing：立即推送状态，避免前端在首个进度事件前一直显示「等待」。
        emit_state(app, state, &task.task_id);
        let app2 = app.clone();
        let state2 = state.clone();
        let id = task.task_id.clone();
        tauri::async_runtime::spawn(async move {
            run_task(app2, state2, id, run_id, cfg).await;
        });
        return;
    }
}

/// 队列任务配置：任务目录已有完整 manifest 即走断点续跑。
///
/// 重启恢复任务可能没有 ROI；只有 manifest 存在时 `resume_dir` 才能让
/// `RunConfig::validate` 跳过 input/roi 校验，因此这里必须以磁盘状态为准。
pub fn cfg_for_queued_task(task: &TaskDto, settings: &Settings) -> Result<RunConfig, OcrError> {
    let has_manifest = Path::new(&task.task_dir)
        .join(ocr_core::MANIFEST_FILE)
        .is_file();
    cfg_from_task(task, settings, has_manifest)
}

/// 在后台任务中执行一次流水线，结束后清空 active 并推进队列。
pub async fn run_task(
    app: AppHandle,
    state: Arc<AppState>,
    task_id: String,
    run_id: u64,
    cfg: RunConfig,
) {
    run_task_inner(&app, &state, &task_id, run_id, cfg).await;
    // 旧执行器（暂停后已继续）不得清空新执行器的 active，也不得重复推进队列。
    if state.clear_active_if(&task_id, run_id) {
        pump(&app, &state);
    }
}

async fn run_task_inner(
    app: &AppHandle,
    state: &Arc<AppState>,
    task_id: &str,
    run_id: u64,
    cfg: RunConfig,
) {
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
    // 等信号量期间可能已被暂停/继续（run_id 变化）：取消或过期都不再执行。
    if cancel.load(Ordering::SeqCst) || state.run_id(task_id) != Some(run_id) {
        return;
    }

    let resume_from = cfg.resume_dir.as_ref().and_then(|dir| {
        let store = TaskStore::open(dir).ok()?;
        let manifest = store.load_manifest().ok()?;
        Some(summarize_resumable_dir(dir, &manifest).batches_done)
    });
    if let Some(n) = resume_from {
        state.update_task_if(task_id, run_id, |t| t.progress.resumed_from = Some(n));
    }
    let resumed_from = resume_from.unwrap_or(0);
    let resumed_opt = (resumed_from > 0).then_some(resumed_from);

    let model = cfg.api.model.clone();
    let model_for_events = model.clone();
    let throttle = Arc::new(Mutex::new(Throttle::new()));
    let last_decoder = Arc::new(Mutex::new(None::<String>));
    let last_status = Arc::new(Mutex::new(None::<TaskStatus>));
    let progress_app = app.clone();
    let progress_state = state.clone();
    let progress_task = task_id.to_string();
    let progress_cancel = cancel.clone();
    let hooks = PipelineHooks {
        progress: Some(Arc::new(move |ev: &ProgressEvent| {
            // 暂停后、或任务已被移除/继续（run_id 变化）时，旧执行器不得再改状态或发事件。
            if progress_cancel.load(Ordering::SeqCst)
                || progress_state.run_id(&progress_task) != Some(run_id)
            {
                return;
            }
            let stage = ev.stage.as_str();
            let decoder = {
                let mut last = last_decoder.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(value) = &ev.decoder {
                    *last = Some(value.clone());
                }
                last.clone()
            };
            progress_state.update_progress_if(
                &progress_task,
                run_id,
                TaskProgress {
                    frames_extracted: ev.frames_extracted,
                    frames_kept: ev.frames_kept as u64,
                    batches_done: ev.batches_done,
                    batches_total: ev.batches_total,
                    tokens: ev.tokens,
                    prompt_tokens: ev.prompt_tokens,
                    completion_tokens: ev.completion_tokens,
                    resumed_from: resumed_opt,
                    failed_batches: ev.failed_batches,
                    failed_batch_indices: ev.failed_batch_indices.clone(),
                    model: Some(model_for_events.clone()),
                    decoder: decoder.clone(),
                },
            );
            // 阶段切换立即同步状态，避免前端在「等待」上停留。
            if ev.stage != PipelineStage::Done {
                let status = status_for_stage(ev.stage);
                progress_state.set_status_if(&progress_task, run_id, status);
                let changed = {
                    let mut last = last_status.lock().unwrap_or_else(|e| e.into_inner());
                    if *last != Some(status) {
                        *last = Some(status);
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    emit_state(&progress_app, &progress_state, &progress_task);
                }
            }
            // 结构化实时日志：阶段摘要 + 每批完成/失败/重试。
            if let Some(message) = &ev.message {
                let level = if ev.batch_failed { "error" } else { "info" };
                log(
                    &progress_app,
                    &progress_state,
                    level,
                    Some(&progress_task),
                    Some(stage),
                    message,
                );
                if let Some(index) = ev.batch_index.filter(|_| !ev.batch_failed) {
                    let requests = ev.batch_requests.unwrap_or(1);
                    let splits = ev.batch_splits.unwrap_or(0);
                    let retries = ev.batch_retries.unwrap_or(0);
                    if splits > 0 || retries > 0 || requests > 1 {
                        let mut reasons = Vec::new();
                        if splits > 0 {
                            reasons.push(format!("拆批 {splits} 次"));
                        }
                        if retries > 0 {
                            reasons.push(format!("重试 {retries} 次"));
                        }
                        let detail = if reasons.is_empty() {
                            format!("{requests} 次请求")
                        } else {
                            format!("{requests} 次请求（{}）", reasons.join("，"))
                        };
                        log(
                            &progress_app,
                            &progress_state,
                            "warn",
                            Some(&progress_task),
                            Some(stage),
                            &format!("recognize 批次 #{} 经 {detail} 成功", index + 1),
                        );
                    }
                }
            }
            let emit = throttle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .check(stage);
            if emit {
                let payload_status = if ev.stage == PipelineStage::Done {
                    if ev.failed_batches > 0 {
                        TaskStatus::Partial
                    } else {
                        TaskStatus::Done
                    }
                } else {
                    status_for_stage(ev.stage)
                };
                let payload = ProgressPayload {
                    task_id: progress_task.clone(),
                    stage: stage.to_string(),
                    status: payload_status,
                    frames_extracted: ev.frames_extracted,
                    frames_kept: ev.frames_kept as u64,
                    batches_done: ev.batches_done,
                    batches_total: ev.batches_total,
                    tokens: ev.tokens,
                    prompt_tokens: ev.prompt_tokens,
                    completion_tokens: ev.completion_tokens,
                    resumed_from: resumed_opt,
                    message: ev.message.clone(),
                    failed_batches: ev.failed_batches,
                    failed_batch_indices: ev.failed_batch_indices.clone(),
                    model: Some(model_for_events.clone()),
                    decoder,
                };
                let _ = progress_app.emit(EVENT_PROGRESS, &payload);
            }
        })),
        cancel: Some(cancel),
    };

    if state.run_id(task_id) != Some(run_id) {
        return;
    }
    let video_name = state
        .task(task_id)
        .map(|t| t.name)
        .unwrap_or_else(|| task_id.to_string());
    let decode_plan = ocr_core::ffmpeg::HwAccel::candidates()
        .iter()
        .map(|hw| hw.label())
        .collect::<Vec<_>>()
        .join(" → ");
    if let Some(index) = cfg.pgs_subtitle_index {
        log(
            app,
            state,
            "info",
            Some(task_id),
            Some("task"),
            &format!(
                "开始执行：{video_name}，模型 {model}，使用内封 PGS 字幕轨 #{index} 直出 OCR（免视频抽帧）"
            ),
        );
    } else {
        log(
            app,
            state,
            "info",
            Some(task_id),
            Some("task"),
            &format!("开始执行：{video_name}，模型 {model}，解码器策略 {decode_plan}"),
        );
    }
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
    if cfg.pgs_subtitle_index.is_some() {
        log(
            app,
            state,
            "info",
            Some(task_id),
            Some("task"),
            "框区：PGS 直出模式，不启用主/副框区",
        );
    } else if cfg.secondary_roi.is_some() {
        log(
            app,
            state,
            "info",
            Some(task_id),
            Some("task"),
            &format!(
                "双框区：主框 {} + 副框 {}（副框独立输出）",
                cfg.primary_alignment, cfg.secondary_alignment
            ),
        );
    } else {
        log(
            app,
            state,
            "info",
            Some(task_id),
            Some("task"),
            &format!("单框区：主框 {}（未启用副框区）", cfg.primary_alignment),
        );
    }

    // 清理可能残留的旧完成标记（例如同一目录重新运行/续跑）。
    if let Some(dir) = cfg.resume_dir.as_ref().or(cfg.task_dir.as_ref()) {
        let _ = std::fs::remove_file(dir.join(COMPLETED_MARKER));
    }

    let result = ocr_core::pipeline::run_with(&cfg, hooks).await;
    // 旧执行器收尾（例如用户已暂停后继续）不得覆写新条目。
    if state.run_id(task_id) != Some(run_id) {
        return;
    }
    match result {
        Ok(report) => {
            let dto = report_to_dto(&report);
            if !state.finish_with_report_if(task_id, run_id, dto.clone()) {
                return;
            }
            // 仅当完整导出 SRT 成功且无批/行级失败时，写入 `.completed` 标记并按开关清理 `frames/`。
            let report_for_finalize = report.clone();
            let auto_clean = state.settings_snapshot().auto_clean_frames;
            if let Ok((_, info_msg, warn_msg)) = tokio::task::spawn_blocking(move || {
                finalize_completed_dir(&report_for_finalize, auto_clean)
            })
            .await
            {
                if let Some(msg) = info_msg {
                    log(app, state, "info", Some(task_id), Some("task"), &msg);
                }
                if let Some(msg) = warn_msg {
                    log(app, state, "warn", Some(task_id), Some("task"), &msg);
                }
            }
            let done = dto.batches_done();
            let output = report
                .output
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<未生成>".into());
            let text = if report.cancelled {
                format!(
                    "已暂停：完成 {}/{} 批，已保留已完成批次，可随时续跑",
                    done, report.batches_total
                )
            } else if report.batch_errors > 0 {
                format!(
                    "部分失败：{} 批失败（可续跑补齐），导出 {} 条字幕，{} token，总耗时 {} ms，输出 {}",
                    report.batch_errors,
                    report.segments_exported,
                    report.usage.total_tokens,
                    report.total.as_millis(),
                    output
                )
            } else {
                format!(
                    "完成：{} 条字幕，{} token，总耗时 {} ms，输出 {}",
                    report.segments_exported,
                    report.usage.total_tokens,
                    report.total.as_millis(),
                    output
                )
            };
            log(app, state, "info", Some(task_id), Some("task"), &text);
            emit_state(app, state, task_id);
            let final_status = state
                .task(task_id)
                .map(|t| t.status)
                .unwrap_or(TaskStatus::Done);
            let final_decoder = state.task(task_id).and_then(|t| t.progress.decoder);
            let _ = app.emit(
                EVENT_PROGRESS,
                &ProgressPayload {
                    task_id: task_id.to_string(),
                    stage: "done".into(),
                    status: final_status,
                    frames_extracted: report.frames_extracted,
                    frames_kept: report.frames_kept,
                    batches_done: done,
                    batches_total: report.batches_total,
                    tokens: report.usage.total_tokens,
                    prompt_tokens: report.usage.prompt_tokens,
                    completion_tokens: report.usage.completion_tokens,
                    resumed_from: resumed_opt,
                    message: Some(text),
                    failed_batches: report.batch_errors,
                    failed_batch_indices: report.failed_batch_indices.clone(),
                    model: Some(model),
                    decoder: final_decoder,
                },
            );
        }
        Err(err) => {
            let ipc = IpcError::from(err);
            if !state.finish_with_error_if(task_id, run_id, ipc.clone()) {
                return;
            }
            log(
                app,
                state,
                "error",
                Some(task_id),
                Some("task"),
                &format!("执行失败：{ipc}"),
            );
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
            progress: Some(task.progress),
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
        // 统一在日志出口脱敏，避免第三方错误体回显明文 api_key。
        text: crate::dto::redact_secret(text, &state.settings_snapshot().api.api_key),
    };
    state.push_log(entry.clone());
    let _ = app.emit(EVENT_LOG, &entry);
}

/// 判断流水线是否完全成功：未取消、无整批失败、无单行失败且已生成 SRT 文件。
pub fn is_fully_succeeded(report: &ocr_core::pipeline::PipelineReport) -> bool {
    !report.cancelled
        && report.batch_errors == 0
        && report.failed_rows == 0
        && report.output.as_ref().is_some_and(|p| p.is_file())
}

/// 完全成功后写入 `.completed` 标记；仅在完全成功且 `auto_clean_frames == true` 时清理 `frames/` 与 `secondary/frames/`。
pub fn finalize_completed_dir(
    report: &ocr_core::pipeline::PipelineReport,
    auto_clean_frames: bool,
) -> (bool, Option<String>, Option<String>) {
    if !is_fully_succeeded(report) {
        return (false, None, None);
    }
    let mut warn_msg = std::fs::write(report.task_dir.join(COMPLETED_MARKER), b"completed\n")
        .err()
        .map(|e| format!("写入完成标记失败：{e}"));
    let mut info_msg = None;
    if auto_clean_frames {
        let mut cleaned = false;
        for frames_dir in [
            report.task_dir.join("frames"),
            report.task_dir.join("secondary").join("frames"),
        ] {
            if frames_dir.is_dir() {
                match std::fs::remove_dir_all(&frames_dir) {
                    Ok(()) => {
                        cleaned = true;
                    }
                    Err(e) => {
                        let msg = format!("自动清理关键帧失败：{e}");
                        warn_msg = Some(match warn_msg {
                            Some(prev) => format!("{prev}；{msg}"),
                            None => msg,
                        });
                    }
                }
            }
        }
        if cleaned {
            info_msg =
                Some("已自动清理关键帧缓存（保留 manifest.json / results.jsonl）".to_string());
        }
    }
    (true, info_msg, warn_msg)
}

/// 由任务信息构造新的执行配置（resume 时只带目录与设置）。
pub fn cfg_from_task(
    task: &TaskDto,
    settings: &Settings,
    resume: bool,
) -> Result<RunConfig, OcrError> {
    let task_dir = PathBuf::from(&task.task_dir);
    let api = settings.effective_api();
    let output = match settings.output_policy {
        OutputPolicy::VideoDir => None,
        OutputPolicy::TaskDir => Some(task_dir.join("output.srt")),
    };
    let secondary_roi = task.secondary_roi.as_ref().map(|r| r.to_roi());
    if resume {
        build_run_config(
            None,
            None,
            task.primary_alignment,
            secondary_roi,
            task.secondary_alignment,
            task.primary_wrap.clone(),
            task.secondary_wrap.clone(),
            task.regions.clone(),
            &task.run,
            &task.export,
            &api,
            None,
            Some(task_dir.clone()),
            output.clone(),
            settings.ffmpeg_pathbuf(),
            settings.ffprobe_pathbuf(),
            task.pgs_subtitle_index,
        )
    } else {
        build_run_config(
            Some(PathBuf::from(&task.path)),
            task.roi.as_ref().map(|r| r.to_roi()),
            task.primary_alignment,
            secondary_roi,
            task.secondary_alignment,
            task.primary_wrap.clone(),
            task.secondary_wrap.clone(),
            task.regions.clone(),
            &task.run,
            &task.export,
            &api,
            Some(task_dir.clone()),
            None,
            output,
            settings.ffmpeg_pathbuf(),
            settings.ffprobe_pathbuf(),
            task.pgs_subtitle_index,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{ExportSettings, RoiDto, RunSettings, SubtitleRegionDto};
    use ocr_core::config::EndTimeMode;
    use ocr_core::types::{
        BatchRecord, FrameEntry, Manifest, OcrMode, Roi, SubtitleItem, VideoMeta,
    };
    use ocr_core::vad::VadConfig;
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-runner-{tag}-{}-{}-{}",
            std::process::id(),
            now_ms(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manifest_with(batch_size: usize, frames: usize) -> Manifest {
        let entries: Vec<FrameEntry> = (1..=frames as u32)
            .map(|id| FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: (id as u64 + 1) * 1000,
                image: PathBuf::from(format!("frames/{id:06}.jpg")),
            })
            .collect();
        Manifest::new(
            VideoMeta {
                path: PathBuf::from("/videos/ep1.mp4"),
                width: 1920,
                height: 1080,
                duration_ms: 60_000,
                fps: 30.0,
                bit_depth: Some(8),
                codec: Some("h264".into()),
                pix_fmt: Some("yuv420p".into()),
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            ocr_core::types::DedupMode::Iou,
            1280,
            batch_size as u32,
            entries,
        )
    }

    /// 构造与 core `record_in_manifest` 完全匹配的有效记录。
    fn valid_record(manifest: &Manifest, index: usize) -> BatchRecord {
        let chunk: Vec<&FrameEntry> = manifest
            .frames
            .chunks(manifest.batch_size.max(1) as usize)
            .nth(index)
            .map(|c| c.iter().collect())
            .unwrap_or_default();
        BatchRecord {
            batch_index: index as u32,
            first_id: chunk.first().map(|f| f.id).unwrap_or(0),
            last_id: chunk.last().map(|f| f.id).unwrap_or(0),
            mode: manifest.mode,
            attempts: 1,
            items: chunk
                .iter()
                .map(|f| SubtitleItem {
                    id: f.id,
                    zh: format!("第{}行", f.id),
                    en: String::new(),
                })
                .collect(),
        }
    }

    fn task_for(dir: &Path, roi: Option<RoiDto>) -> TaskDto {
        TaskDto {
            task_id: dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            path: "/videos/ep1.mp4".into(),
            name: "ep1.mp4".into(),
            status: TaskStatus::Waiting,
            task_dir: dir.display().to_string(),
            roi,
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
        let b = task_dir_for(&root, Path::new("/videos/第一集:01?.mp4"));
        let name = a.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.ends_with("-第一集_01_"), "{name}");
        assert!(!name.contains('/'));
        assert!(a.starts_with(&root));
        // 同毫秒批量导入也不得冲突（全局序号兜底）。
        assert_ne!(a, b);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn settings_with_valid_api() -> Settings {
        let mut settings = Settings::default();
        settings.api.base_url = "https://example.com/v1".into();
        settings.api.api_key = "sk-test-123456".into();
        settings.api.model = "test-model".into();
        settings
    }

    #[test]
    fn queued_task_uses_manifest_to_decide_resume() {
        let root = temp_dir("resume-config");
        let dir = root.join("1700000000000-000001-ep1");
        let store = TaskStore::open(&dir).unwrap();
        let manifest = manifest_with(18, 40);
        store.save_manifest(&manifest).unwrap();
        let settings = settings_with_valid_api();

        // 重启恢复任务没有 ROI：有 manifest 时必须走续跑，否则 validate 必败。
        let task = task_for(&dir, None);
        let cfg = cfg_for_queued_task(&task, &settings).unwrap();
        assert_eq!(cfg.resume_dir.as_deref(), Some(dir.as_path()));
        assert!(cfg.input.is_none());
        assert!(cfg.roi.is_none());
        cfg.validate().expect("manifest 续跑配置应通过校验");

        // 同会话暂停任务带 ROI，也必须以磁盘 manifest 为准走续跑，避免重抽帧。
        let task_with_roi = task_for(
            &dir,
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        let cfg = cfg_for_queued_task(&task_with_roi, &settings).unwrap();
        assert_eq!(cfg.resume_dir.as_deref(), Some(dir.as_path()));
        assert!(cfg.roi.is_none());

        // 尚无 manifest（抽帧中途暂停）：只能新跑，保留 input/roi。
        let fresh = root.join("1700000000001-000002-fresh");
        let task = task_for(
            &fresh,
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        let cfg = cfg_for_queued_task(&task, &settings).unwrap();
        assert!(cfg.resume_dir.is_none());
        assert!(cfg.input.is_some());
        assert!(cfg.roi.is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resumable_scan_counts_only_valid_batches() {
        let root = temp_dir("resume");
        let dir = root.join("1700000000000-000001-ep1");
        let store = TaskStore::open(&dir).unwrap();
        let manifest = manifest_with(18, 40).with_target_language(Some("韩语".into()));
        store.save_manifest(&manifest).unwrap();
        store.append_result(&valid_record(&manifest, 0)).unwrap();
        // 空 items / 模式不符 / 越界记录均不得计入进度。
        let mut empty = valid_record(&manifest, 1);
        empty.items.clear();
        store.append_result(&empty).unwrap();
        let mut wrong_mode = valid_record(&manifest, 1);
        wrong_mode.mode = OcrMode::Zh;
        store.append_result(&wrong_mode).unwrap();
        let mut out_of_range = valid_record(&manifest, 1);
        out_of_range.batch_index = 99;
        store.append_result(&out_of_range).unwrap();

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1, "{list:?}");
        let item = &list[0];
        assert_eq!(item.batches_done, 1);
        assert_eq!(item.batches_total, 3);
        assert_eq!(item.frames_kept, 40);
        assert_eq!(item.name, "ep1.mp4");
        assert_eq!(item.target_language.as_deref(), Some("韩语"));
        assert_eq!(item.status, TaskStatus::Paused);

        // 补齐剩余有效批次后，不再出现在可续跑列表。
        store.append_result(&valid_record(&manifest, 1)).unwrap();
        assert_eq!(read_resumable(&root)[0].batches_done, 2);
        store.append_result(&valid_record(&manifest, 2)).unwrap();
        assert!(read_resumable(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resumable_and_config_restore_pgs_track() {
        let root = temp_dir("resume-pgs");
        let dir = root.join("pgs-task");
        let store = TaskStore::open(&dir).unwrap();
        let manifest = manifest_with(18, 40).with_pgs_subtitle_index(Some(3));
        store.save_manifest(&manifest).unwrap();
        store.append_result(&valid_record(&manifest, 0)).unwrap();

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].pgs_subtitle_index, Some(3));

        let settings = settings_with_valid_api();
        let mut task = task_for(&dir, None);
        task.pgs_subtitle_index = Some(3);
        let cfg = cfg_for_queued_task(&task, &settings).unwrap();
        assert_eq!(cfg.resume_dir.as_deref(), Some(dir.as_path()));
        assert_eq!(cfg.pgs_subtitle_index, Some(3));
        cfg.validate().expect("PGS 续跑配置应通过校验");

        // 新跑任务也必须把 PGS 轨道透传给 core。
        let fresh = task_for(&root.join("pgs-fresh"), None);
        let mut fresh = fresh;
        fresh.pgs_subtitle_index = Some(2);
        let cfg = cfg_from_task(&fresh, &settings, false).unwrap();
        assert_eq!(cfg.pgs_subtitle_index, Some(2));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cfg_from_task_passes_dual_roi_alignment_and_active_profile_rpm() {
        use ocr_core::types::{SubtitleAlignment, SubtitleWrap};

        let root = temp_dir("dual-roi");
        let mut task = task_for(
            &root.join("dual"),
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        task.primary_alignment = SubtitleAlignment::An1;
        task.secondary_roi = Some(RoiDto {
            x: 0.1,
            y: 0.05,
            w: 0.8,
            h: 0.1,
        });
        task.secondary_alignment = SubtitleAlignment::An8;
        task.primary_wrap = SubtitleWrap::new("(", ")");
        task.secondary_wrap = SubtitleWrap::new("【", "】");

        let mut settings = Settings::default();
        settings.api.rpm = Some(30);
        let cfg = cfg_from_task(&task, &settings, false).unwrap();
        assert_eq!(cfg.primary_alignment, SubtitleAlignment::An1);
        assert_eq!(cfg.secondary_alignment, SubtitleAlignment::An8);
        assert_eq!(cfg.primary_wrap, SubtitleWrap::new("(", ")"));
        assert_eq!(cfg.secondary_wrap, SubtitleWrap::new("【", "】"));
        let secondary = cfg.secondary_roi.expect("副框区应透传");
        assert!((secondary.y - 0.05).abs() < f32::EPSILON);
        assert_eq!(cfg.api.rpm, Some(30));

        // 活跃配置档命中时，运行配置必须使用该档 API 与 RPM。
        settings.profiles.push(crate::dto::ProviderProfileDto {
            id: "p1".into(),
            name: "P1".into(),
            api: crate::dto::ApiSettings {
                base_url: "https://p1.example.com/v1".into(),
                api_key: "sk-p1-123456".into(),
                model: "model-p1".into(),
                rpm: Some(120),
                ..Default::default()
            },
            input_cost_per_million: None,
            output_cost_per_million: None,
            currency: "CNY".into(),
        });
        settings.active_ocr_profile_id = Some("p1".into());
        let cfg = cfg_from_task(&task, &settings, false).unwrap();
        assert_eq!(cfg.api.model, "model-p1");
        assert_eq!(cfg.api.rpm, Some(120));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_run_config_passes_phase3_settings_vad_and_region_anchors() {
        let root = temp_dir("phase3-config");
        let video = root.join("ep1.mp4");
        std::fs::write(&video, b"video").unwrap();
        let mut task = task_for(
            &root.join("phase3"),
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        task.path = video.display().to_string();
        let vad = VadConfig {
            enabled: true,
            threshold: 0.62,
            hysteresis: 0.21,
            min_speech_ms: 320,
            min_silence_ms: 140,
            pad_ms: 45,
        };
        task.run = RunSettings {
            fps: 8.0,
            iou_threshold: 0.75,
            mad_threshold: 0.03,
            stitch_width: 1536,
            batch_size: 12,
            text_det_dedup: false,
            pixel_diff_thresh: 42,
            min_duration_ms: 350,
            end_time_mode: EndTimeMode::LastFrame,
            min_gap_ms: 120,
            anchor_expand_x: 0.35,
            anchor_expand_y: 0.2,
            vad: vad.clone(),
            ..RunSettings::default()
        };
        let omitted: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "anchor": {
                "id": 1,
                "cx": 0.5,
                "cy": 0.88,
                "height": 0.06,
                "language": "zh"
            }
        }))
        .unwrap();
        let explicit: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r2",
            "slot": 2,
            "roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1},
            "anchor": {
                "id": 2,
                "cx": 0.4,
                "cy": 0.1,
                "height": 0.07,
                "language": "en",
                "dedup_expand_x": 0.5,
                "dedup_expand_y": 0.15
            }
        }))
        .unwrap();
        task.regions = vec![omitted, explicit];

        let settings = settings_with_valid_api();
        let cfg = cfg_from_task(&task, &settings, false).unwrap();
        assert_eq!(cfg.fps, 8.0);
        assert_eq!(cfg.dedup_iou_threshold, Some(0.75));
        assert_eq!(cfg.dedup_mad_threshold, Some(0.03));
        assert_eq!(cfg.stitch_width, 1536);
        assert_eq!(cfg.batch_size, 12);
        assert!(!cfg.text_det_dedup);
        assert_eq!(cfg.pixel_diff_thresh, 42);
        assert_eq!(cfg.min_duration_ms, 350);
        assert_eq!(cfg.end_time_mode, EndTimeMode::LastFrame);
        assert_eq!(cfg.min_gap_ms, 120);
        assert_eq!(cfg.anchor_expand_x, 0.35);
        assert_eq!(cfg.anchor_expand_y, 0.2);
        assert_eq!(cfg.vad, vad);
        cfg.validate().expect("Phase 3 配置应通过 core 校验");

        assert_eq!(cfg.regions.len(), 2);
        let anchor0 = cfg.regions[0].anchor.as_ref().expect("锚点应透传");
        assert_eq!(anchor0.id, 1);
        assert_eq!(anchor0.language.as_deref(), Some("zh"));
        assert!((anchor0.dedup_expand_x - f64::from(0.35_f32)).abs() < 1e-12);
        assert!((anchor0.dedup_expand_y - f64::from(0.2_f32)).abs() < 1e-12);

        let anchor1 = cfg.regions[1].anchor.as_ref().expect("锚点应透传");
        assert_eq!(anchor1.id, 2);
        assert_eq!(anchor1.language.as_deref(), Some("en"));
        assert!((anchor1.dedup_expand_x - 0.5).abs() < 1e-12);
        assert!((anchor1.dedup_expand_y - 0.15).abs() < 1e-12);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finalize_completed_dir_requires_zero_errors_and_exported_srt() {
        use ocr_core::pipeline::PipelineReport;

        let setup_dir = |tag: &str| {
            let dir = temp_dir(tag);
            let frames = dir.join("frames");
            std::fs::create_dir_all(&frames).unwrap();
            std::fs::write(frames.join("000001.jpg"), b"img").unwrap();
            let srt = dir.join("out.srt");
            std::fs::write(&srt, b"1\n00:00:01,000 --> 00:00:02,000\nhi\n").unwrap();
            (dir, frames, srt)
        };

        // 1) 完全成功且开启 auto_clean_frames：写入 .completed 并删除 frames/。
        let (dir1, frames1, srt1) = setup_dir("ok-clean");
        let ok_report = PipelineReport {
            task_dir: dir1.clone(),
            output: Some(srt1),
            ..Default::default()
        };
        let (marked, info, warn) = finalize_completed_dir(&ok_report, true);
        assert!(marked);
        assert!(info.is_some());
        assert!(warn.is_none());
        assert!(dir1.join(COMPLETED_MARKER).is_file());
        assert!(!frames1.exists());
        let _ = std::fs::remove_dir_all(&dir1);

        // 2) failed_rows > 0：不得写入 .completed，也不得删除 frames/。
        let (dir2, frames2, srt2) = setup_dir("failed-rows");
        let failed_rows_report = PipelineReport {
            task_dir: dir2.clone(),
            output: Some(srt2),
            failed_rows: 1,
            ..Default::default()
        };
        let (marked, _, _) = finalize_completed_dir(&failed_rows_report, true);
        assert!(!marked);
        assert!(!dir2.join(COMPLETED_MARKER).exists());
        assert!(frames2.is_dir());
        let _ = std::fs::remove_dir_all(&dir2);

        // 3) batch_errors > 0：不得写入 .completed，也不得删除 frames/。
        let (dir3, frames3, srt3) = setup_dir("batch-err");
        let batch_err_report = PipelineReport {
            task_dir: dir3.clone(),
            output: Some(srt3),
            batch_errors: 1,
            ..Default::default()
        };
        let (marked, _, _) = finalize_completed_dir(&batch_err_report, true);
        assert!(!marked);
        assert!(!dir3.join(COMPLETED_MARKER).exists());
        assert!(frames3.is_dir());
        let _ = std::fs::remove_dir_all(&dir3);

        // 4) cancelled 或缺少导出 SRT 文件：不得写入 .completed，也不得删除 frames/。
        let (dir4, frames4, _) = setup_dir("no-srt");
        let missing_srt_report = PipelineReport {
            task_dir: dir4.clone(),
            output: Some(dir4.join("missing.srt")),
            ..Default::default()
        };
        assert!(!finalize_completed_dir(&missing_srt_report, true).0);
        assert!(!dir4.join(COMPLETED_MARKER).exists());
        assert!(frames4.is_dir());
        let _ = std::fs::remove_dir_all(&dir4);

        // 5) 双框任务完全成功且 auto_clean_frames == true：同时清理 frames/ 与 secondary/frames/。
        let (dir5, frames5, srt5) = setup_dir("dual-clean");
        let sec_frames5 = dir5.join("secondary").join("frames");
        std::fs::create_dir_all(&sec_frames5).unwrap();
        std::fs::write(sec_frames5.join("000001.jpg"), b"img2").unwrap();
        let dual_ok_report = PipelineReport {
            task_dir: dir5.clone(),
            output: Some(srt5),
            ..Default::default()
        };
        let (marked, info, warn) = finalize_completed_dir(&dual_ok_report, true);
        assert!(marked);
        assert!(info.is_some());
        assert!(warn.is_none());
        assert!(!frames5.exists());
        assert!(!sec_frames5.exists());
        let _ = std::fs::remove_dir_all(&dir5);
    }

    #[test]
    fn resumable_scan_merges_dual_roi_and_restores_alignments() {
        use ocr_core::types::SubtitleAlignment;

        let root = temp_dir("resume-dual");
        let dir = root.join("1700000000000-000001-ep1");
        let sec_dir = dir.join("secondary");
        let store = TaskStore::open(&dir).unwrap();
        let sec_roi = Roi::new(0.1, 0.05, 0.8, 0.1);
        let primary_manifest = manifest_with(18, 40).with_dual_roi(
            SubtitleAlignment::An1,
            Some(sec_roi),
            SubtitleAlignment::An9,
        );
        store.save_manifest(&primary_manifest).unwrap();
        // 主框完成全部 3 批，但副框尚未生成 secondary/manifest.json → 仍应出现在可续跑列表。
        for i in 0..3 {
            store
                .append_result(&valid_record(&primary_manifest, i))
                .unwrap();
        }

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].primary_alignment, SubtitleAlignment::An1);
        assert_eq!(list[0].secondary_alignment, SubtitleAlignment::An9);
        assert!(list[0].secondary_roi.is_some());
        assert_eq!(list[0].batches_done, 3);
        assert_eq!(list[0].batches_total, 3);

        // 写入 secondary/manifest.json（2 批），完成第 0 批 → 合并为 4 / 5 批。
        let sec_store = TaskStore::open(&sec_dir).unwrap();
        let sec_manifest = manifest_with(18, 25);
        sec_store.save_manifest(&sec_manifest).unwrap();
        sec_store
            .append_result(&valid_record(&sec_manifest, 0))
            .unwrap();

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].batches_done, 4);
        assert_eq!(list[0].batches_total, 5);
        assert_eq!(list[0].frames_kept, 65);

        // 副框也补齐全部批次 → 主/副均已完成，不再出现在可续跑列表。
        sec_store
            .append_result(&valid_record(&sec_manifest, 1))
            .unwrap();
        assert!(read_resumable(&root).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    struct MockServer {
        base: String,
        hits: Arc<std::sync::atomic::AtomicUsize>,
        join: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.join.abort();
        }
    }

    async fn start_mock_server() -> MockServer {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let join = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let counter = counter.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let headers_end = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..headers_end]).to_string();
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    while buf.len() < headers_end + len {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    let content = serde_json::json!({
                        "items": [{ "id": 1, "zh": "后续", "en": "later" }]
                    })
                    .to_string();
                    let payload = serde_json::json!({
                        "choices": [{ "message": { "role": "assistant", "content": content } }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        MockServer {
            base: format!("http://{addr}"),
            hits,
            join,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_resume_preserves_phase3_run_settings() {
        use ocr_core::pipeline::{self, PipelineHooks};
        use ocr_core::types::{SubtitleAlignment, SubtitleRegionConfig, SubtitleWrap};

        let root = temp_dir("phase3-restart");
        let custom_vad = VadConfig {
            enabled: true,
            threshold: 0.62,
            hysteresis: 0.21,
            min_speech_ms: 320,
            min_silence_ms: 140,
            pad_ms: 45,
        };
        let snapshot = RunSettings {
            fps: 8.0,
            iou_threshold: 0.75,
            mad_threshold: 0.03,
            stitch_width: 1536,
            batch_size: 4,
            mode: OcrMode::Bilingual,
            target_language: Some("韩语".into()),
            text_det_dedup: false,
            pixel_diff_thresh: 42,
            min_duration_ms: 0,
            end_time_mode: EndTimeMode::LastFrame,
            min_gap_ms: 0,
            anchor_expand_x: 0.35,
            anchor_expand_y: 0.2,
            vad: custom_vad.clone(),
            ..RunSettings::default()
        };

        // ---- 场景 1：80ms 字幕在 min_duration_ms=0 / min_gap_ms=0 快照下续跑导出 ----
        let task_dir = root.join("1700000000000-000001-short");
        let store = TaskStore::open(&task_dir).unwrap();
        let frames_dir = task_dir.join("frames");
        std::fs::create_dir_all(&frames_dir).unwrap();
        let frame_img = image::RgbImage::from_pixel(64, 32, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=5u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            frame_img.save(task_dir.join(&rel)).unwrap();
            let (start, end) = if id == 1 {
                (1000, 1080)
            } else {
                (id as u64 * 1000, id as u64 * 1000 + 500)
            };
            frames.push(FrameEntry {
                id,
                start_ms: start,
                end_ms: end,
                image: rel,
            });
        }
        let video_path = root.join("ep1.mp4");
        std::fs::write(&video_path, b"video").unwrap();
        let mut manifest = Manifest::new(
            VideoMeta {
                path: video_path.clone(),
                width: 1920,
                height: 1080,
                duration_ms: 60_000,
                fps: 30.0,
                bit_depth: Some(8),
                codec: Some("h264".into()),
                pix_fmt: Some("yuv420p".into()),
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            snapshot.mode,
            snapshot.fps,
            snapshot.dedup_mode,
            snapshot.stitch_width,
            snapshot.batch_size,
            frames,
        )
        .with_target_language(snapshot.target_language.clone())
        .with_wrap(SubtitleWrap::default(), SubtitleWrap::default());
        // manifest 字段故意与快照冲突，证明恢复时优先使用 task_run_settings.json。
        manifest.vad_enabled = Some(false);
        manifest.pixel_diff_thresh = Some(7);
        manifest.min_duration_ms = Some(200);
        manifest.end_time_mode = Some("next_frame".into());
        store.save_manifest(&manifest).unwrap();
        let mut batch0 = valid_record(&manifest, 0);
        batch0.items[0].zh = "短字幕".into();
        batch0.items[0].en = "short".into();
        for item in batch0.items.iter_mut().skip(1) {
            item.zh.clear();
            item.en.clear();
        }
        store.append_result(&batch0).unwrap();
        save_task_run_settings(&task_dir, &snapshot).unwrap();

        let mock = start_mock_server().await;
        let mut settings = Settings::default();
        settings.api.base_url = format!("{}/v1", mock.base);
        settings.api.api_key = "sk-test-123456".into();
        settings.api.model = "mock-vl".into();
        settings.output_policy = OutputPolicy::TaskDir;
        // 全局设置改为完全不同的 Phase 3 参数，不得影响已有任务续跑。
        settings.run = RunSettings {
            fps: 1.0,
            stitch_width: 512,
            batch_size: 18,
            min_duration_ms: 300,
            min_gap_ms: 80,
            pixel_diff_thresh: 9,
            end_time_mode: EndTimeMode::NextFrame,
            anchor_expand_x: 0.1,
            anchor_expand_y: 0.05,
            vad: VadConfig::default(),
            ..RunSettings::default()
        };

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1, "应恢复 1 个未完成任务：{list:?}");
        let item = &list[0];
        assert_eq!(item.run.min_duration_ms, 0);
        assert_eq!(item.run.min_gap_ms, 0);
        assert_eq!(item.run.pixel_diff_thresh, 42);
        assert_eq!(item.run.end_time_mode, EndTimeMode::LastFrame);
        assert_eq!(item.run.vad, custom_vad);
        assert_eq!(item.frames_kept, 5);
        assert_eq!(item.batches_done, 1);
        assert_eq!(item.batches_total, 2);

        let task = task_from_resumable(item);
        assert_eq!(task.progress.frames_kept, 5);
        assert_eq!(task.progress.batches_done, 1);
        assert_eq!(task.progress.resumed_from, Some(1));
        let cfg = cfg_for_queued_task(&task, &settings).unwrap();
        assert_eq!(cfg.resume_dir.as_deref(), Some(task_dir.as_path()));
        assert!(cfg.input.is_none());
        assert!(cfg.roi.is_none());
        assert_eq!(cfg.min_duration_ms, 0);
        assert_eq!(cfg.min_gap_ms, 0);
        assert_eq!(cfg.pixel_diff_thresh, 42);
        assert_eq!(cfg.end_time_mode, EndTimeMode::LastFrame);
        assert_eq!(cfg.vad, custom_vad);
        assert_eq!(cfg.fps, 8.0);
        assert_eq!(cfg.stitch_width, 1536);
        assert_eq!(cfg.batch_size, 4);
        assert_eq!(cfg.target_language.as_deref(), Some("韩语"));
        assert!(!cfg.text_det_dedup);
        assert_eq!(cfg.anchor_expand_x, 0.35);
        assert_eq!(cfg.anchor_expand_y, 0.2);
        cfg.validate().expect("恢复后的 Phase 3 配置应通过校验");

        let report = pipeline::run_with(&cfg, PipelineHooks::default())
            .await
            .expect("续跑导出应成功");
        assert_eq!(report.frames_extracted, 0, "续跑必须复用已有帧，不得重抽帧");
        assert_eq!(report.frames_kept, 5);
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(
            report.batches_run,
            1,
            "batches_done={} total={} frames={} parsed={} failed={}",
            report.batches_skipped + report.batches_run,
            report.batches_total,
            report.frames_kept,
            report.items_parsed,
            report.failed_rows
        );
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
        let content = std::fs::read_to_string(task_dir.join("output.srt")).unwrap();
        assert!(
            content.contains("00:00:01,000 --> 00:00:01,080"),
            "80ms 字幕不得被默认 min_duration_ms=100 过滤：{content}"
        );
        assert!(content.contains("短字幕"), "{content}");
        assert_eq!(report.segments_exported, 2);

        // ---- 场景 2：双区域任务只完成首区域抽帧，重启后保留参数与锚点拓展并复用已有帧 ----
        let dual_dir = root.join("1700000000001-000002-dual");
        let dual_store = TaskStore::open(&dual_dir).unwrap();
        let dual_frames_dir = dual_dir.join("frames");
        std::fs::create_dir_all(&dual_frames_dir).unwrap();
        let mut dual_frames = Vec::new();
        for id in 1..=2u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            let bytes = format!("kept-primary-frame-{id}");
            std::fs::write(dual_dir.join(&rel), bytes).unwrap();
            dual_frames.push(FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: id as u64 * 1000 + 500,
                image: rel,
            });
        }
        let region1: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "anchor": {
                "id": 1,
                "cx": 0.5,
                "cy": 0.88,
                "height": 0.06,
                "language": "zh"
            }
        }))
        .unwrap();
        let region2: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r2",
            "slot": 2,
            "roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1},
            "anchor": {
                "id": 2,
                "cx": 0.4,
                "cy": 0.1,
                "height": 0.07,
                "language": "en",
                "dedup_expand_x": 0.5,
                "dedup_expand_y": 0.15
            }
        }))
        .unwrap();
        let dual_regions: Vec<SubtitleRegionConfig> = vec![
            region1
                .to_config_with_expand(f64::from(0.35_f32), f64::from(0.2_f32))
                .unwrap(),
            region2
                .to_config_with_expand(f64::from(0.35_f32), f64::from(0.2_f32))
                .unwrap(),
        ];
        let dual_run = RunSettings {
            fps: 6.0,
            stitch_width: 1280,
            batch_size: 4,
            mode: OcrMode::Bilingual,
            text_det_dedup: true,
            ..snapshot.clone()
        };
        let dual_video = root.join("dual.mp4");
        std::fs::write(&dual_video, b"video").unwrap();
        let mut dual_manifest = Manifest::new(
            VideoMeta {
                path: dual_video,
                width: 1920,
                height: 1080,
                duration_ms: 60_000,
                fps: 30.0,
                bit_depth: Some(8),
                codec: Some("h264".into()),
                pix_fmt: Some("yuv420p".into()),
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            dual_regions[0].roi,
            dual_run.mode,
            dual_run.fps,
            dual_run.dedup_mode,
            dual_run.stitch_width,
            dual_run.batch_size,
            dual_frames,
        )
        .with_dual_roi(
            SubtitleAlignment::An2,
            Some(dual_regions[1].roi),
            SubtitleAlignment::An8,
        )
        .with_regions(dual_regions.clone());
        dual_manifest.pixel_diff_thresh = Some(7);
        dual_manifest.end_time_mode = Some("next_frame".into());
        dual_manifest.min_duration_ms = Some(200);
        dual_manifest.vad_enabled = Some(false);
        dual_store.save_manifest(&dual_manifest).unwrap();
        // 首个区域识别批次已完成，但第二区域尚未抽帧（无 secondary/manifest.json）。
        dual_store
            .append_result(&valid_record(&dual_manifest, 0))
            .unwrap();
        save_task_run_settings(&dual_dir, &dual_run).unwrap();

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1, "双区域缺副框 manifest 仍应可续跑：{list:?}");
        let dual_item = &list[0];
        assert_eq!(dual_item.task_id, "1700000000001-000002-dual");
        assert_eq!(dual_item.frames_kept, 2);
        assert_eq!(dual_item.run.pixel_diff_thresh, 42);
        assert_eq!(dual_item.run.end_time_mode, EndTimeMode::LastFrame);
        assert_eq!(dual_item.run.vad, custom_vad);
        assert_eq!(dual_item.run.min_duration_ms, 0);
        assert_eq!(dual_item.run.min_gap_ms, 0);
        assert_eq!(dual_item.run.fps, 6.0);
        assert_eq!(dual_item.run.stitch_width, 1280);
        assert_eq!(dual_item.regions.len(), 2);

        let dual_task = task_from_resumable(dual_item);
        assert_eq!(dual_task.regions.len(), 2);
        let dual_cfg = cfg_for_queued_task(&dual_task, &settings).unwrap();
        assert_eq!(dual_cfg.resume_dir.as_deref(), Some(dual_dir.as_path()));
        assert!(dual_cfg.input.is_none());
        assert!(dual_cfg.roi.is_none());
        assert_eq!(dual_cfg.pixel_diff_thresh, 42);
        assert_eq!(dual_cfg.end_time_mode, EndTimeMode::LastFrame);
        assert_eq!(dual_cfg.vad, custom_vad);
        assert_eq!(dual_cfg.min_duration_ms, 0);
        assert_eq!(dual_cfg.min_gap_ms, 0);
        assert_eq!(dual_cfg.fps, 6.0);
        assert_eq!(dual_cfg.stitch_width, 1280);
        assert_eq!(dual_cfg.regions.len(), 2);
        let anchor0 = dual_cfg.regions[0]
            .anchor
            .as_ref()
            .expect("首区域锚点应保留");
        assert_eq!(anchor0.id, 1);
        assert!((anchor0.dedup_expand_x - f64::from(0.35_f32)).abs() < 1e-12);
        assert!((anchor0.dedup_expand_y - f64::from(0.2_f32)).abs() < 1e-12);
        let anchor1 = dual_cfg.regions[1]
            .anchor
            .as_ref()
            .expect("次区域锚点应保留");
        assert_eq!(anchor1.id, 2);
        assert!((anchor1.dedup_expand_x - 0.5).abs() < 1e-12);
        assert!((anchor1.dedup_expand_y - 0.15).abs() < 1e-12);
        dual_cfg.validate().expect("双区域恢复配置应通过校验");
        // 已有帧与 manifest 保持原样，续跑通过 resume_dir 复用，不重抽首区域。
        let validated = pipeline::load_and_validate_manifest(&dual_store, &dual_dir)
            .expect("已有帧应仍完整可复用");
        assert_eq!(validated.frames.len(), 2);
        for id in 1..=2u32 {
            let bytes = std::fs::read(dual_dir.join(format!("frames/{id:06}.jpg"))).unwrap();
            assert_eq!(bytes, format!("kept-primary-frame-{id}").into_bytes());
        }

        // ---- 场景 3：旧任务无快照时回退 manifest 字段 + RunSettings::default() ----
        let legacy_dir = root.join("1700000000002-000003-legacy");
        let legacy_store = TaskStore::open(&legacy_dir).unwrap();
        let legacy_frames_dir = legacy_dir.join("frames");
        std::fs::create_dir_all(&legacy_frames_dir).unwrap();
        let mut legacy_frames = Vec::new();
        for id in 1..=6u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            std::fs::write(legacy_dir.join(&rel), b"img").unwrap();
            legacy_frames.push(FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: id as u64 * 1000 + 500,
                image: rel,
            });
        }
        let mut legacy_manifest = Manifest::new(
            VideoMeta {
                path: root.join("legacy.mp4"),
                width: 1920,
                height: 1080,
                duration_ms: 60_000,
                fps: 30.0,
                bit_depth: Some(8),
                codec: Some("h264".into()),
                pix_fmt: Some("yuv420p".into()),
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            ocr_core::types::DedupMode::Iou,
            1280,
            4,
            legacy_frames,
        )
        .with_target_language(Some("日语".into()));
        legacy_manifest.vad_enabled = Some(true);
        legacy_manifest.pixel_diff_thresh = Some(42);
        legacy_manifest.min_duration_ms = Some(0);
        legacy_manifest.end_time_mode = Some("last_frame".into());
        legacy_store.save_manifest(&legacy_manifest).unwrap();
        legacy_store
            .append_result(&valid_record(&legacy_manifest, 0))
            .unwrap();
        assert!(!task_run_settings_path(&legacy_dir).exists());

        let list = read_resumable(&root);
        let legacy_item = list
            .iter()
            .find(|item| item.task_id == "1700000000002-000003-legacy")
            .expect("旧任务应从 manifest 回退恢复");
        let legacy_run = &legacy_item.run;
        assert_eq!(legacy_run.mode, OcrMode::Zh);
        assert_eq!(legacy_run.target_language.as_deref(), Some("日语"));
        assert_eq!(legacy_run.batch_size, 4);
        assert_eq!(legacy_run.stitch_width, 1280);
        assert_eq!(legacy_run.pixel_diff_thresh, 42);
        assert_eq!(legacy_run.min_duration_ms, 0);
        assert_eq!(legacy_run.end_time_mode, EndTimeMode::LastFrame);
        assert!(legacy_run.vad.enabled);
        assert_eq!(legacy_run.vad.threshold, VadConfig::default().threshold);
        assert_eq!(legacy_run.min_gap_ms, RunSettings::default().min_gap_ms);
        assert_eq!(
            legacy_run.anchor_expand_x,
            RunSettings::default().anchor_expand_x
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_settings_from_manifest_restores_explicit_vad_enabled_false() {
        let mut manifest = manifest_with(4, 1);
        manifest.vad_enabled = Some(false);
        let run = run_settings_from_manifest(&manifest);
        assert!(!run.vad.enabled, "manifest 显式关闭 VAD 必须恢复为 false");
        assert_eq!(run.vad.threshold, VadConfig::default().threshold);

        manifest.vad_enabled = None;
        let run = run_settings_from_manifest(&manifest);
        assert!(run.vad.enabled, "缺省 manifest 应沿用新的默认开启");
    }
}
