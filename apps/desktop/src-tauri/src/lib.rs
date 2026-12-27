//! Tauri v2 入口：注册插件、全局状态与全部 IPC Command。

pub mod commands;
pub mod config_store;
pub mod dto;
pub mod event_sink;
pub mod logging;
pub mod mcp;
pub mod mcp_path_policy;
mod media_server;
pub mod proof;
pub mod proof_dict;
pub mod proof_review;
pub mod proof_subtitle;
pub mod runner;
pub mod state;
pub mod task_service;

use std::sync::Arc;

use tauri::Manager;

use crate::state::AppState;

fn format_main_window_title(version: &str) -> String {
    let trimmed = version.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        "OCR 字幕提取".to_string()
    } else {
        format!("OCR 字幕提取 v{trimmed}")
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(|app| {
            let config_dir = app.path().app_config_dir()?;
            let default_tasks_root = app.path().app_local_data_dir()?.join("tasks");
            let mut startup_load_err: Option<dto::IpcError> = None;
            let settings = match config_store::load_from(&config_dir) {
                Ok(s) => s,
                Err(err) => {
                    let path = config_store::settings_path(&config_dir);
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "读取设置失败，回退默认设置（保留磁盘原文件不覆盖）"
                    );
                    eprintln!(
                        "警告：读取设置失败（{}），回退默认设置（保留磁盘原文件不覆盖）：{err}",
                        path.display()
                    );
                    startup_load_err = Some(err);
                    dto::Settings::default()
                }
            };
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|p| p.to_path_buf()))
                .unwrap_or_else(|| config_dir.clone());
            let state = Arc::new(AppState::new(
                settings,
                config_dir,
                default_tasks_root,
                exe_dir,
            ));
            logging::install_panic_hook(state.log_dir(), Arc::clone(&state.secret_registry));
            let callback_state = Arc::clone(&state);
            let on_important: logging::ImportantLogCallback = Arc::new(move |record| {
                // 回调内只拿内存日志锁，严禁反向获取 settings 锁。
                callback_state.push_persisted_log(record);
            });
            if let Err(err) =
                logging::init_global_tracing(Arc::clone(&state.log_pipeline), Some(on_important))
            {
                eprintln!("警告：{err}");
            }
            let startup_mcp = state.settings_snapshot().mcp;
            tracing::info!(
                version = %app.package_info().version,
                log_dir = %state.log_dir().display(),
                mcp_enabled = startup_mcp.enabled,
                mcp_bind_mode = ?startup_mcp.bind_mode,
                mcp_port = startup_mcp.port,
                mcp_access_mode = ?startup_mcp.access_mode,
                "应用启动日志管线已就绪"
            );
            if let Some(err) = startup_load_err {
                let message = format!(
                    "启动读取 settings.json 失败，已使用默认设置并保留原文件（{}）：{err}",
                    config_store::settings_path(&state.config_path).display()
                );
                if let Some(record) = state.log_pipeline.record_app_log("warn", None, &message) {
                    state.push_log(dto::LogPayload {
                        id: record.id,
                        ts: record.ts_ms,
                        level: record.level.to_ascii_lowercase(),
                        task_id: record.task_id,
                        stage: Some("config".into()),
                        text: record.message,
                        source: record.source,
                    });
                }
            }
            std::fs::create_dir_all(state.tasks_root())?;
            let event_sink: Arc<dyn event_sink::EventSink> =
                Arc::new(event_sink::TauriEventSink(app.handle().clone()));
            let mcp_manager = Arc::new(mcp::manager::McpServerManager::new(
                Arc::clone(&state),
                event_sink,
            )?);
            app.manage(state);
            app.manage(Arc::clone(&mcp_manager));
            let start_manager = Arc::clone(&mcp_manager);
            tauri::async_runtime::spawn(async move {
                start_manager.start_initial_if_enabled().await;
            });
            // AI 审阅取消表独立于任务状态，后台批次共享原子取消标记。
            app.manage(Arc::new(proof::ReviewRegistry::default()));
            let title = format_main_window_title(&app.package_info().version.to_string());
            if let Some(window) = app.get_webview_window("main") {
                if let Err(err) = window.set_title(&title) {
                    tracing::warn!(error = %err, "设置主窗口动态标题失败");
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::detect_ffmpeg,
            commands::probe_video,
            commands::prepare_video_playback,
            commands::stop_video_playback,
            commands::extract_preview,
            commands::export_text_subtitle,
            commands::check_aspect_ratios,
            commands::load_settings,
            commands::save_settings,
            commands::get_mcp_status,
            commands::apply_mcp_config,
            commands::get_mcp_token,
            commands::rotate_mcp_token,
            commands::list_network_interfaces,
            commands::test_connection,
            commands::list_resumable_tasks,
            commands::list_tasks,
            commands::start_task,
            commands::pause_task,
            commands::resume_task,
            commands::cancel_task,
            commands::remove_task,
            commands::get_logs,
            commands::clear_logs,
            commands::report_client_log,
            commands::export_logs,
            commands::open_output,
            commands::read_output,
            commands::reveal_in_folder,
            commands::open_task_dir,
            commands::validate_settings,
            commands::get_cache_dir_info,
            commands::open_cache_dir,
            commands::clear_completed_cache,
            commands::auto_detect_roi,
            commands::detect_frame_rois,
            commands::analyze_subtitle_anchors,
            commands::probe_frame_anchors,
            commands::preview_ocr_frame,
            commands::analyze_region_style_rule,
            proof::load_subtitle_file,
            proof::save_subtitle_file,
            proof::list_dictionaries,
            proof::download_dictionary,
            proof::spellcheck_cues,
            proof::add_ignored_word,
            proof::start_ai_review,
            proof::cancel_ai_review,
        ])
        .build(tauri::generate_context!())
        .expect("启动 Tauri 应用失败")
        .run(|app_handle, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                if let Some(manager) = app_handle.try_state::<Arc<mcp::manager::McpServerManager>>()
                {
                    let stopped = tauri::async_runtime::block_on(
                        manager.shutdown_and_wait(std::time::Duration::from_secs(3)),
                    );
                    if !stopped {
                        tracing::warn!("退出时等待 MCP 服务停服超时");
                    }
                }
                if let Some(state) = app_handle.try_state::<Arc<AppState>>() {
                    if let Some(server) = state.media_server.get() {
                        let drained = tauri::async_runtime::block_on(
                            server.shutdown_and_wait(std::time::Duration::from_secs(3)),
                        );
                        if !drained {
                            tracing::warn!("退出时等待本地媒体服务流回收超时");
                        }
                    }
                    let flushed = state
                        .log_pipeline
                        .flush_and_shutdown(std::time::Duration::from_secs(2));
                    if !flushed {
                        eprintln!("退出时刷新持久化日志超时");
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::format_main_window_title;

    #[test]
    fn test_format_main_window_title_version() {
        assert_eq!(format_main_window_title("1.0.13"), "OCR 字幕提取 v1.0.13");
    }

    #[test]
    fn test_format_main_window_title_strips_leading_v() {
        assert_eq!(
            format_main_window_title(" v1.0.13 "),
            "OCR 字幕提取 v1.0.13"
        );
        assert_eq!(format_main_window_title("V1.0.13"), "OCR 字幕提取 v1.0.13");
    }

    #[test]
    fn test_format_main_window_title_empty_fallback() {
        assert_eq!(format_main_window_title(""), "OCR 字幕提取");
        assert_eq!(format_main_window_title("  v "), "OCR 字幕提取");
    }

    #[test]
    fn capabilities_allow_clipboard_write_text() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("capabilities")
            .join("default.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("读取 {} 失败：{err}", path.display()));
        let json: serde_json::Value =
            serde_json::from_str(&raw).expect("capabilities/default.json 必须是合法 JSON");
        let permissions = json
            .get("permissions")
            .and_then(serde_json::Value::as_array)
            .expect("capabilities/default.json 缺少 permissions 数组");
        assert!(
            permissions
                .iter()
                .filter_map(serde_json::Value::as_str)
                .any(|permission| permission == "clipboard-manager:allow-write-text"),
            "capabilities/default.json 缺少 clipboard-manager:allow-write-text"
        );
    }
}
