//! 全部 Tauri Command。返回值统一 `IpcResult<T>`，错误 DTO 不含 api_key 明文。

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use ocr_core::ffmpeg::{self, FfmpegTools};
use ocr_core::pipeline;
use ocr_core::stitch::StitchConfig;
use ocr_core::types::OcrMode;
use ocr_core::vlm::{RetryConfig, VlmClient};
use tauri::{AppHandle, State};
use tauri_plugin_opener::OpenerExt;

use crate::config_store;
use crate::dto::*;
use crate::runner;
use crate::state::{AppState, WAIT_INACTIVE_TIMEOUT};

fn detect_tools(
    ffmpeg_path: Option<PathBuf>,
    ffprobe_path: Option<PathBuf>,
) -> IpcResult<FfmpegTools> {
    // 统一走 core 的探测逻辑：同目录便携 FFmpeg 自动发现、ffmpeg ↔ ffprobe
    // 同目录推导均由 `FfmpegTools::detect_with` 保证，命令/预览/流水线行为一致。
    FfmpegTools::detect_with(ffmpeg_path, ffprobe_path).map_err(IpcError::from)
}

#[tauri::command]
pub async fn detect_ffmpeg(req: Option<DetectFfmpegRequest>) -> IpcResult<DetectFfmpegResult> {
    let req = req.unwrap_or_default();
    let source = if req.ffmpeg_path.is_some() || req.ffprobe_path.is_some() {
        "manual"
    } else {
        "path"
    };
    let ffmpeg = req.ffmpeg_path;
    let ffprobe = req.ffprobe_path;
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

/// 文本软字幕默认输出路径：`<视频名>.track<index>.srt`。
///
/// 使用 `OpenOptions::create_new(true)` 原子占位；若同名已存在，依次尝试 `.1`..`.9999`，
/// 候选耗尽时直接返回错误，绝不静默覆盖用户文件。
pub fn default_text_subtitle_output(video: &Path, subtitle_index: usize) -> IpcResult<PathBuf> {
    reserve_text_subtitle_output_with_limit(video, subtitle_index, 9999)
}

fn reserve_text_subtitle_output_with_limit(
    video: &Path,
    subtitle_index: usize,
    max_suffix: u32,
) -> IpcResult<PathBuf> {
    let dir = video
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = video
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "subtitle".into());

    let try_reserve = |candidate: &Path| -> IpcResult<bool> {
        if ffmpeg::same_file_path(video, candidate) {
            return Ok(false);
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(candidate)
        {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(IpcError::new(
                "io",
                format!("无法创建字幕输出文件 {}：{e}", candidate.display()),
            )),
        }
    };

    let base = dir.join(format!("{stem}.track{subtitle_index}.srt"));
    if try_reserve(&base)? {
        return Ok(base);
    }
    for n in 1..=max_suffix {
        let candidate = dir.join(format!("{stem}.track{subtitle_index}.{n}.srt"));
        if try_reserve(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(IpcError::new(
        "io",
        format!(
            "无法生成不重名的字幕输出路径：{} 及 .1..{max_suffix} 均已被占用",
            base.display()
        ),
    ))
}

fn export_text_subtitle_sync(
    tools: &FfmpegTools,
    video: &Path,
    subtitle_index: usize,
    requested_output: Option<PathBuf>,
) -> IpcResult<PathBuf> {
    if !video.is_file() {
        return Err(IpcError::new(
            "config",
            format!("视频不存在或不是文件：{}", video.display()),
        ));
    }
    if let Some(path) = requested_output {
        if path.as_os_str().is_empty() {
            return Err(IpcError::new("config", "输出路径为空"));
        }
        tools
            .extract_text_subtitle_to_srt(video, subtitle_index, &path)
            .map_err(IpcError::from)?;
        return Ok(path);
    }

    let path = default_text_subtitle_output(video, subtitle_index)?;
    if let Err(err) = tools.extract_text_subtitle_to_reserved_srt(video, subtitle_index, &path) {
        let _ = std::fs::remove_file(&path);
        return Err(IpcError::from(err));
    }
    Ok(path)
}

/// 将内封文本软字幕轨无损导出为 SRT（不经过 OCR）。
#[tauri::command]
pub async fn export_text_subtitle(
    state: State<'_, Arc<AppState>>,
    req: ExportTextSubtitleRequest,
) -> IpcResult<ExportTextSubtitleResult> {
    let started = std::time::Instant::now();
    let settings = state.settings_snapshot();
    let ffmpeg_path = req
        .ffmpeg_path
        .map(PathBuf::from)
        .or_else(|| settings.ffmpeg_pathbuf());
    let ffprobe_path = req
        .ffprobe_path
        .map(PathBuf::from)
        .or_else(|| settings.ffprobe_pathbuf());
    let video = PathBuf::from(&req.video_path);
    if !video.is_file() {
        return Err(IpcError::new(
            "config",
            format!("视频不存在或不是文件：{}", video.display()),
        ));
    }
    let subtitle_index = req.subtitle_index;
    let requested_output = req.output_path.map(PathBuf::from);
    let output = tauri::async_runtime::spawn_blocking(move || -> IpcResult<PathBuf> {
        let tools = detect_tools(ffmpeg_path, ffprobe_path)?;
        export_text_subtitle_sync(&tools, &video, subtitle_index, requested_output)
    })
    .await
    .map_err(|e| IpcError::new("io", format!("字幕导出任务异常：{e}")))??;

    Ok(ExportTextSubtitleResult {
        output_path: output.display().to_string(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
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
    // 活跃 OCR 档命中时先同步旧 `api` 与顶层单价，避免前端保存后读回不一致。
    let mut settings = settings;
    settings.sync_active_ocr_profile();
    settings.clamp_preview_comparison_font_size();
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

/// 解析测试连接实际使用的代理：代理开关关闭时强制直连；
/// 开启时显式 `proxy_url`（含空串表示直连）优先，
/// 缺省时仅使用请求内 `api.proxy_url`，绝不回退到已保存设置。
fn resolve_smoke_proxy(
    req_proxy: Option<&str>,
    api_proxy: &str,
    proxy_enabled: bool,
) -> Option<String> {
    if !proxy_enabled {
        return None;
    }
    match req_proxy {
        Some(raw) => {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        None => {
            let trimmed = api_proxy.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
    }
}

#[tauri::command]
pub async fn test_connection(
    _state: State<'_, Arc<AppState>>,
    req: SmokeRequest,
) -> IpcResult<SmokeResultDto> {
    let mut api_settings = req.api;
    let proxy_enabled = req.proxy_enabled.unwrap_or(api_settings.proxy_enabled);
    let proxy_url = resolve_smoke_proxy(
        req.proxy_url.as_deref(),
        &api_settings.proxy_url,
        proxy_enabled,
    );
    api_settings.proxy_enabled = proxy_url.is_some();
    api_settings.proxy_url = proxy_url.unwrap_or_default();
    api_settings.validate()?;
    let api_key = api_settings.api_key.clone();
    let jpeg = match &req.preview_jpeg_base64 {
        Some(b64) if !b64.trim().is_empty() => base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| IpcError::new("media", format!("预览图解码失败：{e}")))?,
        _ => BUILTIN_SAMPLE_JPEG.to_vec(),
    };
    let api = api_settings.to_api_config();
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
    let root = state.tasks_root();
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
            target_language: item.target_language.clone(),
            ..RunSettings::default()
        };
        let info = TaskDto {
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
            run,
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
        };
        let _ = state_arc.try_insert_task(info, Arc::new(AtomicBool::new(false)));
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
    let mut created: Vec<TaskDto> = Vec::new();
    for path in &req.paths {
        let task_dir = runner::task_dir_for(&state_arc.tasks_root(), path);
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
        };
        if let Err(err) = state_arc.try_insert_task(info.clone(), Arc::new(AtomicBool::new(false)))
        {
            for prev in &created {
                let _ = state_arc.remove_task(&prev.task_id);
            }
            return Err(err);
        }
        created.push(info);
    }
    // 用户主动开始提取时恢复自动推进，任务按队列串行执行。
    state_arc.set_auto_advance(true);
    runner::pump(&app, &state_arc);
    // pump 已认领首个任务并切到 probing；返回最新快照，避免前端 upsert 用
    // 旧 `waiting` 覆盖已经收到的状态事件。
    Ok(created
        .iter()
        .map(|t| state_arc.task(&t.task_id).unwrap_or_else(|| t.clone()))
        .collect())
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
    let task = state.try_resume_task(&req.task_id)?;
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
    // pump 可能已把任务认领为 probing；返回最新快照避免前端回写成 waiting。
    Ok(state.task(&req.task_id).unwrap_or(task))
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

async fn remove_task_with_timeout(
    state: &AppState,
    req: &RemoveTaskRequest,
    wait_timeout: Duration,
) -> IpcResult<&'static str> {
    let task = state
        .task(&req.task_id)
        .ok_or_else(|| IpcError::new("config", "任务不存在"))?;
    // 只要任务仍在运行或仍是当前 active 执行者（含刚点暂停尚未完全退出的情况），
    // 一律先请求取消并等待退出，避免后台落盘与删除目录并发冲突。
    if task.status.is_running() || state.active_task().as_deref() == Some(req.task_id.as_str()) {
        state.request_cancel(&req.task_id);
        let exited = if wait_timeout == WAIT_INACTIVE_TIMEOUT {
            state.wait_inactive(&req.task_id).await.is_ok()
        } else {
            state
                .wait_inactive_timeout(&req.task_id, wait_timeout)
                .await
        };
        if !exited {
            return Err(IpcError::new(
                "timeout",
                "等待后台任务退出超时，为避免并发冲突已中止删除，请稍后重试",
            ));
        }
    }
    let dir = PathBuf::from(&task.task_dir);
    if req.delete_dir && dir.exists() && !within_root(&state.tasks_root(), &dir) {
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
            return Ok("任务目录尚未创建，已从队列移除");
        }
        tauri::async_runtime::spawn_blocking(move || std::fs::remove_dir_all(&dir))
            .await
            .map_err(|e| IpcError::new("io", format!("删除任务目录异常：{e}")))?
            .map_err(|e| IpcError::new("io", format!("删除任务目录失败：{e}")))?;
        Ok("已删除任务及进度目录")
    } else {
        Ok("已从队列移除（保留任务目录）")
    }
}

#[tauri::command]
pub async fn remove_task(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: RemoveTaskRequest,
) -> IpcResult<()> {
    let msg = remove_task_with_timeout(&state, &req, WAIT_INACTIVE_TIMEOUT).await?;
    runner::log(&app, &state, "info", None, Some("task"), msg);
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

/// 递归统计目录占用（任务缓存大小展示用）。
fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(path) else {
        return total;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => total += dir_size(&p),
            Ok(t) if t.is_file() => {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
            _ => {}
        }
    }
    total
}

#[tauri::command]
pub async fn get_cache_dir_info(state: State<'_, Arc<AppState>>) -> IpcResult<CacheDirInfoDto> {
    let root = state.cache_root();
    tauri::async_runtime::spawn_blocking(move || {
        let mut task_count = 0usize;
        let mut size_bytes = 0u64;
        if let Ok(entries) = std::fs::read_dir(&root.path) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    task_count += 1;
                    size_bytes += dir_size(&path);
                }
            }
        }
        CacheDirInfoDto {
            path: root.path.display().to_string(),
            is_portable: root.is_portable,
            is_custom: root.is_custom,
            size_bytes,
            task_count,
        }
    })
    .await
    .map_err(|e| IpcError::new("io", format!("统计缓存目录异常：{e}")))
}

#[tauri::command]
pub async fn open_cache_dir(app: AppHandle, state: State<'_, Arc<AppState>>) -> IpcResult<()> {
    let path = state.cache_root().path;
    std::fs::create_dir_all(&path)
        .map_err(|e| IpcError::new("io", format!("创建缓存目录失败：{e}")))?;
    app.opener()
        .open_path(path.display().to_string(), None::<&str>)
        .map_err(|e| IpcError::new("io", format!("打开缓存目录失败：{e}")))
}

fn is_subtitle_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("srt")
                || ext.eq_ignore_ascii_case("ass")
                || ext.eq_ignore_ascii_case("vtt")
        })
}

