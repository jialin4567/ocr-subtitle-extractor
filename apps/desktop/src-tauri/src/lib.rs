//! Tauri v2 入口：注册插件、全局状态与全部 IPC Command。

pub mod commands;
pub mod config_store;
pub mod dto;
pub mod runner;
pub mod state;

use std::sync::Arc;

use tauri::Manager;

use crate::state::AppState;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(|app| {
            let config_dir = app.path().app_config_dir()?;
            let default_tasks_root = app.path().app_local_data_dir()?.join("tasks");
            let settings = config_store::load_from(&config_dir).unwrap_or_else(|err| {
                eprintln!("读取设置失败，使用默认值：{err}");
                dto::Settings::default()
            });
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|p| p.to_path_buf()))
                .unwrap_or_else(|| config_dir.clone());
            let state = AppState::new(settings, config_dir, default_tasks_root, exe_dir);
            std::fs::create_dir_all(state.tasks_root())?;
            app.manage(Arc::new(state));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::detect_ffmpeg,
            commands::probe_video,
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
            commands::preview_ocr_frame,
        ])
        .run(tauri::generate_context!())
        .expect("启动 Tauri 应用失败");
}
