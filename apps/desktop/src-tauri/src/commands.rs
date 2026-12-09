//! 全部 Tauri Command。返回值统一 `IpcResult<T>`，错误 DTO 不含 api_key 明文。

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use base64::Engine;
use ocr_core::ffmpeg::{self, FfmpegTools};
use ocr_core::pipeline;
use ocr_core::stitch::StitchConfig;
use ocr_core::vlm::{RetryConfig, VlmClient};
use tauri::{AppHandle, State};
use tauri_plugin_opener::OpenerExt;

use crate::config_store;
use crate::dto::*;
use crate::runner;
use crate::state::AppState;

/// 只指定 ffmpeg 时，优先使用同目录的 ffprobe，避免手动选择两次。
fn with_sibling_ffprobe(
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let ffprobe = ffprobe.or_else(|| {
        let name = if cfg!(windows) {
            "ffprobe.exe"
        } else {
            "ffprobe"
        };
        ffmpeg
            .as_ref()
            .map(|p| p.with_file_name(name))
            .filter(|p| p.is_file())
    });
    (ffmpeg, ffprobe)
}

fn detect_tools(
    ffmpeg_path: Option<PathBuf>,
    ffprobe_path: Option<PathBuf>,
) -> IpcResult<FfmpegTools> {
    let (ffmpeg, ffprobe) = with_sibling_ffprobe(ffmpeg_path, ffprobe_path);
    FfmpegTools::detect_with(ffmpeg, ffprobe).map_err(IpcError::from)
}

#[tauri::command]
pub async fn detect_ffmpeg(req: Option<DetectFfmpegRequest>) -> IpcResult<DetectFfmpegResult> {
    let req = req.unwrap_or_default();
    let (ffmpeg, ffprobe) = with_sibling_ffprobe(req.ffmpeg_path, req.ffprobe_path);
    let source = if ffmpeg.is_some() || ffprobe.is_some() {
        "manual"
    } else {
        "path"
    };
    tauri::async_runtime::spawn_blocking(move || {
        detect_tools(ffmpeg, ffprobe).map(|tools| {
            let version = tools.version();
            DetectFfmpegResult {
                ok: true,
                ffmpeg: Some(tools.ffmpeg.display().to_string()),
                ffprobe: Some(tools.ffprobe.display().to_string()),
                version,
                source: source.into(),
            }
        })
    })
    .await
    .map_err(|e| IpcError::new("io", format!("探测任务异常：{e}")))?
    .map_err(|err| {
        IpcError::new("ffmpeg_missing", err.message)
            .with_hint("安装 ffmpeg/ffprobe，或在设置中指定可执行文件路径")
    })
}

#[tauri::command]
pub async fn probe_video(
    state: State<'_, Arc<AppState>>,
    req: ProbeVideoRequest,
) -> IpcResult<VideoMetaDto> {
    let settings = state.settings_snapshot();
    let ffmpeg_path = req.ffmpeg_path.or_else(|| settings.ffmpeg_pathbuf());
    let ffprobe_path = req.ffprobe_path.or_else(|| settings.ffprobe_pathbuf());
    let path = req.path;
    tauri::async_runtime::spawn_blocking(move || {
        let tools = detect_tools(ffmpeg_path, ffprobe_path)?;
        ffmpeg::probe_video(&tools, &path)
            .map(VideoMetaDto::from)
            .map_err(IpcError::from)
    })
    .await
    .map_err(|e| IpcError::new("io", format!("探针任务异常：{e}")))?
}

#[tauri::command]
pub async fn extract_preview(
    state: State<'_, Arc<AppState>>,
    req: PreviewFrameRequest,
) -> IpcResult<PreviewFrameDto> {
    let settings = state.settings_snapshot();
    let ffmpeg_path = req.ffmpeg_path.or_else(|| settings.ffmpeg_pathbuf());
    let ffprobe_path = req.ffprobe_path.or_else(|| settings.ffprobe_pathbuf());
    let path = req.path;
    let time_ms = req.time_ms;
    let max_width = req.max_width;
    tauri::async_runtime::spawn_blocking(move || {
        let tools = detect_tools(ffmpeg_path, ffprobe_path)?;
        let jpeg = ffmpeg::extract_preview_jpeg(&tools, &path, time_ms, max_width)
            .map_err(IpcError::from)?;
        let img = image::load_from_memory(&jpeg)
            .map_err(|e| IpcError::new("media", format!("预览解码失败：{e}")))?;
        Ok(PreviewFrameDto {
            jpeg_base64: base64::engine::general_purpose::STANDARD.encode(&jpeg),
            width: img.width(),
            height: img.height(),
            time_ms,
        })
    })
    .await
    .map_err(|e| IpcError::new("io", format!("预览任务异常：{e}")))?
}

