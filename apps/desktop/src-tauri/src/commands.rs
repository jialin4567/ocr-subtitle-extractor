//! 全部 Tauri Command。返回值统一 `IpcResult<T>`，错误 DTO 不含 api_key 明文。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

use base64::Engine;
use ocr_core::ffmpeg::{self, FfmpegTools};
use ocr_core::pipeline;
use ocr_core::stitch::StitchConfig;
use ocr_core::types::{OcrMode, Roi, SubtitleAlignment, SubtitleAnchorLine, VideoMeta};
use ocr_core::vad::VadConfig;
use ocr_core::vlm::{RetryConfig, VlmClient};
use tauri::{AppHandle, State};
use tauri_plugin_opener::OpenerExt;

use crate::config_store;
use crate::dto::*;
use crate::event_sink::TauriEventSink;
use crate::mcp::manager::{clamp_mcp_settings_for_save, load_revocation_guard, McpServerManager};
use crate::media_server::{
    choose_playback_mode, content_type_for_direct, MediaServer, PlaybackMode,
};
use crate::runner;
use crate::state::{AppState, PlaybackSessionState};
use crate::task_service::TaskService;
#[cfg(test)]
use crate::task_service::{
    begin_resume_task, enqueue_tasks, remove_task_with_timeout, validate_enqueue_request,
};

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

/// 与 `media_server::MAX_START_MS` 对齐的流起始毫秒安全上限。
pub(crate) const MAX_STREAM_START_MS: u64 = 86_400_000_000;

/// 计算实际生效的流起始毫秒：`Direct` 固定 0；`Remux` / `Transcode`
/// 夹紧到 `[0, MAX_STREAM_START_MS]` 且严格小于 `duration_ms`（`duration_ms > 0` 时）。
pub(crate) fn clamp_stream_start_ms(mode: PlaybackMode, requested: u64, duration_ms: u64) -> u64 {
    match mode {
        PlaybackMode::Direct => 0,
        PlaybackMode::Remux | PlaybackMode::Transcode => {
            let capped = requested.min(MAX_STREAM_START_MS);
            if duration_ms > 0 {
                capped.min(duration_ms.saturating_sub(1))
            } else {
                capped
            }
        }
    }
}

fn playback_mode_name(mode: PlaybackMode) -> &'static str {
    match mode {
        PlaybackMode::Direct => "direct",
        PlaybackMode::Remux => "remux",
        PlaybackMode::Transcode => "transcode",
    }
}

fn playback_session_guard(state: &AppState) -> std::sync::MutexGuard<'_, PlaybackSessionState> {
    state
        .playback_session
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 在已持有会话锁时停止旧转流并解除旧活跃媒体保护，返回被解除的旧 `media_id`。
fn release_current_playback_locked(
    session: &mut PlaybackSessionState,
    server: &MediaServer,
) -> Option<String> {
    server.stop_active_streams();
    let previous = session.active_id.take();
    if let Some(media_id) = previous.as_deref() {
        server.release_active(media_id);
    }
    previous
}

/// `stop_video_playback` 的核心逻辑（与 Tauri State 解耦便于单测）。
fn stop_video_playback_inner(
    state: &AppState,
    server: Option<&MediaServer>,
    req: Option<StopVideoPlaybackRequest>,
) -> IpcResult<()> {
    let media_id = match req.and_then(|r| r.media_id) {
        Some(raw) => {
            if raw.trim().is_empty() {
                return Err(IpcError::new("config", "media_id 不能为空白"));
            }
            Some(raw)
        }
        None => None,
    };

    let mut session = playback_session_guard(state);
    match media_id {
        Some(media_id) => {
            if let Some(server) = server {
                server.stop_stream_for(&media_id);
                server.release_active(&media_id);
            }
            if session.active_id.as_deref() == Some(media_id.as_str()) {
                session.active_id = None;
            }
        }
        None => {
            session.epoch = session.epoch.wrapping_add(1);
            let previous = session.active_id.take();
            if let Some(server) = server {
                server.stop_active_streams();
                if let Some(previous_id) = previous.as_deref() {
                    server.release_active(previous_id);
                }
            }
        }
    }
    Ok(())
}

/// `prepare_video_playback` 的可注入核心：入口递增 epoch，完成探测与服务初始化后
/// 在同一提交临界区内校验 epoch 并提交会话，避免旧请求覆盖新会话。
async fn prepare_video_playback_inner<Probe, ProbeFut, BeforeServer, BeforeServerFut>(
    state: &Arc<AppState>,
    req: PrepareVideoPlaybackRequest,
    probe: Probe,
    before_server_init: BeforeServer,
) -> IpcResult<PrepareVideoPlaybackResponse>
where
    Probe: FnOnce(PathBuf, Option<PathBuf>, Option<PathBuf>) -> ProbeFut,
    ProbeFut: std::future::Future<Output = IpcResult<VideoMeta>>,
    BeforeServer: FnOnce() -> BeforeServerFut,
    BeforeServerFut: std::future::Future<Output = ()>,
{
    let my_epoch = {
        let mut session = playback_session_guard(state);
        session.epoch = session.epoch.wrapping_add(1);
        session.epoch
    };

    if req.path.trim().is_empty() {
        return Err(IpcError::new("config", "视频路径为空"));
    }
    let path = PathBuf::from(&req.path);
    if !path.is_file() {
        return Err(IpcError::new(
            "config",
            format!("视频不存在或不是文件：{}", path.display()),
        ));
    }

    let settings = state.settings_snapshot();
    let ffmpeg_path = settings.ffmpeg_pathbuf();
    let ffprobe_path = settings.ffprobe_pathbuf();
    let probe_path = path.clone();
    let meta = probe(probe_path, ffmpeg_path, ffprobe_path).await?;

    let mode = if req.force_transcode {
        PlaybackMode::Transcode
    } else {
        choose_playback_mode(&meta)
    };
    let content_type = content_type_for_direct(&meta).to_string();
    let duration_ms = meta.duration_ms;
    let stream_start_ms = clamp_stream_start_ms(mode, req.start_ms.unwrap_or(0), duration_ms);

    before_server_init().await;

    let state_arc = state.clone();
    let resolver: Arc<dyn Fn() -> Option<FfmpegTools> + Send + Sync> = Arc::new(move || {
        let settings = state_arc.settings_snapshot();
        detect_tools(settings.ffmpeg_pathbuf(), settings.ffprobe_pathbuf()).ok()
    });
    let server = state
        .media_server
        .get_or_try_init(|| MediaServer::start(resolver))
        .await
        .map_err(|e| IpcError::new("media", format!("启动本地媒体服务失败：{e}")))?;

    let mut session = playback_session_guard(state);
    if session.epoch != my_epoch {
        return Err(IpcError::new(
            "playback_superseded",
            "播放会话已被较新的请求或停止操作取代，请重新发起播放",
        ));
    }

    let _ = release_current_playback_locked(&mut session, server);
    let registration = server
        .register(path, mode, content_type, duration_ms)
        .map_err(|e| IpcError::new("media", format!("注册播放媒体失败：{e}")))?;
    if !server.mark_active(&registration.media_id) {
        server.release_active(&registration.media_id);
        return Err(IpcError::new("media", "标记播放会话受保护失败：媒体未注册"));
    }
    let url = match mode {
        PlaybackMode::Direct => registration.url,
        PlaybackMode::Remux | PlaybackMode::Transcode => server
            .build_stream_url(&registration.media_id, Some(stream_start_ms))
            .ok_or_else(|| {
                server.release_active(&registration.media_id);
                IpcError::new("media", "生成播放地址失败：媒体未注册")
            })?,
    };
    session.active_id = Some(registration.media_id.clone());

    Ok(PrepareVideoPlaybackResponse {
        media_id: registration.media_id,
        url,
        mode: playback_mode_name(mode).to_string(),
        seekable: registration.seekable,
        stream_start_ms,
        duration_ms,
    })
}

/// 准备视频播放：探测元数据、决策模式、按需启动本地媒体服务并注册播放地址。
#[tauri::command]
pub async fn prepare_video_playback(
    req: PrepareVideoPlaybackRequest,
    state: State<'_, Arc<AppState>>,
) -> IpcResult<PrepareVideoPlaybackResponse> {
    let state_arc = state.inner().clone();
    prepare_video_playback_inner(
        &state_arc,
        req,
        |path, ffmpeg_path, ffprobe_path| async move {
            tauri::async_runtime::spawn_blocking(move || -> IpcResult<VideoMeta> {
                let tools = detect_tools(ffmpeg_path, ffprobe_path)?;
                ffmpeg::probe_video(&tools, &path).map_err(IpcError::from)
            })
            .await
            .map_err(|e| IpcError::new("io", format!("探针任务异常：{e}")))?
        },
        || std::future::ready(()),
    )
    .await
}

/// 停止视频播放：传入 `media_id` 仅停止并释放该流；缺省则停止全部活跃流。
#[tauri::command]
pub async fn stop_video_playback(
    req: Option<StopVideoPlaybackRequest>,
    state: State<'_, Arc<AppState>>,
) -> IpcResult<()> {
    let app_state: &AppState = state.inner().as_ref();
    let server = app_state.media_server.get();
    stop_video_playback_inner(app_state, server, req)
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
    let result: IpcResult<Settings> = async {
        let _guard = state.settings_save_lock.lock().await;
        let dir = state.config_path.clone();
        let settings = tauri::async_runtime::spawn_blocking(move || config_store::load_from(&dir))
            .await
            .map_err(|e| IpcError::new("io", format!("读取设置任务异常：{e}")))??;
        state.apply_settings(settings.clone());
        Ok(settings)
    }
    .await;
    if let Err(err) = &result {
        tracing::warn!(
            command = "load_settings",
            code = %err.code,
            error = %state.secret_registry.redact(&err.message),
            "命令执行失败"
        );
    }
    result
}

#[tauri::command]
pub async fn save_settings(
    state: State<'_, Arc<AppState>>,
    settings: Settings,
) -> IpcResult<Settings> {
    save_settings_for_state(state.inner(), settings).await
}

/// 保存设置核心逻辑：在持锁后强制保留当前已应用的 MCP 配置，避免普通设置
/// 保存（例如旧草稿或自动保存）覆盖通过 `apply_mcp_config` 应用的 MCP 配置。
pub(crate) async fn save_settings_for_state(
    state: &Arc<AppState>,
    mut settings: Settings,
) -> IpcResult<Settings> {
    let result: IpcResult<Settings> = async {
        // 写盘与内存更新必须在同一把锁内完成，避免并发保存乱序/半截状态。
        let _guard = state.settings_save_lock.lock().await;
        settings.mcp = state.settings_snapshot().mcp;
        // 按内存镜像与磁盘撤权守护记录合并结果钳制 MCP 配置：普通保存绝不
        // 清除撤权保护，也不得把已降权/停用的服务写回更高权限或重新启用。
        let mut revocation_guard = state
            .mcp_revocation_guard
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        revocation_guard.merge(&load_revocation_guard(&state.config_path));
        clamp_mcp_settings_for_save(&mut settings.mcp, &revocation_guard);
        // 活跃 OCR 档命中时先同步旧 `api` 与顶层单价，避免前端保存后读回不一致。
        settings.sync_active_ocr_profile();
        settings.clamp_preview_comparison_font_size();
        settings.validate()?;
        let dir = state.config_path.clone();
        let to_save = settings.clone();
        tauri::async_runtime::spawn_blocking(move || config_store::save_to(&dir, &to_save))
            .await
            .map_err(|e| IpcError::new("io", format!("保存设置任务异常：{e}")))??;
        state.apply_settings(settings.clone());
        Ok(settings)
    }
    .await;
    if let Err(err) = &result {
        tracing::warn!(
            command = "save_settings",
            code = %err.code,
            error = %state.secret_registry.redact(&err.message),
            "命令执行失败"
        );
    }
    result
}

#[tauri::command]
pub async fn get_mcp_status(manager: State<'_, Arc<McpServerManager>>) -> IpcResult<McpStatusDto> {
    Ok(manager.get_status())
}

#[tauri::command]
pub async fn apply_mcp_config(
    manager: State<'_, Arc<McpServerManager>>,
    config: McpSettings,
) -> IpcResult<McpStatusDto> {
    let result = manager.apply_config(config).await;
    if let Err(err) = &result {
        tracing::warn!(
            command = "apply_mcp_config",
            code = %err.code,
            error = %err.message,
            "命令执行失败"
        );
    }
    result
}

#[tauri::command]
pub async fn get_mcp_token(manager: State<'_, Arc<McpServerManager>>) -> IpcResult<McpTokenDto> {
    let result = manager.get_token();
    if let Err(err) = &result {
        tracing::warn!(
            command = "get_mcp_token",
            code = %err.code,
            error = %err.message,
            "命令执行失败"
        );
    }
    result
}

#[tauri::command]
pub async fn rotate_mcp_token(manager: State<'_, Arc<McpServerManager>>) -> IpcResult<McpTokenDto> {
    let result = manager.rotate_token().await;
    if let Err(err) = &result {
        tracing::warn!(
            command = "rotate_mcp_token",
            code = %err.code,
            error = %err.message,
            "命令执行失败"
        );
    }
    result
}

#[tauri::command]
pub async fn list_network_interfaces() -> IpcResult<Vec<NetworkInterfaceDto>> {
    crate::mcp::network::list_network_interfaces()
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
    list_resumable_tasks_for_state(state.inner()).await
}

/// 可续跑列表核心（供 IPC 与重启恢复单测共用）：扫描磁盘并把未完成任务恢复进内存队列。
pub(crate) async fn list_resumable_tasks_for_state(
    state: &Arc<AppState>,
) -> IpcResult<Vec<ResumableTaskDto>> {
    let root = state.tasks_root();
    let list = tauri::async_runtime::spawn_blocking(move || runner::read_resumable(&root))
        .await
        .map_err(|e| IpcError::new("io", format!("扫描任务异常：{e}")))?;

    #[cfg(test)]
    state.run_list_resumable_after_scan_hook().await;

    // 把重启前未完成的任务恢复进内存队列：在锁内复核未在移除/清理中且磁盘标记仍有效后再提交。
    let mut valid = Vec::with_capacity(list.len());
    for item in list {
        let info = runner::task_from_resumable(&item);
        if state.reconcile_resumable_task(info) {
            valid.push(item);
        }
    }
    Ok(valid)
}

#[tauri::command]
pub async fn list_tasks(state: State<'_, Arc<AppState>>) -> IpcResult<Vec<TaskDto>> {
    Ok(state.tasks_snapshot())
}

/// 统一封装任务生命周期服务（Tauri 事件出口）。
fn task_service(app: AppHandle, state: &Arc<AppState>) -> TaskService {
    TaskService::new(state.clone(), Arc::new(TauriEventSink::new(app)))
}

#[tauri::command]
pub async fn start_task(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: EnqueueTasksRequest,
) -> IpcResult<Vec<TaskDto>> {
    task_service(app, state.inner()).start_task(req)
}

#[tauri::command]
pub async fn pause_task(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: TaskIdRequest,
) -> IpcResult<TaskDto> {
    task_service(app, state.inner()).pause_task(&req.task_id)
}

#[tauri::command]
pub async fn resume_task(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: TaskIdRequest,
) -> IpcResult<TaskDto> {
    task_service(app, state.inner()).resume_task(&req.task_id)
}

#[tauri::command]
pub async fn cancel_task(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: TaskIdRequest,
) -> IpcResult<TaskDto> {
    task_service(app, state.inner()).cancel_task(&req.task_id)
}

#[tauri::command]
pub async fn remove_task(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    req: RemoveTaskRequest,
) -> IpcResult<()> {
    task_service(app, state.inner()).remove_task(req).await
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

const MAX_CLIENT_LOG_SOURCE_CHARS: usize = 64;
const MAX_CLIENT_LOG_MESSAGE_CHARS: usize = 512;
const CLIENT_LOG_SOURCE_PREFIX_BYTES: usize = 512;
const CLIENT_LOG_MESSAGE_PREFIX_BYTES: usize = 4096;
const CLIENT_LOG_SOURCE_FIELD: &str = " source=";

fn normalize_client_log_level(level: &str) -> &'static str {
    match level.trim().to_ascii_lowercase().as_str() {
        "info" => "info",
        "error" => "error",
        _ => "warn",
    }
}

fn sanitize_client_log_source(source: &str) -> String {
    let cleaned: String = source
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '/' | '-'))
        .take(MAX_CLIENT_LOG_SOURCE_CHARS)
        .collect();
    if cleaned.is_empty() {
        "frontend".to_string()
    } else {
        cleaned
    }
}

/// 有界跳过前导空白/控制字符：最多检查 `max_scan_bytes` 字节，避免超长空白输入触发全量扫描。
fn skip_leading_filler_bounded(input: &str, max_scan_bytes: usize) -> Option<&str> {
    for (index, ch) in input.char_indices() {
        if index >= max_scan_bytes {
            break;
        }
        if !ch.is_control() && !ch.is_whitespace() {
            return Some(&input[index..]);
        }
    }
    None
}

fn collapse_client_log_message(message: &str) -> Option<String> {
    let mut normalized = String::with_capacity(message.len().min(1024));
    let mut pending_space = false;
    for ch in message.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = !normalized.is_empty();
            continue;
        }
        if pending_space {
            normalized.push(' ');
            pending_space = false;
        }
        normalized.push(ch);
    }
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn truncate_client_log_chars(text: &str, max_chars: usize, force_ellipsis: bool) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if !force_ellipsis && text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let mut truncated: String = text.chars().take(max_chars - 3).collect();
    truncated.push_str("...");
    truncated
}

#[cfg(test)]
fn sanitize_client_log_message(message: &str) -> Option<String> {
    let collapsed = collapse_client_log_message(message)?;
    Some(truncate_client_log_chars(
        &collapsed,
        MAX_CLIENT_LOG_MESSAGE_CHARS,
        false,
    ))
}

/// 前端轻量日志上报核心：只发一条 tracing 事件，统一经 `TracingLogLayer` 脱敏后
/// 写入持久化 `LogPipeline`（WARN/ERROR 再通过 `on_important` 写入内存日志）。
pub(crate) fn report_client_log_for_state(
    state: &AppState,
    level: &str,
    source: &str,
    message: &str,
) {
    let level = normalize_client_log_level(level);
    let source = match skip_leading_filler_bounded(source, CLIENT_LOG_SOURCE_PREFIX_BYTES) {
        Some(source) => {
            let (redacted, _) = state
                .secret_registry
                .redact_bounded_prefix(source, CLIENT_LOG_SOURCE_PREFIX_BYTES);
            sanitize_client_log_source(&redacted)
        }
        None => "frontend".to_string(),
    };
    let Some(message_start) = skip_leading_filler_bounded(message, CLIENT_LOG_MESSAGE_PREFIX_BYTES)
    else {
        return;
    };
    let (redacted, input_truncated) = state
        .secret_registry
        .redact_bounded_prefix(message_start, CLIENT_LOG_MESSAGE_PREFIX_BYTES);
    let Some(collapsed) = collapse_client_log_message(&redacted) else {
        return;
    };
    // `TracingLogLayer` 会在消息末尾追加 `source=<source>` 字段，为最终落盘消息
    // 预留该后缀长度后仍严格保证不超过 512 字符。
    let suffix_chars = CLIENT_LOG_SOURCE_FIELD.chars().count() + source.chars().count();
    let max_body_chars = MAX_CLIENT_LOG_MESSAGE_CHARS
        .saturating_sub(suffix_chars)
        .max(1);
    let collapsed_chars = collapsed.chars().count();
    let message = truncate_client_log_chars(
        &collapsed,
        max_body_chars,
        input_truncated || collapsed_chars > max_body_chars,
    );
    match level {
        "info" => {
            tracing::info!(target: "ocr_desktop_lib::frontend", source = %source, "{}", message);
        }
        "error" => {
            tracing::error!(target: "ocr_desktop_lib::frontend", source = %source, "{}", message);
        }
        _ => {
            tracing::warn!(target: "ocr_desktop_lib::frontend", source = %source, "{}", message);
        }
    }
}

#[tauri::command]
pub fn report_client_log(
    state: State<'_, Arc<AppState>>,
    level: String,
    source: String,
    message: String,
) -> IpcResult<()> {
    report_client_log_for_state(state.inner().as_ref(), &level, &source, &message);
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
use ocr_core::auto_roi::{AnchorAnalysisResult, AnchorProbeResult, AutoRoiResult};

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
                anchor: None,
                style_rule: None,
                role: Default::default(),
                name: None,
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
        representative_time_ms: result.representative_time_ms,
        line_boxes: Vec::new(),
    }
}

/// 组装单帧框选结果：抽样叠加框、代表帧时间戳与紧贴行框均基于同一份
/// 单帧检测结果，保证空字幕带时 `line_boxes` 为空且 `representative_time_ms` 为 `None`。
pub(crate) fn map_single_frame_result(
    boxes: &[ocr_core::auto_roi::TextBox],
    detection: ocr_core::auto_roi::SingleFrameDetectionResult,
    time_ms: u64,
    backend: String,
    elapsed_ms: u64,
) -> AutoDetectRoiResult {
    let ocr_core::auto_roi::SingleFrameDetectionResult { bands, line_boxes } = detection;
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
    let (representative_time_ms, line_boxes) = if bands.is_empty() {
        (None, Vec::new())
    } else {
        (
            Some(time_ms),
            line_boxes.into_iter().map(RoiDto::from).collect(),
        )
    };
    let result = AutoRoiResult {
        bands,
        samples: vec![ocr_core::auto_roi::AutoRoiSample {
            time_ms,
            boxes: sample_boxes,
        }],
        backend,
        elapsed_ms,
        representative_time_ms,
    };
    let mut mapped = map_auto_roi_result(result, elapsed_ms);
    mapped.line_boxes = line_boxes;
    mapped
}

const ANCHOR_LOW_CONFIDENCE_HINT: &str =
    "未检测到足够稳定的字幕行锚点，请确认视频含有清晰字幕，或改用手动框选字幕区域";

/// 一键分析抽样帧数硬上限，防止 IPC 传入超大预算拖垮分析。
pub(crate) const MAX_ANCHOR_ANALYSIS_SAMPLES: usize = 240;

fn anchor_alignment_for_cy(cy: f64) -> SubtitleAlignment {
    if cy < 0.35 {
        SubtitleAlignment::An8
    } else if cy > 0.60 {
        SubtitleAlignment::An2
    } else {
        SubtitleAlignment::An5
    }
}

