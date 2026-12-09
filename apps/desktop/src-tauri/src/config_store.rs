//! 设置持久化：原子写入（tmp → fsync → rename），失败不破坏旧文件。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::dto::{IpcError, IpcResult, Settings};

pub const SETTINGS_FILE: &str = "settings.json";

pub fn settings_path(config_dir: &Path) -> PathBuf {
    config_dir.join(SETTINGS_FILE)
}

/// 读取设置；文件不存在返回默认值，内容损坏返回可读错误（不覆盖用户的坏文件）。
pub fn load_from(config_dir: &Path) -> IpcResult<Settings> {
    let path = settings_path(config_dir);
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Settings::default());
        }
        Err(err) => {
            return Err(IpcError::new(
                "io",
                format!("读取设置失败（{}）：{err}", path.display()),
            ))
        }
    };
    let text = String::from_utf8(raw)
        .map_err(|_| IpcError::new("config", "settings.json 不是合法 UTF-8"))?;
    let settings: Settings = serde_json::from_str(&text)
        .map_err(|e| IpcError::new("config", format!("settings.json 解析失败：{e}")))?;
    settings.validate()?;
    Ok(settings)
}

/// 原子保存：先写同目录 tmp 并 fsync，再 rename 覆盖。
pub fn save_to(config_dir: &Path, settings: &Settings) -> IpcResult<()> {
    settings.validate()?;
    fs::create_dir_all(config_dir).map_err(|e| {
        IpcError::new(
            "io",
            format!("创建配置目录失败（{}）：{e}", config_dir.display()),
        )
    })?;
    let path = settings_path(config_dir);
    let tmp = config_dir.join(format!("{SETTINGS_FILE}.tmp"));
    let data = serde_json::to_vec_pretty(settings)
        .map_err(|e| IpcError::new("config", format!("序列化设置失败：{e}")))?;

    {
        let mut file = fs::File::create(&tmp)
            .map_err(|e| IpcError::new("io", format!("创建临时设置文件失败：{e}")))?;
        file.write_all(&data)
            .map_err(|e| IpcError::new("io", format!("写入设置失败：{e}")))?;
        file.write_all(b"\n")
            .map_err(|e| IpcError::new("io", format!("写入设置失败：{e}")))?;
        file.sync_all()
            .map_err(|e| IpcError::new("io", format!("同步设置失败：{e}")))?;
    }
    fs::rename(&tmp, &path).map_err(|e| IpcError::new("io", format!("替换设置文件失败：{e}")))?;
    // 目录项也落盘，避免掉电后 rename 丢失。
    if let Ok(dir) = fs::File::open(config_dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{ApiSettings, Appearance, ExportSettings, RunSettings};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-desktop-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_returns_defaults() {
        let dir = temp_dir("missing");
        let settings = load_from(&dir).unwrap();
        assert_eq!(settings.run.fps, 2.0);
        assert_eq!(settings.appearance, Appearance::System);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrip_is_atomic_and_preserves_key() {
        let dir = temp_dir("roundtrip");
        let settings = Settings {
            api: ApiSettings {
                base_url: "https://example.com/v1".into(),
                api_key: "sk-secret-123456".into(),
                model: "m".into(),
                ..Default::default()
            },
            run: RunSettings {
                fps: 3.0,
                batch_size: 20,
                ..Default::default()
            },
            export: ExportSettings::default(),
            ..Default::default()
        };
        save_to(&dir, &settings).unwrap();
        let loaded = load_from(&dir).unwrap();
        assert_eq!(loaded.run.fps, 3.0);
        assert_eq!(loaded.api.api_key, "sk-secret-123456");
        // 不得残留 tmp 文件。
        assert!(!dir.join("settings.json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_settings_are_rejected() {
        let dir = temp_dir("invalid");
        let mut settings = Settings::default();
        settings.run.fps = 9.0;
        let err = save_to(&dir, &settings).unwrap_err();
        assert_eq!(err.code, "config");
        // 不得留下半截文件。
        assert!(!dir.join("settings.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_file_reports_config_error() {
        let dir = temp_dir("corrupt");
        fs::write(settings_path(&dir), b"{not json").unwrap();
        let err = load_from(&dir).unwrap_err();
        assert_eq!(err.code, "config");
        let _ = fs::remove_dir_all(&dir);
    }
}