#[tauri::command]
pub async fn check_aspect_ratios(req: AspectRequest) -> IpcResult<Vec<AspectWarningDto>> {
    let reference = req.reference.to_meta();
    let batch: Vec<_> = req.batch.iter().map(|m| m.to_meta()).collect();
    Ok(pipeline::check_aspect_ratios(&reference, &batch)
        .into_iter()
        .map(|w| AspectWarningDto {
            path: w.path.display().to_string(),
            deviation_percent: w.deviation_percent,
        })
        .collect())
}

#[tauri::command]
pub async fn load_settings(state: State<'_, Arc<AppState>>) -> IpcResult<Settings> {
    let _guard = state.settings_save_lock.lock().await;
    let dir = state.config_path.clone();
    let settings = tauri::async_runtime::spawn_blocking(move || config_store::load_from(&dir))
        .await
        .map_err(|e| IpcError::new("io", format!("读取设置任务异常：{e}")))??;
    *state.settings.write().unwrap() = settings.clone();
    Ok(settings)
}

#[tauri::command]
pub async fn save_settings(
    state: State<'_, Arc<AppState>>,
    settings: Settings,
) -> IpcResult<Settings> {
    settings.validate()?;
    // 写盘与内存更新必须在同一把锁内完成，避免并发保存乱序/半截状态。
    let _guard = state.settings_save_lock.lock().await;
    let dir = state.config_path.clone();
    let to_save = settings.clone();
    tauri::async_runtime::spawn_blocking(move || config_store::save_to(&dir, &to_save))
        .await
        .map_err(|e| IpcError::new("io", format!("保存设置任务异常：{e}")))??;
    *state.settings.write().unwrap() = settings.clone();
    Ok(settings)
}

#[tauri::command]
pub async fn test_connection(req: SmokeRequest) -> IpcResult<SmokeResultDto> {
    req.api.validate()?;
    let api_key = req.api.api_key.clone();
    let jpeg = match &req.preview_jpeg_base64 {
        Some(b64) if !b64.trim().is_empty() => base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| IpcError::new("media", format!("预览图解码失败：{e}")))?,
        _ => BUILTIN_SAMPLE_JPEG.to_vec(),
    };
    let api = req.api.to_api_config();
    let mode = req.mode;
    let result = tauri::async_runtime::spawn_blocking(move || {
        let client = VlmClient::new(api, RetryConfig::default(), StitchConfig::default())?;
        Ok::<_, ocr_core::error::OcrError>(client)
    })
    .await
    .map_err(|e| IpcError::new("io", format!("构造客户端异常：{e}")))??;
    let smoke = result
        .smoke(&jpeg, 1, mode)
        .await
        .map_err(|e| redact_ipc_error(IpcError::from(e), &api_key))?;
    Ok(SmokeResultDto {
        ok: smoke.parse_error.is_none(),
        latency_ms: smoke.latency.as_millis() as u64,
        parsed_n: smoke.parsed.as_ref().map(|p| p.items.len()),
        tokens: smoke.usage.total_tokens,
        parse_error: smoke.parse_error.map(|text| redact_secret(&text, &api_key)),
        content_excerpt: redact_secret(&truncate_chars(&smoke.content, 240), &api_key),
    })
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

#[tauri::command]
pub async fn list_resumable_tasks(
    state: State<'_, Arc<AppState>>,
) -> IpcResult<Vec<ResumableTaskDto>> {
    let root = state.tasks_root.clone();
    let list = tauri::async_runtime::spawn_blocking(move || runner::read_resumable(&root))
        .await
        .map_err(|e| IpcError::new("io", format!("扫描任务异常：{e}")))?;

    // 把重启前未完成的任务恢复进内存队列：直接携带 x/y 批进度，前端不归零。
    let state_arc = state.inner().clone();
    for item in &list {
        if state_arc.task(&item.task_id).is_some() {
            continue;
        }
        let run = RunSettings {
            mode: item.mode,
            ..RunSettings::default()
        };
        let info = TaskDto {
            task_id: item.task_id.clone(),
            path: item.video_path.clone(),
            name: item.name.clone(),
            status: TaskStatus::Paused,
            task_dir: item.task_dir.clone(),
            roi: None,
            run,
            export: ExportSettings::default(),
            progress: TaskProgress {
                frames_extracted: 0,
                frames_kept: item.frames_kept as u64,
                batches_done: item.batches_done,
                batches_total: item.batches_total,
                tokens: 0,
                resumed_from: (item.batches_done > 0).then_some(item.batches_done),
            },
            aspect_deviation_percent: None,
            srt_path: None,
            subtitle_count: None,
            failed_rows: None,
            batch_errors: None,
            error: None,
            resumable: true,
        };
        state_arc.insert_task(info, Arc::new(AtomicBool::new(false)));
    }
    Ok(list)
}