/// 递归检查目录中是否存在用户导出的字幕文件（`.srt` / `.ass` / `.vtt`）。
fn dir_contains_subtitle(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() && dir_contains_subtitle(&p) => return true,
            Ok(t) if t.is_file() && is_subtitle_file(&p) => return true,
            _ => {}
        }
    }
    false
}

/// 保留字幕文件并清理缓存中间文件及无字幕的子目录；返回 `(释放字节数, 是否删除过缓存)`。
fn clean_dir_preserving_subtitles(dir: &Path) -> (u64, bool) {
    let mut freed = 0u64;
    let mut removed_any = false;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, false);
    };
    for entry in entries.flatten() {
        let p = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => {
                if !dir_contains_subtitle(&p) {
                    let sub_size = dir_size(&p);
                    if std::fs::remove_dir_all(&p).is_ok() {
                        freed += sub_size;
                        removed_any = true;
                    }
                } else {
                    let (sub_freed, sub_removed) = clean_dir_preserving_subtitles(&p);
                    freed += sub_freed;
                    removed_any |= sub_removed;
                }
            }
            Ok(_) if is_subtitle_file(&p) => {}
            Ok(_) => {
                let file_size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if std::fs::remove_file(&p).is_ok() {
                    freed += file_size;
                    removed_any = true;
                }
            }
            Err(_) => {}
        }
    }
    (freed, removed_any)
}

