//! 设置持久化：原子写入（tmp → fsync → rename），失败不破坏旧文件。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::dto::{IpcError, IpcResult, Settings};

pub const SETTINGS_FILE: &str = "settings.json";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_path(config_dir: &Path) -> PathBuf {
    // 唯一临时名：并发保存不会互相覆盖临时文件。
    config_dir.join(format!(
        "{SETTINGS_FILE}.{}.{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

fn create_private(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // 含明文 api_key，仅允许当前用户读写。
        options.mode(0o600);
    }
    options.open(path)
}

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
    parse_settings_bytes(&raw)
}

fn parse_settings_bytes(raw: &[u8]) -> IpcResult<Settings> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| IpcError::new("config", "settings.json 不是合法 UTF-8"))?;
    let mut settings: Settings = serde_json::from_str(text)
        .map_err(|e| IpcError::new("config", format!("settings.json 解析失败：{e}")))?;
    // 活跃 OCR 档命中时同步旧 `api` 字段，保证升级后的运行时与旧前端一致。
    settings.sync_active_ocr_profile();
    settings.clamp_preview_comparison_font_size();
    settings.validate()?;
    Ok(settings)
}

fn backup_broken_path(config_dir: &Path, unix_ts: u64) -> PathBuf {
    let base = config_dir.join(format!("{SETTINGS_FILE}.broken-{unix_ts}"));
    if !base.exists() {
        return base;
    }
    for n in 1..1000 {
        let candidate = config_dir.join(format!("{SETTINGS_FILE}.broken-{unix_ts}-{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    config_dir.join(format!(
        "{SETTINGS_FILE}.broken-{unix_ts}-{}",
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

/// 若磁盘上已有 `settings.json` 且无法反序列化为合法 `Settings`，覆盖前将其重命名为 `.broken-<unix_ts>` 备份。
fn backup_corrupted_if_needed(config_dir: &Path, path: &Path) -> IpcResult<()> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(IpcError::new(
                "io",
                format!("检查现有设置文件失败（{}）：{err}", path.display()),
            ));
        }
    };
    if parse_settings_bytes(&raw).is_ok() {
        return Ok(());
    }
    let unix_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup = backup_broken_path(config_dir, unix_ts);
    fs::rename(path, &backup).map_err(|e| {
        IpcError::new(
            "io",
            format!(
                "备份损坏设置文件失败（{} -> {}）：{e}",
                path.display(),
                backup.display()
            ),
        )
    })?;
    tracing::warn!(
        from = %path.display(),
        to = %backup.display(),
        "检测到损坏的 settings.json，已在覆盖前自动备份"
    );
    Ok(())
}

/// 原子保存：先写同目录 tmp 并 fsync，再 rename 覆盖。
pub fn save_to(config_dir: &Path, settings: &Settings) -> IpcResult<()> {
    // 落盘前也做一次同步，避免直接调用本函数的调用方写入不一致的 api/档位。
    let mut snapshot = settings.clone();
    snapshot.sync_active_ocr_profile();
    snapshot.clamp_preview_comparison_font_size();
    snapshot.validate()?;
    fs::create_dir_all(config_dir).map_err(|e| {
        IpcError::new(
            "io",
            format!("创建配置目录失败（{}）：{e}", config_dir.display()),
        )
    })?;
    let path = settings_path(config_dir);
    let tmp = temp_path(config_dir);
    let data = serde_json::to_vec_pretty(&snapshot)
        .map_err(|e| IpcError::new("config", format!("序列化设置失败：{e}")))?;

    let write_result = (|| -> IpcResult<()> {
        let mut file = create_private(&tmp)
            .map_err(|e| IpcError::new("io", format!("创建临时设置文件失败：{e}")))?;
        file.write_all(&data)
            .map_err(|e| IpcError::new("io", format!("写入设置失败：{e}")))?;
        file.write_all(b"\n")
            .map_err(|e| IpcError::new("io", format!("写入设置失败：{e}")))?;
        file.sync_all()
            .map_err(|e| IpcError::new("io", format!("同步设置失败：{e}")))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = backup_corrupted_if_needed(config_dir, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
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
        assert_eq!(settings.run.mode, ocr_core::types::OcrMode::Auto);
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
        // 不得残留任何 tmp 文件。
        assert!(!fs::read_dir(&dir).unwrap().any(|e| {
            e.map(|e| e.file_name().to_string_lossy().contains(".tmp"))
                .unwrap_or(false)
        }));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(settings_path(&dir))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "含明文密钥的设置文件应仅本人可读写");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_settings_are_rejected() {
        let dir = temp_dir("invalid");
        let mut settings = Settings::default();
        // 放宽后的 FPS 上限：10.0 合法。
        settings.run.fps = 10.0;
        save_to(&dir, &settings).unwrap();
        assert_eq!(load_from(&dir).unwrap().run.fps, 10.0);

        // fps=11.0 必须被拒绝；失败不得覆盖/破坏已保存文件。
        let before = fs::read(settings_path(&dir)).unwrap();
        settings.run.fps = 11.0;
        let err = save_to(&dir, &settings).unwrap_err();
        assert_eq!(err.code, "config");
        assert_eq!(fs::read(settings_path(&dir)).unwrap(), before);
        let _ = fs::remove_dir_all(&dir);

        // 全新目录保存非法配置不得留下半截文件。
        let dir2 = temp_dir("invalid-fresh");
        let err = save_to(&dir2, &settings).unwrap_err();
        assert_eq!(err.code, "config");
        assert!(!dir2.join("settings.json").exists());
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn corrupted_file_reports_config_error() {
        let dir = temp_dir("corrupt");
        fs::write(settings_path(&dir), b"{not json").unwrap();
        let err = load_from(&dir).unwrap_err();
        assert_eq!(err.code, "config");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_settings_file_still_loads_and_uses_legacy_api() {
        let dir = temp_dir("legacy");
        fs::write(
            settings_path(&dir),
            br#"{
                "api": {
                    "base_url": "https://legacy.example.com/v1",
                    "api_key": "sk-legacy-123456",
                    "model": "legacy-model",
                    "concurrency": 4,
                    "timeout_secs": 120,
                    "json_object": true
                }
            }"#,
        )
        .unwrap();
        let settings = load_from(&dir).unwrap();
        assert_eq!(settings.api.model, "legacy-model");
        assert!(settings.profiles.is_empty());
        assert!(settings.active_ocr_profile_id.is_none());
        assert_eq!(settings.currency, "CNY");
        assert!(settings.api.rpm.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_settings_json_missing_phase3_fields_fills_defaults_and_validates() {
        let dir = temp_dir("legacy-phase3");
        fs::write(
            settings_path(&dir),
            br#"{
                "api": {
                    "base_url": "https://legacy.example.com/v1",
                    "api_key": "sk-legacy-123456",
                    "model": "legacy-model",
                    "concurrency": 4,
                    "timeout_secs": 120,
                    "json_object": true
                },
                "run": {
                    "fps": 2.0,
                    "dedup_mode": "iou",
                    "iou_threshold": 0.8,
                    "mad_threshold": 0.02,
                    "stitch_width": 1280,
                    "batch_size": 18,
                    "mode": "auto"
                }
            }"#,
        )
        .unwrap();
        let settings = load_from(&dir).unwrap();
        assert_eq!(settings.run.min_duration_ms, 100);
        assert_eq!(
            settings.run.end_time_mode,
            ocr_core::config::EndTimeMode::NextFrame
        );
        assert_eq!(settings.run.min_gap_ms, 1);
        assert_eq!(settings.run.pixel_diff_thresh, 25);
        assert_eq!(
            settings.run.anchor_expand_x,
            ocr_core::types::DEFAULT_ANCHOR_EXPAND_X as f32
        );
        assert_eq!(
            settings.run.anchor_expand_y,
            ocr_core::types::DEFAULT_ANCHOR_EXPAND_Y as f32
        );
        assert_eq!(settings.run.vad, ocr_core::vad::VadConfig::default());
        assert!(settings.validate().is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_comparison_font_size_is_clamped_on_save_and_load() {
        let dir = temp_dir("preview-font-size");
        let settings = Settings {
            preview_comparison_font_size: 99,
            ..Settings::default()
        };
        save_to(&dir, &settings).unwrap();
        // 保存时钳制到上限 40 后再落盘。
        let loaded = load_from(&dir).unwrap();
        assert_eq!(loaded.preview_comparison_font_size, 40);

        // 手改成越界小值后读取也必须钳制到下限 12。
        let path = settings_path(&dir);
        let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        raw["preview_comparison_font_size"] = serde_json::json!(3);
        fs::write(&path, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();
        let loaded = load_from(&dir).unwrap();
        assert_eq!(loaded.preview_comparison_font_size, 12);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_profile_is_synced_on_save_and_load() {
        let dir = temp_dir("profiles");
        let mut settings = Settings::default();
        settings.api.model = "legacy".into();
        settings.profiles.push(crate::dto::ProviderProfileDto {
            id: "p1".into(),
            name: "供应商 A".into(),
            api: ApiSettings {
                base_url: "https://a.example.com/v1".into(),
                api_key: "sk-a-123456".into(),
                model: "model-a".into(),
                rpm: Some(90),
                ..Default::default()
            },
            input_cost_per_million: Some(3.0),
            output_cost_per_million: Some(12.0),
            currency: "USD".into(),
        });
        settings.active_ocr_profile_id = Some("p1".into());
        settings.active_review_profile_id = Some("p1".into());
        save_to(&dir, &settings).unwrap();

        let loaded = load_from(&dir).unwrap();
        assert_eq!(loaded.api.model, "model-a");
        assert_eq!(loaded.api.rpm, Some(90));
        assert_eq!(loaded.input_cost_per_million, Some(3.0));
        assert_eq!(loaded.output_cost_per_million, Some(12.0));
        assert_eq!(loaded.currency, "USD");
        assert_eq!(loaded.active_review_profile_id.as_deref(), Some("p1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_file_is_backed_up_before_save_to_overwrites() {
        let dir = temp_dir("backup-broken");
        let broken_content =
            br#"{"api":{"base_url":"https://broken.example.com/v1","api_key":"sk-keep-me"},"#;
        fs::write(settings_path(&dir), broken_content).unwrap();

        let mut replacement = Settings::default();
        replacement.api.base_url = "https://new.example.com/v1".into();
        replacement.api.api_key = "sk-new-123456".into();
        replacement.api.model = "new-model".into();
        save_to(&dir, &replacement).unwrap();

        // 原损坏内容必须被完整备份到 settings.json.broken-<unix_ts>。
        let backups: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("settings.json.broken-"))
            })
            .collect();
        assert_eq!(backups.len(), 1, "应恰好生成 1 份损坏备份：{backups:?}");
        let suffix = backups[0]
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("settings.json.broken-")
            .unwrap();
        assert!(
            suffix.parse::<u64>().is_ok(),
            "备份后缀应为 unix_ts：{suffix}"
        );
        assert_eq!(fs::read(&backups[0]).unwrap(), broken_content);

        // 新的合法设置应已原子写入。
        let loaded = load_from(&dir).unwrap();
        assert_eq!(loaded.api.base_url, "https://new.example.com/v1");
        assert_eq!(loaded.api.api_key, "sk-new-123456");

        // 若原文件合法，再次 save_to 不得产生额外 .broken-* 备份。
        save_to(&dir, &loaded).unwrap();
        let backups_after: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("settings.json.broken-"))
            })
            .collect();
        assert_eq!(backups_after.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
