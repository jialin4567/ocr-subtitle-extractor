//! MCP 鉴权 Token 独立持久化：系统密码学随机源、原子写入与 Unix `0o600` 权限。
//!
//! Token 不进入普通 `Settings` DTO 广播，也不得写入日志或错误消息。

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::dto::{IpcError, IpcResult};

/// Token 持久化文件名（位于应用配置目录下）。
pub const MCP_TOKEN_FILE: &str = "mcp_token";

const TOKEN_MIN_LEN: usize = 32;
const TOKEN_MAX_LEN: usize = 128;

#[cfg(all(
    unix,
    any(target_os = "linux", target_os = "android"),
    any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "m68k",
        target_arch = "powerpc",
        target_arch = "powerpc64",
    )
))]
const O_NOFOLLOW_FLAG: i32 = 0o100000;
#[cfg(all(
    unix,
    any(target_os = "linux", target_os = "android"),
    not(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "m68k",
        target_arch = "powerpc",
        target_arch = "powerpc64",
    ))
))]
const O_NOFOLLOW_FLAG: i32 = 0o400000;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const O_NOFOLLOW_FLAG: i32 = 0x0100;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
#[link(name = "bcrypt")]
extern "system" {
    fn BCryptGenRandom(
        h_algorithm: *mut std::ffi::c_void,
        pb_buffer: *mut u8,
        cb_buffer: u32,
        dw_flags: u32,
    ) -> i32;
}

#[cfg(unix)]
fn os_random_bytes_16() -> Result<[u8; 16], String> {
    let mut file = File::open("/dev/urandom")
        .map_err(|err| format!("打开系统随机源 /dev/urandom 失败：{err}"))?;
    let mut bytes = [0u8; 16];
    file.read_exact(&mut bytes)
        .map_err(|err| format!("读取系统随机源 /dev/urandom 失败：{err}"))?;
    Ok(bytes)
}

#[cfg(windows)]
fn os_random_bytes_16() -> Result<[u8; 16], String> {
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

    let mut bytes = [0u8; 16];
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status == 0 {
        Ok(bytes)
    } else {
        Err(format!(
            "调用 BCryptGenRandom 获取系统随机源失败：status=0x{:08x}",
            status as u32
        ))
    }
}

#[cfg(not(any(unix, windows)))]
fn os_random_bytes_16() -> Result<[u8; 16], String> {
    Err("当前平台缺少可用的系统密码学随机源".to_string())
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// 生成 32 位小写 hex Token（16 字节系统密码学随机数）。
pub fn generate_mcp_token() -> IpcResult<String> {
    let bytes = os_random_bytes_16()
        .map_err(|err| IpcError::new("internal", format!("生成 MCP Token 失败：{err}")))?;
    Ok(encode_hex(&bytes))
}

fn validate_token_format(token: &str) -> IpcResult<()> {
    if !(TOKEN_MIN_LEN..=TOKEN_MAX_LEN).contains(&token.len()) {
        return Err(IpcError::new(
            "config",
            format!("MCP Token 长度应在 {TOKEN_MIN_LEN}~{TOKEN_MAX_LEN} 字节"),
        ));
    }
    if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(IpcError::new("config", "MCP Token 必须为无空白 ASCII 字符"));
    }
    Ok(())
}

fn token_path(config_dir: &Path) -> PathBuf {
    config_dir.join(MCP_TOKEN_FILE)
}