/// 严格白名单清理已完成任务目录：仅清理存在 `.completed` 标记且不在活跃/等待/暂停任务中的目录；
/// 删除期间通过 `cleaning_dirs` 阻止竞态启动/续跑/认领，且仅在删除成功后才计入统计；
/// 若目录内存在导出的字幕文件（`.srt`/`.ass`/`.vtt`），仅清理缓存中间文件而保留字幕输出。
pub fn clear_completed_cache_sync(state: &AppState, root: &Path) -> ClearCacheResultDto {
    let mut candidates = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join(runner::COMPLETED_MARKER).is_file() {
                candidates.push(path);
            }
        }
    }

    let guard = state.begin_cache_cleanup(candidates);
    let mut freed_bytes = 0u64;
    let mut removed_count = 0usize;
    for path in guard.dirs() {
        if !path.join(runner::COMPLETED_MARKER).is_file() {
            continue;
        }
        if dir_contains_subtitle(path) {
            let (freed, removed_any) = clean_dir_preserving_subtitles(path);
            if removed_any {
                freed_bytes += freed;
                removed_count += 1;
            }
        } else {
            let size = dir_size(path);
            if std::fs::remove_dir_all(path).is_ok() {
                freed_bytes += size;
                removed_count += 1;
            }
        }
    }
    drop(guard);

    ClearCacheResultDto {
        freed_bytes,
        removed_count,
    }
}

/// 清理已完成任务（保留可续跑、运行中、等待中及未标记完成的目录），返回释放字节与清理任务数。
#[tauri::command]
pub async fn clear_completed_cache(
    state: State<'_, Arc<AppState>>,
) -> IpcResult<ClearCacheResultDto> {
    let root = state.cache_root().path;
    let state_arc = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || clear_completed_cache_sync(&state_arc, &root))
        .await
        .map_err(|e| IpcError::new("io", format!("清理缓存任务异常：{e}")))
}

/// 预览帧裁剪 ROI 并编码为 JPEG。
fn crop_preview_jpeg(jpeg: &[u8], roi: &ocr_core::types::Roi) -> IpcResult<Vec<u8>> {
    roi.validate().map_err(IpcError::from)?;
    let img = image::load_from_memory(jpeg)
        .map_err(|e| IpcError::new("media", format!("预览帧解码失败：{e}")))?
        .to_rgb8();
    let (frame_w, frame_h) = (img.width(), img.height());
    let (x, y, w, h) = roi.to_pixels(frame_w, frame_h);
    if w < 2 || h < 2 || x >= frame_w || y >= frame_h {
        return Err(IpcError::new("media", "ROI 裁剪尺寸非法"));
    }
    let cropped =
        image::imageops::crop_imm(&img, x, y, w.min(frame_w - x), h.min(frame_h - y)).to_image();
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 92);
    encoder
        .encode_image(&cropped)
        .map_err(|e| IpcError::new("media", format!("预览帧编码失败：{e}")))?;
    Ok(out)
}

/// 单帧预览的主/副字幕映射：
/// - `auto`：原样显示；中文/主语言进 `text`，外语进 `secondary_text`，
///   仅外语时把外语提升为主字幕，避免前端提示“未识别到主字幕”；
/// - `bilingual`：`zh -> text`、`en -> secondary_text`；
/// - `zh`：`zh -> text`；
/// - `en`：模型只填 `en`，必须放入主字幕 `text`，否则前端会提示“未识别到主字幕”。
pub fn map_preview_texts(mode: ocr_core::types::OcrMode, zh: &str, en: &str) -> (String, String) {
    match mode {
        OcrMode::Auto => {
            if zh.is_empty() {
                (en.to_string(), String::new())
            } else {
                (zh.to_string(), en.to_string())
            }
        }
        OcrMode::Bilingual => (zh.to_string(), en.to_string()),
        OcrMode::Zh => (zh.to_string(), String::new()),
        OcrMode::En => {
            if !en.is_empty() {
                (en.to_string(), String::new())
            } else {
                (zh.to_string(), String::new())
            }
        }
    }
}

/// 单帧试识别只裁剪主框区，因此同一框区内的主语与副语必须统一应用主框区包装，
/// 与批量导出（主框区内的两条语言行都套 `primary_wrap`）保持一致的包装维度。
fn apply_preview_wrap(
    wrap: &ocr_core::types::SubtitleWrap,
    text: String,
    secondary_text: String,
) -> (String, String) {
    (wrap.apply(&text), wrap.apply(&secondary_text))
}

/// 自动框选结果 DTO 组装（供命令与单测复用）。
use ocr_core::auto_roi::AutoRoiResult;

fn map_detected_language_to_region_language(detected: Option<&str>) -> String {
    match detected {
        Some(lang @ ("zh" | "zh-tw" | "en" | "ja" | "ko")) => lang.to_string(),
        _ => "auto".into(),
    }
}

pub(crate) fn map_auto_roi_result(result: AutoRoiResult, elapsed_ms: u64) -> AutoDetectRoiResult {
    const LOW_CONFIDENCE_SCORE: f32 = 0.45;

    let low_confidence = result.bands.is_empty()
        || result
            .bands
            .iter()
            .any(|band| band.score < LOW_CONFIDENCE_SCORE);
    let regions: Vec<SubtitleRegionDto> = result
        .bands
        .iter()
        .enumerate()
        .map(|(index, band)| {
            let language =
                map_detected_language_to_region_language(band.detected_language.as_deref());
            SubtitleRegionDto {
                id: format!("auto-{}", index + 1),
                slot: (index + 1).min(ocr_core::types::MAX_SUBTITLE_REGIONS) as u8,
                roi: RoiDto::from(band.roi),
                language,
                detected_language: band.detected_language.clone(),
                alignment: band.alignment_hint,
                wrap: ocr_core::types::SubtitleWrap::default(),
                origin: Some("auto".into()),
            }
        })
        .collect();
    let bands: Vec<AutoRoiBandDto> = result
        .bands
        .iter()
        .map(|band| AutoRoiBandDto {
            roi: RoiDto::from(band.roi),
            score: band.score,
            detected_language: band.detected_language.clone(),
            alignment_hint: band.alignment_hint,
            kind: "single".into(),
            sub_rois: Vec::new(),
            sample_count: band.sample_count,
        })
        .collect();
    let hit_frames = result
        .samples
        .iter()
        .filter(|sample| sample.boxes.iter().any(|b| b.band_index.is_some()))
        .count();
    let sampled_frames = result.samples.len();
    let samples: Vec<AutoRoiSampleDto> = result
        .samples
        .into_iter()
        .map(|sample| AutoRoiSampleDto {
            time_ms: sample.time_ms,
            boxes: sample
                .boxes
                .into_iter()
                .map(|b| AutoRoiBoxDto {
                    x: b.x,
                    y: b.y,
                    w: b.w,
                    h: b.h,
                    confidence: b.confidence,
                    band_index: b.band_index,
                })
                .collect(),
        })
        .collect();
    let fallback_hint = if result.bands.is_empty() {
        Some("未检测到字幕区，请手动框选".into())
    } else if low_confidence {
        Some("检测置信度偏低，建议人工确认框选结果或手动微调".into())
    } else {
        None
    };
    AutoDetectRoiResult {
        regions,
        bands,
        samples,
        sampled_frames,
        hit_frames,
        low_confidence,
        backend: result.backend,
        elapsed_ms,
        fallback_hint,
    }
}