#[tauri::command]
pub async fn list_tasks(state: State<'_, Arc<AppState>>) -> IpcResult<Vec<TaskDto>> {
    Ok(state.tasks_snapshot())
}

#[tauri::command]
pub async fn start_task(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: EnqueueTasksRequest,
) -> IpcResult<Vec<TaskDto>> {
    if req.paths.is_empty() {
        return Err(IpcError::new("config", "没有选择视频文件"));
    }
    req.run.validate()?;
    // 先整体校验，避免部分路径无效时留下已插入但未调度的孤儿任务。
    for path in &req.paths {
        if !path.is_file() {
            return Err(IpcError::new(
                "config",
                format!("视频不存在或不是文件：{}", path.display()),
            ));
        }
    }
    let state_arc = state.inner().clone();
    let mut created = Vec::new();
    for path in &req.paths {
        let task_dir = runner::task_dir_for(&state_arc.tasks_root, path);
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
        };
        state_arc.insert_task(info.clone(), Arc::new(AtomicBool::new(false)));
        created.push(info);
    }
    // 用户主动开始提取时恢复自动推进，任务按队列串行执行。
    state_arc.set_auto_advance(true);
    runner::pump(&app, &state_arc);
    Ok(created)
}

#[tauri::command]
pub async fn pause_task(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: TaskIdRequest,
) -> IpcResult<TaskDto> {
    let task = state
        .task(&req.task_id)
        .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
    // 仅运行中的任务可暂停，避免把已完成任务误改回 Paused。
    if !task.status.is_running() {
        return Err(IpcError::new("config", "任务未在运行，无法暂停"));
    }
    if !state.request_cancel(&req.task_id) {
        return Err(IpcError::new("config", "任务不存在"));
    }
    state.set_status(&req.task_id, TaskStatus::Paused);
    // 手动暂停当前任务：不再自动启动后续等待任务。
    state.set_auto_advance(false);
    runner::log(
        &app,
        &state,
        "info",
        Some(&req.task_id),
        Some("task"),
        "已请求暂停，当前批次完成后保留进度",
    );
    runner::emit_state(&app, &state, &req.task_id);
    state
        .task(&req.task_id)
        .ok_or_else(|| IpcError::new("config", "任务不存在"))
}

#[tauri::command]
pub async fn resume_task(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: TaskIdRequest,
) -> IpcResult<TaskDto> {
    let mut task = state
        .task(&req.task_id)
        .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
    if task.status.is_running() {
        return Err(IpcError::new("config", "任务仍在运行"));
    }
    task.status = TaskStatus::Waiting;
    task.error = None;
    task.resumable = false;
    state.insert_task(task.clone(), Arc::new(AtomicBool::new(false)));
    let state_arc = state.inner().clone();
    // 继续任务即恢复自动推进。
    state.set_auto_advance(true);
    runner::log(
        &app,
        &state,
        "info",
        Some(&req.task_id),
        Some("task"),
        "继续任务（读取任务目录断点）",
    );
    runner::emit_state(&app, &state, &req.task_id);
    runner::pump(&app, &state_arc);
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

#[tauri::command]
pub async fn remove_task(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: RemoveTaskRequest,
) -> IpcResult<()> {
    let task = state
        .task(&req.task_id)
        .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
    // 运行中任务先取消并等待执行器退出，避免边写边删/删除后仍有幽灵事件。
    if task.status.is_running() {
        state.request_cancel(&req.task_id);
        state.wait_inactive(&req.task_id).await;
    }
    let dir = PathBuf::from(&task.task_dir);
    if req.delete_dir && dir.exists() && !within_root(&state.tasks_root, &dir) {
        return Err(IpcError::new(
            "config",
            format!("拒绝删除任务目录之外的路径：{}", dir.display()),
        ));
    }
    state
        .remove_task(&req.task_id)
        .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
    if req.delete_dir {
        // 目录尚未创建（等待任务）视为无需删除，而不是报错导致前后端失步。
        if !dir.exists() {
            runner::log(
                &app,
                &state,
                "info",
                None,
                Some("task"),
                "任务目录尚未创建，已从队列移除",
            );
            return Ok(());
        }
        tauri::async_runtime::spawn_blocking(move || std::fs::remove_dir_all(&dir))
            .await
            .map_err(|e| IpcError::new("io", format!("删除任务目录异常：{e}")))?
            .map_err(|e| IpcError::new("io", format!("删除任务目录失败：{e}")))?;
        runner::log(
            &app,
            &state,
            "info",
            None,
            Some("task"),
            "已删除任务及进度目录",
        );
    } else {
        runner::log(
            &app,
            &state,
            "info",
            None,
            Some("task"),
            "已从队列移除（保留任务目录）",
        );
    }
    Ok(())
}

#[tauri::command]
pub async fn get_logs(
    state: State<'_, Arc<AppState>>,
    req: Option<LogsRequest>,
) -> IpcResult<Vec<LogPayload>> {
    let req = req.unwrap_or_default();
    Ok(state.logs_snapshot(req.limit, req.level.as_deref(), req.task_id.as_deref()))
}

#[tauri::command]
pub async fn clear_logs(state: State<'_, Arc<AppState>>) -> IpcResult<()> {
    state.clear_logs();
    Ok(())
}

/// 导出日志仅允许写入 `.txt`/`.log`，且不得覆盖配置目录。
fn validate_log_export_path(path: &Path, config_dir: &Path) -> IpcResult<()> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    if !matches!(ext.as_deref(), Some("txt") | Some("log")) {
        return Err(IpcError::new("config", "日志只能导出为 .txt 或 .log 文件"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| IpcError::new("config", "日志路径缺少父目录"))?;
    let parent = parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf());
    let config = config_dir
        .canonicalize()
        .unwrap_or_else(|_| config_dir.to_path_buf());
    if parent.starts_with(&config) {
        return Err(IpcError::new("config", "禁止将日志写入配置目录"));
    }
    Ok(())
}

#[tauri::command]
pub async fn export_logs(
    state: State<'_, Arc<AppState>>,
    req: ExportLogsRequest,
) -> IpcResult<String> {
    let text = state.logs.lock().unwrap().to_text();
    let path = req.path;
    validate_log_export_path(&path, &state.config_path)?;
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, text)?;
        Ok::<_, std::io::Error>(path)
    })
    .await
    .map_err(|e| IpcError::new("io", format!("导出日志异常：{e}")))?
    .map(|p| p.display().to_string())
    .map_err(|e| IpcError::new("io", format!("导出日志失败：{e}")))
}