fn open_read_no_follow(path: &Path) -> IpcResult<File> {
    let meta = fs::symlink_metadata(path)
        .map_err(|err| IpcError::new("io", format!("读取 MCP Token 元数据失败：{err}")))?;
    if meta.file_type().is_symlink() {
        return Err(IpcError::new(
            "config",
            format!("MCP Token 文件不允许为符号链接：{}", path.display()),
        ));
    }
    if !meta.is_file() {
        return Err(IpcError::new(
            "config",
            format!("MCP Token 路径不是普通文件：{}", path.display()),
        ));
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(O_NOFOLLOW_FLAG);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .map_err(|err| IpcError::new("io", format!("打开 MCP Token 文件失败：{err}")))?;
    let opened = file
        .metadata()
        .map_err(|err| IpcError::new("io", format!("读取 MCP Token 文件元数据失败：{err}")))?;
    if !opened.is_file() {
        return Err(IpcError::new(
            "config",
            format!("MCP Token 路径不是普通文件：{}", path.display()),
        ));
    }
    Ok(file)
}

fn create_temp_token_file(config_dir: &Path) -> IpcResult<(PathBuf, File)> {
    for attempt in 0..8u32 {
        let random = os_random_bytes_16()
            .map_err(|err| IpcError::new("internal", format!("生成临时文件名失败：{err}")))?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let suffix = encode_hex(&random[..8]);
        let path = config_dir.join(format!(
            ".{MCP_TOKEN_FILE}.{}.{seq}.{suffix}.tmp",
            std::process::id()
        ));

        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempt < 7 => {
                continue;
            }
            Err(err) => {
                return Err(IpcError::new(
                    "io",
                    format!("创建 MCP Token 临时文件失败：{err}"),
                ))
            }
        }
    }
    Err(IpcError::new("io", "创建 MCP Token 临时文件失败"))
}

fn read_existing_token(path: &Path) -> IpcResult<String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|err| IpcError::new("io", format!("读取 MCP Token 元数据失败：{err}")))?;
    if meta.file_type().is_symlink() {
        return Err(IpcError::new(
            "config",
            format!("MCP Token 文件不允许为符号链接：{}", path.display()),
        ));
    }
    if !meta.is_file() {
        return Err(IpcError::new(
            "config",
            format!("MCP Token 路径不是普通文件：{}", path.display()),
        ));
    }

    let mut file = open_read_no_follow(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| IpcError::new("io", format!("收紧 MCP Token 文件权限失败：{err}")))?;
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw)
        .map_err(|err| IpcError::new("io", format!("读取 MCP Token 文件失败：{err}")))?;
    let token = raw.trim();
    if token.is_empty() {
        return Err(IpcError::new("config", "MCP Token 文件为空"));
    }
    validate_token_format(token)?;
    Ok(token.to_string())
}

pub(crate) fn sync_directory(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let handle = File::open(dir)?;
        handle.sync_all()
    }
    // Windows/NTFS 不允许对目录句柄调用 FlushFileBuffers（Rust `File::sync_all()`），
    // 即使使用 `FILE_FLAG_BACKUP_SEMANTICS` 打开目录也会返回 `ERROR_ACCESS_DENIED (os error 5)`。
    // 与 `proof.rs`、`logging.rs` 保持一致，非 Unix 平台目录同步为 no-op。
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

enum NewTokenPublish {
    Published,
    AlreadyExists,
}