/// 自动框选：两阶段抽样整帧文本检测并聚类出字幕带/预填多框。
#[tauri::command]
pub async fn auto_detect_roi(
    state: State<'_, Arc<AppState>>,
    req: AutoDetectRoiRequest,
) -> IpcResult<AutoDetectRoiResult> {
    let started = std::time::Instant::now();
    if !req.path.is_file() {
        return Err(IpcError::new(
            "config",
            format!("视频不存在或不是文件：{}", req.path.display()),
        ));
    }
    let settings = state.settings_snapshot();
    let effective_mode = req.mode.unwrap_or(settings.run.mode);
    let ffmpeg_path = req.ffmpeg_path.or_else(|| settings.ffmpeg_pathbuf());
    let ffprobe_path = req.ffprobe_path.or_else(|| settings.ffprobe_pathbuf());
    let mut opts = ocr_core::auto_roi::AutoRoiOptions {
        mode: effective_mode,
        ..Default::default()
    };
    if let Some(max_regions) = req.max_regions {
        opts.max_regions = max_regions;
    }
    if let Some(initial_samples) = req.initial_samples {
        opts.initial_samples = initial_samples;
    }
    if let Some(max_samples) = req.max_samples {
        opts.max_samples = max_samples;
    }
    if let Some(trim_edge_ratio) = req.trim_edge_ratio {
        if !trim_edge_ratio.is_finite() {
            return Err(IpcError::new("config", "trim_edge_ratio 非法"));
        }
        opts.trim_edge_ratio = trim_edge_ratio.clamp(0.0, 0.45);
    }
    let path = req.path;

    tauri::async_runtime::spawn_blocking(move || -> IpcResult<AutoDetectRoiResult> {
        let tools = detect_tools(ffmpeg_path, ffprobe_path)?;
        let detector = ocr_core::text_detector::TractTextDetector::global();
        // 自动框选为一次性交互操作，当前不暴露单独取消命令。
        let cancel = AtomicBool::new(false);
        let result = ocr_core::auto_roi::auto_detect_video_rois(
            &tools,
            &path,
            &opts,
            detector,
            |_done, _total| {},
            &cancel,
        )
        .map_err(IpcError::from)?;
        Ok(map_auto_roi_result(
            result,
            started.elapsed().as_millis() as u64,
        ))
    })
    .await
    .map_err(|e| IpcError::new("io", format!("自动框选任务异常：{e}")))?
}

/// 单帧快速框选：抽取指定时间点整帧并检测字幕带，供「框选当前帧」使用。
#[tauri::command]
pub async fn detect_frame_rois(
    state: State<'_, Arc<AppState>>,
    req: DetectFrameRoisRequest,
) -> IpcResult<AutoDetectRoiResult> {
    let started = std::time::Instant::now();
    let path = PathBuf::from(req.path.trim());
    if path.as_os_str().is_empty() || !path.is_file() {
        return Err(IpcError::new(
            "config",
            format!("视频不存在或不是文件：{}", path.display()),
        ));
    }
    let settings = state.settings_snapshot();
    let effective_mode = req.mode.unwrap_or(settings.run.mode);
    let ffmpeg_path = req
        .ffmpeg_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| settings.ffmpeg_pathbuf());
    let ffprobe_path = req
        .ffprobe_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| settings.ffprobe_pathbuf());
    let time_ms = req.time_ms;

    tauri::async_runtime::spawn_blocking(move || -> IpcResult<AutoDetectRoiResult> {
        use ocr_core::auto_roi::TextDetector as _;
        let tools = detect_tools(ffmpeg_path, ffprobe_path)?;
        let meta = ffmpeg::probe_video(&tools, &path).map_err(IpcError::from)?;
        let rgb = ffmpeg::extract_frame_rgb24(&tools, &path, time_ms, meta.width, meta.height)
            .map_err(IpcError::from)?;
        let detector = ocr_core::text_detector::TractTextDetector::global();
        let boxes = detector
            .detect_high_res(&rgb, meta.width, meta.height)
            .map_err(IpcError::from)?;
        let bands = match ocr_core::lang_classifier::TractLineClassifier::global() {
            Ok(classifier) => ocr_core::auto_roi::detect_single_frame_bands_with_mode(
                &boxes,
                &rgb,
                meta.width,
                meta.height,
                effective_mode,
                classifier,
            ),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "单帧框选初始化行级语种分类器失败，回退无语种过滤检测"
                );
                ocr_core::auto_roi::detect_single_frame_bands(&boxes)
            }
        };
        let sample_boxes = boxes
            .iter()
            .map(|b| {
                let cx = b.x + b.w * 0.5;
                let cy = b.y + b.h * 0.5;
                let band_index = bands
                    .iter()
                    .enumerate()
                    .filter_map(|(index, band)| {
                        let band_bottom = band.roi.y + band.roi.h;
                        let band_right = band.roi.x + band.roi.w;
                        let inside = cy >= band.roi.y - 0.02
                            && cy <= band_bottom + 0.02
                            && cx >= band.roi.x - 0.02
                            && cx <= band_right + 0.02;
                        if !inside {
                            return None;
                        }
                        let vertical = (cy - (band.roi.y + band.roi.h * 0.5)).abs();
                        Some((index, vertical))
                    })
                    .min_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|(index, _)| index);
                ocr_core::auto_roi::DetectedSampleBox {
                    x: b.x,
                    y: b.y,
                    w: b.w,
                    h: b.h,
                    confidence: b.confidence,
                    band_index,
                }
            })
            .collect();
        let result = AutoRoiResult {
            bands,
            samples: vec![ocr_core::auto_roi::AutoRoiSample {
                time_ms,
                boxes: sample_boxes,
            }],
            backend: detector.name().to_string(),
            elapsed_ms: started.elapsed().as_millis() as u64,
        };
        Ok(map_auto_roi_result(
            result,
            started.elapsed().as_millis() as u64,
        ))
    })
    .await
    .map_err(|e| IpcError::new("io", format!("单帧框选任务异常：{e}")))?
}

type PreviewOcrTarget = (
    String,
    u8,
    ocr_core::types::SubtitleWrap,
    ocr_core::types::Roi,
);
type PreviewOcrSprite = (String, u8, ocr_core::types::SubtitleWrap, Vec<u8>);

