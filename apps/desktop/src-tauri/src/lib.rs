//! Tauri v2 入口：注册插件、全局状态与全部 IPC Command。

pub mod commands;
pub mod config_store;
pub mod dto;
mod media_server;
pub mod proof;
pub mod proof_dict;
pub mod proof_review;
pub mod proof_subtitle;
pub mod runner;
pub mod state;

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
            let state = AppState::new(settings, config_dir, default_tasks_root, exe_dir);
            if let Some(err) = startup_load_err {
                state.push_log(dto::LogPayload {
                    ts: runner::now_ms(),
                    level: "warn".into(),
                    task_id: None,
                    stage: Some("config".into()),
                    text: format!(
                        "启动读取 settings.json 失败，已使用默认设置并保留原文件（{}）：{err}",
                        config_store::settings_path(&state.config_path).display()
                    ),
                });
            }
            std::fs::create_dir_all(state.tasks_root())?;
            app.manage(Arc::new(state));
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
            commands::test_connection,
            commands::list_resumable_tasks,
            commands::list_tasks,
            commands::start_task,
            commands::pause_task,
            commands::resume_task,
            commands::remove_task,
            commands::get_logs,
            commands::clear_logs,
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
                if let Some(state) = app_handle.try_state::<Arc<AppState>>() {
                    if let Some(server) = state.media_server.get() {
                        let drained = tauri::async_runtime::block_on(
                            server.shutdown_and_wait(std::time::Duration::from_secs(3)),
                        );
                        if !drained {
                            tracing::warn!("退出时等待本地媒体服务流回收超时");
                        }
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
}