fn write_temp_token_file(config_dir: &Path, token: &str) -> IpcResult<(PathBuf, File)> {
    let (tmp, mut file) = create_temp_token_file(config_dir)?;
    let write_result = (|| -> IpcResult<()> {
        file.write_all(token.as_bytes()).map_err(|err| {
            IpcError::new(
                "io",
                format!("写入 MCP Token 临时文件失败（尚未发布）：{err}"),
            )
        })?;
        file.sync_all().map_err(|err| {
            IpcError::new(
                "io",
                format!("同步 MCP Token 临时文件失败（尚未发布）：{err}"),
            )
        })?;
        Ok(())
    })();
    if let Err(err) = write_result {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok((tmp, file))
}

#[cfg(unix)]
fn publish_new_token_with<S>(
    config_dir: &Path,
    token: &str,
    sync_dir: S,
) -> IpcResult<NewTokenPublish>
where
    S: FnOnce(&Path) -> std::io::Result<()>,
{
    validate_token_format(token)?;
    fs::create_dir_all(config_dir).map_err(|err| {
        IpcError::new(
            "io",
            format!("创建 MCP 配置目录失败（{}）：{err}", config_dir.display()),
        )
    })?;

    let path = token_path(config_dir);
    let (tmp, file) = write_temp_token_file(config_dir, token)?;
    drop(file);
    let linked = fs::hard_link(&tmp, &path);
    let _ = fs::remove_file(&tmp);
    match linked {
        Ok(()) => {
            sync_dir(config_dir).map_err(|err| {
                IpcError::new(
                    "io",
                    format!("MCP Token 文件已发布，但目录持久性未确认：{err}"),
                )
            })?;
            Ok(NewTokenPublish::Published)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(NewTokenPublish::AlreadyExists)
        }
        Err(err) => Err(IpcError::new(
            "io",
            format!("发布 MCP Token 文件失败（尚未发布目标文件）：{err}"),
        )),
    }
}

#[cfg(not(unix))]
fn publish_new_token_with<S>(
    config_dir: &Path,
    token: &str,
    sync_dir: S,
) -> IpcResult<NewTokenPublish>
where
    S: FnOnce(&Path) -> std::io::Result<()>,
{
    validate_token_format(token)?;
    fs::create_dir_all(config_dir).map_err(|err| {
        IpcError::new(
            "io",
            format!("创建 MCP 配置目录失败（{}）：{err}", config_dir.display()),
        )
    })?;

    let path = token_path(config_dir);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => Some(meta),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(IpcError::new(
                "io",
                format!("检查 MCP Token 目标失败：{err}"),
            ))
        }
    };
    if let Some(meta) = meta {
        if meta.file_type().is_symlink() {
            return Err(IpcError::new(
                "config",
                format!("MCP Token 文件不允许为符号链接：{}", path.display()),
            ));
        }
        if !meta.is_file() {
            return Err(IpcError::new(
                "config",
                format!("MCP Token 路径不是普通文件：{}", path.display()),
            ));
        }
        return Ok(NewTokenPublish::AlreadyExists);
    }

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Ok(NewTokenPublish::AlreadyExists)
        }
        Err(err) => {
            return Err(IpcError::new(
                "io",
                format!("创建 MCP Token 文件失败（尚未发布）：{err}"),
            ))
        }
    };
    let write_result = (|| -> IpcResult<()> {
        file.write_all(token.as_bytes()).map_err(|err| {
            IpcError::new("io", format!("写入 MCP Token 文件失败（尚未发布）：{err}"))
        })?;
        file.sync_all().map_err(|err| {
            IpcError::new("io", format!("同步 MCP Token 文件失败（尚未发布）：{err}"))
        })?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&path);
        return Err(err);
    }
    sync_dir(config_dir).map_err(|err| {
        IpcError::new(
            "io",
            format!("MCP Token 文件已发布，但目录持久性未确认：{err}"),
        )
    })?;
    Ok(NewTokenPublish::Published)
}

/// 读取已有 Token；不存在时生成随机 Token 并原子发布。
pub fn load_or_create_token(config_dir: &Path) -> IpcResult<String> {
    load_or_create_token_with(config_dir, || {}, sync_directory).inspect_err(|err| {
        tracing::warn!(
            operation = "load_or_create_mcp_token",
            code = %err.code,
            reason = %err.message,
            "MCP Token 加载/创建失败"
        );
    })
}

fn load_or_create_token_with<F, S>(
    config_dir: &Path,
    before_publish: F,
    sync_dir: S,
) -> IpcResult<String>
where
    F: FnOnce(),
    S: FnOnce(&Path) -> std::io::Result<()>,
{
    let path = token_path(config_dir);
    match fs::symlink_metadata(&path) {
        Ok(_) => read_existing_token(&path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            before_publish();
            let token = generate_mcp_token()?;
            match publish_new_token_with(config_dir, &token, sync_dir)? {
                NewTokenPublish::Published => Ok(token),
                NewTokenPublish::AlreadyExists => read_existing_token(&path),
            }
        }
        Err(err) => Err(IpcError::new(
            "io",
            format!("检查 MCP Token 文件失败：{err}"),
        )),
    }
}

/// 显式轮换替换 Token：同目录随机临时文件（`create_new` + `0o600`）→ `sync_all` → `rename` → 目录 fsync。
pub fn write_token_atomic(config_dir: &Path, token: &str) -> IpcResult<()> {
    write_token_atomic_with(config_dir, token, sync_directory).inspect_err(|err| {
        tracing::warn!(
            operation = "write_mcp_token_atomic",
            code = %err.code,
            reason = %err.message,
            "MCP Token 轮换写入失败"
        );
    })
}