/// 单帧试识别：抽帧 + ROI 裁剪 + 1 行拼图请求，不写任务目录。
///
/// 传入 `regions` 时对每个字幕框分别裁剪并识别，顶层字段取首框结果、
/// `total_tokens` 为各框之和；`regions` 为空时保持旧单 `roi` 行为。
#[tauri::command]
pub async fn preview_ocr_frame(
    state: State<'_, Arc<AppState>>,
    req: PreviewOcrFrameRequest,
) -> IpcResult<PreviewOcrResultDto> {
    let started = std::time::Instant::now();
    if !req.timestamp_sec.is_finite() || req.timestamp_sec < 0.0 {
        return Err(IpcError::new("config", "时间点非法"));
    }
    let settings = state.settings_snapshot();
    let api_settings = req.api.unwrap_or_else(|| settings.effective_api());
    api_settings.validate()?;
    let api_key = api_settings.api_key.clone();
    let api = api_settings.to_api_config();
    let model = api.model.clone();
    let mode = req.mode.unwrap_or(settings.run.mode);
    let target_language = req
        .target_language
        .clone()
        .or_else(|| settings.run.target_language.clone());
    let stitch_width = req.stitch_width.unwrap_or(settings.run.stitch_width);
    let stitch_cfg = StitchConfig::for_width(stitch_width, 1);
    let ffmpeg_path = req.ffmpeg_path.or_else(|| settings.ffmpeg_pathbuf());
    let ffprobe_path = req.ffprobe_path.or_else(|| settings.ffprobe_pathbuf());
    let path = req.path;
    let time_ms = (req.timestamp_sec * 1000.0).round() as u64;

    let mut regions = req.regions;
    regions.sort_by_key(|region| region.slot);
    let is_multi = !regions.is_empty();
    let legacy_roi = req.roi.to_roi();
    let primary_wrap = req.primary_wrap;
    let targets: Vec<PreviewOcrTarget> = if is_multi {
        regions
            .iter()
            .map(|region| {
                (
                    region.id.clone(),
                    region.slot,
                    region.wrap.clone(),
                    region.roi.to_roi(),
                )
            })
            .collect()
    } else {
        vec![(String::new(), 0, primary_wrap.clone(), legacy_roi)]
    };

    let sprites =
        tauri::async_runtime::spawn_blocking(move || -> IpcResult<Vec<PreviewOcrSprite>> {
            let tools = detect_tools(ffmpeg_path, ffprobe_path)?;
            let frame = ffmpeg::extract_preview_jpeg(&tools, &path, time_ms, None)
                .map_err(IpcError::from)?;
            let mut sprites = Vec::with_capacity(targets.len());
            for (id, slot, wrap, roi) in targets {
                let cropped = crop_preview_jpeg(&frame, &roi)?;
                let sprite = ocr_core::stitch::render_single_jpeg(&cropped, &stitch_cfg)
                    .map_err(IpcError::from)?;
                sprites.push((id, slot, wrap, sprite.jpeg));
            }
            Ok(sprites)
        })
        .await
        .map_err(|e| IpcError::new("io", format!("预览抽帧任务异常：{e}")))??;

    let client = tauri::async_runtime::spawn_blocking(move || {
        VlmClient::new(api, RetryConfig::default(), stitch_cfg)
            .map(|client| client.with_target_language(target_language))
            .map_err(IpcError::from)
    })
    .await
    .map_err(|e| IpcError::new("io", format!("构造客户端异常：{e}")))??;

    let mut region_results = Vec::new();
    let mut first_text: Option<(String, String)> = None;
    let mut parse_errors: Vec<Option<String>> = Vec::new();
    let mut total_tokens = 0u64;

    for (index, (id, slot, wrap, jpeg)) in sprites.into_iter().enumerate() {
        let smoke = client
            .smoke(&jpeg, 1, mode)
            .await
            .map_err(|e| redact_ipc_error(IpcError::from(e), &api_key))?;
        let tokens = smoke.usage.total_tokens;
        total_tokens = total_tokens.saturating_add(tokens);
        let (raw_text, raw_secondary) = smoke
            .parsed
            .as_ref()
            .and_then(|parsed| parsed.items.first())
            .map(|item| map_preview_texts(mode, &item.zh, &item.en))
            .unwrap_or_default();
        // 试识别只裁剪主框区（或单个 region），主语与副语都按该框包装统一套壳，
        // 与批量导出按框区包装的语义保持一致；`[OCR_FAILED]` 与空行由 `apply` 自动跳过。
        let (text, secondary_text) = apply_preview_wrap(&wrap, raw_text, raw_secondary);
        let parse_error = redact_preview_parse_error(smoke.parse_error, &api_key);
        parse_errors.push(parse_error.clone());
        if index == 0 {
            first_text = Some((text.clone(), secondary_text.clone()));
        }
        if is_multi {
            region_results.push(PreviewOcrRegionResult {
                id,
                slot,
                text,
                secondary_text,
                tokens,
                parse_error,
            });
        }
    }

    let (text, secondary_text) = first_text.unwrap_or_default();
    Ok(PreviewOcrResultDto {
        text,
        secondary_text,
        elapsed_ms: started.elapsed().as_millis() as u64,
        total_tokens,
        model,
        parse_error: aggregate_preview_parse_errors(&parse_errors),
        region_results,
    })
}

/// 脱敏单框试识别的解析错误，供每框结果与顶层聚合共用。
fn redact_preview_parse_error(error: Option<String>, api_key: &str) -> Option<String> {
    error.map(|text| redact_secret(&text, api_key))
}