#[tauri::command]
pub async fn open_output(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: TaskIdRequest,
) -> IpcResult<()> {
    let task = state
        .task(&req.task_id)
        .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
    let path = task
        .srt_path
        .ok_or_else(|| IpcError::new("config", "该任务还没有导出字幕"))?;
    app.opener()
        .open_path(path, None::<&str>)
        .map_err(|e| IpcError::new("io", format!("打开字幕失败：{e}")))
}

#[tauri::command]
pub async fn read_output(state: State<'_, Arc<AppState>>, req: TaskIdRequest) -> IpcResult<String> {
    let task = state
        .task(&req.task_id)
        .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
    let path = task
        .srt_path
        .ok_or_else(|| IpcError::new("config", "该任务还没有导出字幕"))?;
    tauri::async_runtime::spawn_blocking(move || std::fs::read_to_string(&path))
        .await
        .map_err(|e| IpcError::new("io", format!("读取字幕任务异常：{e}")))?
        .map_err(|e| IpcError::new("io", format!("读取字幕失败：{e}")))
}

#[tauri::command]
pub async fn reveal_in_folder(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: TaskIdRequest,
) -> IpcResult<()> {
    // 不接受任意路径：只定位当前受管任务已产生的字幕文件。
    let task = state
        .task(&req.task_id)
        .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
    let path = task
        .srt_path
        .ok_or_else(|| IpcError::new("config", "该任务还没有导出字幕"))?;
    app.opener()
        .reveal_item_in_dir(path)
        .map_err(|e| IpcError::new("io", format!("打开目录失败：{e}")))
}

#[tauri::command]
pub async fn open_task_dir(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: TaskIdRequest,
) -> IpcResult<()> {
    let task = state
        .task(&req.task_id)
        .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
    app.opener()
        .open_path(task.task_dir, None::<&str>)
        .map_err(|e| IpcError::new("io", format!("打开任务目录失败：{e}")))
}

/// 设置预览（不落盘、不请求网络），供无任务时检查 ROI 配置合法性。
#[tauri::command]
pub async fn validate_settings(settings: Settings) -> IpcResult<()> {
    settings.validate()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-commands-{tag}-{}-{}",
            std::process::id(),
            runner::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn log_export_rejects_bad_extension_and_config_dir() {
        let root = temp_dir("logs");
        let config = root.join("config");
        std::fs::create_dir_all(&config).unwrap();

        assert!(validate_log_export_path(&root.join("run.txt"), &config).is_ok());
        assert!(validate_log_export_path(&root.join("run.LOG"), &config).is_ok());
        assert!(validate_log_export_path(&root.join("run.json"), &config).is_err());
        assert!(validate_log_export_path(&root.join("run"), &config).is_err());
        // 配置目录内的 .txt 也必须拒绝，避免覆盖 settings 同级敏感文件。
        assert!(validate_log_export_path(&config.join("settings.txt"), &config).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