fn write_token_atomic_with<S>(config_dir: &Path, token: &str, sync_dir: S) -> IpcResult<()>
where
    S: FnOnce(&Path) -> std::io::Result<()>,
{
    validate_token_format(token)?;
    fs::create_dir_all(config_dir).map_err(|err| {
        IpcError::new(
            "io",
            format!("创建 MCP 配置目录失败（{}）：{err}", config_dir.display()),
        )
    })?;

    let path = token_path(config_dir);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(IpcError::new(
                    "config",
                    format!("MCP Token 文件不允许为符号链接：{}", path.display()),
                ));
            }
            if !meta.is_file() {
                return Err(IpcError::new(
                    "config",
                    format!("MCP Token 路径不是普通文件：{}", path.display()),
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(IpcError::new(
                "io",
                format!("检查 MCP Token 目标失败：{err}"),
            ))
        }
    }

    let (tmp, file) = write_temp_token_file(config_dir, token)?;
    drop(file);

    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(IpcError::new(
            "io",
            format!("替换 MCP Token 文件失败（尚未替换目标）：{err}"),
        ));
    }
    sync_dir(config_dir).map_err(|err| {
        IpcError::new(
            "io",
            format!("MCP Token 文件已替换，但目录持久性未确认：{err}"),
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::McpTokenDto;

    fn temp_config_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-desktop-mcp-token-{tag}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn assert_hex_32_lower(token: &str) {
        assert_eq!(token.len(), 32, "{token}");
        assert!(
            token
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
            "{token}"
        );
    }

    #[test]
    fn generate_mcp_token_is_32_hex_and_unique() {
        let first = generate_mcp_token().unwrap();
        let second = generate_mcp_token().unwrap();
        assert_hex_32_lower(&first);
        assert_hex_32_lower(&second);
        assert_ne!(first, second);
    }

    #[test]
    fn load_or_create_creates_private_token_then_reloads_same() {
        let dir = temp_config_dir("create");
        let token = load_or_create_token(&dir).unwrap();
        assert_hex_32_lower(&token);

        let path = token_path(&dir);
        assert_eq!(fs::read_to_string(&path).unwrap(), token);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "mode={mode:o}");
        }
        assert!(!fs::read_dir(&dir).unwrap().any(|entry| {
            entry
                .map(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
                .unwrap_or(false)
        }));

        let reloaded = load_or_create_token(&dir).unwrap();
        assert_eq!(reloaded, token);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_tightens_existing_file_permissions() {
        let dir = temp_config_dir("tighten");
        let token = generate_mcp_token().unwrap();
        let path = token_path(&dir);
        fs::write(&path, format!("{token}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }

        let loaded = load_or_create_token(&dir).unwrap();
        assert_eq!(loaded, token);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "mode={mode:o}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_token_atomic_overwrites_and_rejects_invalid_token() {
        let dir = temp_config_dir("atomic");
        let first = generate_mcp_token().unwrap();
        let second = generate_mcp_token().unwrap();
        write_token_atomic(&dir, &first).unwrap();
        assert_eq!(load_or_create_token(&dir).unwrap(), first);

        write_token_atomic(&dir, &second).unwrap();
        assert_eq!(load_or_create_token(&dir).unwrap(), second);

        let before = fs::read_to_string(token_path(&dir)).unwrap();
        assert!(write_token_atomic(&dir, "short-token").is_err());
        assert!(write_token_atomic(&dir, &format!("{second} white")).is_err());
        assert_eq!(fs::read_to_string(token_path(&dir)).unwrap(), before);
        assert!(!fs::read_dir(&dir).unwrap().any(|entry| {
            entry
                .map(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
                .unwrap_or(false)
        }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_rejects_invalid_existing_token_content() {
        let dir = temp_config_dir("invalid");
        let path = token_path(&dir);
        fs::write(&path, "").unwrap();
        assert!(load_or_create_token(&dir).is_err());
        fs::write(&path, "too-short").unwrap();
        assert!(load_or_create_token(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn load_and_write_reject_symlink_token_file() {
        use std::os::unix::fs::symlink;

        let dir = temp_config_dir("symlink");
        let outside = dir.join("outside-token");
        let valid = generate_mcp_token().unwrap();
        fs::write(&outside, &valid).unwrap();
        let link = token_path(&dir);
        symlink(&outside, &link).unwrap();

        assert!(load_or_create_token(&dir).is_err());
        let replacement = generate_mcp_token().unwrap();
        assert!(write_token_atomic(&dir, &replacement).is_err());
        // 符号链接指向的外部文件不得被改写。
        assert_eq!(fs::read_to_string(&outside).unwrap(), valid);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn linux_x86_64_nofollow_flag_matches_kernel_constant() {
        assert_eq!(O_NOFOLLOW_FLAG, 0o400000);
    }

    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    #[test]
    fn linux_arm_nofollow_flag_matches_kernel_constant() {
        assert_eq!(O_NOFOLLOW_FLAG, 0o100000);
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_first_create_converges_on_one_token_and_permissions() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let dir = temp_config_dir("concurrent");
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let dir = dir.clone();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    load_or_create_token_with(
                        &dir,
                        || {
                            barrier.wait();
                        },
                        sync_directory,
                    )
                })
            })
            .collect();

        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        let first = results[0].as_ref().unwrap();
        let second = results[1].as_ref().unwrap();
        assert_eq!(first, second);
        assert_hex_32_lower(first);

        let path = token_path(&dir);
        assert_eq!(fs::read_to_string(&path).unwrap(), first.as_str());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "mode={mode:o}");
        }
        assert!(!fs::read_dir(&dir).unwrap().any(|entry| {
            entry
                .map(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
                .unwrap_or(false)
        }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn directory_sync_failure_is_reported_as_unconfirmed_persistence() {
        let dir = temp_config_dir("dirsync-first");
        let simulated_error =
            |_path: &Path| Err(std::io::Error::other("simulated dir fsync failure"));

        let err = load_or_create_token_with(&dir, || {}, simulated_error).unwrap_err();
        assert!(
            err.message.contains("目录持久性未确认"),
            "unexpected message: {}",
            err.message
        );
        let first = fs::read_to_string(token_path(&dir)).unwrap();
        assert_hex_32_lower(&first);

        let replacement = generate_mcp_token().unwrap();
        let err = write_token_atomic_with(&dir, &replacement, simulated_error).unwrap_err();
        assert!(
            err.message.contains("已替换") && err.message.contains("目录持久性未确认"),
            "unexpected message: {}",
            err.message
        );
        assert_eq!(fs::read_to_string(token_path(&dir)).unwrap(), replacement);
        assert!(!fs::read_dir(&dir).unwrap().any(|entry| {
            entry
                .map(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
                .unwrap_or(false)
        }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_directory_succeeds_on_temp_dir() {
        let dir = temp_config_dir("sync-dir");
        sync_directory(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn publish_point_rejects_preexisting_symlink_without_touching_sentinel() {
        use std::os::unix::fs::symlink;

        let dir = temp_config_dir("publish-symlink");
        let sentinel = dir.join("external-sentinel");
        let sentinel_content = generate_mcp_token().unwrap();
        fs::write(&sentinel, &sentinel_content).unwrap();
        symlink(&sentinel, token_path(&dir)).unwrap();

        assert!(load_or_create_token(&dir).is_err());
        let replacement = generate_mcp_token().unwrap();
        assert!(write_token_atomic(&dir, &replacement).is_err());
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), sentinel_content);
        assert!(fs::symlink_metadata(token_path(&dir))
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_dto_debug_redacts_plaintext() {
        let dto = McpTokenDto {
            token: "0123456789abcdef0123456789abcdef".into(),
        };
        let rendered = format!("{dto:?}");
        assert!(
            !rendered.contains("0123456789abcdef0123456789abcdef"),
            "{rendered}"
        );
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
    }
}