/// 汇总多框解析错误并标注框号（1-based）；无错误时返回 `None`。
fn aggregate_preview_parse_errors(parse_errors: &[Option<String>]) -> Option<String> {
    let parts: Vec<String> = parse_errors
        .iter()
        .enumerate()
        .filter_map(|(index, error)| {
            error
                .as_ref()
                .map(|text| format!("框{}: {text}", index + 1))
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("；"))
    }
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
    fn preview_text_mapping_handles_single_language_foreign() {
        // bilingual：中文主字幕、外语副字幕。
        assert_eq!(
            map_preview_texts(OcrMode::Bilingual, "你好", "Hello"),
            ("你好".into(), "Hello".into())
        );
        // en 单语：模型只填 en，必须成为主字幕，副字幕留空。
        assert_eq!(
            map_preview_texts(OcrMode::En, "", "Hello"),
            ("Hello".into(), String::new())
        );
        // en 单语但模型误填了 zh：仍作为主字幕兜底。
        assert_eq!(
            map_preview_texts(OcrMode::En, "你好", ""),
            ("你好".into(), String::new())
        );
        assert_eq!(
            map_preview_texts(OcrMode::En, "", "안녕하세요"),
            ("안녕하세요".into(), String::new())
        );
        // zh 单语只保留主字幕。
        assert_eq!(
            map_preview_texts(OcrMode::Zh, "你好", "Hello"),
            ("你好".into(), String::new())
        );
        // 空结果保持空。
        assert_eq!(
            map_preview_texts(OcrMode::En, "", ""),
            (String::new(), String::new())
        );
    }

    #[test]
    fn smoke_proxy_resolution_respects_explicit_clear() {
        let old = "http://127.0.0.1:7890";
        // 显式空串明确表示直连，不回退到旧代理或 api.proxy_url。
        assert_eq!(resolve_smoke_proxy(Some(""), old, true), None);
        assert_eq!(resolve_smoke_proxy(Some("   "), old, true), None);
        assert_eq!(
            resolve_smoke_proxy(Some("  socks5://127.0.0.1:1080  "), old, true),
            Some("socks5://127.0.0.1:1080".into())
        );
        // 缺省时仅使用请求内 api.proxy_url。
        assert_eq!(
            resolve_smoke_proxy(None, "  http://127.0.0.1:8888  ", true),
            Some("http://127.0.0.1:8888".into())
        );
        assert_eq!(resolve_smoke_proxy(None, "", true), None);
        assert_eq!(resolve_smoke_proxy(None, "   ", true), None);
        // 开关关闭时即使有地址/显式覆盖也直连。
        assert_eq!(resolve_smoke_proxy(Some(old), old, false), None);
        assert_eq!(resolve_smoke_proxy(None, old, false), None);
    }

    #[test]
    fn preview_text_mapping_handles_auto_mode() {
        // 双语：主语言/中文进主字幕，外语进副字幕。
        assert_eq!(
            map_preview_texts(OcrMode::Auto, "你好", "안녕하세요"),
            ("你好".into(), "안녕하세요".into())
        );
        // 单语外语：提升为主字幕，避免“未识别到主字幕”。
        assert_eq!(
            map_preview_texts(OcrMode::Auto, "", "Bonjour"),
            ("Bonjour".into(), String::new())
        );
        // 单语中文：只在主字幕。
        assert_eq!(
            map_preview_texts(OcrMode::Auto, "你好", ""),
            ("你好".into(), String::new())
        );
        assert_eq!(
            map_preview_texts(OcrMode::Auto, "", ""),
            (String::new(), String::new())
        );
    }

    #[test]
    fn preview_wrap_applies_primary_wrap_to_both_languages() {
        // 单帧试识别只裁剪主框区：框区内主语与副语统一应用主框区包装。
        let wrap = ocr_core::types::SubtitleWrap::new("(", ")");
        assert_eq!(
            apply_preview_wrap(&wrap, "你好".into(), "Hello".into()),
            ("(你好)".into(), "(Hello)".into())
        );
        // 空包装不改变正文。
        let empty = ocr_core::types::SubtitleWrap::default();
        assert_eq!(
            apply_preview_wrap(&empty, "你好".into(), "Hello".into()),
            ("你好".into(), "Hello".into())
        );
        // 空行不产生 `()` 幽灵行。
        assert_eq!(
            apply_preview_wrap(&wrap, String::new(), String::new()),
            (String::new(), String::new())
        );
    }

    #[test]
    fn preview_multi_box_parse_errors_are_retained_and_aggregated() {
        let api_key = "sk-live-secret-123456";
        let raw_errors = vec![
            None,
            Some(format!("第 2 框输出缺少时间戳 key={api_key}")),
            Some("第 3 框尾行缺失".into()),
        ];
        let redacted: Vec<Option<String>> = raw_errors
            .into_iter()
            .map(|error| redact_preview_parse_error(error, api_key))
            .collect();
        let regions: Vec<PreviewOcrRegionResult> = redacted
            .iter()
            .enumerate()
            .map(|(index, parse_error)| PreviewOcrRegionResult {
                id: format!("region-{index}"),
                slot: (index + 1) as u8,
                text: String::new(),
                secondary_text: String::new(),
                tokens: 0,
                parse_error: parse_error.clone(),
            })
            .collect();
        // 每框保留各自的脱敏错误，且密钥不泄露。
        assert!(regions[0].parse_error.is_none());
        let second = regions[1]
            .parse_error
            .as_deref()
            .expect("第 2 框错误应保留");
        assert!(!second.contains(api_key), "{second}");
        assert!(second.contains("***"), "{second}");
        assert_eq!(regions[2].parse_error.as_deref(), Some("第 3 框尾行缺失"));
        // 顶层聚合所有出错框号，不再只保留首框。
        let summary = aggregate_preview_parse_errors(&redacted).expect("顶层应聚合解析错误");
        assert!(summary.contains("框2: "), "{summary}");
        assert!(summary.contains("框3: "), "{summary}");
        assert!(!summary.contains("框1: "), "{summary}");
        assert!(!summary.contains(api_key), "{summary}");
        assert_eq!(aggregate_preview_parse_errors(&[None, None]), None);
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

    fn make_state(root: &Path) -> AppState {
        AppState::new(
            Settings::default(),
            root.join("config"),
            root.to_path_buf(),
            root.join("exe"),
        )
    }

    fn task_with_status(id: &str, dir: &Path, status: TaskStatus) -> TaskDto {
        TaskDto {
            task_id: id.into(),
            path: "/videos/a.mp4".into(),
            name: "a.mp4".into(),
            status,
            task_dir: dir.display().to_string(),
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
    fn default_text_subtitle_output_never_overwrites_and_errors_when_exhausted() {
        let root = temp_dir("subtitle-out");
        let video = root.join("movie.mkv");
        std::fs::write(&video, b"x").unwrap();

        let first = default_text_subtitle_output(&video, 2).unwrap();
        assert_eq!(first, root.join("movie.track2.srt"));
        assert!(first.is_file());

        let second = default_text_subtitle_output(&video, 2).unwrap();
        assert_eq!(second, root.join("movie.track2.1.srt"));
        assert!(second.is_file());

        // 候选耗尽时必须报错，绝不回退覆盖 base。
        let err = reserve_text_subtitle_output_with_limit(&video, 2, 1).unwrap_err();
        assert_eq!(err.code, "io");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn export_text_subtitle_sync_rejects_input_conflict_and_existing_output() {
        let root = temp_dir("subtitle-export-guard");
        let video = root.join("movie.mkv");
        std::fs::write(&video, b"video-data").unwrap();
        let tools_ok = FfmpegTools {
            ffmpeg: PathBuf::from("/bin/true"),
            ffprobe: PathBuf::from("/bin/true"),
        };

        // 1) output_path 指向输入视频本身（含相对等价路径）。
        let err =
            export_text_subtitle_sync(&tools_ok, &video, 0, Some(root.join(".").join("movie.mkv")))
                .unwrap_err();
        assert_eq!(err.code, "config");
        assert_eq!(std::fs::read(&video).unwrap(), b"video-data");

        // 2) 显式传入已存在的 output_path 时拒绝静默覆盖。
        let existing = root.join("custom.srt");
        std::fs::write(&existing, b"original-srt").unwrap();
        let err =
            export_text_subtitle_sync(&tools_ok, &video, 0, Some(existing.clone())).unwrap_err();
        assert_eq!(err.code, "config");
        assert_eq!(std::fs::read(&existing).unwrap(), b"original-srt");

        // 3) 自动生成路径遇到 ffmpeg 失败时应清理占位文件，不留 0 字节垃圾文件。
        let tools_fail = FfmpegTools {
            ffmpeg: PathBuf::from("/bin/false"),
            ffprobe: PathBuf::from("/bin/true"),
        };
        let err = export_text_subtitle_sync(&tools_fail, &video, 0, None).unwrap_err();
        assert_eq!(err.code, "media");
        assert!(!root.join("movie.track0.srt").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_completed_cache_uses_strict_whitelist_and_preserves_unmarked() {
        let root = temp_dir("clear-cache-whitelist");
        let st = make_state(&root);

        // 1) 有 .completed 标记且在内存中为 Done -> 应被清理并精确统计大小。
        let done_dir = root.join("done-task");
        std::fs::create_dir_all(&done_dir).unwrap();
        std::fs::write(done_dir.join(runner::COMPLETED_MARKER), b"completed\n").unwrap();
        std::fs::write(done_dir.join("data.bin"), vec![1u8; 128]).unwrap();
        let expected_size = dir_size(&done_dir);
        st.insert_task(
            task_with_status("done-task", &done_dir, TaskStatus::Done),
            Arc::new(AtomicBool::new(false)),
        );

        // 2) 有 .completed 但任务处于 Waiting / Paused -> 必须保留。
        let waiting_dir = root.join("waiting-task");
        std::fs::create_dir_all(&waiting_dir).unwrap();
        std::fs::write(waiting_dir.join(runner::COMPLETED_MARKER), b"completed\n").unwrap();
        st.insert_task(
            task_with_status("waiting-task", &waiting_dir, TaskStatus::Waiting),
            Arc::new(AtomicBool::new(false)),
        );

        // 3) 损坏 manifest（无 .completed）-> 一律保留。
        let corrupt_dir = root.join("corrupt-manifest");
        std::fs::create_dir_all(&corrupt_dir).unwrap();
        std::fs::write(corrupt_dir.join(ocr_core::MANIFEST_FILE), b"{broken json").unwrap();

        // 4) 有完整 manifest 但无 .completed（例如导出失败或未知状态）-> 一律保留。
        let unmarked_dir = root.join("unmarked-task");
        std::fs::create_dir_all(&unmarked_dir).unwrap();
        std::fs::write(unmarked_dir.join(ocr_core::MANIFEST_FILE), b"{}").unwrap();
        std::fs::write(unmarked_dir.join("payload.bin"), b"keep-me").unwrap();

        let res = clear_completed_cache_sync(&st, &root);
        assert_eq!(res.removed_count, 1);
        assert_eq!(res.freed_bytes, expected_size);
        assert!(!done_dir.exists());
        assert!(waiting_dir.is_dir());
        assert!(corrupt_dir.is_dir());
        assert!(unmarked_dir.is_dir());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn clear_completed_cache_does_not_count_bytes_when_remove_fails() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_dir("clear-cache-fail");
        let st = make_state(&root);

        let locked_dir = root.join("locked-done");
        let child_dir = locked_dir.join("inner");
        std::fs::create_dir_all(&child_dir).unwrap();
        std::fs::write(locked_dir.join(runner::COMPLETED_MARKER), b"completed\n").unwrap();
        std::fs::write(child_dir.join("file.bin"), vec![7u8; 256]).unwrap();

        // 把 locked_dir 设为只读不可写（0o555），使非 root 用户 remove_dir_all 无法删掉其子项。
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let res = clear_completed_cache_sync(&st, &root);
        // 若当前进程以 root 运行（能绕过 chmod 555），跳过失败断言但仍验证清理状态收敛。
        let removed = !locked_dir.exists();
        if !removed {
            assert_eq!(res.removed_count, 0);
            assert_eq!(res.freed_bytes, 0);
        } else {
            assert_eq!(res.removed_count, 1);
            assert!(res.freed_bytes > 0);
        }
        assert!(!st.is_cleaning_dir(&locked_dir));

        if locked_dir.exists() {
            let _ = std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_roi_result_maps_regions_and_hints() {
        use ocr_core::auto_roi::{AutoRoiResult, AutoRoiSample, DetectedBand, DetectedSampleBox};
        use ocr_core::types::{Roi, SubtitleAlignment};

        let empty = map_auto_roi_result(
            AutoRoiResult {
                bands: Vec::new(),
                samples: Vec::new(),
                backend: "tract".into(),
                elapsed_ms: 1,
            },
            12,
        );
        assert!(empty.regions.is_empty());
        assert!(empty.low_confidence);
        assert_eq!(
            empty.fallback_hint.as_deref(),
            Some("未检测到字幕区，请手动框选")
        );
        assert_eq!(empty.elapsed_ms, 12);

        let result = AutoRoiResult {
            bands: vec![DetectedBand {
                roi: Roi::new(0.1, 0.8, 0.8, 0.1),
                score: 0.8,
                alignment_hint: SubtitleAlignment::An2,
                detected_language: None,
                sample_count: 3,
            }],
            samples: vec![AutoRoiSample {
                time_ms: 1000,
                boxes: vec![DetectedSampleBox {
                    x: 0.1,
                    y: 0.8,
                    w: 0.8,
                    h: 0.1,
                    confidence: 0.9,
                    band_index: Some(0),
                }],
            }],
            backend: "tract".into(),
            elapsed_ms: 2,
        };
        let out = map_auto_roi_result(result, 20);
        assert_eq!(out.regions.len(), 1);
        assert_eq!(out.regions[0].slot, 1);
        assert_eq!(out.regions[0].language, "auto");
        assert_eq!(out.regions[0].origin.as_deref(), Some("auto"));
        assert_eq!(out.regions[0].alignment, SubtitleAlignment::An2);
        assert_eq!(out.bands.len(), 1);
        assert_eq!(out.bands[0].kind, "single");
        assert_eq!(out.sampled_frames, 1);
        assert_eq!(out.hit_frames, 1);
        assert!(!out.low_confidence);
        assert!(out.fallback_hint.is_none());
    }

    #[test]
    fn auto_roi_result_maps_detected_language_safely() {
        use ocr_core::auto_roi::{AutoRoiResult, DetectedBand};
        use ocr_core::types::{Roi, SubtitleAlignment};

        let cases = [
            (Some("zh"), "zh"),
            (Some("zh-tw"), "zh-tw"),
            (Some("en"), "en"),
            (Some("ja"), "ja"),
            (Some("ko"), "ko"),
            (Some("foreign"), "auto"),
            (Some("fr"), "auto"),
            (None, "auto"),
        ];
        let bands = cases
            .iter()
            .enumerate()
            .map(|(idx, (detected, _))| DetectedBand {
                roi: Roi::new(0.1, 0.1 + idx as f32 * 0.08, 0.8, 0.06),
                score: 0.9,
                alignment_hint: SubtitleAlignment::An2,
                detected_language: detected.map(str::to_string),
                sample_count: 2,
            })
            .collect();

        let out = map_auto_roi_result(
            AutoRoiResult {
                bands,
                samples: Vec::new(),
                backend: "tract".into(),
                elapsed_ms: 15,
            },
            15,
        );
        assert_eq!(out.regions.len(), cases.len());
        for (idx, (raw_detected, expected_lang)) in cases.iter().enumerate() {
            assert_eq!(out.regions[idx].language, *expected_lang);
            assert_eq!(out.regions[idx].detected_language.as_deref(), *raw_detected);
            assert_eq!(out.bands[idx].detected_language.as_deref(), *raw_detected);
        }
    }

    #[test]
    fn clear_completed_cache_preserves_exported_subtitles_in_task_dir() {
        let root = temp_dir("clear-cache-keep-srt");
        let st = make_state(&root);

        let task_dir = root.join("task-dir-output");
        let frames_dir = task_dir.join("frames");
        let region_dir = task_dir.join("region_2").join("frames");
        let extra_sub_dir = task_dir.join("exports");
        let empty_dir = task_dir.join("empty_cache");
        std::fs::create_dir_all(&frames_dir).unwrap();
        std::fs::create_dir_all(&region_dir).unwrap();
        std::fs::create_dir_all(&extra_sub_dir).unwrap();
        std::fs::create_dir_all(&empty_dir).unwrap();

        let srt_content = b"1\n00:00:01,000 --> 00:00:02,000\nhello\n";
        let ass_content = b"[Script Info]\nTitle: test\n";
        let vtt_content = b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nhi\n";
        std::fs::write(task_dir.join("output.srt"), srt_content).unwrap();
        std::fs::write(task_dir.join("custom.ass"), ass_content).unwrap();
        std::fs::write(extra_sub_dir.join("nested.vtt"), vtt_content).unwrap();

        // 中间缓存文件：frames / region_* / manifest / results / decisions / .completed / 子目录杂项。
        std::fs::write(frames_dir.join("000001.jpg"), vec![1u8; 200]).unwrap();
        std::fs::write(region_dir.join("000002.jpg"), vec![2u8; 150]).unwrap();
        std::fs::write(
            task_dir.join("region_2").join(ocr_core::MANIFEST_FILE),
            vec![3u8; 40],
        )
        .unwrap();
        std::fs::write(task_dir.join(ocr_core::MANIFEST_FILE), vec![4u8; 64]).unwrap();
        std::fs::write(task_dir.join("results.jsonl"), vec![5u8; 80]).unwrap();
        std::fs::write(task_dir.join("decisions.jsonl"), vec![6u8; 32]).unwrap();
        std::fs::write(extra_sub_dir.join("temp.log"), vec![7u8; 16]).unwrap();
        std::fs::write(task_dir.join(runner::COMPLETED_MARKER), b"completed\n").unwrap();

        let expected_freed = 200 + 150 + 40 + 64 + 80 + 32 + 16 + b"completed\n".len() as u64;
        st.insert_task(
            task_with_status("done-task", &task_dir, TaskStatus::Done),
            Arc::new(AtomicBool::new(false)),
        );

        let res = clear_completed_cache_sync(&st, &root);
        assert_eq!(res.removed_count, 1);
        assert_eq!(res.freed_bytes, expected_freed);

        // 字幕文件必须完好保留。
        assert_eq!(
            std::fs::read(task_dir.join("output.srt")).unwrap(),
            srt_content
        );
        assert_eq!(
            std::fs::read(task_dir.join("custom.ass")).unwrap(),
            ass_content
        );
        assert_eq!(
            std::fs::read(extra_sub_dir.join("nested.vtt")).unwrap(),
            vtt_content
        );

        // 缓存中间文件与无字幕子目录应已清除。
        assert!(!frames_dir.exists());
        assert!(!task_dir.join("region_2").exists());
        assert!(!empty_dir.exists());
        assert!(!task_dir.join(ocr_core::MANIFEST_FILE).exists());
        assert!(!task_dir.join("results.jsonl").exists());
        assert!(!task_dir.join("decisions.jsonl").exists());
        assert!(!extra_sub_dir.join("temp.log").exists());
        assert!(!task_dir.join(runner::COMPLETED_MARKER).exists());

        // 再次清理不应重复计数，也不得破坏已保留的字幕。
        let res2 = clear_completed_cache_sync(&st, &root);
        assert_eq!(res2.removed_count, 0);
        assert_eq!(res2.freed_bytes, 0);
        assert!(task_dir.join("output.srt").is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn remove_task_waits_for_active_paused_task_before_deleting_dir() {
        let root = temp_dir("remove-paused-active");
        let st = Arc::new(make_state(&root));
        let task_dir = root.join("paused-active-task");
        std::fs::create_dir_all(&task_dir).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let mut dto = task_with_status("t1", &task_dir, TaskStatus::Waiting);
        dto.task_dir = task_dir.display().to_string();
        st.insert_task(dto, cancel.clone());
        let (_, run_id) = st.claim_next_waiting().expect("应认领任务");
        // 模拟用户点击暂停：状态立即切为 Paused，但后台执行器仍在收尾落盘。
        st.set_status("t1", TaskStatus::Paused);
        assert_eq!(st.active_task().as_deref(), Some("t1"));

        let st_bg = st.clone();
        let dir_bg = task_dir.clone();
        let finished_write = Arc::new(AtomicBool::new(false));
        let finished_bg = finished_write.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            // 验证在后台退出前，目录仍存在，未发生并发删除。
            assert!(dir_bg.is_dir(), "等待退出前不得提前删目录");
            std::fs::write(dir_bg.join("results.jsonl"), b"flushed\n").unwrap();
            finished_bg.store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(st_bg.clear_active_if("t1", run_id));
        });

        let req = RemoveTaskRequest {
            task_id: "t1".into(),
            delete_dir: true,
        };
        remove_task_with_timeout(&st, &req, Duration::from_secs(2))
            .await
            .expect("等待后台退出后应成功移除");
        assert!(cancel.load(std::sync::atomic::Ordering::SeqCst));
        assert!(finished_write.load(std::sync::atomic::Ordering::SeqCst));
        assert!(st.task("t1").is_none());
        assert!(!task_dir.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn remove_task_aborts_when_active_task_wait_times_out() {
        let root = temp_dir("remove-timeout");
        let st = Arc::new(make_state(&root));
        let task_dir = root.join("stuck-task");
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("keep.txt"), b"busy").unwrap();

        let mut dto = task_with_status("t1", &task_dir, TaskStatus::Waiting);
        dto.task_dir = task_dir.display().to_string();
        st.insert_task(dto, Arc::new(AtomicBool::new(false)));
        let _ = st.claim_next_waiting().expect("应认领任务");
        st.set_status("t1", TaskStatus::Paused);

        let req = RemoveTaskRequest {
            task_id: "t1".into(),
            delete_dir: true,
        };
        let err = remove_task_with_timeout(&st, &req, Duration::from_millis(40))
            .await
            .unwrap_err();
        assert_eq!(err.code, "timeout");
        assert!(err.message.contains("超时"));
        // 超时中止时不得移除任务或删除目录，防止并发冲突。
        assert!(st.task("t1").is_some());
        assert!(task_dir.join("keep.txt").is_file());

        let _ = std::fs::remove_dir_all(&root);
    }
}