/// 合并缺省值并校验一键分析参数：完全缺省仍为 `24 / 36`，
/// 校验 `1 <= initial_samples <= max_samples <= MAX_ANCHOR_ANALYSIS_SAMPLES`，
/// 且拒绝非有限 `trim_edge_ratio`，合法有限值钳制到 `[0.0, 0.45]`。
pub(crate) fn build_anchor_analysis_options(
    mode: OcrMode,
    req: &AnalyzeSubtitleAnchorsRequest,
) -> IpcResult<ocr_core::auto_roi::AutoRoiOptions> {
    let mut opts = ocr_core::auto_roi::AutoRoiOptions {
        mode,
        ..Default::default()
    };
    let initial_samples = req.initial_samples.unwrap_or(opts.initial_samples);
    let max_samples = req.max_samples.unwrap_or(opts.max_samples);
    if initial_samples == 0 {
        return Err(IpcError::new("config", "initial_samples 必须至少为 1"));
    }
    if initial_samples > max_samples {
        return Err(IpcError::new(
            "config",
            format!("initial_samples（{initial_samples}）不能超过 max_samples（{max_samples}）"),
        ));
    }
    if max_samples > MAX_ANCHOR_ANALYSIS_SAMPLES {
        return Err(IpcError::new(
            "config",
            format!("max_samples 不能超过 {MAX_ANCHOR_ANALYSIS_SAMPLES}，当前为 {max_samples}"),
        ));
    }
    opts.initial_samples = initial_samples;
    opts.max_samples = max_samples;
    if let Some(trim_edge_ratio) = req.trim_edge_ratio {
        if !trim_edge_ratio.is_finite() {
            return Err(IpcError::new("config", "trim_edge_ratio 非法"));
        }
        opts.trim_edge_ratio = trim_edge_ratio.clamp(0.0, 0.45) as f32;
    }
    Ok(opts)
}

/// 执行一键分析的 VAD 引导策略（可注入 VAD 执行闭包便于单测）：
/// 关闭时绝不调用闭包；成功（含无音轨返回空片段）透传为 `Some`；
/// 非取消错误降级为 `None`，`Cancelled` 原样透传。
pub(crate) fn resolve_anchor_analysis_speech<F>(
    use_vad: bool,
    vad_cfg: &VadConfig,
    mut run_vad: F,
) -> IpcResult<Option<Vec<ocr_core::vad::SpeechSegment>>>
where
    F: FnMut(&VadConfig) -> ocr_core::error::Result<Vec<ocr_core::vad::SpeechSegment>>,
{
    if !use_vad {
        return Ok(None);
    }
    match run_vad(vad_cfg) {
        Ok(segments) => Ok(Some(segments)),
        Err(ocr_core::error::OcrError::Cancelled) => {
            Err(IpcError::from(ocr_core::error::OcrError::Cancelled))
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "VAD 人声检测失败，降级为非 VAD 引导字幕行分析"
            );
            Ok(None)
        }
    }
}

/// 将锚点行原始语种标签映射到前端 `RegionLanguage` 白名单与 `detectedLanguage`。
/// 无法具体归类时返回 `("auto", None)`，不把未知标签猜成具体语种。
fn map_anchor_region_language(detected: Option<&str>) -> (&str, Option<&str>) {
    match detected {
        Some(lang) if matches!(lang, "zh" | "zh-tw" | "en" | "ja" | "ko") => (lang, Some(lang)),
        _ => ("auto", None),
    }
}

/// 逐条转换并校验探测锚点：数量上限 `MAX_SUBTITLE_REGIONS`，
/// 逐条校验通过后再检查整组 ID 唯一，避免重复 ID 穿过探测入口。
pub(crate) fn convert_probe_anchor_lines(
    raw_anchors: Vec<SubtitleAnchorLineDto>,
) -> IpcResult<Vec<SubtitleAnchorLine>> {
    if raw_anchors.len() > ocr_core::types::MAX_SUBTITLE_REGIONS {
        return Err(IpcError::new(
            "config",
            format!(
                "锚点数量不能超过 {} 个",
                ocr_core::types::MAX_SUBTITLE_REGIONS
            ),
        ));
    }
    let mut anchors = Vec::with_capacity(raw_anchors.len());
    for anchor in raw_anchors {
        anchors.push(SubtitleAnchorLine::try_from(anchor).map_err(IpcError::from)?);
    }
    let mut seen = std::collections::HashSet::with_capacity(anchors.len());
    for anchor in &anchors {
        if !seen.insert(anchor.id) {
            return Err(IpcError::new(
                "config",
                format!("锚点 ID 重复：{}", anchor.id),
            ));
        }
    }
    Ok(anchors)
}

/// 工字锚点分析结果 DTO 组装（供命令与单测复用）：
/// 在 IPC 结果边界统一截断为最多 `MAX_SUBTITLE_REGIONS` 条，并由同一批选中锚点
/// 生成 `lines` 与兼容 `regions`，保证两数组同序一一对应、槽位连续唯一。
pub(crate) fn map_anchor_analysis_result(
    result: AnchorAnalysisResult,
    elapsed_ms: u64,
) -> AnalyzeSubtitleAnchorsResult {
    let truncated_line_count = result
        .lines
        .len()
        .saturating_sub(ocr_core::types::MAX_SUBTITLE_REGIONS);
    let selected: Vec<SubtitleAnchorLine> = result
        .lines
        .into_iter()
        .take(ocr_core::types::MAX_SUBTITLE_REGIONS)
        .collect();
    let regions: Vec<SubtitleRegionDto> = selected
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let roi = line.vlm_safe_roi.unwrap_or_else(|| {
                line.to_horizontal_band_roi(0.15)
                    .unwrap_or_else(|_| Roi::new(0.0, 0.0, 1.0, 1.0))
            });
            let (language, detected_language) =
                map_anchor_region_language(line.language.as_deref());
            SubtitleRegionDto {
                id: format!("anchor-{}", line.id),
                slot: (index + 1).min(ocr_core::types::MAX_SUBTITLE_REGIONS) as u8,
                roi: RoiDto::from(roi),
                language: language.to_string(),
                detected_language: detected_language.map(str::to_string),
                alignment: anchor_alignment_for_cy(line.cy),
                wrap: ocr_core::types::SubtitleWrap::default(),
                origin: Some("auto".into()),
                anchor: None,
                style_rule: None,
                role: Default::default(),
                name: None,
            }
        })
        .collect();
    let lines: Vec<SubtitleAnchorLineDto> = selected
        .iter()
        .cloned()
        .map(SubtitleAnchorLineDto::from)
        .collect();
    let fallback_hint = result
        .low_confidence
        .then(|| ANCHOR_LOW_CONFIDENCE_HINT.to_string());
    AnalyzeSubtitleAnchorsResult {
        lines,
        regions,
        truncated_line_count,
        sampled_frames: result.sampled_frames,
        used_vad_guidance: result.used_vad_guidance,
        used_high_recall_fallback: result.used_high_recall_fallback,
        low_confidence: result.low_confidence,
        elapsed_ms,
        fallback_hint,
        representative_time_ms: result.representative_time_ms,
    }
}

/// 当前帧多锚点探测结果 DTO 组装：严格按传入锚点原顺序一一对应，
/// 未命中/缺失探测结果返回 `matched = false` 与空框列表。
pub(crate) fn map_frame_anchor_probes(
    anchors: &[SubtitleAnchorLine],
    probes: &[Option<AnchorProbeResult>],
) -> Vec<FrameAnchorProbeItemDto> {
    anchors
        .iter()
        .enumerate()
        .map(
            |(index, anchor)| match probes.get(index).and_then(|probe| probe.as_ref()) {
                Some(probe) => FrameAnchorProbeItemDto {
                    anchor_id: anchor.id,
                    matched: true,
                    dedup_roi: Some(RoiDto::from(probe.dedup_roi)),
                    ocr_roi: Some(RoiDto::from(probe.ocr_roi)),
                    matched_boxes: probe
                        .matched_boxes
                        .iter()
                        .map(|b| AutoRoiBoxDto {
                            x: b.x,
                            y: b.y,
                            w: b.w,
                            h: b.h,
                            confidence: b.confidence,
                            band_index: None,
                        })
                        .collect(),
                },
                None => FrameAnchorProbeItemDto {
                    anchor_id: anchor.id,
                    matched: false,
                    dedup_roi: None,
                    ocr_roi: None,
                    matched_boxes: Vec::new(),
                },
            },
        )
        .collect()
}

/// 自动框选阻塞核心：不依赖 Tauri 运行时，供 IPC 命令与 MCP 工具共享。
///
/// - `cancel` 由调用方共享，超时/取消时由 MCP 工具置位，core 在抽样检查点协作退出；
/// - 参数校验与结果映射保持与原 IPC 命令一致。
pub(crate) fn auto_detect_roi_blocking(
    settings: &Settings,
    req: &AutoDetectRoiRequest,
    cancel: &AtomicBool,
) -> IpcResult<AutoDetectRoiResult> {
    let started = std::time::Instant::now();
    if req.path.as_os_str().is_empty() || !req.path.is_file() {
        return Err(IpcError::new(
            "config",
            format!("视频不存在或不是文件：{}", req.path.display()),
        ));
    }
    let effective_mode = req.mode.unwrap_or(settings.run.mode);
    let ffmpeg_path = req
        .ffmpeg_path
        .clone()
        .or_else(|| settings.ffmpeg_pathbuf());
    let ffprobe_path = req
        .ffprobe_path
        .clone()
        .or_else(|| settings.ffprobe_pathbuf());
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
    let tools = detect_tools(ffmpeg_path, ffprobe_path)?;
    let detector = ocr_core::text_detector::TractTextDetector::global();
    let result = ocr_core::auto_roi::auto_detect_video_rois(
        &tools,
        &req.path,
        &opts,
        detector,
        |_done, _total| {},
        cancel,
    )
    .map_err(IpcError::from)?;
    Ok(map_auto_roi_result(
        result,
        started.elapsed().as_millis() as u64,
    ))
}

/// 自动框选：两阶段抽样整帧文本检测并聚类出字幕带/预填多框。
#[tauri::command]
pub async fn auto_detect_roi(
    state: State<'_, Arc<AppState>>,
    req: AutoDetectRoiRequest,
) -> IpcResult<AutoDetectRoiResult> {
    let started = std::time::Instant::now();
    let video_name = req
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "<unknown>".to_string());
    let requested_mode = req.mode;
    let requested_max_regions = req.max_regions;
    let settings = state.settings_snapshot();
    let result: IpcResult<AutoDetectRoiResult> = tauri::async_runtime::spawn_blocking(move || {
        let cancel = AtomicBool::new(false);
        auto_detect_roi_blocking(&settings, &req, &cancel)
    })
    .await
    .map_err(|e| IpcError::new("io", format!("自动框选任务异常：{e}")))?;
    log_auto_detect_roi_result(
        &video_name,
        requested_mode,
        requested_max_regions,
        started.elapsed().as_millis() as u64,
        &result,
    );
    result
}

fn log_auto_detect_roi_result(
    video_name: &str,
    requested_mode: Option<OcrMode>,
    requested_max_regions: Option<usize>,
    elapsed_ms: u64,
    result: &IpcResult<AutoDetectRoiResult>,
) {
    match result {
        Ok(out) => tracing::info!(
            video = %video_name,
            mode = ?requested_mode,
            regions = out.regions.len(),
            bands = out.bands.len(),
            backend = %out.backend,
            low_confidence = out.low_confidence,
            elapsed_ms = out.elapsed_ms,
            "自动框选完成"
        ),
        Err(err) => tracing::warn!(
            video = %video_name,
            mode = ?requested_mode,
            requested_max_regions = ?requested_max_regions,
            elapsed_ms = elapsed_ms,
            error_code = %err.code,
            "自动框选失败"
        ),
    }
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
        let detection = match ocr_core::lang_classifier::TractLineClassifier::global() {
            Ok(classifier) => ocr_core::auto_roi::detect_single_frame_bands_and_lines_with_mode(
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
                ocr_core::auto_roi::detect_single_frame_bands_and_lines(&boxes)
            }
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(map_single_frame_result(
            &boxes,
            detection,
            time_ms,
            detector.name().to_string(),
            elapsed_ms,
        ))
    })
    .await
    .map_err(|e| IpcError::new("io", format!("单帧框选任务异常：{e}")))?
}

/// VAD 引导一键分析字幕行锚点：优先在 VAD 人声区间抽样，
/// 无音轨或 VAD 异常时自动降级为全片抽样，绝不因音轨问题阻断分析。
#[tauri::command]
pub async fn analyze_subtitle_anchors(
    state: State<'_, Arc<AppState>>,
    req: AnalyzeSubtitleAnchorsRequest,
) -> IpcResult<AnalyzeSubtitleAnchorsResult> {
    let started = std::time::Instant::now();
    let path = PathBuf::from(req.path.trim());
    if req.path.trim().is_empty() || !path.is_file() {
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
    let opts = build_anchor_analysis_options(effective_mode, &req)?;
    let use_vad = req.vad_enabled();
    let vad_cfg = match req.vad {
        Some(vad) => VadConfig::try_from(vad).map_err(IpcError::from)?,
        None => VadConfig::default(),
    };

    tauri::async_runtime::spawn_blocking(move || -> IpcResult<AnalyzeSubtitleAnchorsResult> {
        let tools = detect_tools(ffmpeg_path, ffprobe_path)?;
        let meta = ffmpeg::probe_video(&tools, &path).map_err(IpcError::from)?;
        let speech = resolve_anchor_analysis_speech(use_vad, &vad_cfg, |cfg| {
            ocr_core::vad::detect_speech_in_video(&tools, &path, meta.duration_ms, cfg)
        })?;
        let result = ocr_core::auto_roi::analyze_subtitle_anchor_lines_with_global_detector(
            &tools,
            &path,
            &meta,
            &opts,
            effective_mode,
            speech.as_deref(),
        )
        .map_err(IpcError::from)?;
        Ok(map_anchor_analysis_result(
            result,
            started.elapsed().as_millis() as u64,
        ))
    })
    .await
    .map_err(|e| IpcError::new("io", format!("字幕锚点分析任务异常：{e}")))?
}

/// 当前帧多锚点实时探测：单帧抽取 + 高召回文本检测，按锚点顺序返回双轨框。
#[tauri::command]
pub async fn probe_frame_anchors(
    state: State<'_, Arc<AppState>>,
    req: ProbeFrameAnchorsRequest,
) -> IpcResult<ProbeFrameAnchorsResult> {
    let started = std::time::Instant::now();
    let ProbeFrameAnchorsRequest {
        path: raw_path,
        time_ms,
        anchors: raw_anchors,
        ffmpeg_path: raw_ffmpeg_path,
        ffprobe_path: raw_ffprobe_path,
    } = req;
    let anchors = convert_probe_anchor_lines(raw_anchors)?;
    if anchors.is_empty() {
        return Ok(ProbeFrameAnchorsResult {
            time_ms,
            items: Vec::new(),
            elapsed_ms: started.elapsed().as_millis() as u64,
        });
    }
    let path = PathBuf::from(raw_path.trim());
    if raw_path.trim().is_empty() || !path.is_file() {
        return Err(IpcError::new(
            "config",
            format!("视频不存在或不是文件：{}", path.display()),
        ));
    }
    let settings = state.settings_snapshot();
    let ffmpeg_path = raw_ffmpeg_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| settings.ffmpeg_pathbuf());
    let ffprobe_path = raw_ffprobe_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| settings.ffprobe_pathbuf());

    tauri::async_runtime::spawn_blocking(move || -> IpcResult<ProbeFrameAnchorsResult> {
        let tools = detect_tools(ffmpeg_path, ffprobe_path)?;
        let meta = ffmpeg::probe_video(&tools, &path).map_err(IpcError::from)?;
        let rgb = ffmpeg::extract_frame_rgb24(&tools, &path, time_ms, meta.width, meta.height)
            .map_err(IpcError::from)?;
        let detector = ocr_core::text_detector::TractTextDetector::global();
        let boxes = detector
            .detect_high_res(&rgb, meta.width, meta.height)
            .map_err(IpcError::from)?;
        let probes = ocr_core::auto_roi::probe_anchor_lines_in_frame(&anchors, &boxes);
        Ok(ProbeFrameAnchorsResult {
            time_ms,
            items: map_frame_anchor_probes(&anchors, &probes),
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    })
    .await
    .map_err(|e| IpcError::new("io", format!("当前帧锚点探测任务异常：{e}")))?
}

#[derive(Debug, Clone)]
pub(crate) struct PreviewOcrTarget {
    pub(crate) id: String,
    pub(crate) slot: u8,
    pub(crate) wrap: ocr_core::types::SubtitleWrap,
    pub(crate) roi: ocr_core::types::Roi,
    pub(crate) effective_mode: OcrMode,
    pub(crate) effective_target_language: Option<String>,
    pub(crate) normalized_style_rule: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct PreviewOcrSprite {
    pub(crate) id: String,
    pub(crate) slot: u8,
    pub(crate) wrap: ocr_core::types::SubtitleWrap,
    pub(crate) jpeg: Vec<u8>,
    pub(crate) effective_mode: OcrMode,
    pub(crate) effective_target_language: Option<String>,
    pub(crate) normalized_style_rule: Option<String>,
}

/// 单帧试识别执行计划：由请求与本地设置解析得到，供命令与 MCP 工具共享。
#[derive(Debug, Clone)]
pub(crate) struct PreviewOcrPlan {
    pub(crate) api_key: String,
    pub(crate) api: ocr_core::config::ApiConfig,
    pub(crate) model: String,
    pub(crate) stitch_cfg: StitchConfig,
    pub(crate) ffmpeg_path: Option<PathBuf>,
    pub(crate) ffprobe_path: Option<PathBuf>,
    pub(crate) path: PathBuf,
    pub(crate) time_ms: u64,
    pub(crate) targets: Vec<PreviewOcrTarget>,
    pub(crate) is_multi: bool,
}

/// 第一阶段：校验时间点/API 设置与样式规则，并展开单框或多框裁剪目标。
pub(crate) fn build_preview_ocr_plan(
    settings: &Settings,
    req: &PreviewOcrFrameRequest,
) -> IpcResult<PreviewOcrPlan> {
    if !req.timestamp_sec.is_finite() || req.timestamp_sec < 0.0 {
        return Err(IpcError::new("config", "时间点非法"));
    }
    let api_settings = req.api.clone().unwrap_or_else(|| settings.effective_api());
    api_settings.validate()?;
    let api_key = api_settings.api_key.clone();
    let api = api_settings.to_api_config();
    let model = api.model.clone();
    let effective_mode = req.mode.unwrap_or(settings.run.mode);
    // 归一化空串/纯空白目标语言，确保分组键与 VlmClient 实际生效值一致。
    let effective_target_language = req
        .target_language
        .clone()
        .or_else(|| settings.run.target_language.clone())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let stitch_width = req.stitch_width.unwrap_or(settings.run.stitch_width);
    let stitch_cfg = StitchConfig::for_width(stitch_width, 1);
    let ffmpeg_path = req
        .ffmpeg_path
        .clone()
        .or_else(|| settings.ffmpeg_pathbuf());
    let ffprobe_path = req
        .ffprobe_path
        .clone()
        .or_else(|| settings.ffprobe_pathbuf());
    let time_ms = (req.timestamp_sec * 1000.0).round() as u64;

    let top_level_style_rule = ocr_core::types::normalize_style_rule(req.style_rule.as_deref())
        .map_err(|err| IpcError::new("config", format!("顶层 style_rule 不合法：{err}")))?;
    let mut regions = req.regions.clone();
    regions.sort_by_key(|region| region.slot);
    let is_multi = !regions.is_empty();
    if is_multi && top_level_style_rule.is_some() {
        return Err(IpcError::new(
            "config",
            "已提供 regions 时不得同时设置顶层 style_rule（请写入对应字幕区域）",
        ));
    }
    let targets: Vec<PreviewOcrTarget> = if is_multi {
        regions
            .iter()
            .enumerate()
            .map(|(index, region)| {
                region.validate().map_err(|err| IpcError {
                    message: format!("第 {} 个字幕区域：{}", index + 1, err.message),
                    ..err
                })?;
                let normalized_style_rule = ocr_core::types::normalize_style_rule(
                    region.style_rule.as_deref(),
                )
                .map_err(|err| {
                    IpcError::new(
                        "config",
                        format!("第 {} 个字幕区域 styleRule 不合法：{err}", index + 1),
                    )
                })?;
                Ok(PreviewOcrTarget {
                    id: region.id.clone(),
                    slot: region.slot,
                    wrap: region.wrap.clone(),
                    roi: region.roi.to_roi(),
                    effective_mode,
                    effective_target_language: effective_target_language.clone(),
                    normalized_style_rule,
                })
            })
            .collect::<IpcResult<Vec<_>>>()?
    } else {
        req.roi.validate()?;
        vec![PreviewOcrTarget {
            id: String::new(),
            slot: 0,
            wrap: req.primary_wrap.clone(),
            roi: req.roi.to_roi(),
            effective_mode,
            effective_target_language,
            normalized_style_rule: top_level_style_rule,
        }]
    };
    Ok(PreviewOcrPlan {
        api_key,
        api,
        model,
        stitch_cfg,
        ffmpeg_path,
        ffprobe_path,
        path: req.path.clone(),
        time_ms,
        targets,
        is_multi,
    })
}

/// 第二阶段（阻塞）：抽帧并裁剪各目标 ROI，保留未编号的单框裁剪 JPEG。
///
/// 编号与拼图推迟到第三阶段按请求上下文分组后统一完成，确保同组 `k` 个区域
/// 合并为一张带 `[01]..[kk]` 编号的拼图并按单次逻辑请求识别。
pub(crate) fn prepare_preview_sprites(
    plan: &PreviewOcrPlan,
    cancel: &AtomicBool,
) -> IpcResult<Vec<PreviewOcrSprite>> {
    if cancel.load(Ordering::Relaxed) {
        return Err(IpcError::from(ocr_core::error::OcrError::Cancelled));
    }
    let tools = detect_tools(plan.ffmpeg_path.clone(), plan.ffprobe_path.clone())?;
    let frame = ffmpeg::extract_preview_jpeg(&tools, &plan.path, plan.time_ms, None)
        .map_err(IpcError::from)?;
    let mut sprites = Vec::with_capacity(plan.targets.len());
    for target in &plan.targets {
        if cancel.load(Ordering::Relaxed) {
            return Err(IpcError::from(ocr_core::error::OcrError::Cancelled));
        }
        let cropped = crop_preview_jpeg(&frame, &target.roi)?;
        sprites.push(PreviewOcrSprite {
            id: target.id.clone(),
            slot: target.slot,
            wrap: target.wrap.clone(),
            jpeg: cropped,
            effective_mode: target.effective_mode,
            effective_target_language: target.effective_target_language.clone(),
            normalized_style_rule: target.normalized_style_rule.clone(),
        });
    }
    Ok(sprites)
}

/// 等待一次异步 VLM 调用：提供取消通知时，取消/超时立即 drop 飞行中的 future。
async fn await_preview_call<T, F>(
    future: F,
    cancel: &AtomicBool,
    notify: Option<&tokio::sync::Notify>,
) -> Result<T, ocr_core::error::OcrError>
where
    F: std::future::Future<Output = Result<T, ocr_core::error::OcrError>>,
{
    if cancel.load(Ordering::Relaxed) {
        return Err(ocr_core::error::OcrError::Cancelled);
    }
    let Some(notify) = notify else {
        return future.await;
    };
    let notified = notify.notified();
    tokio::pin!(notified);
    // 先注册 waiter 再复查标志，避免取消发生在复查与注册之间导致丢唤醒。
    notified.as_mut().enable();
    if cancel.load(Ordering::Relaxed) {
        return Err(ocr_core::error::OcrError::Cancelled);
    }
    tokio::pin!(future);
    tokio::select! {
        biased;
        _ = &mut notified => Err(ocr_core::error::OcrError::Cancelled),
        result = &mut future => result,
    }
}

fn preview_sprites_share_request_context(a: &PreviewOcrSprite, b: &PreviewOcrSprite) -> bool {
    a.effective_mode == b.effective_mode
        && a.effective_target_language == b.effective_target_language
        && a.normalized_style_rule == b.normalized_style_rule
}

#[cfg(test)]
type PreviewStitchTestHook = std::sync::Arc<dyn Fn(&[Vec<u8>]) + Send + Sync>;

#[cfg(test)]
static PREVIEW_STITCH_TEST_HOOK: std::sync::Mutex<Option<PreviewStitchTestHook>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn run_preview_stitch_test_hook(jpegs: &[Vec<u8>]) {
    let hook = PREVIEW_STITCH_TEST_HOOK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(hook) = hook {
        hook(jpegs);
    }
}

/// 将同组 `k` 张未编号裁剪图通过 `ocr-core::stitch::render_sprite_from_jpegs`
/// 在纯内存中拼成 1 张带 `[01]..[kk]` 双侧编号的 JPEG（不创建任何临时文件）。
fn render_preview_group_jpeg(jpegs: &[Vec<u8>], cfg: &StitchConfig) -> IpcResult<Vec<u8>> {
    if jpegs.is_empty() {
        return Err(IpcError::new("config", "试识别拼图分组为空"));
    }
    let slices: Vec<&[u8]> = jpegs.iter().map(Vec::as_slice).collect();
    ocr_core::stitch::render_sprite_from_jpegs(&slices, cfg).map_err(IpcError::from)
}

/// 单个分组请求/解析失败时，把脱敏错误写入组内全部区域结果，保留其他分组结果。
fn record_preview_group_failure(
    group: &[(usize, PreviewOcrSprite)],
    results: &mut [Option<PreviewOcrRegionResult>],
    parse_errors: &mut [Option<String>],
    first_transport_error: &mut Option<IpcError>,
    api_key: &str,
    err: IpcError,
) {
    let ipc = redact_ipc_error(err, api_key);
    let message = if ipc.message.trim().is_empty() {
        ipc.code.clone()
    } else {
        ipc.message.clone()
    };
    if first_transport_error.is_none() {
        *first_transport_error = Some(ipc);
    }
    for (original_index, sprite) in group {
        parse_errors[*original_index] = Some(message.clone());
        results[*original_index] = Some(PreviewOcrRegionResult {
            id: sprite.id.clone(),
            slot: sprite.slot,
            text: String::new(),
            secondary_text: String::new(),
            tokens: 0,
            parse_error: Some(message.clone()),
        });
    }
}

/// 第三阶段：按 `(effective_mode, effective_target_language, normalized_style_rule)`
/// 异构分组，同组拼成一张编号拼图后仅发 1 次请求；结果按原始 `plan.targets` 位置稳定归位。
pub(crate) async fn recognize_preview_sprites(
    plan: &PreviewOcrPlan,
    sprites: Vec<PreviewOcrSprite>,
    started: std::time::Instant,
    cancel: &AtomicBool,
    notify: Option<&tokio::sync::Notify>,
) -> IpcResult<PreviewOcrResultDto> {
    if cancel.load(Ordering::Relaxed) {
        return Err(IpcError::from(ocr_core::error::OcrError::Cancelled));
    }

    // 保持首次出现顺序分组；组内保留原始下标，以便最终按 plan.targets 顺序回填。
    let mut groups: Vec<Vec<(usize, PreviewOcrSprite)>> = Vec::new();
    let mut total_sprites = 0usize;
    for (index, sprite) in sprites.into_iter().enumerate() {
        total_sprites += 1;
        if let Some(group) = groups
            .iter_mut()
            .find(|group| preview_sprites_share_request_context(&group[0].1, &sprite))
        {
            group.push((index, sprite));
        } else {
            groups.push(vec![(index, sprite)]);
        }
    }

    let api_key = &plan.api_key;
    let is_multi = plan.is_multi;
    let mut results: Vec<Option<PreviewOcrRegionResult>> =
        (0..total_sprites).map(|_| None).collect();
    let mut parse_errors: Vec<Option<String>> = vec![None; total_sprites];
    let mut first_transport_error: Option<IpcError> = None;
    let mut any_call_ok = false;
    let mut total_tokens = 0u64;

    // 整次试识别仅构造一个共享客户端：各异构组复用其 HTTP 客户端与同一 RPM 限速器，
    // 确保跨组首发/重试/降级共享最小发包间隔。
    let api = plan.api.clone();
    let stitch_cfg_for_client = plan.stitch_cfg;
    let client = tokio::task::spawn_blocking(move || {
        VlmClient::new(api, RetryConfig::default(), stitch_cfg_for_client).map_err(IpcError::from)
    })
    .await
    .map_err(|e| IpcError::new("io", format!("构造客户端异常：{e}")))??;
    if cancel.load(Ordering::Relaxed) {
        return Err(IpcError::from(ocr_core::error::OcrError::Cancelled));
    }

    for group in groups {
        if cancel.load(Ordering::Relaxed) {
            return Err(IpcError::from(ocr_core::error::OcrError::Cancelled));
        }
        let Some((_, first_sprite)) = group.first() else {
            continue;
        };
        let group_size = group.len();
        let group_mode = first_sprite.effective_mode;
        let group_target_language = first_sprite.effective_target_language.clone();
        let group_style_rule = first_sprite.normalized_style_rule.clone();

        let group_jpegs: Vec<Vec<u8>> = group
            .iter()
            .map(|(_, sprite)| sprite.jpeg.clone())
            .collect();
        let stitch_cfg_for_stitch = plan.stitch_cfg;
        let stitched = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            run_preview_stitch_test_hook(&group_jpegs);
            render_preview_group_jpeg(&group_jpegs, &stitch_cfg_for_stitch)
        })
        .await;
        if cancel.load(Ordering::Relaxed) {
            return Err(IpcError::from(ocr_core::error::OcrError::Cancelled));
        }
        let stitched_jpeg = match stitched {
            Ok(Ok(jpeg)) => jpeg,
            Ok(Err(err)) => {
                record_preview_group_failure(
                    &group,
                    &mut results,
                    &mut parse_errors,
                    &mut first_transport_error,
                    api_key,
                    err,
                );
                continue;
            }
            Err(err) => {
                record_preview_group_failure(
                    &group,
                    &mut results,
                    &mut parse_errors,
                    &mut first_transport_error,
                    api_key,
                    IpcError::new("io", format!("试识别拼图任务异常：{err}")),
                );
                continue;
            }
        };
        if cancel.load(Ordering::Relaxed) {
            return Err(IpcError::from(ocr_core::error::OcrError::Cancelled));
        }

        match await_preview_call(
            client.smoke_with_options(
                &stitched_jpeg,
                group_size,
                group_mode,
                group_target_language.as_deref(),
                group_style_rule.as_deref(),
            ),
            cancel,
            notify,
        )
        .await
        {
            Ok(smoke) => {
                any_call_ok = true;
                let tokens = smoke.usage.total_tokens;
                total_tokens = total_tokens.saturating_add(tokens);
                if let Some(parsed) = smoke.parsed.as_ref() {
                    for (group_pos, (original_index, sprite)) in group.iter().enumerate() {
                        let local_id = group_pos as u32 + 1;
                        let Some(item) = parsed.items.iter().find(|item| item.id == local_id)
                        else {
                            let message = format!("响应缺少编号 {local_id} 对应结果");
                            parse_errors[*original_index] = Some(message.clone());
                            results[*original_index] = Some(PreviewOcrRegionResult {
                                id: sprite.id.clone(),
                                slot: sprite.slot,
                                text: String::new(),
                                secondary_text: String::new(),
                                tokens: if group_pos == 0 { tokens } else { 0 },
                                parse_error: Some(message),
                            });
                            continue;
                        };
                        // 试识别只裁剪主框区（或单个 region），主语与副语都按该框包装统一套壳，
                        // 与批量导出按框区包装的语义保持一致；`[OCR_FAILED]` 与空行由 `apply` 自动跳过。
                        let (raw_text, raw_secondary) =
                            map_preview_texts(group_mode, &item.zh, &item.en);
                        let (text, secondary_text) =
                            apply_preview_wrap(&sprite.wrap, raw_text, raw_secondary);
                        parse_errors[*original_index] = None;
                        results[*original_index] = Some(PreviewOcrRegionResult {
                            id: sprite.id.clone(),
                            slot: sprite.slot,
                            text,
                            secondary_text,
                            // 组内共享一次逻辑请求用量：仅在组内首框归属总用量，避免重复累加。
                            tokens: if group_pos == 0 { tokens } else { 0 },
                            parse_error: None,
                        });
                    }
                } else {
                    let message = redact_preview_parse_error(smoke.parse_error, api_key)
                        .filter(|text| !text.trim().is_empty())
                        .unwrap_or_else(|| "响应解析失败".to_string());
                    for (group_pos, (original_index, sprite)) in group.iter().enumerate() {
                        parse_errors[*original_index] = Some(message.clone());
                        results[*original_index] = Some(PreviewOcrRegionResult {
                            id: sprite.id.clone(),
                            slot: sprite.slot,
                            text: String::new(),
                            secondary_text: String::new(),
                            tokens: if group_pos == 0 { tokens } else { 0 },
                            parse_error: Some(message.clone()),
                        });
                    }
                }
            }
            Err(ocr_core::error::OcrError::Cancelled) => {
                return Err(IpcError::from(ocr_core::error::OcrError::Cancelled));
            }
            Err(err) => {
                // 单个异构组失败仅记录该组脱敏错误，不影响其他成功组结果。
                record_preview_group_failure(
                    &group,
                    &mut results,
                    &mut parse_errors,
                    &mut first_transport_error,
                    api_key,
                    IpcError::from(err),
                );
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(IpcError::from(ocr_core::error::OcrError::Cancelled));
    }
    if !any_call_ok {
        if let Some(err) = first_transport_error {
            return Err(err);
        }
    }

    let region_results: Vec<PreviewOcrRegionResult> = results
        .into_iter()
        .map(|result| result.expect("每个试识别框都应写入结果"))
        .collect();
    let (text, secondary_text) = region_results
        .first()
        .map(|result| (result.text.clone(), result.secondary_text.clone()))
        .unwrap_or_default();
    let output_regions = if is_multi { region_results } else { Vec::new() };
    Ok(PreviewOcrResultDto {
        text,
        secondary_text,
        elapsed_ms: started.elapsed().as_millis() as u64,
        total_tokens,
        model: plan.model.clone(),
        parse_error: aggregate_preview_parse_errors(&parse_errors),
        region_results: output_regions,
    })
}

/// 单帧试识别共享入口：不依赖 Tauri 运行时，供 IPC 命令与 MCP 工具共享。
///
/// 内部使用 `tokio::task::spawn_blocking` 隔离抽帧/拼图/客户端构造等 CPU 与阻塞操作；
/// `cancel` 在阶段间与逐框循环中协作检查，超时时由 MCP 工具置位并经 `notify`
/// 中断飞行中的异步 VLM 请求；无法中断的阻塞阶段会一直持有许可直到其真正结束。
pub(crate) async fn execute_preview_ocr_frame(
    settings: &Settings,
    req: PreviewOcrFrameRequest,
    cancel: Arc<AtomicBool>,
    notify: Option<Arc<tokio::sync::Notify>>,
) -> IpcResult<PreviewOcrResultDto> {
    let started = std::time::Instant::now();
    let plan = build_preview_ocr_plan(settings, &req)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(IpcError::from(ocr_core::error::OcrError::Cancelled));
    }
    let plan_for_sprites = plan.clone();
    let cancel_for_sprites = Arc::clone(&cancel);
    let sprites = tokio::task::spawn_blocking(move || {
        prepare_preview_sprites(&plan_for_sprites, &cancel_for_sprites)
    })
    .await
    .map_err(|e| IpcError::new("io", format!("预览抽帧任务异常：{e}")))??;
    if cancel.load(Ordering::Relaxed) {
        return Err(IpcError::from(ocr_core::error::OcrError::Cancelled));
    }
    recognize_preview_sprites(&plan, sprites, started, &cancel, notify.as_deref()).await
}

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
    let video_name = req
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "<unknown>".to_string());
    let timestamp_sec = req.timestamp_sec;
    let requested_regions = req.regions.len().max(1);
    let settings = state.settings_snapshot();
    let cancel = Arc::new(AtomicBool::new(false));
    let result = execute_preview_ocr_frame(&settings, req, cancel, None).await;
    log_preview_ocr_result(
        &video_name,
        timestamp_sec,
        requested_regions,
        started.elapsed().as_millis() as u64,
        &result,
    );
    result
}

/// 仅允许严格匹配 `image/(jpeg|jpg|png|webp);base64`（大小写无关）的图片 Data URL 元信息。
fn is_supported_image_data_url_meta(meta: &str) -> bool {
    [
        "image/jpeg;base64",
        "image/jpg;base64",
        "image/png;base64",
        "image/webp;base64",
    ]
    .iter()
    .any(|allowed| meta.eq_ignore_ascii_case(allowed))
}

/// 解码一张样式分析样本图：允许裸 Base64 或严格图片 `data:image/<subtype>;base64,` 前缀，
/// 并在解码前按编码长度拦截超过 `MAX_STYLE_SAMPLE_BYTES` 的输入。
fn decode_style_sample_base64(raw: &str, label: &str) -> IpcResult<Vec<u8>> {
    let trimmed = raw.trim();
    let payload = if trimmed.len() >= 5 && trimmed.as_bytes()[..5].eq_ignore_ascii_case(b"data:") {
        let rest = &trimmed[5..];
        let Some((meta, data)) = rest.split_once(',') else {
            return Err(IpcError::new(
                "config",
                format!("{label} 的 Data URL 缺少逗号分隔符"),
            ));
        };
        if !is_supported_image_data_url_meta(meta) {
            return Err(IpcError::new(
                "config",
                format!(
                    "{label} 的 Data URL 仅支持 data:image/(jpeg|jpg|png|webp);base64, 图片格式"
                ),
            ));
        }
        data
    } else {
        trimmed
    };
    if payload.trim().is_empty() {
        return Err(IpcError::new("config", format!("{label} 为空")));
    }
    let max_encoded_len = ocr_core::MAX_STYLE_SAMPLE_BYTES.div_ceil(3) * 4;
    if payload.len() > max_encoded_len {
        return Err(IpcError::new(
            "config",
            format!(
                "{label} 编码长度 {} 超过单图上限（{} 字节）",
                payload.len(),
                ocr_core::MAX_STYLE_SAMPLE_BYTES
            ),
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload.as_bytes())
        .map_err(|err| IpcError::new("config", format!("{label} Base64 解码失败：{err}")))?;
    if bytes.is_empty() {
        return Err(IpcError::new("config", format!("{label} 解码后为空")));
    }
    if bytes.len() > ocr_core::MAX_STYLE_SAMPLE_BYTES {
        return Err(IpcError::new(
            "config",
            format!(
                "{label} 大小 {} 字节超过上限 {} 字节",
                bytes.len(),
                ocr_core::MAX_STYLE_SAMPLE_BYTES
            ),
        ));
    }
    Ok(bytes)
}

/// 校验并执行一次性样本视觉样式分析（供 IPC 与单测共用）。
pub(crate) async fn execute_analyze_region_style_rule(
    settings: &Settings,
    req: AnalyzeRegionStyleRuleRequest,
) -> IpcResult<AnalyzeRegionStyleRuleResult> {
    let started = std::time::Instant::now();
    let api_settings = req.api.clone().unwrap_or_else(|| settings.effective_api());
    api_settings.validate()?;
    let api_key = api_settings.api_key.clone();
    let api = api_settings.to_api_config();
    let model = api.model.clone();

    let effective_sample_count = req.sample_images.len() + usize::from(req.capture_current_frame);
    if !(1..=3).contains(&effective_sample_count) {
        return Err(IpcError::new(
            "config",
            format!("主样本图（含当前帧）数量需为 1~3 张，当前为 {effective_sample_count} 张"),
        ));
    }
    if req.contrast_images.len() > 2 {
        return Err(IpcError::new(
            "config",
            format!(
                "对比样本图最多 2 张，当前为 {} 张",
                req.contrast_images.len()
            ),
        ));
    }

    if req.capture_current_frame {
        let Some(path) = req.path.as_ref() else {
            return Err(IpcError::new(
                "config",
                "captureCurrentFrame=true 时必须提供 path",
            ));
        };
        if path.as_os_str().is_empty() {
            return Err(IpcError::new(
                "config",
                "captureCurrentFrame=true 时 path 不得为空",
            ));
        }
        let Some(timestamp_sec) = req.timestamp_sec else {
            return Err(IpcError::new(
                "config",
                "captureCurrentFrame=true 时必须提供 timestampSec",
            ));
        };
        const MAX_CAPTURE_TIMESTAMP_SEC: f64 = 86_400.0 * 365.0;
        let timestamp_ms = timestamp_sec * 1000.0;
        if !timestamp_sec.is_finite()
            || timestamp_sec < 0.0
            || timestamp_sec > MAX_CAPTURE_TIMESTAMP_SEC
            || !timestamp_ms.is_finite()
            || timestamp_ms > u64::MAX as f64
        {
            return Err(IpcError::new(
                "config",
                format!(
                    "captureCurrentFrame=true 时 timestampSec 必须为有限、>= 0 且不超过 {MAX_CAPTURE_TIMESTAMP_SEC} 秒的数字"
                ),
            ));
        }
        let Some(roi) = req.roi.as_ref() else {
            return Err(IpcError::new(
                "config",
                "captureCurrentFrame=true 时必须提供 roi",
            ));
        };
        roi.validate().map_err(|err| IpcError {
            message: format!("captureCurrentFrame=true 时 ROI 非法：{}", err.message),
            ..err
        })?;
    } else {
        let mut unexpected = Vec::new();
        if req.path.is_some() {
            unexpected.push("path");
        }
        if req.timestamp_sec.is_some() {
            unexpected.push("timestampSec");
        }
        if req.roi.is_some() {
            unexpected.push("roi");
        }
        if !unexpected.is_empty() {
            return Err(IpcError::new(
                "config",
                format!(
                    "captureCurrentFrame=false 时不得提供采帧参数（{}）；如需采帧请显式设置 captureCurrentFrame=true",
                    unexpected.join("、")
                ),
            ));
        }
    }

    let mut sample_images = req
        .sample_images
        .iter()
        .enumerate()
        .map(|(index, raw)| decode_style_sample_base64(raw, &format!("主样本图{}", index + 1)))
        .collect::<IpcResult<Vec<_>>>()?;
    let contrast_images = req
        .contrast_images
        .iter()
        .enumerate()
        .map(|(index, raw)| decode_style_sample_base64(raw, &format!("对比图{}", index + 1)))
        .collect::<IpcResult<Vec<_>>>()?;

    if req.capture_current_frame {
        let path = req.path.clone().expect("capture path 已校验");
        let timestamp_sec = req.timestamp_sec.expect("capture timestampSec 已校验");
        let roi = req.roi.as_ref().expect("capture roi 已校验").to_roi();
        let ffmpeg_path = req
            .ffmpeg_path
            .clone()
            .or_else(|| settings.ffmpeg_pathbuf());
        let ffprobe_path = req
            .ffprobe_path
            .clone()
            .or_else(|| settings.ffprobe_pathbuf());
        let time_ms = (timestamp_sec * 1000.0).round() as u64;
        let captured = tokio::task::spawn_blocking(move || -> IpcResult<Vec<u8>> {
            let tools = detect_tools(ffmpeg_path, ffprobe_path)?;
            let frame = ffmpeg::extract_preview_jpeg(&tools, &path, time_ms, None)
                .map_err(IpcError::from)?;
            crop_preview_jpeg(&frame, &roi)
        })
        .await
        .map_err(|e| IpcError::new("io", format!("当前帧样式采样任务异常：{e}")))??;
        sample_images.push(captured);
    }

    let request = ocr_core::vlm::StyleRuleAnalyzeRequest {
        intent: req.intent,
        sample_images,
        contrast_images,
    };
    let client = VlmClient::new(api, RetryConfig::default(), StitchConfig::default())
        .map_err(|err| redact_ipc_error(IpcError::from(err), &api_key))?;
    let result = client
        .analyze_region_style_rule(request)
        .await
        .map_err(|err| redact_ipc_error(IpcError::from(err), &api_key))?;
    Ok(AnalyzeRegionStyleRuleResult {
        usable: result.usable,
        visual_traits: result.visual_traits,
        contrast_traits: result.contrast_traits,
        warning: result.warning,
        style_rule: result.style_rule,
        exclude_style_rule: result.exclude_style_rule,
        keep_style_rule: result.keep_style_rule,
        auto_apply: result.auto_apply,
        model,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// 一次性样本视觉样式分析：支持前端传图或按视频时间戳+ROI 取当前帧。
#[tauri::command]
pub async fn analyze_region_style_rule(
    state: State<'_, Arc<AppState>>,
    req: AnalyzeRegionStyleRuleRequest,
) -> IpcResult<AnalyzeRegionStyleRuleResult> {
    let settings = state.settings_snapshot();
    execute_analyze_region_style_rule(&settings, req).await
}

fn log_preview_ocr_result(
    video_name: &str,
    timestamp_sec: f64,
    requested_regions: usize,
    elapsed_ms: u64,
    result: &IpcResult<PreviewOcrResultDto>,
) {
    match result {
        Ok(out) => tracing::info!(
            video = %video_name,
            timestamp_sec = timestamp_sec,
            model = %out.model,
            regions = if out.region_results.is_empty() {
                1
            } else {
                out.region_results.len()
            },
            tokens = out.total_tokens,
            elapsed_ms = out.elapsed_ms,
            text_chars = out.text.chars().count(),
            parse_failed = out.parse_error.is_some(),
            "单帧试识别完成"
        ),
        Err(err) => tracing::warn!(
            video = %video_name,
            timestamp_sec = timestamp_sec,
            regions = requested_regions,
            elapsed_ms = elapsed_ms,
            error_code = %err.code,
            "单帧试识别失败"
        ),
    }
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

    #[tokio::test]
    async fn cancellable_preview_call_drops_in_flight_future_immediately() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));

        let task_cancel = Arc::clone(&cancel);
        let task_notify = Arc::clone(&notify);
        let task_entered = Arc::clone(&entered);
        let task_dropped = Arc::clone(&dropped);
        let task = tokio::spawn(async move {
            await_preview_call(
                async move {
                    let _guard = DropFlag(task_dropped);
                    task_entered.store(true, Ordering::SeqCst);
                    std::future::pending::<Result<(), ocr_core::error::OcrError>>().await
                },
                &task_cancel,
                Some(&task_notify),
            )
            .await
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !entered.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "挂起的异步调用未开始执行"
            );
            tokio::task::yield_now().await;
        }
        assert!(!dropped.load(Ordering::SeqCst));
        cancel.store(true, Ordering::SeqCst);
        notify.notify_waiters();

        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("取消后应立即退出")
            .expect("await_preview_call 任务异常");
        assert!(matches!(result, Err(ocr_core::error::OcrError::Cancelled)));
        assert!(
            dropped.load(Ordering::SeqCst),
            "飞行中的异步调用必须在取消后立即被 drop"
        );
    }

    #[test]
    fn preview_plan_preserves_api_timeout_secs() {
        let settings = Settings {
            api: ApiSettings {
                base_url: "http://127.0.0.1:9/v1".into(),
                api_key: "sk-test-key".into(),
                model: "test-model".into(),
                timeout_secs: 37,
                ..ApiSettings::default()
            },
            ..Settings::default()
        };
        let req = PreviewOcrFrameRequest {
            path: PathBuf::from("/tmp/opencode/preview-timeout.mp4"),
            timestamp_sec: 1.5,
            roi: RoiDto {
                x: 0.1,
                y: 0.2,
                w: 0.5,
                h: 0.3,
            },
            mode: None,
            target_language: None,
            api: None,
            stitch_width: None,
            primary_wrap: Default::default(),
            regions: Vec::new(),
            style_rule: None,
            ffmpeg_path: None,
            ffprobe_path: None,
        };
        let plan = build_preview_ocr_plan(&settings, &req).expect("计划构造应成功");
        assert_eq!(
            plan.api.timeout_secs, 37,
            "api.timeout_secs 必须传入 VLM ApiConfig"
        );
    }

    #[test]
    fn preview_and_auto_roi_diagnostics_never_log_untrusted_payload_or_unsaved_key() {
        use crate::logging::{FileLogQuery, TracingLogLayer};
        use tracing_subscriber::prelude::*;

        struct CaptureWriter(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for CaptureWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let root = temp_dir("diagnostics-redaction");
        let state = Arc::new(AppState::new_with_log_dir(
            Settings::default(),
            root.join("settings.json"),
            root.join("tasks"),
            root.join("exe"),
            root.join("logs"),
        ));
        let raw_events = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let writer_sink = Arc::clone(&raw_events);
        let fmt_layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_target(false)
            .with_writer(move || CaptureWriter(Arc::clone(&writer_sink)));
        let pipeline_layer = TracingLogLayer::new((*state.log_pipeline).clone(), None);
        let subscriber = tracing_subscriber::registry()
            .with(fmt_layer)
            .with(pipeline_layer);

        let unsaved_key = "local-test+key/1234";
        let encoded_upper = "local-test%2Bkey%2F1234";
        let encoded_lower = "local-test%2bkey%2f1234";
        let untrusted_marker = "UNTRUSTED_UPSTREAM_BODY";
        let untrusted_body = format!(
            "{untrusted_marker} auth failed for {unsaved_key} ({encoded_upper}/{encoded_lower})"
        );

        let preview_ok: IpcResult<PreviewOcrResultDto> = Ok(PreviewOcrResultDto {
            text: "ok".into(),
            secondary_text: String::new(),
            elapsed_ms: 7,
            total_tokens: 11,
            model: "test-model".into(),
            parse_error: Some(untrusted_body.clone()),
            region_results: vec![PreviewOcrRegionResult {
                id: "r1".into(),
                slot: 1,
                text: String::new(),
                secondary_text: String::new(),
                tokens: 11,
                parse_error: Some(untrusted_body.clone()),
            }],
        });
        let preview_err: IpcResult<PreviewOcrResultDto> =
            Err(IpcError::new("api", untrusted_body.clone()).with_hint(untrusted_body.clone()));
        let auto_err: IpcResult<AutoDetectRoiResult> =
            Err(IpcError::new("media", untrusted_body.clone()));

        tracing::subscriber::with_default(subscriber, || {
            log_preview_ocr_result("ep1.mp4", 12.5, 1, 9, &preview_ok);
            log_preview_ocr_result("ep1.mp4", 12.5, 2, 13, &preview_err);
            log_auto_detect_roi_result("ep1.mp4", Some(OcrMode::Bilingual), Some(4), 15, &auto_err);
        });

        let raw_events = String::from_utf8(raw_events.lock().unwrap().clone()).unwrap();
        assert!(raw_events.contains("parse_failed=true"), "{raw_events}");
        assert!(raw_events.contains("error_code=api"), "{raw_events}");
        assert!(raw_events.contains("error_code=media"), "{raw_events}");

        assert!(state
            .log_pipeline
            .flush_and_shutdown(Duration::from_secs(2)));
        let persisted = state.log_pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(persisted.len(), 3);
        let joined = persisted
            .iter()
            .map(|record| record.message.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [unsaved_key, encoded_upper, encoded_lower, untrusted_marker] {
            assert!(
                !raw_events.contains(forbidden),
                "日志事件泄露 {forbidden}: {raw_events}"
            );
            assert!(
                !joined.contains(forbidden),
                "JSONL 泄露 {forbidden}: {joined}"
            );
        }
        assert!(joined.contains("parse_failed=true"), "{joined}");
        assert!(joined.contains("error_code=api"), "{joined}");
        assert!(joined.contains("error_code=media"), "{joined}");
        // 单次请求传入的未保存密钥绝不登记进全局 SecretRegistry。
        assert_eq!(state.secret_registry.redact(unsaved_key), unsaved_key);

        drop(state);
        let _ = std::fs::remove_dir_all(&root);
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
    fn queue_entry_rejects_invalid_regions() {
        let root = temp_dir("queue-invalid-regions");
        let state = make_state(&root);
        let video = root.join("ep1.mp4");
        std::fs::write(&video, b"video").unwrap();

        // 1) regions 为空 + 旧式 roi 非法：start_task 校验同步返回 config，队列无新增任务。
        let bad_enqueue: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": [video.display().to_string()],
            "regions": [],
            "roi": {"x": 0.0, "y": 0.0, "w": 0.0, "h": 0.1}
        }))
        .unwrap();
        let before = state.tasks_snapshot().len();
        let err = enqueue_tasks(&state, &bad_enqueue).unwrap_err();
        assert_eq!(err.code, "config");
        assert_eq!(state.tasks_snapshot().len(), before);
        assert!(state.tasks_snapshot().is_empty(), "校验失败不得插入队列");

        // PGS 无 ROI 仍合法；旧任务无锚点/仅从清单恢复主 ROI（roi=None）也合法。
        let pgs_enqueue: EnqueueTasksRequest = serde_json::from_value(serde_json::json!({
            "paths": [video.display().to_string()],
            "pgs_subtitle_index": 0
        }))
        .unwrap();
        assert!(validate_enqueue_request(&pgs_enqueue).is_ok());
        let legacy_task = task_with_status("legacy", &root.join("legacy"), TaskStatus::Paused);
        assert!(legacy_task.roi.is_none());
        assert!(legacy_task.validate_regions().is_ok());
        let legacy_no_anchor: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "legacy-r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1}
        }))
        .unwrap();
        let mut legacy_with_region = legacy_task.clone();
        legacy_with_region.regions = vec![legacy_no_anchor];
        assert!(legacy_with_region.validate_regions().is_ok());

        // 2) 暂停任务 ROI/槽位合法但锚点 cx 越界：resume_task 返回 config，状态仍 Paused。
        let paused_dir = root.join("paused-bad-anchor");
        std::fs::create_dir_all(&paused_dir).unwrap();
        let mut paused = task_with_status("paused-bad-anchor", &paused_dir, TaskStatus::Paused);
        paused.roi = Some(RoiDto {
            x: 0.1,
            y: 0.8,
            w: 0.8,
            h: 0.1,
        });
        paused.regions = vec![serde_json::from_value(serde_json::json!({
            "id": "r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "anchor": {
                "id": 1,
                "cx": 1.5,
                "cy": 0.88,
                "height": 0.06
            }
        }))
        .unwrap()];
        state.insert_task(paused, Arc::new(AtomicBool::new(false)));
        let err = begin_resume_task(&state, "paused-bad-anchor").unwrap_err();
        assert_eq!(err.code, "config");
        let after = state.task("paused-bad-anchor").expect("任务应仍在");
        assert_eq!(after.status, TaskStatus::Paused);
        assert!(after.error.is_none());
        assert!(
            runner::cfg_from_task(&after, &Settings::default(), true).is_err(),
            "build_run_config 必须传播区域锚点转换错误，不得静默丢弃锚点"
        );

        let _ = std::fs::remove_dir_all(&root);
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
                representative_time_ms: None,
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
            representative_time_ms: Some(1000),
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
                representative_time_ms: None,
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
    fn auto_roi_result_passes_through_representative_time_and_defaults_line_boxes_empty() {
        use ocr_core::auto_roi::AutoRoiResult;

        let out = map_auto_roi_result(
            AutoRoiResult {
                bands: Vec::new(),
                samples: Vec::new(),
                backend: "tract".into(),
                elapsed_ms: 3,
                representative_time_ms: Some(4321),
            },
            8,
        );
        assert_eq!(out.representative_time_ms, Some(4321));
        assert!(out.line_boxes.is_empty());
    }

    struct ScriptBySplitY {
        split_y: f32,
        above_script: ocr_core::lang_classifier::LineScript,
        below_script: ocr_core::lang_classifier::LineScript,
    }

    impl ocr_core::lang_classifier::TextLineClassifier for ScriptBySplitY {
        fn classify_line(
            &self,
            _rgb: &[u8],
            _width: u32,
            _height: u32,
            box_norm: &ocr_core::auto_roi::TextBox,
        ) -> ocr_core::error::Result<ocr_core::lang_classifier::LineScriptResult> {
            let script = if box_norm.y < self.split_y {
                self.above_script
            } else {
                self.below_script
            };
            use ocr_core::lang_classifier::LineScript;
            Ok(ocr_core::lang_classifier::LineScriptResult {
                script,
                confidence: 0.94,
                decoded_text: String::new(),
                zh_count: usize::from(script == LineScript::Zh) * 4,
                zh_mean_conf: if script == LineScript::Zh { 0.94 } else { 0.0 },
                en_count: usize::from(script == LineScript::En) * 4,
                en_mean_conf: if script == LineScript::En { 0.94 } else { 0.0 },
                digit_punct_count: 0,
            })
        }
    }

    #[test]
    fn single_frame_result_empty_when_mode_filters_all_bands() {
        use ocr_core::auto_roi::{detect_single_frame_bands_and_lines_with_mode, TextBox};
        use ocr_core::lang_classifier::LineScript;

        let boxes = vec![
            TextBox::new(0.2, 0.85, 0.6, 0.05, 0.95),
            TextBox::new(0.25, 0.91, 0.5, 0.04, 0.92),
        ];
        let rgb = vec![0u8; 64 * 36 * 3];
        let classifier = ScriptBySplitY {
            split_y: 0.5,
            above_script: LineScript::Zh,
            below_script: LineScript::Foreign,
        };
        let detection = detect_single_frame_bands_and_lines_with_mode(
            &boxes,
            &rgb,
            64,
            36,
            OcrMode::Zh,
            &classifier,
        );
        assert!(
            detection.bands.is_empty(),
            "Zh 模式应排除所有 Foreign 行：{:?}",
            detection.bands
        );
        assert!(detection.line_boxes.is_empty());

        let result = map_single_frame_result(&boxes, detection, 1500, "tract".into(), 20);
        assert!(result.bands.is_empty());
        assert!(result.line_boxes.is_empty());
        assert_eq!(result.representative_time_ms, None);
    }

    #[test]
    fn single_frame_result_keeps_only_mode_kept_line_boxes_and_representative() {
        use ocr_core::auto_roi::{detect_single_frame_bands_and_lines_with_mode, TextBox};
        use ocr_core::lang_classifier::LineScript;

        let boxes = vec![
            // 被 Zh 模式保留的中文行（外扩后下沿 0.91，±0.02 容差可触及 0.93）。
            TextBox::new(0.2, 0.85, 0.6, 0.05, 0.95),
            // 紧邻其下但被 Zh 模式排除的外语行（cy=0.925），旧几何反推曾会误捞回。
            TextBox::new(0.24, 0.905, 0.52, 0.04, 0.93),
        ];
        let rgb = vec![0u8; 64 * 36 * 3];
        let classifier = ScriptBySplitY {
            split_y: 0.89,
            above_script: LineScript::Zh,
            below_script: LineScript::Foreign,
        };
        let detection = detect_single_frame_bands_and_lines_with_mode(
            &boxes,
            &rgb,
            64,
            36,
            OcrMode::Zh,
            &classifier,
        );
        assert_eq!(
            detection.bands.len(),
            1,
            "仅应保留中文行：{:?}",
            detection.bands
        );

        let result = map_single_frame_result(&boxes, detection, 2400, "tract".into(), 30);
        assert_eq!(result.bands.len(), 1, "{:?}", result.bands);
        assert_eq!(result.line_boxes.len(), 1, "{:?}", result.line_boxes);
        assert!(
            (result.line_boxes[0].y - 0.85).abs() < 1e-6,
            "仅应保留有效中文行，绝不包含紧邻被排除行：{:?}",
            result.line_boxes
        );
        assert_eq!(result.representative_time_ms, Some(2400));
    }

    #[test]
    fn single_frame_result_keeps_two_tight_line_boxes_for_merged_bilingual_band() {
        use ocr_core::auto_roi::{detect_single_frame_bands_and_lines_with_mode, TextBox};
        use ocr_core::lang_classifier::LineScript;

        let boxes = vec![
            TextBox::new(0.26, 0.91, 0.48, 0.04, 0.93),
            TextBox::new(0.22, 0.85, 0.56, 0.05, 0.95),
            TextBox::new(0.92, 0.93, 0.07, 0.05, 0.99),
        ];
        let rgb = vec![0u8; 64 * 36 * 3];
        let classifier = ScriptBySplitY {
            split_y: 0.89,
            above_script: LineScript::Zh,
            below_script: LineScript::Foreign,
        };
        let detection = detect_single_frame_bands_and_lines_with_mode(
            &boxes,
            &rgb,
            64,
            36,
            OcrMode::Bilingual,
            &classifier,
        );
        let result = map_single_frame_result(&boxes, detection, 3600, "tract".into(), 25);
        assert_eq!(result.bands.len(), 1, "{:?}", result.bands);
        assert_eq!(result.line_boxes.len(), 2, "{:?}", result.line_boxes);
        assert!(result.line_boxes[0].y < result.line_boxes[1].y);
        assert!((result.line_boxes[0].y - 0.85).abs() < 1e-6);
        assert!((result.line_boxes[1].y - 0.91).abs() < 1e-6);
        assert_eq!(result.representative_time_ms, Some(3600));
    }

    #[test]
    fn anchor_analysis_result_passes_through_representative_time() {
        let out = map_anchor_analysis_result(
            AnchorAnalysisResult {
                lines: Vec::new(),
                sampled_frames: 3,
                used_vad_guidance: false,
                used_high_recall_fallback: false,
                low_confidence: true,
                representative_time_ms: Some(2468),
            },
            9,
        );
        assert_eq!(out.representative_time_ms, Some(2468));

        let none_out = map_anchor_analysis_result(
            AnchorAnalysisResult {
                lines: Vec::new(),
                sampled_frames: 0,
                used_vad_guidance: false,
                used_high_recall_fallback: false,
                low_confidence: true,
                representative_time_ms: None,
            },
            1,
        );
        assert_eq!(none_out.representative_time_ms, None);
    }

    #[test]
    fn auto_detect_roi_result_serializes_representative_time_and_line_boxes_keys() {
        let result = AutoDetectRoiResult {
            regions: Vec::new(),
            bands: Vec::new(),
            samples: Vec::new(),
            sampled_frames: 0,
            hit_frames: 0,
            low_confidence: true,
            backend: "tract".into(),
            elapsed_ms: 5,
            fallback_hint: None,
            representative_time_ms: Some(777),
            line_boxes: vec![RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }],
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["representative_time_ms"], 777);
        let boxes: Vec<RoiDto> = serde_json::from_value(json["line_boxes"].clone()).unwrap();
        assert_eq!(
            boxes,
            vec![RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }]
        );
        let back: AutoDetectRoiResult = serde_json::from_value(json).unwrap();
        assert_eq!(back.representative_time_ms, Some(777));
        assert_eq!(back.line_boxes.len(), 1);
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

    #[test]
    fn anchor_analysis_mapping_builds_independent_lines_regions_and_hint() {
        use ocr_core::types::Roi;

        let bottom = SubtitleAnchorLine {
            id: 1,
            cx: 0.5,
            cy: 0.86,
            height: 0.06,
            language: Some("zh".into()),
            dedup_expand_x: 0.1,
            dedup_expand_y: 0.0,
            vlm_safe_roi: Some(Roi::new(0.05, 0.82, 0.9, 0.1)),
        };
        let top = SubtitleAnchorLine {
            id: 2,
            cx: 0.5,
            cy: 0.20,
            height: 0.05,
            language: Some("en".into()),
            dedup_expand_x: 0.1,
            dedup_expand_y: 0.0,
            vlm_safe_roi: None,
        };
        let expected_top_band = top.to_horizontal_band_roi(0.15).unwrap();

        let result = map_anchor_analysis_result(
            AnchorAnalysisResult {
                lines: vec![bottom.clone(), top],
                sampled_frames: 9,
                used_vad_guidance: true,
                used_high_recall_fallback: true,
                low_confidence: false,
                representative_time_ms: Some(4321),
            },
            123,
        );
        assert_eq!(result.lines.len(), 2);
        assert_eq!(result.regions.len(), 2);
        assert_eq!(result.lines[0].id, 1);
        assert_eq!(result.lines[1].id, 2);
        assert_eq!(result.lines[1].language.as_deref(), Some("en"));
        assert_eq!(result.sampled_frames, 9);
        assert!(result.used_vad_guidance);
        assert!(result.used_high_recall_fallback);
        assert!(!result.low_confidence);
        assert_eq!(result.truncated_line_count, 0);
        assert_eq!(result.elapsed_ms, 123);
        assert!(result.fallback_hint.is_none());

        // 第 1 行优先使用 vlm_safe_roi，底部字幕对齐 an2，语言字段同步。
        assert_eq!(result.regions[0].id, "anchor-1");
        assert_eq!(result.regions[0].slot, 1);
        assert_eq!(
            result.regions[0].roi,
            RoiDto::from(Roi::new(0.05, 0.82, 0.9, 0.1))
        );
        assert_eq!(result.regions[0].language, "zh");
        assert_eq!(result.regions[0].detected_language.as_deref(), Some("zh"));
        assert_eq!(result.regions[0].alignment, SubtitleAlignment::An2);
        assert_eq!(result.regions[0].origin.as_deref(), Some("auto"));

        // 第 2 行无安全宽带时回退全宽水平条带，顶部字幕对齐 an8。
        assert_eq!(result.regions[1].id, "anchor-2");
        assert_eq!(result.regions[1].slot, 2);
        assert_eq!(result.regions[1].roi, RoiDto::from(expected_top_band));
        assert_eq!(result.regions[1].language, "en");
        assert_eq!(result.regions[1].detected_language.as_deref(), Some("en"));
        assert_eq!(result.regions[1].alignment, SubtitleAlignment::An8);

        // 低置信结果提供清晰中文回退提示。
        let low = map_anchor_analysis_result(
            AnchorAnalysisResult {
                lines: vec![bottom],
                sampled_frames: 1,
                used_vad_guidance: false,
                used_high_recall_fallback: false,
                low_confidence: true,
                representative_time_ms: None,
            },
            8,
        );
        assert!(low.low_confidence);
        let hint = low.fallback_hint.as_deref().expect("低置信应返回提示");
        assert!(hint.contains("字幕"), "{hint}");
        assert!(hint.contains("手动"), "{hint}");
        assert!(!low.used_vad_guidance);
    }

    #[test]
    fn frame_anchor_probe_mapping_keeps_anchor_order_and_hit_state() {
        use ocr_core::auto_roi::TextBox;
        use ocr_core::types::Roi;

        let a1 = SubtitleAnchorLine {
            id: 3,
            ..Default::default()
        };
        let a2 = SubtitleAnchorLine {
            id: 7,
            ..Default::default()
        };
        let a3 = SubtitleAnchorLine {
            id: 9,
            ..Default::default()
        };
        let probes = vec![
            Some(AnchorProbeResult {
                dedup_roi: Roi::new(0.1, 0.8, 0.8, 0.1),
                ocr_roi: Roi::new(0.05, 0.78, 0.9, 0.14),
                matched_boxes: vec![
                    TextBox::new(0.1, 0.8, 0.4, 0.1, 0.9),
                    TextBox::new(0.52, 0.81, 0.38, 0.1, 0.8),
                ],
            }),
            None,
            Some(AnchorProbeResult {
                dedup_roi: Roi::new(0.2, 0.1, 0.6, 0.06),
                ocr_roi: Roi::new(0.15, 0.08, 0.7, 0.1),
                matched_boxes: vec![TextBox::new(0.2, 0.1, 0.6, 0.06, 0.95)],
            }),
        ];

        let items = map_frame_anchor_probes(&[a1, a2, a3], &probes);
        assert_eq!(items.len(), 3);
        assert_eq!(
            items.iter().map(|item| item.anchor_id).collect::<Vec<_>>(),
            vec![3, 7, 9]
        );
        assert!(items[0].matched);
        assert_eq!(
            items[0].dedup_roi,
            Some(RoiDto::from(Roi::new(0.1, 0.8, 0.8, 0.1)))
        );
        assert_eq!(
            items[0].ocr_roi,
            Some(RoiDto::from(Roi::new(0.05, 0.78, 0.9, 0.14)))
        );
        assert_eq!(items[0].matched_boxes.len(), 2);
        assert_eq!(items[0].matched_boxes[1].x, 0.52);
        assert_eq!(items[0].matched_boxes[1].confidence, 0.8);
        assert!(items[0].matched_boxes[1].band_index.is_none());

        assert!(!items[1].matched);
        assert!(items[1].dedup_roi.is_none());
        assert!(items[1].ocr_roi.is_none());
        assert!(items[1].matched_boxes.is_empty());

        assert!(items[2].matched);
        assert_eq!(items[2].matched_boxes.len(), 1);

        // 探测结果数量少于锚点时，后续锚点仍按原顺序返回未命中。
        let short = map_frame_anchor_probes(
            &[
                SubtitleAnchorLine {
                    id: 11,
                    ..Default::default()
                },
                SubtitleAnchorLine {
                    id: 12,
                    ..Default::default()
                },
            ],
            &[],
        );
        assert_eq!(short.len(), 2);
        assert_eq!(short[0].anchor_id, 11);
        assert_eq!(short[1].anchor_id, 12);
        assert!(short
            .iter()
            .all(|item| !item.matched && item.matched_boxes.is_empty()));
    }

    fn anchor_req_with_samples(
        initial_samples: Option<usize>,
        max_samples: Option<usize>,
        trim_edge_ratio: Option<f64>,
    ) -> AnalyzeSubtitleAnchorsRequest {
        AnalyzeSubtitleAnchorsRequest {
            path: "/tmp/unused.mp4".into(),
            mode: None,
            use_vad: None,
            vad: None,
            initial_samples,
            max_samples,
            trim_edge_ratio,
            ffmpeg_path: None,
            ffprobe_path: None,
        }
    }

    #[test]
    fn anchor_analysis_sample_budget_merges_defaults_and_rejects_invalid() {
        // 完全缺省保持 core 默认 24 / 36。
        let defaults = build_anchor_analysis_options(
            OcrMode::Auto,
            &anchor_req_with_samples(None, None, None),
        )
        .unwrap();
        assert_eq!(defaults.initial_samples, 24);
        assert_eq!(defaults.max_samples, 36);
        assert_eq!(
            defaults.trim_edge_ratio,
            ocr_core::auto_roi::AutoRoiOptions::default().trim_edge_ratio
        );

        // ① initial_samples=0 或 initial_samples > max_samples：纯校验即返回 config，
        // 不进入媒体任务（工具探测/VAD 均未启动）。
        let err = build_anchor_analysis_options(
            OcrMode::Auto,
            &anchor_req_with_samples(Some(0), Some(36), None),
        )
        .unwrap_err();
        assert_eq!(err.code, "config");
        let err = build_anchor_analysis_options(
            OcrMode::Auto,
            &anchor_req_with_samples(Some(12), Some(8), None),
        )
        .unwrap_err();
        assert_eq!(err.code, "config");
        // 只提高首轮或只压低总上限时不得静默提高 max_samples。
        let err = build_anchor_analysis_options(
            OcrMode::Auto,
            &anchor_req_with_samples(Some(37), None, None),
        )
        .unwrap_err();
        assert_eq!(err.code, "config");
        let err = build_anchor_analysis_options(
            OcrMode::Auto,
            &anchor_req_with_samples(None, Some(12), None),
        )
        .unwrap_err();
        assert_eq!(err.code, "config");

        // ② 硬上限 B：1 / B 通过，B+1 拒绝。
        let cap = MAX_ANCHOR_ANALYSIS_SAMPLES;
        let cap_ok = build_anchor_analysis_options(
            OcrMode::Auto,
            &anchor_req_with_samples(Some(1), Some(cap), None),
        )
        .unwrap();
        assert_eq!(cap_ok.initial_samples, 1);
        assert_eq!(cap_ok.max_samples, cap);
        let err = build_anchor_analysis_options(
            OcrMode::Auto,
            &anchor_req_with_samples(Some(1), Some(cap + 1), None),
        )
        .unwrap_err();
        assert_eq!(err.code, "config");

        // ③ trim_edge_ratio 非有限值拒绝，有限值钳制到 [0.0, 0.45]。
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = build_anchor_analysis_options(
                OcrMode::Auto,
                &anchor_req_with_samples(None, None, Some(bad)),
            )
            .unwrap_err();
            assert_eq!(err.code, "config");
        }
        let low = build_anchor_analysis_options(
            OcrMode::Auto,
            &anchor_req_with_samples(None, None, Some(-0.3)),
        )
        .unwrap();
        assert_eq!(low.trim_edge_ratio, 0.0);
        let high = build_anchor_analysis_options(
            OcrMode::Auto,
            &anchor_req_with_samples(None, None, Some(0.9)),
        )
        .unwrap();
        assert_eq!(high.trim_edge_ratio, 0.45);
        let mid = build_anchor_analysis_options(
            OcrMode::Auto,
            &anchor_req_with_samples(None, None, Some(0.075)),
        )
        .unwrap();
        assert_eq!(mid.trim_edge_ratio, 0.075_f32);
    }

    #[test]
    fn anchor_analysis_mapping_truncates_to_region_limit() {
        let limit = ocr_core::types::MAX_SUBTITLE_REGIONS;
        let make_lines = |count: usize| -> Vec<SubtitleAnchorLine> {
            (1..=count)
                .map(|id| SubtitleAnchorLine {
                    id: id as u32,
                    ..Default::default()
                })
                .collect()
        };
        let anchor_result = |lines: Vec<SubtitleAnchorLine>| AnchorAnalysisResult {
            lines,
            sampled_frames: 4,
            used_vad_guidance: false,
            used_high_recall_fallback: true,
            low_confidence: false,
            representative_time_ms: None,
        };

        // ① 6 条有效行：两数组完整保留 6 项，槽位 1..=6，无截断。
        let six = map_anchor_analysis_result(anchor_result(make_lines(limit)), 10);
        assert_eq!(six.lines.len(), limit);
        assert_eq!(six.regions.len(), limit);
        assert_eq!(six.truncated_line_count, 0);
        assert_eq!(
            six.regions.iter().map(|r| r.slot).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5, 6]
        );
        for (index, (line, region)) in six.lines.iter().zip(six.regions.iter()).enumerate() {
            assert_eq!(line.id, (index + 1) as u32);
            assert_eq!(region.id, format!("anchor-{}", line.id));
            assert_eq!(region.slot, (index + 1) as u8);
        }

        // ② 7 条有效行（ID 1..=7）：统一截断为 6 条，lines 与 regions 同序对齐，
        // 槽位唯一连续，截断计数与 low_confidence 独立。
        let seven = map_anchor_analysis_result(anchor_result(make_lines(limit + 1)), 11);
        assert_eq!(seven.lines.len(), limit);
        assert_eq!(seven.regions.len(), limit);
        assert_eq!(seven.truncated_line_count, 1);
        assert!(!seven.low_confidence);
        let slots: Vec<u8> = seven.regions.iter().map(|r| r.slot).collect();
        assert_eq!(slots, vec![1, 2, 3, 4, 5, 6]);
        let unique_slots: std::collections::HashSet<u8> = slots.iter().copied().collect();
        assert_eq!(unique_slots.len(), slots.len());
        for (index, (line, region)) in seven.lines.iter().zip(seven.regions.iter()).enumerate() {
            assert_eq!(line.id, (index + 1) as u32);
            assert_eq!(region.id, format!("anchor-{}", line.id));
            assert_eq!(region.slot, (index + 1) as u8);
        }
        // 返回的 lines 可通过 probe_frame_anchors 的入口数量/ID 校验。
        let probe_lines = convert_probe_anchor_lines(seven.lines.clone()).unwrap();
        assert_eq!(probe_lines.len(), limit);
    }

    #[test]
    fn anchor_analysis_mapping_region_language_stays_in_frontend_whitelist() {
        use ocr_core::types::Roi;

        let line = |id: u32, language: Option<&str>| SubtitleAnchorLine {
            id,
            language: language.map(str::to_string),
            vlm_safe_roi: Some(Roi::new(0.05, 0.82, 0.9, 0.1)),
            ..Default::default()
        };
        let result = map_anchor_analysis_result(
            AnchorAnalysisResult {
                lines: vec![line(1, Some("foreign")), line(2, Some("zh-tw"))],
                sampled_frames: 2,
                used_vad_guidance: false,
                used_high_recall_fallback: false,
                low_confidence: false,
                representative_time_ms: None,
            },
            5,
        );

        // 原始分类标签保留在 lines[].language。
        assert_eq!(result.lines[0].language.as_deref(), Some("foreign"));
        assert_eq!(result.lines[1].language.as_deref(), Some("zh-tw"));

        // ① 未知标签：region.language 回退 auto，detectedLanguage 序列化省略。
        assert_eq!(result.regions[0].language, "auto");
        assert!(result.regions[0].detected_language.is_none());
        let foreign_json = serde_json::to_value(&result.regions[0]).unwrap();
        assert_eq!(foreign_json["language"], "auto");
        assert!(
            foreign_json.get("detectedLanguage").is_none(),
            "{foreign_json}"
        );

        // ② 白名单内的 zh-tw：language 与 detectedLanguage（camelCase）均保留。
        assert_eq!(result.regions[1].language, "zh-tw");
        assert_eq!(
            result.regions[1].detected_language.as_deref(),
            Some("zh-tw")
        );
        let zh_tw_json = serde_json::to_value(&result.regions[1]).unwrap();
        assert_eq!(zh_tw_json["language"], "zh-tw");
        assert_eq!(zh_tw_json["detectedLanguage"], "zh-tw");
    }

    #[test]
    fn probe_frame_anchor_ids_reject_duplicates_before_media_and_preserve_order() {
        // ① 两个缺省锚点都取 id=1：入口校验返回 config 并指出重复 ID，
        // 校验发生在 spawn_blocking/媒体工具探测之前。
        let dup_req: ProbeFrameAnchorsRequest = serde_json::from_value(serde_json::json!({
            "path": "/tmp/does-not-exist.mp4",
            "time_ms": 0,
            "anchors": [{}, {}]
        }))
        .unwrap();
        assert_eq!(
            dup_req.anchors.iter().map(|a| a.id).collect::<Vec<_>>(),
            vec![1, 1]
        );
        let err = convert_probe_anchor_lines(dup_req.anchors).unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("重复"), "{}", err.message);
        assert!(err.message.contains('1'), "{}", err.message);

        // ② 非连续但唯一的合法 ID 不重排、不重编号，仍按原顺序返回。
        let req: ProbeFrameAnchorsRequest = serde_json::from_value(serde_json::json!({
            "path": "/tmp/does-not-exist.mp4",
            "time_ms": 0,
            "anchors": [{"id": 7}, {"id": 3}]
        }))
        .unwrap();
        let anchors = convert_probe_anchor_lines(req.anchors).unwrap();
        assert_eq!(anchors.iter().map(|a| a.id).collect::<Vec<_>>(), vec![7, 3]);
        let items = map_frame_anchor_probes(&anchors, &[]);
        assert_eq!(
            items.iter().map(|i| i.anchor_id).collect::<Vec<_>>(),
            vec![7, 3]
        );

        // 超过上限仍拒绝。
        let limit = ocr_core::types::MAX_SUBTITLE_REGIONS;
        let too_many: Vec<SubtitleAnchorLineDto> = (1..=(limit + 1))
            .map(|id| SubtitleAnchorLineDto {
                id: id as u32,
                ..Default::default()
            })
            .collect();
        let err = convert_probe_anchor_lines(too_many).unwrap_err();
        assert_eq!(err.code, "config");
    }

    #[test]
    fn anchor_analysis_vad_policy_priority_attempts_and_degradation() {
        let parse = |value: serde_json::Value| -> AnalyzeSubtitleAnchorsRequest {
            serde_json::from_value(value).unwrap()
        };

        // ① 均省略，或仅传 vad.threshold：均应尝试调用 VAD。
        let omitted = parse(serde_json::json!({"path": "/tmp/a.mp4"}));
        assert!(omitted.vad_enabled());
        let threshold_only = parse(serde_json::json!({
            "path": "/tmp/a.mp4",
            "vad": {"threshold": 0.6}
        }));
        assert_eq!(threshold_only.vad.as_ref().unwrap().enabled, None);
        assert!(threshold_only.vad_enabled());

        // ② 顶层 use_vad:false 优先于嵌套 vad.enabled:true。
        let top_off = parse(serde_json::json!({
            "path": "/tmp/a.mp4",
            "use_vad": false,
            "vad": {"enabled": true}
        }));
        assert!(!top_off.vad_enabled());
        // ③ 仅传 vad.enabled:false：不尝试 VAD。
        let nested_off = parse(serde_json::json!({
            "path": "/tmp/a.mp4",
            "vad": {"enabled": false}
        }));
        assert!(!nested_off.vad_enabled());
        // 顶层 true 优先于嵌套 false。
        let top_on = parse(serde_json::json!({
            "path": "/tmp/a.mp4",
            "use_vad": true,
            "vad": {"enabled": false}
        }));
        assert!(top_on.vad_enabled());

        let cfg = VadConfig::default();
        for (req, expected_calls) in [
            (&omitted, 1usize),
            (&threshold_only, 1usize),
            (&top_off, 0usize),
            (&nested_off, 0usize),
            (&top_on, 1usize),
        ] {
            let calls = std::cell::Cell::new(0usize);
            let speech = resolve_anchor_analysis_speech(req.vad_enabled(), &cfg, |_| {
                calls.set(calls.get() + 1);
                // 无音轨时 core 返回空片段，仍按成功透传。
                Ok(Vec::new())
            })
            .unwrap();
            assert_eq!(calls.get(), expected_calls);
            if expected_calls == 1 {
                assert_eq!(speech, Some(Vec::new()));
            } else {
                assert!(speech.is_none());
            }
        }

        // 非取消运行时错误降级为 None，不阻断字幕行分析。
        let calls = std::cell::Cell::new(0usize);
        let degraded = resolve_anchor_analysis_speech(true, &cfg, |_| {
            calls.set(calls.get() + 1);
            Err(ocr_core::error::OcrError::Media("音轨解码失败".into()))
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
        assert!(degraded.is_none());

        // Cancelled 原样透传，不吞成降级。
        let calls = std::cell::Cell::new(0usize);
        let err = resolve_anchor_analysis_speech(true, &cfg, |_| {
            calls.set(calls.get() + 1);
            Err(ocr_core::error::OcrError::Cancelled)
        })
        .unwrap_err();
        assert_eq!(calls.get(), 1);
        assert_eq!(err.code, "cancelled");
    }

    #[test]
    fn clamp_stream_start_ms_enforces_direct_and_duration_bounds() {
        // Direct 固定 0，忽略请求值与时长。
        assert_eq!(
            clamp_stream_start_ms(PlaybackMode::Direct, 123_456, 10_000),
            0
        );
        // Remux / Transcode 合法区间原样保留。
        assert_eq!(
            clamp_stream_start_ms(PlaybackMode::Remux, 2_500, 10_000),
            2_500
        );
        assert_eq!(clamp_stream_start_ms(PlaybackMode::Transcode, 0, 10_000), 0);
        // start_ms >= duration_ms 时安全夹紧到 duration_ms - 1，绝不触发 400。
        assert_eq!(
            clamp_stream_start_ms(PlaybackMode::Remux, 10_000, 10_000),
            9_999
        );
        assert_eq!(
            clamp_stream_start_ms(PlaybackMode::Transcode, u64::MAX, 10_000),
            9_999
        );
        // 极短时长（1ms）与 duration_ms == 0 边界。
        assert_eq!(clamp_stream_start_ms(PlaybackMode::Remux, 5, 1), 0);
        assert_eq!(
            clamp_stream_start_ms(PlaybackMode::Transcode, 12_345, 0),
            12_345
        );
        // duration_ms == 0 时仍受安全上限保护。
        assert_eq!(
            clamp_stream_start_ms(PlaybackMode::Remux, u64::MAX, 0),
            MAX_STREAM_START_MS
        );
        assert_eq!(
            clamp_stream_start_ms(PlaybackMode::Remux, u64::MAX, u64::MAX),
            MAX_STREAM_START_MS
        );
        assert_eq!(playback_mode_name(PlaybackMode::Direct), "direct");
        assert_eq!(playback_mode_name(PlaybackMode::Remux), "remux");
        assert_eq!(playback_mode_name(PlaybackMode::Transcode), "transcode");
    }

    fn set_active_playback(state: &AppState, media_id: &str) {
        playback_session_guard(state).active_id = Some(media_id.to_string());
    }

    fn playback_meta(path: &Path, codec: &str, container: &str, audio: Option<&str>) -> VideoMeta {
        VideoMeta {
            path: path.to_path_buf(),
            width: 1280,
            height: 720,
            duration_ms: 10_000,
            fps: 30.0,
            bit_depth: None,
            codec: Some(codec.to_string()),
            pix_fmt: None,
            container: Some(container.to_string()),
            audio_codec: audio.map(str::to_string),
            subtitle_streams: Vec::new(),
        }
    }

    fn direct_playback_meta(path: &Path) -> VideoMeta {
        playback_meta(path, "h264", "mov,mp4,m4a,3gp,3g2,mj2", Some("aac"))
    }

    fn remux_playback_meta(path: &Path) -> VideoMeta {
        playback_meta(path, "h264", "matroska,webm", Some("ac3"))
    }

    async fn fetch_playback_url(url: &str) -> Vec<u8> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let rest = url
            .strip_prefix("http://")
            .expect("播放地址应以 http:// 开头");
        let (host, path) = rest.split_once('/').expect("播放地址应包含路径");
        let mut stream = tokio::net::TcpStream::connect(host)
            .await
            .expect("连接媒体服务失败");
        stream
            .write_all(
                format!("GET /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .expect("写入播放请求失败");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .await
            .expect("读取播放响应失败");
        let header_end = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("播放响应缺少头部结束标记");
        response[header_end + 4..].to_vec()
    }

    #[tokio::test]
    async fn playback_switch_releases_previous_active_and_stop_is_idempotent() {
        let root = temp_dir("playback-switch");
        let st = make_state(&root);
        let server = MediaServer::start(Arc::new(|| None))
            .await
            .expect("启动 MediaServer 失败");

        let first = server
            .register(
                root.join("first.mp4"),
                PlaybackMode::Direct,
                "video/mp4".into(),
                10_000,
            )
            .unwrap();
        assert!(server.mark_active(&first.media_id));
        set_active_playback(&st, &first.media_id);
        assert_eq!(
            playback_session_guard(&st).active_id.as_deref(),
            Some(first.media_id.as_str())
        );

        // 切换媒体：先释放旧保护，再保护新项。
        let released = {
            let mut session = playback_session_guard(&st);
            release_current_playback_locked(&mut session, &server)
        };
        assert_eq!(released.as_deref(), Some(first.media_id.as_str()));
        assert!(playback_session_guard(&st).active_id.is_none());
        let second = server
            .register(
                root.join("second.mp4"),
                PlaybackMode::Remux,
                "video/mp4".into(),
                10_000,
            )
            .unwrap();
        assert!(server.mark_active(&second.media_id));
        set_active_playback(&st, &second.media_id);

        // 传入匹配 media_id：停止该流并清空活跃保护。
        stop_video_playback_inner(
            &st,
            Some(&server),
            Some(StopVideoPlaybackRequest {
                media_id: Some(second.media_id.clone()),
            }),
        )
        .unwrap();
        assert!(playback_session_guard(&st).active_id.is_none());

        // 未传 media_id：停止全部并释放当前保护；重复调用安全。
        assert!(server.mark_active(&second.media_id));
        set_active_playback(&st, &second.media_id);
        stop_video_playback_inner(&st, Some(&server), None).unwrap();
        assert!(playback_session_guard(&st).active_id.is_none());
        stop_video_playback_inner(&st, Some(&server), None).unwrap();
        stop_video_playback_inner(
            &st,
            Some(&server),
            Some(StopVideoPlaybackRequest { media_id: None }),
        )
        .unwrap();
        assert!(playback_session_guard(&st).active_id.is_none());

        // media_server 尚未初始化时直接返回 Ok。
        stop_video_playback_inner(&st, None, None).expect("未初始化媒体服务时应安全返回");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn release_current_playback_unprotects_previous_media_id() {
        let root = temp_dir("playback-unprotect");
        let st = make_state(&root);
        let server = MediaServer::start(Arc::new(|| None))
            .await
            .expect("启动 MediaServer 失败");

        // 填满 64 项注册表并全部标记受保护，此时新路径应因无淘汰候选而失败。
        let mut first_id = String::new();
        for i in 0..64 {
            let reg = server
                .register(
                    root.join(format!("media-{i}.mp4")),
                    PlaybackMode::Direct,
                    "video/mp4".into(),
                    1_000,
                )
                .unwrap();
            assert!(server.mark_active(&reg.media_id));
            if i == 0 {
                first_id = reg.media_id;
            }
        }
        assert!(server
            .register(
                root.join("overflow-before-release.mp4"),
                PlaybackMode::Direct,
                "video/mp4".into(),
                1_000,
            )
            .is_err());

        // 释放旧活跃项后应重新出现可淘汰候选，新注册成功。
        set_active_playback(&st, &first_id);
        let released = {
            let mut session = playback_session_guard(&st);
            release_current_playback_locked(&mut session, &server)
        };
        assert_eq!(released.as_deref(), Some(first_id.as_str()));
        assert!(playback_session_guard(&st).active_id.is_none());
        assert!(server
            .register(
                root.join("overflow-after-release.mp4"),
                PlaybackMode::Direct,
                "video/mp4".into(),
                1_000,
            )
            .is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn playback_concurrent_prepare_newer_session_wins_and_stop_releases() {
        let root = temp_dir("playback-concurrent-diff");
        let a_path = root.join("a.mp4");
        let b_path = root.join("b.mp4");
        std::fs::write(&a_path, b"a").unwrap();
        std::fs::write(&b_path, b"b").unwrap();
        let st = Arc::new(make_state(&root));

        let probe_entered = Arc::new(tokio::sync::Notify::new());
        let release_probe = Arc::new(tokio::sync::Notify::new());

        // 较早请求：入口递增 epoch 后停在探测阶段，等待较新请求先提交。
        let st_old = st.clone();
        let entered = probe_entered.clone();
        let release = release_probe.clone();
        let old_task = tokio::spawn(async move {
            prepare_video_playback_inner(
                &st_old,
                PrepareVideoPlaybackRequest {
                    path: a_path.display().to_string(),
                    force_transcode: false,
                    start_ms: None,
                },
                move |path, _, _| {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(direct_playback_meta(&path))
                    }
                },
                || std::future::ready(()),
            )
            .await
        });

        probe_entered.notified().await;

        let newer = prepare_video_playback_inner(
            &st,
            PrepareVideoPlaybackRequest {
                path: b_path.display().to_string(),
                force_transcode: false,
                start_ms: None,
            },
            |path, _, _| async move { Ok(direct_playback_meta(&path)) },
            || std::future::ready(()),
        )
        .await
        .expect("较新请求应成功提交");
        assert_eq!(
            playback_session_guard(&st).active_id.as_deref(),
            Some(newer.media_id.as_str())
        );

        release_probe.notify_one();
        let older_err = old_task
            .await
            .unwrap()
            .expect_err("较早请求应因 epoch 过期失败");
        assert_eq!(older_err.code, "playback_superseded");
        assert_eq!(
            playback_session_guard(&st).active_id.as_deref(),
            Some(newer.media_id.as_str())
        );

        // 只有较新 ID 是当前受保护会话：填满 64 项后新路径仍因无淘汰候选失败。
        let server = st.media_server.get().expect("媒体服务应已初始化");
        for i in 0..63 {
            let reg = server
                .register(
                    root.join(format!("extra-{i}.mp4")),
                    PlaybackMode::Direct,
                    "video/mp4".into(),
                    1_000,
                )
                .unwrap();
            assert!(server.mark_active(&reg.media_id));
        }
        assert!(server
            .register(
                root.join("overflow-while-active.mp4"),
                PlaybackMode::Direct,
                "video/mp4".into(),
                1_000,
            )
            .is_err());

        // 无参 stop 释放保护：随后新路径可淘汰旧会话并成功注册。
        stop_video_playback_inner(&st, Some(server), None).unwrap();
        assert!(playback_session_guard(&st).active_id.is_none());
        assert!(server
            .register(
                root.join("overflow-after-stop.mp4"),
                PlaybackMode::Direct,
                "video/mp4".into(),
                1_000,
            )
            .is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn playback_concurrent_same_path_prepare_never_returns_replaced_registration() {
        let root = temp_dir("playback-concurrent-same");
        let path = root.join("same.mp4");
        std::fs::write(&path, b"same-file").unwrap();
        let st = Arc::new(make_state(&root));

        let probe_entered = Arc::new(tokio::sync::Notify::new());
        let release_probe = Arc::new(tokio::sync::Notify::new());

        let st_old = st.clone();
        let entered = probe_entered.clone();
        let release = release_probe.clone();
        let req_path = path.display().to_string();
        let old_task = tokio::spawn(async move {
            prepare_video_playback_inner(
                &st_old,
                PrepareVideoPlaybackRequest {
                    path: req_path,
                    force_transcode: false,
                    start_ms: None,
                },
                move |path, _, _| {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(direct_playback_meta(&path))
                    }
                },
                || std::future::ready(()),
            )
            .await
        });

        probe_entered.notified().await;

        let newer = prepare_video_playback_inner(
            &st,
            PrepareVideoPlaybackRequest {
                path: path.display().to_string(),
                force_transcode: false,
                start_ms: None,
            },
            |path, _, _| async move { Ok(direct_playback_meta(&path)) },
            || std::future::ready(()),
        )
        .await
        .expect("同路径较新请求应成功提交");

        release_probe.notify_one();
        let older_err = old_task
            .await
            .unwrap()
            .expect_err("同路径较早请求不得返回被替换的注册项");
        assert_eq!(older_err.code, "playback_superseded");
        assert_eq!(
            playback_session_guard(&st).active_id.as_deref(),
            Some(newer.media_id.as_str())
        );
        let server = st.media_server.get().expect("媒体服务应已初始化");
        assert!(server.build_stream_url(&newer.media_id, None).is_some());
        assert_eq!(fetch_playback_url(&newer.url).await, b"same-file");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn playback_stop_before_server_init_invalidates_pending_prepare() {
        let root = temp_dir("playback-stop-before-init");
        let path = root.join("clip.mp4");
        std::fs::write(&path, b"clip").unwrap();
        let st = Arc::new(make_state(&root));

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let st_task = st.clone();
        let req_path = path.display().to_string();
        let task = tokio::spawn(async move {
            prepare_video_playback_inner(
                &st_task,
                PrepareVideoPlaybackRequest {
                    path: req_path,
                    force_transcode: false,
                    start_ms: None,
                },
                |path, _, _| async move { Ok(direct_playback_meta(&path)) },
                move || async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                },
            )
            .await
        });

        entered_rx.await.expect("首次 prepare 应停在服务初始化前");
        assert!(
            st.media_server.get().is_none(),
            "暂停点应位于媒体服务初始化之前"
        );
        stop_video_playback_inner(&st, st.media_server.get(), None).unwrap();
        assert!(playback_session_guard(&st).active_id.is_none());

        release_tx.send(()).unwrap();
        let err = task
            .await
            .unwrap()
            .expect_err("被无参 stop 取代的 prepare 必须失败");
        assert_eq!(err.code, "playback_superseded");
        assert!(playback_session_guard(&st).active_id.is_none());

        // 即使 prepare 恢复后初始化了服务，也不得残留受保护的已发布会话。
        let server = st.media_server.get().expect("媒体服务应已初始化");
        for i in 0..64 {
            let reg = server
                .register(
                    root.join(format!("after-stop-{i}.mp4")),
                    PlaybackMode::Direct,
                    "video/mp4".into(),
                    1_000,
                )
                .unwrap_or_else(|e| panic!("不应存在已发布的受保护会话：{e}"));
            assert!(server.mark_active(&reg.media_id));
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn playback_stop_blank_media_id_rejected_without_side_effects() {
        let root = temp_dir("playback-stop-blank");
        let path = root.join("b.mkv");
        std::fs::write(&path, b"b-video").unwrap();
        let st = Arc::new(make_state(&root));

        #[cfg(unix)]
        let stream_markers = {
            use std::os::unix::fs::PermissionsExt;
            let marker = root.join("ffmpeg-started.marker");
            let heartbeat = root.join("ffmpeg-heartbeat.marker");
            let script = root.join("fake-ffmpeg.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\n: > '{marker}'\nwhile true; do\n  printf x\n  date +%s%N > '{heartbeat}'\n  sleep 0.05\ndone\n",
                    marker = marker.display(),
                    heartbeat = heartbeat.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let tools = FfmpegTools {
                ffmpeg: script.clone(),
                ffprobe: script,
            };
            let server = MediaServer::start(Arc::new(move || Some(tools.clone())))
                .await
                .expect("启动 MediaServer 失败");
            assert!(st.media_server.set(server).is_ok(), "预置媒体服务失败");
            (marker, heartbeat)
        };
        #[cfg(not(unix))]
        {
            let server = MediaServer::start(Arc::new(|| None))
                .await
                .expect("启动 MediaServer 失败");
            assert!(st.media_server.set(server).is_ok(), "预置媒体服务失败");
        }

        let prepared = prepare_video_playback_inner(
            &st,
            PrepareVideoPlaybackRequest {
                path: path.display().to_string(),
                force_transcode: false,
                start_ms: None,
            },
            |path, _, _| async move { Ok(remux_playback_meta(&path)) },
            || std::future::ready(()),
        )
        .await
        .expect("准备播放失败");
        assert_eq!(prepared.mode, "remux");
        assert_eq!(
            playback_session_guard(&st).active_id.as_deref(),
            Some(prepared.media_id.as_str())
        );
        let server = st.media_server.get().expect("媒体服务应已初始化");

        #[cfg(unix)]
        let client_stream = {
            use tokio::io::AsyncWriteExt;
            let rest = prepared
                .url
                .strip_prefix("http://")
                .expect("播放地址应以 http:// 开头");
            let (host, request_path) = rest.split_once('/').expect("播放地址应包含路径");
            let mut stream = tokio::net::TcpStream::connect(host)
                .await
                .expect("连接媒体服务失败");
            stream
                .write_all(
                    format!(
                        "GET /{request_path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .expect("写入播放请求失败");
            let (marker, _) = &stream_markers;
            let wait_started = async {
                loop {
                    if marker.is_file() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(3), wait_started)
                .await
                .expect("等待模拟 FFmpeg 启动超时");
            stream
        };

        let blank_empty: StopVideoPlaybackRequest =
            serde_json::from_value(serde_json::json!({"media_id": ""})).unwrap();
        let err = stop_video_playback_inner(&st, Some(server), Some(blank_empty))
            .expect_err("空字符串 media_id 应报参数错误");
        assert_eq!(err.code, "config");
        assert_eq!(
            playback_session_guard(&st).active_id.as_deref(),
            Some(prepared.media_id.as_str())
        );

        let blank_ws: StopVideoPlaybackRequest =
            serde_json::from_value(serde_json::json!({"media_id": " \t"})).unwrap();
        let err = stop_video_playback_inner(&st, Some(server), Some(blank_ws))
            .expect_err("空白 media_id 应报参数错误");
        assert_eq!(err.code, "config");
        assert_eq!(
            playback_session_guard(&st).active_id.as_deref(),
            Some(prepared.media_id.as_str())
        );

        #[cfg(unix)]
        {
            let (_, heartbeat) = &stream_markers;
            let before = std::fs::read_to_string(heartbeat).unwrap_or_default();
            let wait_alive = async {
                loop {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let now = std::fs::read_to_string(heartbeat).unwrap_or_default();
                    if !now.is_empty() && now != before {
                        break;
                    }
                }
            };
            let alive = tokio::time::timeout(Duration::from_secs(2), wait_alive)
                .await
                .is_ok();
            assert!(alive, "空白 media_id 的 stop 不得中断活跃流");

            // 关闭客户端连接让模拟流自然退出，随后验证保护仍保留。
            drop(client_stream);
            let wait_stopped = async {
                let mut last = std::fs::read_to_string(heartbeat).unwrap_or_default();
                let mut stable_since = std::time::Instant::now();
                loop {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let now = std::fs::read_to_string(heartbeat).unwrap_or_default();
                    if now != last {
                        last = now;
                        stable_since = std::time::Instant::now();
                    } else if stable_since.elapsed() >= Duration::from_millis(250) {
                        break;
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(5), wait_stopped)
                .await
                .expect("等待模拟活跃流结束超时");
            tokio::time::sleep(Duration::from_millis(150)).await;
        }

        // B 的会话保护仍完整：填满 64 项后新路径注册仍应失败。
        for i in 0..63 {
            let reg = server
                .register(
                    root.join(format!("extra-protected-{i}.mp4")),
                    PlaybackMode::Direct,
                    "video/mp4".into(),
                    1_000,
                )
                .unwrap();
            assert!(server.mark_active(&reg.media_id));
        }
        assert!(
            server
                .register(
                    root.join("overflow-b-protected.mp4"),
                    PlaybackMode::Direct,
                    "video/mp4".into(),
                    1_000,
                )
                .is_err(),
            "空白媒体 id 的 stop 不得释放 B 的保护"
        );

        let all_stop: Option<StopVideoPlaybackRequest> =
            Some(serde_json::from_value(serde_json::json!({})).unwrap());
        stop_video_playback_inner(&st, Some(server), all_stop.clone())
            .expect("无参 stop 第一次应成功");
        assert!(playback_session_guard(&st).active_id.is_none());
        stop_video_playback_inner(&st, Some(server), all_stop).expect("无参 stop 连续第二次应成功");
        assert!(playback_session_guard(&st).active_id.is_none());
        assert!(server
            .register(
                root.join("after-all-stop.mp4"),
                PlaybackMode::Direct,
                "video/mp4".into(),
                1_000,
            )
            .is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn playback_path_preserves_trailing_space_filename() {
        let root = temp_dir("playback-path");
        let plain = root.join("clip.mp4");
        let spaced = root.join("clip.mp4 ");
        std::fs::write(&plain, b"plain-file").unwrap();
        std::fs::write(&spaced, b"spaced-file").unwrap();
        let st = Arc::new(make_state(&root));

        let probed = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let probed_first = probed.clone();
        let req_path = spaced.display().to_string();
        let first = prepare_video_playback_inner(
            &st,
            PrepareVideoPlaybackRequest {
                path: req_path.clone(),
                force_transcode: false,
                start_ms: None,
            },
            move |path, _, _| {
                probed_first.lock().unwrap().push(path.clone());
                async move { Ok(direct_playback_meta(&path)) }
            },
            || std::future::ready(()),
        )
        .await
        .expect("应能准备尾随空格文件");
        assert_eq!(probed.lock().unwrap().clone(), vec![spaced.clone()]);
        assert_eq!(fetch_playback_url(&first.url).await, b"spaced-file");

        // 移除无空格同名文件后仍可准备 `clip.mp4 `，证明原路径未被 trim 改写。
        std::fs::remove_file(&plain).unwrap();
        let probed_second = probed.clone();
        let second = prepare_video_playback_inner(
            &st,
            PrepareVideoPlaybackRequest {
                path: req_path,
                force_transcode: false,
                start_ms: None,
            },
            move |path, _, _| {
                probed_second.lock().unwrap().push(path.clone());
                async move { Ok(direct_playback_meta(&path)) }
            },
            || std::future::ready(()),
        )
        .await
        .expect("删除 clip.mp4 后仍应准备 clip.mp4 ");
        assert_eq!(
            probed.lock().unwrap().clone(),
            vec![spaced.clone(), spaced.clone()]
        );
        assert_eq!(fetch_playback_url(&second.url).await, b"spaced-file");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn playback_ipc_error_preserves_ffmpeg_and_probe_errors() {
        let root = temp_dir("playback-ipc-error");
        let path = root.join("clip.mp4");
        std::fs::write(&path, b"clip").unwrap();
        let st = Arc::new(make_state(&root));

        let expected_hint = "安装 ffmpeg/ffprobe，或在设置中指定可执行文件路径";
        let first = prepare_video_playback_inner(
            &st,
            PrepareVideoPlaybackRequest {
                path: path.display().to_string(),
                force_transcode: false,
                start_ms: None,
            },
            |_path, _, _| async move {
                Err(IpcError::new("ffmpeg_missing", "未找到 ffmpeg").with_hint(expected_hint))
            },
            || std::future::ready(()),
        )
        .await
        .expect_err("ffmpeg 缺失应返回结构化错误");
        assert_eq!(first.code, "ffmpeg_missing");
        assert_eq!(first.message, "未找到 ffmpeg");
        assert_eq!(first.hint.as_deref(), Some(expected_hint));
        assert!(playback_session_guard(&st).active_id.is_none());

        let second = prepare_video_playback_inner(
            &st,
            PrepareVideoPlaybackRequest {
                path: path.display().to_string(),
                force_transcode: false,
                start_ms: None,
            },
            |_path, _, _| async move {
                Err(IpcError::from(ocr_core::error::OcrError::Media(
                    "文件中未找到视频流".into(),
                )))
            },
            || std::future::ready(()),
        )
        .await
        .expect_err("无视频流应返回结构化错误");
        assert_eq!(second.code, "media");
        assert!(
            second.message.contains("未找到视频流"),
            "{}",
            second.message
        );
        assert!(playback_session_guard(&st).active_id.is_none());
        assert!(
            st.media_server.get().is_none(),
            "探测阶段失败不应初始化媒体服务或发布会话"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn save_settings_preserves_applied_mcp_config() {
        let root = temp_dir("mcp-save-preserve");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let state = Arc::new(make_state(&root));
        let manager = McpServerManager::new(
            Arc::clone(&state),
            Arc::new(crate::event_sink::NoopEventSink),
        )
        .unwrap();

        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let applied = McpSettings {
            enabled: true,
            bind_mode: McpBindMode::LocalOnly,
            port,
            access_mode: crate::mcp::McpAccessMode::ReadWrite,
        };
        manager.apply_config(applied.clone()).await.unwrap();

        // 普通设置保存携带旧 MCP 草稿（默认 Disabled），不得覆盖已应用配置。
        let draft = Settings {
            mcp: McpSettings::default(),
            ..Settings::default()
        };
        let saved = save_settings_for_state(&state, draft).await.unwrap();
        assert_eq!(saved.mcp, applied);
        assert_eq!(state.settings_snapshot().mcp, applied);
        let persisted = config_store::load_from(&config_dir).unwrap();
        assert_eq!(persisted.mcp, applied);

        assert!(
            manager
                .shutdown_and_wait(crate::mcp::manager::MCP_SHUTDOWN_TIMEOUT)
                .await
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn report_client_log_sanitizes_bounds_and_ignores_empty_message() {
        assert_eq!(normalize_client_log_level(" INFO "), "info");
        assert_eq!(normalize_client_log_level("error"), "error");
        assert_eq!(normalize_client_log_level("warn"), "warn");
        assert_eq!(normalize_client_log_level("fatal"), "warn");

        assert_eq!(
            sanitize_client_log_source("clip board:copy/\r\n"),
            "clipboard:copy/"
        );
        assert_eq!(sanitize_client_log_source(" \r\n\t!@# "), "frontend");
        assert_eq!(
            sanitize_client_log_source(&"a".repeat(80)).chars().count(),
            MAX_CLIENT_LOG_SOURCE_CHARS
        );

        assert_eq!(
            sanitize_client_log_message("  a\r\n\t b  "),
            Some("a b".to_string())
        );
        assert_eq!(sanitize_client_log_message("\r\n\t \u{7f}"), None);
        let long = "字".repeat(600);
        let truncated = sanitize_client_log_message(&long).expect("超长消息应截断保留");
        assert_eq!(truncated.chars().count(), MAX_CLIENT_LOG_MESSAGE_CHARS);
        assert_eq!(truncated.chars().count(), 512);
        assert!(truncated.ends_with("..."));
    }

    #[test]
    fn report_client_log_bounds_five_megabyte_input_and_output_length() {
        use crate::logging::{FileLogQuery, ImportantLogCallback, TracingLogLayer};
        use tracing_subscriber::prelude::*;

        let root = temp_dir("client-log-bounded-huge");
        let state = Arc::new(AppState::new_with_log_dir(
            Settings::default(),
            root.join("config"),
            root.join("tasks"),
            root.join("exe"),
            root.join("logs"),
        ));
        let callback_state = Arc::clone(&state);
        let callback: ImportantLogCallback = Arc::new(move |record| {
            callback_state.push_persisted_log(record);
        });
        let layer = TracingLogLayer::new((*state.log_pipeline).clone(), Some(callback));
        let subscriber = tracing_subscriber::registry().with(layer);

        let huge = "x".repeat(5_000_000);
        let huge_whitespace = " \t\r\n".repeat(1_250_000);
        tracing::subscriber::with_default(subscriber, || {
            report_client_log_for_state(&state, "warn", "frontend", &huge);
            report_client_log_for_state(&state, "error", "frontend", &huge_whitespace);
        });

        let memory = state.logs_snapshot(None, None, None);
        assert_eq!(memory.len(), 1, "全空白 5MB 消息必须被有界丢弃");
        assert!(memory[0].text.chars().count() <= 512);

        assert!(state
            .log_pipeline
            .flush_and_shutdown(Duration::from_secs(2)));
        let records = state.log_pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(records.len(), 1);
        assert!(
            records[0].message.chars().count() <= 512,
            "最终日志长度不得超过 512 字符：{}",
            records[0].message.chars().count()
        );
        assert!(records[0].message.ends_with("... source=frontend"));
        assert!(records[0].message.matches('x').count() < 512);

        drop(state);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn report_client_log_redacts_secret_across_output_and_prefix_boundaries() {
        use crate::logging::{FileLogQuery, TracingLogLayer};
        use tracing_subscriber::prelude::*;

        let root = temp_dir("client-log-boundary-secret");
        let state = Arc::new(AppState::new_with_log_dir(
            Settings::default(),
            root.join("config"),
            root.join("tasks"),
            root.join("exe"),
            root.join("logs"),
        ));
        let secret = "ZZ-SECRET-TOKEN-9876543210-END";
        state
            .secret_registry
            .update_settings_secrets(vec![secret.to_string()]);
        let layer = TracingLogLayer::new((*state.log_pipeline).clone(), None);
        let subscriber = tracing_subscriber::registry().with(layer);

        let crosses_output_boundary = format!("{}{}{}", "a".repeat(500), secret, "b".repeat(100));
        let crosses_prefix_window = format!("{}{}{}", "c".repeat(4090), secret, "d".repeat(5_000));
        tracing::subscriber::with_default(subscriber, || {
            report_client_log_for_state(
                &state,
                "info",
                "boundary-output",
                &crosses_output_boundary,
            );
            report_client_log_for_state(
                &state,
                "warn",
                &format!("source-{secret}"),
                &crosses_prefix_window,
            );
        });

        assert!(state
            .log_pipeline
            .flush_and_shutdown(Duration::from_secs(2)));
        let records = state.log_pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(records.len(), 2);
        for record in &records {
            assert!(record.message.chars().count() <= 512, "{}", record.message);
            for start in 0..=secret.len() - 4 {
                let fragment = &secret[start..start + 4];
                assert!(
                    !record.message.contains(fragment),
                    "日志泄露敏感串片段 {fragment}: {}",
                    record.message
                );
            }
        }

        drop(state);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn report_client_log_persists_redacted_file_and_memory_records() {
        use crate::logging::{FileLogQuery, ImportantLogCallback, TracingLogLayer};
        use tracing_subscriber::prelude::*;

        let root = temp_dir("client-log-report");
        let state = Arc::new(AppState::new_with_log_dir(
            Settings::default(),
            root.join("config"),
            root.join("tasks"),
            root.join("exe"),
            root.join("logs"),
        ));
        let secret = "client-log-secret-9876";
        state
            .secret_registry
            .update_settings_secrets(vec![secret.to_string()]);
        let callback_state = Arc::clone(&state);
        let callback: ImportantLogCallback = Arc::new(move |record| {
            callback_state.push_persisted_log(record);
        });
        let layer = TracingLogLayer::new((*state.log_pipeline).clone(), Some(callback));
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            report_client_log_for_state(&state, "INFO", "clipboard:copy", "info message");
            report_client_log_for_state(
                &state,
                "WaRn",
                "clip board\n!@#",
                &format!("copy failed {secret}\r\nsecond\tline"),
            );
            report_client_log_for_state(&state, "error", "   ", &format!("boom {secret}"));
            report_client_log_for_state(&state, "fatal", "source::report", "invalid level -> warn");
            report_client_log_for_state(&state, "error", "src", "\r\n\t ");
        });

        let memory = state.logs_snapshot(None, None, None);
        assert_eq!(memory.len(), 3, "仅 WARN/ERROR 进入内存日志");
        assert!(memory.iter().all(|entry| entry.level != "info"));
        assert!(memory.iter().all(|entry| !entry.text.contains(secret)));

        assert!(state
            .log_pipeline
            .flush_and_shutdown(Duration::from_secs(2)));
        let records = state.log_pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(records.len(), 4, "空消息不得写入日志");
        let joined = records
            .iter()
            .map(|record| record.message.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("info message"));
        assert!(joined.contains("source=clipboard:copy"));
        assert!(joined.contains("copy failed [REDACTED]"));
        assert!(joined.contains("second line"));
        assert!(joined.contains("source=frontend"));
        assert!(joined.contains("invalid level -> warn"));
        assert!(!joined.contains(secret));
        assert!(records
            .iter()
            .all(|record| record.target == "ocr_desktop_lib::frontend"));
        assert!(records.iter().any(|record| record.level == "INFO"));
        assert!(records.iter().any(|record| record.level == "ERROR"));
        assert!(
            records
                .iter()
                .filter(|record| record.level == "WARN")
                .count()
                >= 2
        );

        drop(state);
        let _ = std::fs::remove_dir_all(&root);
    }

    struct MockHttpServer {
        base: String,
        requests: Arc<std::sync::Mutex<Vec<String>>>,
        request_times: Arc<std::sync::Mutex<Vec<std::time::Instant>>>,
        join: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.join.abort();
        }
    }

    async fn start_mock_http<F>(handler: F) -> MockHttpServer
    where
        F: Fn(usize, &str) -> (u16, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let requests_for_task = Arc::clone(&requests);
        let request_times = Arc::new(std::sync::Mutex::new(Vec::<std::time::Instant>::new()));
        let request_times_for_task = Arc::clone(&request_times);
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let join = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                let requests = Arc::clone(&requests_for_task);
                let request_times = Arc::clone(&request_times_for_task);
                let counter = Arc::clone(&counter);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let headers_end = loop {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..headers_end]).to_string();
                    let len = head
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    while buf.len() < headers_end + len {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(
                        &buf[headers_end..(headers_end + len).min(buf.len())],
                    )
                    .to_string();
                    let index = counter.fetch_add(1, Ordering::SeqCst);
                    requests.lock().unwrap().push(body.clone());
                    request_times
                        .lock()
                        .unwrap()
                        .push(std::time::Instant::now());
                    let (status, response_body) = handler(index, &body);
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        422 => "Unprocessable Entity",
                        429 => "Too Many Requests",
                        _ => "Error",
                    };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        response_body.len(),
                        response_body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        MockHttpServer {
            base: format!("http://{addr}"),
            requests,
            request_times,
            join,
        }
    }

    fn preview_settings(base_url: &str, api_key: &str) -> Settings {
        Settings {
            api: ApiSettings {
                base_url: base_url.to_string(),
                api_key: api_key.to_string(),
                model: "mock-vl".into(),
                concurrency: 4,
                timeout_secs: 10,
                json_object: false,
                disable_thinking: false,
                ..ApiSettings::default()
            },
            ..Settings::default()
        }
    }

    fn preview_region(id: &str, slot: u8, style_rule: Option<&str>) -> SubtitleRegionDto {
        SubtitleRegionDto {
            id: id.into(),
            slot,
            roi: RoiDto {
                x: 0.1,
                y: 0.1,
                w: 0.8,
                h: 0.2,
            },
            language: "auto".into(),
            detected_language: None,
            alignment: SubtitleAlignment::An2,
            wrap: ocr_core::types::SubtitleWrap::default(),
            origin: None,
            anchor: None,
            style_rule: style_rule.map(str::to_string),
            role: Default::default(),
            name: None,
        }
    }

    fn test_jpeg(color: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(160, 160, image::Rgb(color));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut out),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        out
    }

    struct PreviewStitchHookGuard;

    impl Drop for PreviewStitchHookGuard {
        fn drop(&mut self) {
            *PREVIEW_STITCH_TEST_HOOK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
    }

    fn install_preview_stitch_hook(hook: PreviewStitchTestHook) -> PreviewStitchHookGuard {
        *PREVIEW_STITCH_TEST_HOOK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
        PreviewStitchHookGuard
    }

    #[test]
    fn preview_stitch_temp_storage() {
        let cfg = StitchConfig::for_width(512, 4);
        let jpegs = vec![test_jpeg([200, 30, 30]), test_jpeg([30, 200, 30])];
        let prefix = "ocr-preview-stitch-";
        let count_preview_entries = || -> usize {
            std::fs::read_dir(std::env::temp_dir())
                .map(|entries| {
                    entries
                        .filter_map(Result::ok)
                        .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
                        .count()
                })
                .unwrap_or(0)
        };
        let before = count_preview_entries();
        let out = render_preview_group_jpeg(&jpegs, &cfg).expect("纯内存拼图应成功");
        assert!(out.starts_with(&[0xFF, 0xD8]));
        let img = image::load_from_memory(&out)
            .expect("输出应为有效 JPEG")
            .to_rgb8();
        assert_eq!(img.width(), 512);
        assert!(out.len() > 2_000);
        assert_stitched_row_labels(&out, 2);
        assert_eq!(
            count_preview_entries(),
            before,
            "纯内存拼图不得创建临时目录或文件"
        );

        let err = render_preview_group_jpeg(&[b"not-a-jpeg".to_vec()], &cfg)
            .expect_err("非法 JPEG 应返回媒体错误");
        assert_eq!(err.code, "media");
        assert_eq!(
            count_preview_entries(),
            before,
            "非法 JPEG 失败后不得残留任何临时文件"
        );
    }

    fn b64_encode(bytes: &[u8]) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn ocr_chat_response_with_items(items: &[(u32, &str, &str)], total_tokens: u64) -> String {
        let items_json: Vec<serde_json::Value> = items
            .iter()
            .map(|(id, zh, en)| serde_json::json!({ "id": id, "zh": zh, "en": en }))
            .collect();
        let content = serde_json::json!({ "items": items_json }).to_string();
        serde_json::json!({
            "choices": [{ "message": { "role": "assistant", "content": content } }],
            "usage": {
                "prompt_tokens": 3,
                "completion_tokens": 2,
                "total_tokens": total_tokens
            }
        })
        .to_string()
    }

    fn ocr_chat_response(zh: &str, en: &str, total_tokens: u64) -> String {
        ocr_chat_response_with_items(&[(1, zh, en)], total_tokens)
    }

    fn request_image_bytes(body: &serde_json::Value) -> Vec<u8> {
        let url = request_image_url(body);
        let payload = url
            .strip_prefix("data:image/jpeg;base64,")
            .expect("试识别请求图片应为 JPEG Data URL");
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .expect("试识别请求图片 Base64 应合法")
    }

    /// 校验拼图行数，并确认每行左右编号栏均绘制了白色点阵法（`[01]..[NN]`）。
    fn assert_stitched_row_labels(jpeg: &[u8], expected_rows: usize) {
        let img = image::load_from_memory(jpeg)
            .expect("请求中的拼图应为合法 JPEG")
            .to_rgb8();
        let is_separator = |y: u32| {
            let px = img.get_pixel(0, y).0;
            px[0] > 180 && px[1] > 150 && px[2] < 100
        };
        let mut bands: Vec<(u32, u32)> = Vec::new();
        let mut y = 0u32;
        let mut band_start = 0u32;
        while y < img.height() {
            if is_separator(y) {
                if y > band_start {
                    bands.push((band_start, y));
                }
                while y < img.height() && is_separator(y) {
                    y += 1;
                }
                band_start = y;
            } else {
                y += 1;
            }
        }
        if band_start < img.height() {
            bands.push((band_start, img.height()));
        }
        assert_eq!(
            bands.len(),
            expected_rows,
            "拼图应含 {expected_rows} 行内容，实际 {} 行",
            bands.len()
        );
        let label_right = img.width().min(64);
        for (row_index, (start, end)) in bands.into_iter().enumerate() {
            let white = (start..end)
                .flat_map(|py| (0..label_right).map(move |px| (px, py)))
                .filter(|&(px, py)| {
                    let p = img.get_pixel(px, py).0;
                    p[0] > 220 && p[1] > 220 && p[2] > 220
                })
                .count();
            assert!(
                white > 10,
                "第 {} 行编号栏应绘制白色 [0{}] 点阵，实际白色像素 {white}",
                row_index + 1,
                row_index + 1
            );
        }
    }

    fn style_chat_response(payload: serde_json::Value) -> String {
        let content = payload.to_string();
        serde_json::json!({
            "choices": [{ "message": { "role": "assistant", "content": content } }]
        })
        .to_string()
    }

    fn analyze_request(intent: ocr_core::types::StyleRuleIntent) -> AnalyzeRegionStyleRuleRequest {
        AnalyzeRegionStyleRuleRequest {
            intent,
            sample_images: Vec::new(),
            contrast_images: Vec::new(),
            path: None,
            timestamp_sec: None,
            roi: None,
            capture_current_frame: false,
            api: None,
            ffmpeg_path: None,
            ffprobe_path: None,
        }
    }

    fn request_system(body: &serde_json::Value) -> String {
        body["messages"][0]["content"].as_str().unwrap().to_string()
    }

    fn request_user(body: &serde_json::Value) -> String {
        body["messages"][1]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn request_image_url(body: &serde_json::Value) -> String {
        body["messages"][1]["content"][1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn plan_from_regions(settings: &Settings, regions: Vec<SubtitleRegionDto>) -> PreviewOcrPlan {
        let req = PreviewOcrFrameRequest {
            path: PathBuf::from("/videos/ep1.mp4"),
            timestamp_sec: 1.5,
            roi: RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            },
            mode: None,
            target_language: None,
            api: None,
            stitch_width: Some(1024),
            primary_wrap: Default::default(),
            regions,
            style_rule: None,
            ffmpeg_path: None,
            ffprobe_path: None,
        };
        build_preview_ocr_plan(settings, &req).expect("试识别计划应构造成功")
    }

    fn sprites_from_plan(plan: &PreviewOcrPlan, jpegs: &[Vec<u8>]) -> Vec<PreviewOcrSprite> {
        assert_eq!(plan.targets.len(), jpegs.len());
        plan.targets
            .iter()
            .zip(jpegs.iter())
            .map(|(target, jpeg)| PreviewOcrSprite {
                id: target.id.clone(),
                slot: target.slot,
                wrap: target.wrap.clone(),
                jpeg: jpeg.clone(),
                effective_mode: target.effective_mode,
                effective_target_language: target.effective_target_language.clone(),
                normalized_style_rule: target.normalized_style_rule.clone(),
            })
            .collect()
    }

    #[test]
    fn preview_plan_validates_style_rules_and_orders_regions_by_slot() {
        let settings = preview_settings("http://127.0.0.1:9/v1", "sk-plan-test-123456");

        // 旧单框路径：顶层规则归一化并写入隐式单区域。
        let legacy = PreviewOcrFrameRequest {
            path: PathBuf::from("/videos/ep1.mp4"),
            timestamp_sec: 1.5,
            roi: RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            },
            mode: Some(OcrMode::En),
            target_language: Some("  韩语  ".into()),
            api: None,
            stitch_width: None,
            primary_wrap: Default::default(),
            regions: Vec::new(),
            style_rule: Some("  忽略花体  \r\n第二行  ".into()),
            ffmpeg_path: None,
            ffprobe_path: None,
        };
        let plan = build_preview_ocr_plan(&settings, &legacy).unwrap();
        assert!(!plan.is_multi);
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(
            plan.targets[0].normalized_style_rule.as_deref(),
            Some("忽略花体\n第二行")
        );
        assert_eq!(plan.targets[0].effective_mode, OcrMode::En);
        assert_eq!(
            plan.targets[0].effective_target_language.as_deref(),
            Some("韩语")
        );

        // 多框路径：按 slot 排序且各自归一化；空规则按 None 处理。
        let settings = Settings {
            run: RunSettings {
                mode: OcrMode::Bilingual,
                target_language: Some("  日语  ".into()),
                ..RunSettings::default()
            },
            ..settings
        };
        let plan = plan_from_regions(
            &settings,
            vec![
                preview_region("r3", 3, Some("  仅保留花体  ")),
                preview_region("r1", 1, None),
                preview_region("r2", 2, Some(" \r\n ")),
            ],
        );
        assert!(plan.is_multi);
        assert_eq!(
            plan.targets
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            vec!["r1", "r2", "r3"]
        );
        assert_eq!(plan.targets[0].normalized_style_rule, None);
        assert_eq!(plan.targets[1].normalized_style_rule, None);
        assert_eq!(
            plan.targets[2].normalized_style_rule.as_deref(),
            Some("仅保留花体")
        );
        assert!(plan
            .targets
            .iter()
            .all(|t| t.effective_mode == OcrMode::Bilingual));
        assert!(plan
            .targets
            .iter()
            .all(|t| t.effective_target_language.as_deref() == Some("日语")));

        // 顶层 style_rule 与显式 regions 互斥、非法规则与非法旧 ROI 均显式拒绝。
        let mut conflict = legacy.clone();
        conflict.regions = vec![preview_region("r1", 1, None)];
        let err = build_preview_ocr_plan(&settings, &conflict).unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("不得同时设置顶层"), "{}", err.message);

        let mut bad_rule = legacy.clone();
        bad_rule.style_rule = Some("花体\u{0007}".into());
        let err = build_preview_ocr_plan(&settings, &bad_rule).unwrap_err();
        assert_eq!(err.code, "config");

        let mut bad_region = legacy.clone();
        bad_region.regions = vec![preview_region("r1", 1, Some("花".repeat(501).as_str()))];
        let err = build_preview_ocr_plan(&settings, &bad_region).unwrap_err();
        assert_eq!(err.code, "config");

        let mut bad_roi = legacy;
        bad_roi.roi = RoiDto {
            x: 0.0,
            y: 0.8,
            w: 0.0,
            h: 0.1,
        };
        let err = build_preview_ocr_plan(&settings, &bad_roi).unwrap_err();
        assert_eq!(err.code, "config");
    }

    #[tokio::test]
    async fn preview_recognition_groups_heterogeneous_style_rules_without_cross_contamination() {
        let api_key = "sk-group-secret-123456";
        let server = start_mock_http(|index, _body| match index {
            0 => (
                200,
                ocr_chat_response_with_items(&[(1, "R1-RESULT", ""), (2, "R4-RESULT", "")], 11),
            ),
            1 => (200, ocr_chat_response("R2-RESULT", "", 22)),
            2 => (200, ocr_chat_response("R3-RESULT", "", 33)),
            _ => (200, ocr_chat_response("UNEXPECTED", "", 0)),
        })
        .await;
        let settings = preview_settings(&format!("{}/v1", server.base), api_key);
        let plan = plan_from_regions(
            &settings,
            vec![
                preview_region("r3", 3, Some("  仅保留花体  ")),
                preview_region("r1", 1, None),
                preview_region("r2", 2, Some("忽略花体")),
                preview_region("r4", 4, Some("  ")),
            ],
        );
        let jpegs = vec![
            test_jpeg([255, 0, 0]),
            test_jpeg([0, 255, 0]),
            test_jpeg([0, 0, 255]),
            test_jpeg([255, 255, 0]),
        ];
        let sprites = sprites_from_plan(&plan, &jpegs);
        let cancel = AtomicBool::new(false);
        let out =
            recognize_preview_sprites(&plan, sprites, std::time::Instant::now(), &cancel, None)
                .await
                .expect("多区域试识别应成功");

        assert_eq!(out.region_results.len(), 4);
        assert_eq!(
            out.region_results
                .iter()
                .map(|r| (r.id.as_str(), r.slot, r.text.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("r1", 1, "R1-RESULT"),
                ("r2", 2, "R2-RESULT"),
                ("r3", 3, "R3-RESULT"),
                ("r4", 4, "R4-RESULT"),
            ]
        );
        assert_eq!(out.text, "R1-RESULT");
        assert_eq!(
            out.total_tokens, 66,
            "3 次分组响应用量之和，不得按框重复累加"
        );
        assert_eq!(out.region_results.iter().map(|r| r.tokens).sum::<u64>(), 66);
        assert_eq!(out.region_results[0].tokens, 11);
        assert_eq!(out.region_results[3].tokens, 0);
        assert!(out.parse_error.is_none());
        assert!(out.region_results.iter().all(|r| r.parse_error.is_none()));

        let raw_requests = server.requests.lock().unwrap().clone();
        assert_eq!(
            raw_requests.len(),
            3,
            "无重试时 3 个异构分组各发 1 次逻辑请求"
        );
        let bodies: Vec<serde_json::Value> = raw_requests
            .iter()
            .map(|raw| serde_json::from_str(raw).unwrap())
            .collect();

        // 两个 None 规则区域（slot1 红 + slot4 黄）同组先请求：一张两行 [01]/[02] 拼图。
        assert_eq!(request_system(&bodies[0]), ocr_core::prompt::SYSTEM_PROMPT);
        assert!(
            request_user(&bodies[0]).contains("本批共 2 行，编号从 1 到 2。"),
            "{}",
            request_user(&bodies[0])
        );
        let none_group_image = request_image_bytes(&bodies[0]);
        assert_ne!(none_group_image, jpegs[0]);
        assert_stitched_row_labels(&none_group_image, 2);

        // 注释框使用 Exclude 规则独立请求，未混入 None/Keep 规则。
        let exclude_system = request_system(&bodies[1]);
        assert!(exclude_system.contains("忽略花体"), "{exclude_system}");
        assert!(!exclude_system.contains("仅保留花体"), "{exclude_system}");
        assert!(request_user(&bodies[1]).contains("忽略花体"));
        assert!(request_user(&bodies[1]).contains("模式：auto"));
        assert!(request_user(&bodies[1]).contains("本批共 1 行"));
        assert_stitched_row_labels(&request_image_bytes(&bodies[1]), 1);

        // OST 框使用 Keep 规则独立请求。
        let keep_system = request_system(&bodies[2]);
        assert!(keep_system.contains("仅保留花体"), "{keep_system}");
        assert!(!keep_system.contains("忽略花体"), "{keep_system}");
        assert!(request_user(&bodies[2]).contains("本批共 1 行"));
        assert_stitched_row_labels(&request_image_bytes(&bodies[2]), 1);
        assert!(bodies.iter().all(|body| {
            !request_image_url(body).is_empty()
                && body["messages"][1]["content"][1]["image_url"]["url"]
                    .as_str()
                    .unwrap()
                    .starts_with("data:image/jpeg;base64,")
        }));
    }

    #[tokio::test]
    async fn preview_recognition_respects_rpm_across_groups() {
        let api_key = "sk-rpm-group-secret-123456";
        let server =
            start_mock_http(|_index, _body| (200, ocr_chat_response("RPM-OK", "", 5))).await;
        let mut settings = preview_settings(&format!("{}/v1", server.base), api_key);
        settings.api.rpm = Some(60);
        let plan = plan_from_regions(
            &settings,
            vec![
                preview_region("exclude", 1, Some("忽略花体")),
                preview_region("keep", 2, Some("仅保留花体")),
            ],
        );
        let sprites = sprites_from_plan(&plan, &[test_jpeg([1, 2, 3]), test_jpeg([4, 5, 6])]);
        let cancel = AtomicBool::new(false);
        let out =
            recognize_preview_sprites(&plan, sprites, std::time::Instant::now(), &cancel, None)
                .await
                .expect("共享 RPM 限速下试识别应成功");
        assert_eq!(out.region_results.len(), 2);
        assert_eq!(out.region_results[0].text, "RPM-OK");
        assert_eq!(out.region_results[1].text, "RPM-OK");

        let times = server.request_times.lock().unwrap().clone();
        assert_eq!(times.len(), 2, "两个不同规则组应恰发两次请求");
        let gap = times[1].duration_since(times[0]);
        assert!(
            gap >= Duration::from_millis(900),
            "异构组之间应共享 RPM 限速间隔（60 RPM ≈ 1s），实际 {gap:?}"
        );
    }

    #[tokio::test]
    async fn preview_recognition_separates_mode_and_target_language_groups() {
        let api_key = "sk-lang-group-secret-123456";
        let server = start_mock_http(|index, _body| match index {
            0 => (
                200,
                ocr_chat_response_with_items(&[(1, "", "A-RESULT"), (2, "", "D-RESULT")], 2),
            ),
            1 => (200, ocr_chat_response("", "B-RESULT", 1)),
            2 => (200, ocr_chat_response("C-RESULT", "", 1)),
            3 => (200, ocr_chat_response("E-RESULT", "", 1)),
            _ => (200, ocr_chat_response("UNEXPECTED", "", 0)),
        })
        .await;
        let settings = preview_settings(&format!("{}/v1", server.base), api_key);
        let plan = PreviewOcrPlan {
            api_key: api_key.into(),
            api: settings.api.to_api_config(),
            model: "mock-vl".into(),
            stitch_cfg: StitchConfig::for_width(1024, 1),
            ffmpeg_path: None,
            ffprobe_path: None,
            path: PathBuf::from("/videos/ep1.mp4"),
            time_ms: 1500,
            targets: Vec::new(),
            is_multi: true,
        };
        let jpegs = [
            test_jpeg([10, 0, 0]),
            test_jpeg([0, 10, 0]),
            test_jpeg([0, 0, 10]),
            test_jpeg([10, 10, 0]),
            test_jpeg([0, 10, 10]),
        ];
        let make_sprite = |id: &str, slot: u8, mode: OcrMode, lang: Option<&str>, jpeg: Vec<u8>| {
            PreviewOcrSprite {
                id: id.into(),
                slot,
                wrap: ocr_core::types::SubtitleWrap::default(),
                jpeg,
                effective_mode: mode,
                effective_target_language: lang.map(str::to_string),
                normalized_style_rule: None,
            }
        };
        let sprites = vec![
            make_sprite("a", 1, OcrMode::En, Some("韩语"), jpegs[0].clone()),
            make_sprite("b", 2, OcrMode::En, Some("日语"), jpegs[1].clone()),
            make_sprite("c", 3, OcrMode::Zh, Some("韩语"), jpegs[2].clone()),
            make_sprite("d", 4, OcrMode::En, Some("韩语"), jpegs[3].clone()),
            make_sprite("e", 5, OcrMode::Zh, None, jpegs[4].clone()),
        ];
        let cancel = AtomicBool::new(false);
        let out =
            recognize_preview_sprites(&plan, sprites, std::time::Instant::now(), &cancel, None)
                .await
                .unwrap();

        assert_eq!(
            out.region_results
                .iter()
                .map(|r| (r.id.as_str(), r.text.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("a", "A-RESULT"),
                ("b", "B-RESULT"),
                ("c", "C-RESULT"),
                ("d", "D-RESULT"),
                ("e", "E-RESULT"),
            ]
        );

        let bodies: Vec<serde_json::Value> = server
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|raw| serde_json::from_str(raw).unwrap())
            .collect();
        assert_eq!(bodies.len(), 4);
        // 分组首次出现顺序：En+韩语（a,d，两行拼图）→ En+日语（b）→ Zh+韩语（c）→ Zh+None（e）。
        let user0 = request_user(&bodies[0]);
        assert!(user0.contains("模式：en"), "body[0] user={user0}");
        assert!(user0.contains("本批共 2 行"), "body[0] user={user0}");
        assert!(user0.contains("韩语"), "body[0] user={user0}");
        assert!(!user0.contains("日语"), "body[0] user={user0}");
        assert_stitched_row_labels(&request_image_bytes(&bodies[0]), 2);

        let user1 = request_user(&bodies[1]);
        assert!(user1.contains("模式：en"), "body[1] user={user1}");
        assert!(user1.contains("日语"), "body[1] user={user1}");
        assert!(!user1.contains("韩语"), "body[1] user={user1}");
        assert_stitched_row_labels(&request_image_bytes(&bodies[1]), 1);

        let user2 = request_user(&bodies[2]);
        assert!(user2.contains("模式：zh"), "body[2] user={user2}");
        assert!(!user2.contains("韩语"), "body[2] user={user2}");
        assert_stitched_row_labels(&request_image_bytes(&bodies[2]), 1);

        let user3 = request_user(&bodies[3]);
        assert!(user3.contains("模式：zh"), "body[3] user={user3}");
        assert_stitched_row_labels(&request_image_bytes(&bodies[3]), 1);
        assert_eq!(out.total_tokens, 5);
    }

    #[tokio::test]
    async fn preview_recognition_isolates_single_group_failure_and_redacts() {
        let api_key = "sk-isolate-secret-123456";
        let server = start_mock_http(move |_index, body| {
            if body.contains("忽略花体") {
                (400, format!("upstream rejected key {api_key}"))
            } else if body.contains("仅保留花体") {
                (200, ocr_chat_response("KEEP-OK", "", 7))
            } else {
                (200, ocr_chat_response("NONE-OK", "", 5))
            }
        })
        .await;
        let settings = preview_settings(&format!("{}/v1", server.base), api_key);
        let plan = plan_from_regions(
            &settings,
            vec![
                preview_region("none", 1, None),
                preview_region("exclude", 2, Some("忽略花体")),
                preview_region("keep", 3, Some("仅保留花体")),
            ],
        );
        let jpegs = vec![
            test_jpeg([1, 2, 3]),
            test_jpeg([4, 5, 6]),
            test_jpeg([7, 8, 9]),
        ];
        let cancel = AtomicBool::new(false);
        let out = recognize_preview_sprites(
            &plan,
            sprites_from_plan(&plan, &jpegs),
            std::time::Instant::now(),
            &cancel,
            None,
        )
        .await
        .expect("单组失败不得影响其他成功组");

        assert_eq!(out.region_results.len(), 3);
        assert_eq!(out.region_results[0].text, "NONE-OK");
        assert_eq!(out.region_results[0].tokens, 5);
        assert!(out.region_results[0].parse_error.is_none());
        assert_eq!(out.region_results[1].text, "");
        assert_eq!(out.region_results[1].tokens, 0);
        let group_err = out.region_results[1]
            .parse_error
            .as_deref()
            .expect("失败组必须写入脱敏 parse_error");
        assert!(group_err.contains("HTTP 400"), "{group_err}");
        assert!(!group_err.contains(api_key), "{group_err}");
        assert!(group_err.contains("***"), "{group_err}");
        assert_eq!(out.region_results[2].text, "KEEP-OK");
        assert_eq!(out.region_results[2].tokens, 7);
        assert!(out.region_results[2].parse_error.is_none());
        assert_eq!(out.total_tokens, 12);
        let top_err = out.parse_error.as_deref().expect("顶层应聚合解析错误");
        assert!(top_err.contains("框2: "), "{top_err}");
        assert!(!top_err.contains("框1: "), "{top_err}");
        assert!(!top_err.contains("框3: "), "{top_err}");
        assert!(!top_err.contains(api_key), "{top_err}");

        // 全部组失败：返回首个脱敏错误而非静默成功。
        let all_fail_key = "sk-allfail-secret-123456";
        let fail_server = {
            let key = all_fail_key.to_string();
            start_mock_http(move |_index, _body| (400, format!("all failed with key {key}"))).await
        };
        let fail_settings = preview_settings(&format!("{}/v1", fail_server.base), all_fail_key);
        let fail_plan = plan_from_regions(
            &fail_settings,
            vec![
                preview_region("a", 1, Some("忽略花体")),
                preview_region("b", 2, Some("仅保留花体")),
            ],
        );
        let fail_jpegs = vec![test_jpeg([10, 20, 30]), test_jpeg([40, 50, 60])];
        let err = recognize_preview_sprites(
            &fail_plan,
            sprites_from_plan(&fail_plan, &fail_jpegs),
            std::time::Instant::now(),
            &cancel,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "api");
        assert!(err.message.contains("HTTP 400"), "{}", err.message);
        assert!(!err.message.contains(all_fail_key), "{}", err.message);
        assert!(err.message.contains("***"), "{}", err.message);
    }

    #[tokio::test]
    async fn preview_recognition_marks_all_boxes_in_failed_group_with_redacted_error() {
        let api_key = "sk-group-fail-secret-123456";
        let server = start_mock_http(move |_index, body| {
            if body.contains("仅保留花体") {
                (200, ocr_chat_response("OK-ZH", "OK-EN", 7))
            } else {
                (400, format!("upstream rejected key {api_key}"))
            }
        })
        .await;
        let mut settings = preview_settings(&format!("{}/v1", server.base), api_key);
        settings.run.mode = OcrMode::Bilingual;
        let plan = plan_from_regions(
            &settings,
            vec![
                preview_region("ok", 1, Some("仅保留花体")),
                preview_region("fail-a", 2, None),
                preview_region("fail-b", 3, None),
            ],
        );
        let jpegs = vec![
            test_jpeg([21, 22, 23]),
            test_jpeg([31, 32, 33]),
            test_jpeg([41, 42, 43]),
        ];
        let cancel = AtomicBool::new(false);
        let out = recognize_preview_sprites(
            &plan,
            sprites_from_plan(&plan, &jpegs),
            std::time::Instant::now(),
            &cancel,
            None,
        )
        .await
        .expect("单组失败不应影响另一组成双语结果");

        assert_eq!(out.region_results.len(), 3);
        assert_eq!(out.text, "OK-ZH");
        assert_eq!(out.secondary_text, "OK-EN");
        assert_eq!(out.region_results[0].id, "ok");
        assert_eq!(out.region_results[0].text, "OK-ZH");
        assert_eq!(out.region_results[0].secondary_text, "OK-EN");
        assert_eq!(out.region_results[0].tokens, 7);
        assert!(out.region_results[0].parse_error.is_none());
        for (index, id, slot) in [(1usize, "fail-a", 2u8), (2, "fail-b", 3)] {
            let result = &out.region_results[index];
            assert_eq!(result.id, id);
            assert_eq!(result.slot, slot);
            assert!(result.text.is_empty());
            assert!(result.secondary_text.is_empty());
            assert_eq!(result.tokens, 0);
            let err = result
                .parse_error
                .as_deref()
                .expect("失败组内每个框都必须写入脱敏 parse_error");
            assert!(err.contains("HTTP 400"), "{err}");
            assert!(err.contains("***"), "{err}");
            assert!(!err.contains(api_key), "{err}");
        }
        assert_eq!(
            out.region_results[1].parse_error, out.region_results[2].parse_error,
            "同组失败应共享同一条脱敏错误"
        );
        assert_eq!(out.total_tokens, 7);
        let top_err = out.parse_error.as_deref().expect("顶层应聚合失败组错误");
        assert!(top_err.contains("框2: "), "{top_err}");
        assert!(top_err.contains("框3: "), "{top_err}");
        assert!(!top_err.contains("框1: "), "{top_err}");
        assert!(!top_err.contains(api_key), "{top_err}");

        let raw_requests = server.requests.lock().unwrap().clone();
        assert_eq!(raw_requests.len(), 2, "两个分组各 1 次请求");
        let failed_body: serde_json::Value = serde_json::from_str(&raw_requests[1]).unwrap();
        assert!(request_user(&failed_body).contains("本批共 2 行"));
    }

    #[tokio::test]
    async fn preview_recognition_returns_cancelled_immediately() {
        let settings = preview_settings("http://127.0.0.1:9/v1", "sk-cancel-test-123456");
        let plan = plan_from_regions(&settings, vec![preview_region("only", 1, None)]);
        let jpeg = test_jpeg([12, 34, 56]);

        // 进入前已取消：直接返回 Cancelled，不创建客户端也不发请求。
        let cancelled = AtomicBool::new(true);
        let err = recognize_preview_sprites(
            &plan,
            sprites_from_plan(&plan, std::slice::from_ref(&jpeg)),
            std::time::Instant::now(),
            &cancelled,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "cancelled");

        // 飞行中取消：通过 notify 立即打断挂起的 HTTP 请求。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let server_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
            let _ = accepted_tx.send(());
            std::future::pending::<()>().await;
        });
        let settings = preview_settings(&format!("http://{addr}/v1"), "sk-cancel-live-123456");
        let plan = plan_from_regions(&settings, vec![preview_region("only", 1, None)]);
        let cancel = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(tokio::sync::Notify::new());
        let plan_task = plan.clone();
        let cancel_task = Arc::clone(&cancel);
        let notify_task = Arc::clone(&notify);
        let task = tokio::spawn(async move {
            recognize_preview_sprites(
                &plan_task,
                sprites_from_plan(&plan_task, &[jpeg]),
                std::time::Instant::now(),
                &cancel_task,
                Some(&notify_task),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), accepted_rx)
            .await
            .expect("试识别请求未到达 Mock 服务")
            .unwrap();
        cancel.store(true, Ordering::SeqCst);
        notify.notify_waiters();
        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("取消后应立即返回")
            .unwrap();
        assert_eq!(result.unwrap_err().code, "cancelled");
        server_task.abort();

        // 首组成功；末组拼图返回媒体错误前已置位取消：取消必须优先于拼图错误。
        let stitch_server =
            start_mock_http(|_index, _body| (200, ocr_chat_response("FIRST-OK", "", 5))).await;
        let stitch_settings = preview_settings(
            &format!("{}/v1", stitch_server.base),
            "sk-cancel-stitch-secret-123456",
        );
        let stitch_plan = plan_from_regions(
            &stitch_settings,
            vec![
                preview_region("first", 1, Some("仅保留花体")),
                preview_region("last", 2, Some("忽略花体")),
            ],
        );
        let invalid_jpeg = b"not-a-jpeg-cancel-precedence".to_vec();
        let marker = invalid_jpeg.clone();
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let entered_hook = Arc::clone(&entered);
        let release_hook = Arc::clone(&release);
        let _hook_guard = install_preview_stitch_hook(Arc::new(move |jpegs| {
            if jpegs.len() == 1 && jpegs[0] == marker {
                entered_hook.wait();
                release_hook.wait();
            }
        }));
        let stitch_sprites = sprites_from_plan(&stitch_plan, &[test_jpeg([9, 8, 7]), invalid_jpeg]);
        let stitch_cancel = Arc::new(AtomicBool::new(false));
        let stitch_plan_task = stitch_plan.clone();
        let stitch_cancel_task = Arc::clone(&stitch_cancel);
        let stitch_task = tokio::spawn(async move {
            recognize_preview_sprites(
                &stitch_plan_task,
                stitch_sprites,
                std::time::Instant::now(),
                &stitch_cancel_task,
                None,
            )
            .await
        });
        let entered_wait = Arc::clone(&entered);
        tokio::task::spawn_blocking(move || entered_wait.wait())
            .await
            .unwrap();
        stitch_cancel.store(true, Ordering::SeqCst);
        let release_wait = Arc::clone(&release);
        tokio::task::spawn_blocking(move || release_wait.wait())
            .await
            .unwrap();
        let stitch_err = tokio::time::timeout(Duration::from_secs(2), stitch_task)
            .await
            .expect("末组拼图返回后取消应立即返回")
            .unwrap()
            .unwrap_err();
        assert_eq!(stitch_err.code, "cancelled");
        assert_eq!(
            stitch_server.requests.lock().unwrap().len(),
            1,
            "首组成功 1 次请求，末组取消优先且不得发 HTTP"
        );
    }

    #[test]
    fn decode_style_sample_base64_handles_prefix_and_limits() {
        let raw = b"hello-style-rule";
        let encoded = b64_encode(raw);
        assert_eq!(
            decode_style_sample_base64(&encoded, "主样本图1").unwrap(),
            raw
        );
        assert_eq!(
            decode_style_sample_base64(&format!("data:image/jpeg;base64,{encoded}"), "主样本图2")
                .unwrap(),
            raw
        );
        assert_eq!(
            decode_style_sample_base64(&format!("data:image/png;BASE64,{encoded}"), "主样本图3")
                .unwrap(),
            raw
        );

        for (input, label) in [
            ("", "空串"),
            ("   ", "纯空白"),
            ("data:image/jpeg;base64,", "空负载"),
            ("data:image/jpeg;base64", "缺逗号"),
            ("data:image/jpeg,abc", "非 base64 Data URL"),
            ("not base64!!!", "非法 Base64"),
        ] {
            let err = decode_style_sample_base64(input, "样本").unwrap_err();
            assert_eq!(err.code, "config", "{label}: {}", err.message);
        }

        // 真实 JPEG Base64：裸负载与合法图片 Data URL 解出相同字节，
        // 非图片/空媒体类型 Data URL 一律在解码前拒绝。
        let jpeg_payload = b64_encode(BUILTIN_SAMPLE_JPEG);
        let bare_jpeg = decode_style_sample_base64(&jpeg_payload, "主样本图1").unwrap();
        assert_eq!(bare_jpeg, BUILTIN_SAMPLE_JPEG);
        for prefix in [
            "data:image/jpeg;base64,",
            "data:image/jpg;base64,",
            "data:image/png;base64,",
            "data:image/webp;base64,",
            "Data:IMAGE/JPEG;BASE64,",
        ] {
            let decoded =
                decode_style_sample_base64(&format!("{prefix}{jpeg_payload}"), "主样本图1")
                    .unwrap();
            assert_eq!(decoded, bare_jpeg, "合法图片前缀 {prefix} 应解出相同字节");
        }
        for (prefix, label) in [
            ("data:text/plain;base64,", "text/plain"),
            ("data:;base64,", "空媒体类型"),
            ("data:image/gif;base64,", "gif"),
            ("data:image/jpeg,", "缺少 ;base64"),
        ] {
            let err =
                decode_style_sample_base64(&format!("{prefix}{jpeg_payload}"), "样本").unwrap_err();
            assert_eq!(err.code, "config", "{label}: {}", err.message);
        }

        let max_encoded_len = ocr_core::MAX_STYLE_SAMPLE_BYTES.div_ceil(3) * 4;
        let too_long = "A".repeat(max_encoded_len + 1);
        let err = decode_style_sample_base64(&too_long, "主样本图1").unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("超过"), "{}", err.message);
        let too_long_data_url = format!("data:image/jpeg;base64,{too_long}");
        let err = decode_style_sample_base64(&too_long_data_url, "主样本图1").unwrap_err();
        assert_eq!(err.code, "config");
        assert!(
            err.message.contains("超过"),
            "超长负载应在解码前被拦截：{}",
            err.message
        );
    }

    #[tokio::test]
    async fn analyze_region_style_rule_validates_inputs_before_network() {
        let settings = preview_settings("http://127.0.0.1:9/v1", "sk-analyze-test-123456");
        let sample = b64_encode(BUILTIN_SAMPLE_JPEG);
        let valid_roi = RoiDto {
            x: 0.1,
            y: 0.1,
            w: 0.8,
            h: 0.2,
        };

        let mut cases: Vec<(AnalyzeRegionStyleRuleRequest, &str)> = Vec::new();
        cases.push((
            analyze_request(ocr_core::types::StyleRuleIntent::KeepMatching),
            "1~3",
        ));
        let mut too_many_samples = analyze_request(ocr_core::types::StyleRuleIntent::KeepMatching);
        too_many_samples.sample_images = vec![sample.clone(); 4];
        cases.push((too_many_samples, "1~3"));
        let mut too_many_contrasts =
            analyze_request(ocr_core::types::StyleRuleIntent::KeepMatching);
        too_many_contrasts.sample_images = vec![sample.clone()];
        too_many_contrasts.contrast_images = vec![sample.clone(); 3];
        cases.push((too_many_contrasts, "对比样本图最多 2"));
        let mut capture_overflow = analyze_request(ocr_core::types::StyleRuleIntent::KeepMatching);
        capture_overflow.sample_images = vec![sample.clone(); 3];
        capture_overflow.capture_current_frame = true;
        cases.push((capture_overflow, "1~3"));

        let capture_base = || {
            let mut req = analyze_request(ocr_core::types::StyleRuleIntent::ExcludeMatching);
            req.sample_images = vec![sample.clone()];
            req.capture_current_frame = true;
            req
        };
        cases.push((capture_base(), "path"));
        let mut empty_path = capture_base();
        empty_path.path = Some(PathBuf::new());
        cases.push((empty_path, "path"));
        let mut missing_ts = capture_base();
        missing_ts.path = Some(PathBuf::from("/videos/ep1.mp4"));
        cases.push((missing_ts, "timestampSec"));
        let mut nan_ts = capture_base();
        nan_ts.path = Some(PathBuf::from("/videos/ep1.mp4"));
        nan_ts.timestamp_sec = Some(f64::NAN);
        cases.push((nan_ts, "timestampSec"));
        let mut neg_ts = capture_base();
        neg_ts.path = Some(PathBuf::from("/videos/ep1.mp4"));
        neg_ts.timestamp_sec = Some(-0.1);
        cases.push((neg_ts, "timestampSec"));
        let mut huge_ts = capture_base();
        huge_ts.path = Some(PathBuf::from("/videos/ep1.mp4"));
        huge_ts.timestamp_sec = Some(1e100);
        huge_ts.roi = Some(valid_roi);
        cases.push((huge_ts, "timestampSec"));
        let mut missing_roi = capture_base();
        missing_roi.path = Some(PathBuf::from("/videos/ep1.mp4"));
        missing_roi.timestamp_sec = Some(1.5);
        cases.push((missing_roi, "roi"));
        let mut bad_roi = capture_base();
        bad_roi.path = Some(PathBuf::from("/videos/ep1.mp4"));
        bad_roi.timestamp_sec = Some(1.5);
        bad_roi.roi = Some(RoiDto {
            x: 0.0,
            y: 0.8,
            w: 0.0,
            h: 0.1,
        });
        cases.push((bad_roi, "ROI"));
        let mut invalid_b64 = capture_base();
        invalid_b64.capture_current_frame = false;
        invalid_b64.sample_images = vec!["not base64!!!".into()];
        cases.push((invalid_b64, "Base64"));

        for (req, needle) in cases {
            let err = execute_analyze_region_style_rule(&settings, req)
                .await
                .unwrap_err();
            assert_eq!(
                err.code, "config",
                "期望 config，实际 {}: {}",
                err.code, err.message
            );
            assert!(
                err.message.contains(needle),
                "期望错误包含 {needle:?}，实际：{}",
                err.message
            );
        }
    }

    #[tokio::test]
    async fn analyze_region_style_rule_rejects_capture_params_without_capture_flag() {
        let server = start_mock_http(|_index, _body| {
            (
                200,
                style_chat_response(serde_json::json!({
                    "usable": true,
                    "visual_traits": "不应触达",
                    "contrast_traits": "",
                    "warning": ""
                })),
            )
        })
        .await;
        let settings = preview_settings(
            &format!("{}/v1", server.base),
            "sk-analyze-non-capture-123456",
        );
        let sample = b64_encode(BUILTIN_SAMPLE_JPEG);
        let valid_roi = RoiDto {
            x: 0.1,
            y: 0.1,
            w: 0.8,
            h: 0.2,
        };
        let base = || {
            let mut req = analyze_request(ocr_core::types::StyleRuleIntent::KeepMatching);
            req.sample_images = vec![sample.clone()];
            req
        };

        // 省略 captureCurrentFrame（默认 false）但带完整采帧参数：必须显式拒绝。
        let mut full_capture_params = base();
        full_capture_params.path = Some(PathBuf::from("/videos/ep1.mp4"));
        full_capture_params.timestamp_sec = Some(1.5);
        full_capture_params.roi = Some(valid_roi.clone());
        let mut only_path = base();
        only_path.path = Some(PathBuf::from("/videos/ep1.mp4"));
        let mut only_timestamp = base();
        only_timestamp.timestamp_sec = Some(1.5);
        let mut only_roi = base();
        only_roi.roi = Some(valid_roi);

        for req in [full_capture_params, only_path, only_timestamp, only_roi] {
            assert!(!req.capture_current_frame);
            let err = execute_analyze_region_style_rule(&settings, req)
                .await
                .unwrap_err();
            assert_eq!(err.code, "config", "{}", err.message);
            assert!(
                err.message.contains("captureCurrentFrame=false"),
                "{}",
                err.message
            );
        }
        assert!(
            server.requests.lock().unwrap().is_empty(),
            "非采帧模式携带采帧参数必须在解码/发包前返回 config，Mock HTTP 请求数应为 0"
        );
    }

    #[tokio::test]
    async fn analyze_region_style_rule_uses_independent_vlm_request_and_maps_result() {
        let server = start_mock_http(|_index, _body| {
            (
                200,
                style_chat_response(serde_json::json!({
                    "usable": true,
                    "visual_traits": "倾斜连笔的手写花体",
                    "contrast_traits": "端正规整的印刷体",
                    "warning": ""
                })),
            )
        })
        .await;
        let settings = preview_settings(&format!("{}/v1", server.base), "sk-analyze-normal-123456");
        let sample = b64_encode(BUILTIN_SAMPLE_JPEG);
        let mut req = analyze_request(ocr_core::types::StyleRuleIntent::KeepMatching);
        req.sample_images = vec![sample.clone(), format!("data:image/jpeg;base64,{sample}")];
        req.contrast_images = vec![sample];

        let result = execute_analyze_region_style_rule(&settings, req)
            .await
            .expect("Mock VLM 样式分析应成功");
        assert!(result.usable);
        assert_eq!(result.visual_traits, "倾斜连笔的手写花体");
        assert_eq!(result.contrast_traits, "端正规整的印刷体");
        assert_eq!(result.warning, "");
        assert!(result.auto_apply);
        assert_eq!(result.model, "mock-vl");
        let style_rule = result.style_rule.clone().expect("应生成最终样式规则");
        assert!(style_rule.contains("仅保留视觉样式明显匹配"));
        assert!(style_rule.contains("倾斜连笔的手写花体"));
        assert_eq!(result.keep_style_rule.as_deref(), Some(style_rule.as_str()));
        let exclude = result
            .exclude_style_rule
            .clone()
            .expect("应生成对称排除规则");
        assert!(exclude.contains("忽略符合以下视觉样式特征"));
        assert!(exclude.contains("倾斜连笔的手写花体"));

        let raw_requests = server.requests.lock().unwrap().clone();
        assert_eq!(raw_requests.len(), 1, "一次样式分析只发一个独立请求");
        let body: serde_json::Value = serde_json::from_str(&raw_requests[0]).unwrap();
        assert_eq!(
            body["messages"][0]["content"].as_str(),
            Some(ocr_core::prompt::STYLE_ANALYZER_SYSTEM_PROMPT)
        );
        assert_ne!(
            body["messages"][0]["content"].as_str(),
            Some(ocr_core::prompt::SYSTEM_PROMPT)
        );
        let user = request_user(&body);
        assert!(user.contains("SAMPLE-1..SAMPLE-2"), "{user}");
        assert!(user.contains("CONTRAST-1..CONTRAST-1"), "{user}");
        assert!(user.contains("仅识别并保留"), "{user}");
        let image_url = request_image_url(&body);
        assert!(image_url.starts_with("data:image/jpeg;base64,"));
        assert!(image_url.len() > "data:image/jpeg;base64,".len());
    }

    #[tokio::test]
    async fn analyze_region_style_rule_returns_warning_without_overwriting_applicability() {
        let server = start_mock_http(|_index, body| {
            if body.contains("排除与主样本视觉样式匹配") {
                (
                    200,
                    style_chat_response(serde_json::json!({
                        "usable": false,
                        "visual_traits": "",
                        "contrast_traits": "",
                        "warning": "样本过小模糊，请重新裁剪"
                    })),
                )
            } else {
                (
                    200,
                    style_chat_response(serde_json::json!({
                        "usable": true,
                        "visual_traits": "连笔花体",
                        "contrast_traits": "",
                        "warning": "样本接近不可区分，建议补充对比图"
                    })),
                )
            }
        })
        .await;
        let settings =
            preview_settings(&format!("{}/v1", server.base), "sk-analyze-warning-123456");
        let sample = b64_encode(BUILTIN_SAMPLE_JPEG);

        let mut unusable = analyze_request(ocr_core::types::StyleRuleIntent::ExcludeMatching);
        unusable.sample_images = vec![sample.clone()];
        let result = execute_analyze_region_style_rule(&settings, unusable)
            .await
            .expect("usable=false 应返回 DTO 而非报错");
        assert!(!result.usable);
        assert_eq!(result.warning, "样本过小模糊，请重新裁剪");
        assert!(result.style_rule.is_none());
        assert!(result.exclude_style_rule.is_none());
        assert!(result.keep_style_rule.is_none());
        assert!(!result.auto_apply);
        assert_eq!(result.model, "mock-vl");

        let mut warned = analyze_request(ocr_core::types::StyleRuleIntent::KeepMatching);
        warned.sample_images = vec![sample];
        let result = execute_analyze_region_style_rule(&settings, warned)
            .await
            .expect("带 warning 的成功响应应返回 DTO");
        assert!(result.usable);
        assert_eq!(result.warning, "样本接近不可区分，建议补充对比图");
        assert!(result.style_rule.is_some());
        assert!(!result.auto_apply, "存在 warning 时不得自动套用规则");
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn analyze_region_style_rule_redacts_api_error() {
        let api_key = "sk-analyze-redact-123456";
        let server_key = api_key.to_string();
        let server = start_mock_http(move |_index, _body| {
            (401, format!("unauthorized for key {server_key}"))
        })
        .await;
        let settings = preview_settings(&format!("{}/v1", server.base), api_key);
        let mut req = analyze_request(ocr_core::types::StyleRuleIntent::ExcludeMatching);
        req.sample_images = vec![b64_encode(BUILTIN_SAMPLE_JPEG)];
        let err = execute_analyze_region_style_rule(&settings, req)
            .await
            .unwrap_err();
        assert_eq!(err.code, "api");
        assert!(err.message.contains("HTTP 401"), "{}", err.message);
        assert!(!err.message.contains(api_key), "{}", err.message);
        assert!(err.message.contains("***"), "{}", err.message);
    }
}
