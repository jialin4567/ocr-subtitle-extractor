//! MCP 统一路径安全策略与字幕写入 SHA-256 乐观锁。
//!
//! 本模块无 Tauri 耦合，所有 MCP 工具共享同一套三层防护：
//! 1. 任务内部产物严格沙箱在 `tasks_root/<task_dir>` 内；
//! 2. 外部媒体 / 字幕读取白名单扩展名 + 公共黑名单与符号链接逃逸拦截；
//! 3. 字幕写入白名单扩展名 + 父目录规范化校验 + 原子写盘 + 乐观锁。

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde::Deserialize;
use sha2::{Digest, Sha256};

#[cfg(test)]
std::thread_local! {
    static READ_BEFORE_OPEN_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static WRITE_BEFORE_COMMIT_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_read_before_open_hook() {
    let hook = READ_BEFORE_OPEN_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
fn run_write_before_commit_hook() {
    let hook = WRITE_BEFORE_COMMIT_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "m2ts", "flv", "wmv",
];
const SUBTITLE_READ_EXTENSIONS: &[&str] = &["srt", "ass", "ssa", "vtt"];
const SUBTITLE_WRITE_EXTENSIONS: &[&str] = &["srt", "ass", "vtt"];
const FRAME_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png"];

const SENSITIVE_HIDDEN_DIRS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".git-credentials",
];
const UNIX_SENSITIVE_DIRS: &[&str] = &["/etc", "/proc", "/sys", "/dev", "/boot"];
const WINDOWS_SYSTEM_ROOT_FALLBACK: &str = r"C:\Windows";
const WINDOWS_PROGRAM_DATA_FALLBACK: &str = r"C:\ProgramData";

const TASK_RUN_SETTINGS_FILE: &str = "task_run_settings.json";
const OUTPUT_SRT_FILE: &str = "output.srt";

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
const O_NOFOLLOW_FLAG: i32 = 0o400000;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const O_NOFOLLOW_FLAG: i32 = 0x0100;

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
const ELOOP_CODE: i32 = 40;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const ELOOP_CODE: i32 = 62;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 进程内按规范化目标路径分片的目标级互斥锁表。
///
/// 同一目标文件的校验、摘要比对、临时文件写入与提交替换在此锁下串行化；
/// 该保证仅限本进程内的本模块写入者，不宣称能消除跨进程外部写入者的竞态。
static TARGET_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

/// 路径安全策略错误分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathPolicyError {
    /// 路径语法非法（空、相对、含 `..`、非法帧文件名等）。
    InvalidPath(String),
    /// 命中黑名单、越界目录、符号链接逃逸或保留设备名。
    ForbiddenPath(String),
    /// 扩展名不在白名单内或缺少扩展名。
    UnsupportedExtension(String),
    /// 目标不存在。
    NotFound(PathBuf),
    /// 目标已存在且不允许覆盖。
    AlreadyExists(PathBuf),
    /// 覆写已有文件时缺少 `expected_revision`。
    RevisionRequired(PathBuf),
    /// 乐观锁冲突：真实摘要不匹配，或目标不存在却传入 `expected_revision`。
    RevisionConflict(String),
    /// 其余 IO 错误。
    Io(String),
}

impl fmt::Display for PathPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(msg) => write!(f, "非法路径：{msg}"),
            Self::ForbiddenPath(msg) => write!(f, "路径被安全策略禁止：{msg}"),
            Self::UnsupportedExtension(msg) => write!(f, "不支持的扩展名：{msg}"),
            Self::NotFound(path) => write!(f, "路径不存在：{}", path.display()),
            Self::AlreadyExists(path) => write!(f, "目标已存在且不允许覆盖：{}", path.display()),
            Self::RevisionRequired(path) => {
                write!(
                    f,
                    "覆写已有文件必须提供 expected_revision：{}",
                    path.display()
                )
            }
            Self::RevisionConflict(msg) => write!(f, "字幕版本冲突：{msg}"),
            Self::Io(msg) => write!(f, "文件系统错误：{msg}"),
        }
    }
}

impl std::error::Error for PathPolicyError {}

/// 任务内部产物类型。非 `Frame` 变体的文件名与 `ocr-core` 产物约定一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskArtifactKind {
    Manifest,
    RunSettings,
    Results,
    PreOcrDecisions,
    DedupDecisions,
    VadSegments,
    OutputSrt,
    /// 帧编号（绑定到对应区域 `manifest.json` 中 `frames[].id`）。
    Frame(u32),
}

#[derive(Debug, Deserialize)]
struct ManifestFrameIndex {
    #[serde(default)]
    frames: Vec<ManifestFrameEntry>,
}

#[derive(Debug, Deserialize)]
struct ManifestFrameEntry {
    id: u32,
    #[serde(alias = "path")]
    image: String,
}

impl TaskArtifactKind {
    fn fixed_file_name(&self) -> Option<&'static str> {
        match self {
            Self::Manifest => Some("manifest.json"),
            Self::RunSettings => Some(TASK_RUN_SETTINGS_FILE),
            Self::Results => Some("results.jsonl"),
            Self::PreOcrDecisions => Some("pre_ocr_decisions.jsonl"),
            Self::DedupDecisions => Some("dedup_decisions.jsonl"),
            Self::VadSegments => Some("vad_segments.json"),
            Self::OutputSrt => Some(OUTPUT_SRT_FILE),
            Self::Frame(_) => None,
        }
    }

    fn is_task_root_artifact(&self) -> bool {
        matches!(self, Self::RunSettings | Self::OutputSrt)
    }
}

/// MCP 路径安全策略。
#[derive(Debug, Clone)]
pub struct McpPathPolicy {
    pub tasks_root: PathBuf,
    pub config_dir: PathBuf,
    pub log_dir: PathBuf,
    /// 非空时，外部读取目标规范化路径必须位于其中至少一个根目录内。
    pub allowed_read_roots: Vec<PathBuf>,
    /// 非空时，外部写入目标（或最深已存在父目录）必须位于其中至少一个根目录内。
    pub allowed_write_roots: Vec<PathBuf>,
}

impl McpPathPolicy {
    pub fn new(tasks_root: PathBuf, config_dir: PathBuf, log_dir: PathBuf) -> Self {
        Self {
            tasks_root,
            config_dir,
            log_dir,
            allowed_read_roots: Vec::new(),
            allowed_write_roots: Vec::new(),
        }
    }

    // ------------------------------------------------------------------
    // 任务内部产物沙箱
    // ------------------------------------------------------------------

    /// 解析单级任务目录名，规范化后严格校验位于 `tasks_root` 内部。
    pub fn resolve_task_dir(&self, task_dir_name: &str) -> Result<PathBuf, PathPolicyError> {
        validate_task_dir_name(task_dir_name)?;
        let root = normalize_root(&self.tasks_root);
        let candidate = root.join(task_dir_name);
        match fs::symlink_metadata(&candidate) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(PathPolicyError::ForbiddenPath(format!(
                        "任务目录不允许为符号链接：{}",
                        candidate.display()
                    )));
                }
                if !meta.file_type().is_dir() {
                    return Err(PathPolicyError::InvalidPath(format!(
                        "任务路径不是目录：{}",
                        candidate.display()
                    )));
                }
                let canonical =
                    canonicalize_existing(&candidate).map_err(|err| map_io(&candidate, err))?;
                if !policy_path_is_within(&canonical, &root)
                    || paths_equal_policy(&canonical, &root)
                {
                    return Err(PathPolicyError::ForbiddenPath(format!(
                        "任务目录逃逸出 tasks_root：{}",
                        candidate.display()
                    )));
                }
                Ok(canonical)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let canonical = canonicalize_with_nonexistent_tail(&candidate)
                    .map_err(|err| map_io(&candidate, err))?;
                if !policy_path_is_within(&canonical, &root)
                    || paths_equal_policy(&canonical, &root)
                {
                    return Err(PathPolicyError::ForbiddenPath(format!(
                        "任务目录逃逸出 tasks_root：{}",
                        candidate.display()
                    )));
                }
                Ok(canonical)
            }
            Err(err) => Err(map_io(&candidate, err)),
        }
    }

    /// 校验可信任务记录提供的目录：必须是 `tasks_root` 下真实、非符号链接的直接子目录。
    pub fn verify_owned_task_dir(
        &self,
        registered_task_dir: &Path,
    ) -> Result<PathBuf, PathPolicyError> {
        validate_common_candidate(registered_task_dir)?;
        let root = normalize_root(&self.tasks_root);
        let lexical_parent = registered_task_dir.parent().ok_or_else(|| {
            PathPolicyError::InvalidPath(format!(
                "任务目录缺少父目录：{}",
                registered_task_dir.display()
            ))
        })?;
        if !paths_equal_policy(lexical_parent, &root) {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "任务目录不是 tasks_root 的直接子目录：{}",
                registered_task_dir.display()
            )));
        }
        let link_meta = fs::symlink_metadata(registered_task_dir)
            .map_err(|err| map_io(registered_task_dir, err))?;
        if link_meta.file_type().is_symlink() {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "任务目录不允许为符号链接：{}",
                registered_task_dir.display()
            )));
        }
        if !link_meta.file_type().is_dir() {
            return Err(PathPolicyError::InvalidPath(format!(
                "任务路径不是目录：{}",
                registered_task_dir.display()
            )));
        }
        let canonical = canonicalize_existing(registered_task_dir)
            .map_err(|err| map_io(registered_task_dir, err))?;
        let canonical_parent = canonical.parent().ok_or_else(|| {
            PathPolicyError::ForbiddenPath(format!(
                "任务目录缺少父目录：{}",
                registered_task_dir.display()
            ))
        })?;
        if !paths_equal_policy(canonical_parent, &root)
            || !policy_path_is_within(&canonical, &root)
            || paths_equal_policy(&canonical, &root)
        {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "任务目录不在 tasks_root 下：{}",
                registered_task_dir.display()
            )));
        }
        Ok(canonical)
    }

    /// 解析任务内固定产物或关键帧路径，并阻止符号链接逃逸。
    pub fn resolve_task_artifact(
        &self,
        task_dir: &Path,
        region_index: usize,
        kind: &TaskArtifactKind,
    ) -> Result<PathBuf, PathPolicyError> {
        let task_root = self.verify_owned_task_dir(task_dir)?;
        let base = if kind.is_task_root_artifact() {
            task_root.clone()
        } else {
            region_dir_for(&task_root, region_index)?
        };
        let target = match kind {
            TaskArtifactKind::Frame(frame_id) => {
                self.resolve_manifest_frame_target(&task_root, &base, *frame_id)?
            }
            other => {
                let name = other
                    .fixed_file_name()
                    .expect("非 Frame 产物必须具有固定文件名");
                base.join(name)
            }
        };
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() {
                return Err(PathPolicyError::ForbiddenPath(format!(
                    "任务产物不允许为符号链接：{}",
                    target.display()
                )));
            }
        }
        let canonical =
            canonicalize_with_nonexistent_tail(&target).map_err(|err| map_io(&target, err))?;
        if !policy_path_is_within(&canonical, &task_root)
            || paths_equal_policy(&canonical, &task_root)
        {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "任务产物逃逸出任务目录：{}",
                target.display()
            )));
        }
        Ok(canonical)
    }

    fn resolve_manifest_frame_target(
        &self,
        task_root: &Path,
        region_base: &Path,
        frame_id: u32,
    ) -> Result<PathBuf, PathPolicyError> {
        if let Ok(meta) = fs::symlink_metadata(region_base) {
            if meta.file_type().is_symlink() {
                return Err(PathPolicyError::ForbiddenPath(format!(
                    "任务区域目录不允许为符号链接：{}",
                    region_base.display()
                )));
            }
        }
        let manifest_path = region_base.join("manifest.json");
        if let Ok(meta) = fs::symlink_metadata(&manifest_path) {
            if meta.file_type().is_symlink() {
                return Err(PathPolicyError::ForbiddenPath(format!(
                    "任务产物不允许为符号链接：{}",
                    manifest_path.display()
                )));
            }
        }
        let canonical_manifest =
            canonicalize_existing(&manifest_path).map_err(|err| map_io(&manifest_path, err))?;
        if !policy_path_is_within(&canonical_manifest, task_root)
            || paths_equal_policy(&canonical_manifest, task_root)
        {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "任务产物逃逸出任务目录：{}",
                manifest_path.display()
            )));
        }
        let mut manifest_file = open_bound_read_file(&canonical_manifest, None)?;
        let mut manifest_text = String::new();
        manifest_file
            .read_to_string(&mut manifest_text)
            .map_err(|err| map_io(&canonical_manifest, err))?;
        let manifest: ManifestFrameIndex = serde_json::from_str(&manifest_text).map_err(|err| {
            PathPolicyError::InvalidPath(format!(
                "解析 manifest.json 失败（{}）：{err}",
                canonical_manifest.display()
            ))
        })?;
        let entry = manifest
            .frames
            .into_iter()
            .find(|item| item.id == frame_id)
            .ok_or_else(|| {
                PathPolicyError::NotFound(
                    region_base.join("frames").join(format!("frame-{frame_id}")),
                )
            })?;
        let rel_frame = validate_manifest_frame_rel_path(&entry.image)?;

        let frames_dir = region_base.join("frames");
        let frames_meta =
            fs::symlink_metadata(&frames_dir).map_err(|err| map_io(&frames_dir, err))?;
        if frames_meta.file_type().is_symlink() || !frames_meta.is_dir() {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "frames 目录不允许为符号链接：{}",
                frames_dir.display()
            )));
        }
        let canonical_frames =
            canonicalize_existing(&frames_dir).map_err(|err| map_io(&frames_dir, err))?;
        let target = region_base.join(&rel_frame);
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() {
                return Err(PathPolicyError::ForbiddenPath(format!(
                    "任务产物不允许为符号链接：{}",
                    target.display()
                )));
            }
        }
        let canonical_target =
            canonicalize_with_nonexistent_tail(&target).map_err(|err| map_io(&target, err))?;
        if !policy_path_is_within(&canonical_target, &canonical_frames)
            || paths_equal_policy(&canonical_target, &canonical_frames)
        {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "帧路径逃逸出 frames 目录：{}",
                target.display()
            )));
        }
        Ok(canonical_target)
    }

    /// 解析并打开任务产物，将校验结果与实际打开的文件句柄及父目录身份绑定。
    pub fn open_task_artifact_file(
        &self,
        task_dir: &Path,
        region_index: usize,
        kind: &TaskArtifactKind,
    ) -> Result<(PathBuf, File), PathPolicyError> {
        let canonical = self.resolve_task_artifact(task_dir, region_index, kind)?;
        let file = open_bound_read_file(&canonical, None)?;
        Ok((canonical, file))
    }

    // ------------------------------------------------------------------
    // 外部媒体与字幕读取
    // ------------------------------------------------------------------

    pub fn validate_external_read_media(&self, path: &Path) -> Result<PathBuf, PathPolicyError> {
        self.validate_external_read(path, MEDIA_EXTENSIONS)
    }

    pub fn validate_external_read_subtitle(&self, path: &Path) -> Result<PathBuf, PathPolicyError> {
        self.validate_external_read(path, SUBTITLE_READ_EXTENSIONS)
    }

    /// 校验外部媒体路径并返回与之绑定的已打开文件句柄。
    pub fn open_external_read_media(
        &self,
        path: &Path,
    ) -> Result<(PathBuf, File), PathPolicyError> {
        self.open_external_read(path, MEDIA_EXTENSIONS)
    }

    /// 校验外部字幕路径并返回与之绑定的已打开文件句柄。
    pub fn open_external_read_subtitle(
        &self,
        path: &Path,
    ) -> Result<(PathBuf, File), PathPolicyError> {
        self.open_external_read(path, SUBTITLE_READ_EXTENSIONS)
    }

    fn open_external_read(
        &self,
        path: &Path,
        allowed_extensions: &[&str],
    ) -> Result<(PathBuf, File), PathPolicyError> {
        let canonical = self.validate_external_read(path, allowed_extensions)?;
        let parent_dir = bind_parent_dir_if_existing(&canonical)?;
        let file = open_bound_read_file(&canonical, parent_dir.as_ref())?;
        Ok((canonical, file))
    }

    fn validate_external_read(
        &self,
        path: &Path,
        allowed_extensions: &[&str],
    ) -> Result<PathBuf, PathPolicyError> {
        validate_common_candidate(path)?;
        validate_extension(path, allowed_extensions)?;
        // 先校验词法路径，保证 /etc/foo.srt 等即使不存在也直接命中黑名单。
        self.check_forbidden(&lexical_absolute(path))?;

        let canonical = canonicalize_existing(path).map_err(|err| map_io(path, err))?;
        self.check_forbidden(&canonical)?;
        if !self.allowed_read_roots.is_empty() {
            let roots = normalize_roots(&self.allowed_read_roots);
            if !roots
                .iter()
                .any(|root| policy_path_is_within(&canonical, root))
            {
                return Err(PathPolicyError::ForbiddenPath(format!(
                    "路径不在 allowed_read_roots 内：{}",
                    path.display()
                )));
            }
        }

        let link_meta = fs::symlink_metadata(path).map_err(|err| map_io(path, err))?;
        if link_meta.file_type().is_symlink() {
            return Err(PathPolicyError::InvalidPath(format!(
                "读取路径不允许为符号链接：{}",
                path.display()
            )));
        }
        if !link_meta.is_file() {
            return Err(PathPolicyError::InvalidPath(format!(
                "读取路径必须是普通文件：{}",
                path.display()
            )));
        }
        Ok(canonical)
    }

    // ------------------------------------------------------------------
    // 外部字幕写入与乐观锁
    // ------------------------------------------------------------------

    /// 校验外部字幕写入路径；仅允许 `.srt` / `.ass` / `.vtt`。
    pub fn validate_external_write_subtitle(
        &self,
        path: &Path,
        allow_overwrite: bool,
    ) -> Result<PathBuf, PathPolicyError> {
        validate_common_candidate(path)?;
        validate_extension(path, SUBTITLE_WRITE_EXTENSIONS)?;
        let lexical = lexical_absolute(path);
        self.check_forbidden(&lexical)?;

        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(PathPolicyError::ForbiddenPath(format!(
                        "写入目标不允许为符号链接：{}",
                        path.display()
                    )));
                }
                if !meta.is_file() {
                    return Err(PathPolicyError::ForbiddenPath(format!(
                        "写入目标必须是普通文件：{}",
                        path.display()
                    )));
                }
                let canonical = canonicalize_existing(path).map_err(|err| map_io(path, err))?;
                self.check_forbidden(&canonical)?;
                self.check_write_roots(&canonical, path)?;
                if !allow_overwrite {
                    return Err(PathPolicyError::AlreadyExists(path.to_path_buf()));
                }
                Ok(canonical)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let parent = path.parent().ok_or_else(|| {
                    PathPolicyError::InvalidPath(format!("缺少父目录：{}", path.display()))
                })?;
                let existing =
                    deepest_existing_ancestor(parent).map_err(|err| map_io(parent, err))?;
                let existing_meta =
                    fs::metadata(&existing).map_err(|err| map_io(&existing, err))?;
                if !existing_meta.is_dir() {
                    return Err(PathPolicyError::InvalidPath(format!(
                        "父路径不是目录：{}",
                        existing.display()
                    )));
                }
                let canonical_existing =
                    canonicalize_existing(&existing).map_err(|err| map_io(&existing, err))?;
                self.check_forbidden(&canonical_existing)?;
                self.check_write_roots(&canonical_existing, path)?;
                let tail = lexical.strip_prefix(&existing).map_err(|_| {
                    PathPolicyError::InvalidPath(format!(
                        "无法解析写入目标相对于父路径的尾部：{}",
                        path.display()
                    ))
                })?;
                let canonical_target = canonical_existing.join(tail);
                self.check_forbidden(&canonical_target)?;
                Ok(canonical_target)
            }
            Err(err) => Err(map_io(path, err)),
        }
    }

    fn check_write_roots(
        &self,
        canonical_existing: &Path,
        lexical_target: &Path,
    ) -> Result<(), PathPolicyError> {
        if self.allowed_write_roots.is_empty() {
            return Ok(());
        }
        let roots = normalize_roots(&self.allowed_write_roots);
        if roots
            .iter()
            .any(|root| policy_path_is_within(canonical_existing, root))
        {
            return Ok(());
        }
        Err(PathPolicyError::ForbiddenPath(format!(
            "路径不在 allowed_write_roots 内：{}",
            lexical_target.display()
        )))
    }

    /// 原子写入字幕并执行 SHA-256 乐观锁校验，返回新内容摘要（小写 64 位 hex）。
    ///
    /// 存在性检查、摘要比对、临时文件写入与提交替换在同一目标锁内完成，
    /// 因此本进程内同一目标的并发保存请求会串行化；跨进程外部写入者不在锁保护范围内。
    pub fn atomic_write_subtitle_with_revision(
        &self,
        path: &Path,
        content: &str,
        expected_revision: Option<&str>,
    ) -> Result<String, PathPolicyError> {
        let initial_target = self.validate_external_write_subtitle(path, true)?;
        let lock_key = PathBuf::from(normalize_policy_path(&initial_target));
        let target_lock = target_lock_for(&lock_key);
        let _guard = target_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // 持锁后重新校验，确保等待期间目标或父目录未被替换。
        let target = self.validate_external_write_subtitle(path, true)?;
        if normalize_policy_path(&target) != normalize_policy_path(&initial_target) {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "写入目标在校验后发生变化：{}",
                path.display()
            )));
        }

        let pre_parent_dir = bind_parent_dir_if_existing(&target)?;
        let existing = match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(PathPolicyError::ForbiddenPath(format!(
                        "写入目标不允许为符号链接：{}",
                        target.display()
                    )));
                }
                if !meta.is_file() {
                    return Err(PathPolicyError::ForbiddenPath(format!(
                        "写入目标必须是普通文件：{}",
                        target.display()
                    )));
                }
                Some(meta)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(map_io(&target, err)),
        };
        match (existing.is_some(), expected_revision) {
            (true, None) => return Err(PathPolicyError::RevisionRequired(target)),
            (true, Some(expected)) => {
                let actual = compute_file_revision_with_parent(&target, pre_parent_dir.as_ref())?;
                if !actual.eq_ignore_ascii_case(expected) {
                    return Err(PathPolicyError::RevisionConflict(format!(
                        "目标 {} 当前版本为 {actual}，与传入版本 {expected} 不一致",
                        target.display()
                    )));
                }
            }
            (false, Some(expected)) => {
                return Err(PathPolicyError::RevisionConflict(format!(
                    "目标 {} 不存在，但传入了 expected_revision={expected}",
                    target.display()
                )));
            }
            (false, None) => {}
        }

        let parent_dir = self.prepare_write_parent(&target, pre_parent_dir)?;
        let bytes = content.as_bytes();
        let non_overwrite = expected_revision.is_none();
        atomic_write_bytes(&target, bytes, non_overwrite, &parent_dir)?;
        Ok(compute_bytes_revision(bytes))
    }

    fn prepare_write_parent(
        &self,
        canonical_target: &Path,
        expected_parent_dir: Option<File>,
    ) -> Result<Option<File>, PathPolicyError> {
        let parent = canonical_target.parent().ok_or_else(|| {
            PathPolicyError::InvalidPath(format!("缺少父目录：{}", canonical_target.display()))
        })?;
        if parent.as_os_str().is_empty() {
            return Err(PathPolicyError::InvalidPath(format!(
                "缺少父目录：{}",
                canonical_target.display()
            )));
        }
        fs::create_dir_all(parent).map_err(|err| map_io(parent, err))?;
        let meta = fs::symlink_metadata(parent).map_err(|err| map_io(parent, err))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "写入父路径必须是真实目录：{}",
                parent.display()
            )));
        }
        let canonical_parent = canonicalize_existing(parent).map_err(|err| map_io(parent, err))?;
        self.check_forbidden(&canonical_parent)?;
        self.check_write_roots(&canonical_parent, canonical_target)?;
        if !paths_equal_policy(&canonical_parent, parent) {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "写入父目录校验后发生变化：{}",
                parent.display()
            )));
        }

        #[cfg(unix)]
        {
            if let Some(dir) = expected_parent_dir {
                let bound = Some(dir);
                verify_parent_dir_identity(parent, parent, bound.as_ref())?;
                Ok(bound)
            } else {
                let dir = open_dir_no_follow(parent)?;
                Ok(Some(dir))
            }
        }
        #[cfg(not(unix))]
        {
            let _ = expected_parent_dir;
            Ok(None)
        }
    }

    // ------------------------------------------------------------------
    // 公共黑名单
    // ------------------------------------------------------------------

    fn check_forbidden(&self, path: &Path) -> Result<(), PathPolicyError> {
        let windows_dirs = windows_sensitive_dirs();
        self.check_forbidden_with_system_dirs(path, &windows_dirs)
    }

    fn check_forbidden_with_system_dirs(
        &self,
        path: &Path,
        windows_dirs: &[String],
    ) -> Result<(), PathPolicyError> {
        let slash_text = path.to_string_lossy().replace('\\', "/");
        let normalized_raw = strip_windows_local_verbatim_prefix(&slash_text);
        if let Some(component) = normalized_raw.split('/').find_map(|segment| {
            let lower = segment.to_ascii_lowercase();
            SENSITIVE_HIDDEN_DIRS
                .iter()
                .find(|dir| lower == **dir)
                .map(|dir| (*dir).to_string())
        }) {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "路径包含敏感目录 {component}：{}",
                path.display()
            )));
        }

        for root in windows_dirs {
            if policy_path_is_within(path, Path::new(root)) {
                return Err(PathPolicyError::ForbiddenPath(format!(
                    "路径位于系统敏感目录 {root}：{}",
                    path.display()
                )));
            }
        }
        for root in UNIX_SENSITIVE_DIRS {
            if policy_path_is_within(path, Path::new(root)) {
                return Err(PathPolicyError::ForbiddenPath(format!(
                    "路径位于系统敏感目录 {root}：{}",
                    path.display()
                )));
            }
        }
        for forbidden_dir in [&self.config_dir, &self.log_dir] {
            let absolute = normalize_root(forbidden_dir);
            if policy_path_is_within(path, &absolute) {
                return Err(PathPolicyError::ForbiddenPath(format!(
                    "路径位于受保护目录 {}：{}",
                    absolute.display(),
                    path.display()
                )));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 修订摘要（SHA-256）
// ---------------------------------------------------------------------------

/// 计算字节内容的 SHA-256 小写十六进制摘要。
pub fn compute_bytes_revision(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// 计算普通文件当前内容的 SHA-256 摘要。
pub fn compute_file_revision(path: &Path) -> Result<String, PathPolicyError> {
    compute_file_revision_bound(path)
}

fn compute_file_revision_bound(path: &Path) -> Result<String, PathPolicyError> {
    let parent_dir = bind_parent_dir_if_existing(path)?;
    compute_file_revision_with_parent(path, parent_dir.as_ref())
}

fn compute_file_revision_with_parent(
    path: &Path,
    parent_dir: Option<&File>,
) -> Result<String, PathPolicyError> {
    let mut file = open_bound_read_file(path, parent_dir)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|err| map_io(path, err))?;
    Ok(compute_bytes_revision(&bytes))
}

// ---------------------------------------------------------------------------
// 公共路径校验辅助
// ---------------------------------------------------------------------------

fn validate_task_dir_name(name: &str) -> Result<(), PathPolicyError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(PathPolicyError::InvalidPath(format!(
            "任务目录名必须为单级安全名称：{name:?}"
        )));
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(part)), None) if part == name => {}
        _ => {
            return Err(PathPolicyError::InvalidPath(format!(
                "任务目录名必须为单级目录名：{name:?}"
            )));
        }
    }
    if is_windows_reserved_name(name) {
        return Err(PathPolicyError::ForbiddenPath(format!(
            "任务目录名命中 Windows 保留设备名：{name}"
        )));
    }
    Ok(())
}

fn validate_manifest_frame_rel_path(raw: &str) -> Result<PathBuf, PathPolicyError> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || Path::new(raw).is_absolute() {
        return Err(PathPolicyError::InvalidPath(format!(
            "manifest 帧路径非法：{raw:?}"
        )));
    }
    let mut components = Path::new(raw).components();
    let Some(Component::Normal(first)) = components.next() else {
        return Err(PathPolicyError::ForbiddenPath(format!(
            "manifest 帧路径必须位于 frames/ 内：{raw:?}"
        )));
    };
    if first != "frames" {
        return Err(PathPolicyError::ForbiddenPath(format!(
            "manifest 帧路径必须位于 frames/ 内：{raw:?}"
        )));
    }
    let mut rest_count = 0usize;
    let mut file_name: Option<String> = None;
    for comp in components {
        match comp {
            Component::Normal(part) => {
                let text = part.to_string_lossy();
                if text.is_empty() || text.starts_with('.') || is_windows_reserved_name(&text) {
                    return Err(PathPolicyError::ForbiddenPath(format!(
                        "manifest 帧路径包含非法组件：{raw:?}"
                    )));
                }
                rest_count += 1;
                file_name = Some(text.to_string());
            }
            _ => {
                return Err(PathPolicyError::InvalidPath(format!(
                    "manifest 帧路径不允许包含相对跳转：{raw:?}"
                )));
            }
        }
    }
    if rest_count == 0 {
        return Err(PathPolicyError::InvalidPath(format!(
            "manifest 帧路径缺少文件名：{raw:?}"
        )));
    }
    let name = file_name.expect("rest_count > 0 必有文件名");
    let (stem, ext) = name
        .rsplit_once('.')
        .ok_or_else(|| PathPolicyError::InvalidPath(format!("帧文件名缺少扩展名：{raw:?}")))?;
    if stem.is_empty()
        || !FRAME_EXTENSIONS
            .iter()
            .any(|allowed| ext.eq_ignore_ascii_case(allowed))
    {
        return Err(PathPolicyError::UnsupportedExtension(format!(
            "帧文件扩展名必须为 .jpg/.jpeg/.png：{raw:?}"
        )));
    }
    Ok(PathBuf::from(raw))
}

fn region_dir_for(task_dir: &Path, region_index: usize) -> Result<PathBuf, PathPolicyError> {
    match region_index {
        0 => Ok(task_dir.to_path_buf()),
        1 => Ok(task_dir.join("secondary")),
        n => {
            let next = n.checked_add(1).ok_or_else(|| {
                PathPolicyError::InvalidPath(format!("region_index 溢出：{region_index}"))
            })?;
            Ok(task_dir.join(format!("region_{next}")))
        }
    }
}

fn validate_common_candidate(path: &Path) -> Result<(), PathPolicyError> {
    let windows_dirs = windows_sensitive_dirs();
    validate_common_candidate_with_system_dirs(path, &windows_dirs)
}

fn validate_common_candidate_with_system_dirs(
    path: &Path,
    windows_dirs: &[String],
) -> Result<(), PathPolicyError> {
    let raw = path.as_os_str();
    if raw.is_empty() {
        return Err(PathPolicyError::InvalidPath("路径为空".to_string()));
    }
    let text = raw.to_string_lossy();
    if text.contains('\0') {
        return Err(PathPolicyError::InvalidPath(
            "路径包含 NUL 字符".to_string(),
        ));
    }
    let slash_text = text.replace('\\', "/");
    let lower = slash_text.to_ascii_lowercase();
    if lower.starts_with("//?/") || lower.starts_with("//./") {
        return Err(PathPolicyError::ForbiddenPath(format!(
            "禁止 Windows 设备路径：{text}"
        )));
    }
    if lower.starts_with("//") {
        return Err(PathPolicyError::ForbiddenPath(format!(
            "禁止 UNC 路径：{text}"
        )));
    }
    for root in windows_dirs {
        if policy_path_is_within(path, Path::new(root)) {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "路径位于系统敏感目录 {root}：{text}"
            )));
        }
    }
    let segment_reserved = slash_text
        .split('/')
        .find(|segment| is_windows_reserved_name(segment));
    if let Some(name_text) = segment_reserved {
        return Err(PathPolicyError::ForbiddenPath(format!(
            "路径包含 Windows 保留设备名：{name_text}"
        )));
    }
    for component in path.components() {
        if let Component::Normal(name) = component {
            let name_text = name.to_string_lossy();
            if is_windows_reserved_name(&name_text) {
                return Err(PathPolicyError::ForbiddenPath(format!(
                    "路径包含 Windows 保留设备名：{name_text}"
                )));
            }
        }
    }
    if !path.is_absolute() {
        return Err(PathPolicyError::InvalidPath(format!(
            "必须使用绝对路径：{text}"
        )));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir))
        || slash_text.split('/').any(|segment| segment == "..")
    {
        return Err(PathPolicyError::InvalidPath(format!(
            "路径不允许包含 ..：{text}"
        )));
    }
    Ok(())
}

fn windows_sensitive_dirs() -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    let mut push_unique = |value: String| {
        let trimmed = value.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let canonical = normalize_policy_path(Path::new(&trimmed));
        if !dirs
            .iter()
            .any(|existing| normalize_policy_path(Path::new(existing)) == canonical)
        {
            dirs.push(trimmed);
        }
    };

    let mut found_system_root = false;
    for key in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(key) {
            let text = value.to_string_lossy().trim().to_string();
            if !text.is_empty() {
                found_system_root = true;
                push_unique(text);
            }
        }
    }
    if !found_system_root {
        push_unique(WINDOWS_SYSTEM_ROOT_FALLBACK.to_string());
    }
    match std::env::var_os("ProgramData") {
        Some(value) if !value.to_string_lossy().trim().is_empty() => {
            push_unique(value.to_string_lossy().to_string());
        }
        _ => push_unique(WINDOWS_PROGRAM_DATA_FALLBACK.to_string()),
    }
    dirs
}

fn strip_windows_local_verbatim_prefix(text: &str) -> &str {
    if let Some(rest) = text.strip_prefix("//?/") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return rest;
        }
    }
    text
}

fn collapse_policy_segments(raw: &str, absolute: bool, lowercase: bool) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    for segment in raw.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if matches!(parts.last().map(String::as_str), Some(last) if last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..".to_string());
                }
            }
            value => parts.push(if lowercase {
                value.to_ascii_lowercase()
            } else {
                value.to_string()
            }),
        }
    }
    parts
}

/// 将路径转换为统一策略比较文本：剥离系统本地 verbatim 前缀并按组件归一化。
fn normalize_policy_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let stripped = strip_windows_local_verbatim_prefix(&raw);
    let bytes = stripped.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if has_drive {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let parts = collapse_policy_segments(&stripped[2..], true, true);
        if parts.is_empty() {
            format!("{drive}:")
        } else {
            format!("{drive}:/{}", parts.join("/"))
        }
    } else if stripped.starts_with('/') {
        let parts = collapse_policy_segments(stripped, true, false);
        format!("/{}", parts.join("/"))
    } else {
        let parts = collapse_policy_segments(stripped, false, false);
        parts.join("/")
    }
}

fn policy_path_is_within(path: &Path, root: &Path) -> bool {
    let candidate = normalize_policy_path(path);
    let normalized_root = normalize_policy_path(root);
    if normalized_root.is_empty() {
        return false;
    }
    if normalized_root == "/" {
        return candidate.starts_with('/');
    }
    candidate == normalized_root || candidate.starts_with(&format!("{normalized_root}/"))
}

fn paths_equal_policy(left: &Path, right: &Path) -> bool {
    normalize_policy_path(left) == normalize_policy_path(right)
}

fn validate_extension(path: &Path, allowed: &[&str]) -> Result<(), PathPolicyError> {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());
    match ext {
        Some(ext) if allowed.iter().any(|allowed| *allowed == ext) => Ok(()),
        Some(ext) => Err(PathPolicyError::UnsupportedExtension(format!(
            ".{ext}（{}）",
            path.display()
        ))),
        None => Err(PathPolicyError::UnsupportedExtension(format!(
            "缺少扩展名（{}）",
            path.display()
        ))),
    }
}

fn is_windows_reserved_name(name: &str) -> bool {
    let trimmed = name.trim_end_matches([' ', '.']);
    let stem = trimmed.split('.').next().unwrap_or("").to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let bytes = stem.as_bytes();
    bytes.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && (b'1'..=b'9').contains(&bytes[3])
}

fn lexical_absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn normalize_root(root: &Path) -> PathBuf {
    let absolute = lexical_absolute(root);
    canonicalize_with_nonexistent_tail(&absolute).unwrap_or(absolute)
}

fn normalize_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots.iter().map(|root| normalize_root(root)).collect()
}

#[cfg(windows)]
fn strip_windows_local_verbatim_path(path: PathBuf) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return PathBuf::from(rest.to_string());
        }
    }
    path
}

#[cfg(not(windows))]
fn strip_windows_local_verbatim_path(path: PathBuf) -> PathBuf {
    path
}

fn canonicalize_existing(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map(strip_windows_local_verbatim_path)
}

fn canonicalize_with_nonexistent_tail(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        match fs::symlink_metadata(&current) {
            Ok(_) => {
                let mut resolved = canonicalize_existing(&current)?;
                for name in tail.iter().rev() {
                    resolved.push(name);
                }
                return Ok(resolved);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let Some(name) = current.file_name().map(|name| name.to_os_string()) else {
                    return Err(err);
                };
                tail.push(name);
                match current.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => {
                        current = parent.to_path_buf();
                    }
                    _ => return Err(err),
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn deepest_existing_ancestor(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    loop {
        match fs::symlink_metadata(&current) {
            Ok(_) => return Ok(current),
            Err(err) if err.kind() == io::ErrorKind::NotFound => match current.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => {
                    current = parent.to_path_buf();
                }
                _ => return Err(err),
            },
            Err(err) => return Err(err),
        }
    }
}

fn map_io(path: &Path, err: io::Error) -> PathPolicyError {
    if err.kind() == io::ErrorKind::NotFound {
        PathPolicyError::NotFound(path.to_path_buf())
    } else {
        PathPolicyError::Io(format!("{}：{err}", path.display()))
    }
}

#[cfg(unix)]
fn is_symlink_loop_error(err: &io::Error) -> bool {
    err.raw_os_error() == Some(ELOOP_CODE)
}

#[cfg(not(unix))]
fn is_symlink_loop_error(_err: &io::Error) -> bool {
    false
}

fn map_open_io(path: &Path, err: io::Error) -> PathPolicyError {
    if err.kind() == io::ErrorKind::NotFound {
        PathPolicyError::NotFound(path.to_path_buf())
    } else if is_symlink_loop_error(&err) {
        PathPolicyError::InvalidPath(format!("路径不允许为符号链接：{}", path.display()))
    } else {
        PathPolicyError::Io(format!("{}：{err}", path.display()))
    }
}

fn open_file_read_no_follow(path: &Path) -> io::Result<File> {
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
    options.open(path)
}

fn target_lock_for(key: &Path) -> Arc<Mutex<()>> {
    let table = TARGET_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = table
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        guard
            .entry(key.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn reject_symlink_or_non_file_target(target: &Path) -> Result<(), PathPolicyError> {
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(PathPolicyError::ForbiddenPath(format!(
                    "写入目标不允许为符号链接：{}",
                    target.display()
                )));
            }
            if !meta.is_file() {
                return Err(PathPolicyError::ForbiddenPath(format!(
                    "写入目标必须是普通文件：{}",
                    target.display()
                )));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(map_io(target, err)),
    }
}

#[cfg(unix)]
fn open_dir_no_follow(dir: &Path) -> Result<File, PathPolicyError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let meta = fs::symlink_metadata(dir).map_err(|err| map_io(dir, err))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(PathPolicyError::ForbiddenPath(format!(
            "父路径必须是真实目录：{}",
            dir.display()
        )));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(O_NOFOLLOW_FLAG);
    let file = options.open(dir).map_err(|err| map_open_io(dir, err))?;
    let handle_meta = file.metadata().map_err(|err| map_io(dir, err))?;
    if !handle_meta.is_dir() {
        return Err(PathPolicyError::ForbiddenPath(format!(
            "父路径不是目录：{}",
            dir.display()
        )));
    }
    let current_meta = fs::symlink_metadata(dir).map_err(|err| map_io(dir, err))?;
    if current_meta.file_type().is_symlink()
        || !current_meta.is_dir()
        || handle_meta.dev() != current_meta.dev()
        || handle_meta.ino() != current_meta.ino()
        || handle_meta.dev() != meta.dev()
        || handle_meta.ino() != meta.ino()
    {
        return Err(PathPolicyError::ForbiddenPath(format!(
            "父目录句柄与路径身份不一致：{}",
            dir.display()
        )));
    }
    Ok(file)
}

fn bind_parent_dir_if_existing(target: &Path) -> Result<Option<File>, PathPolicyError> {
    #[cfg(unix)]
    {
        let Some(parent) = target.parent() else {
            return Ok(None);
        };
        if parent.as_os_str().is_empty() {
            return Ok(None);
        }
        match fs::symlink_metadata(parent) {
            Ok(_) => open_dir_no_follow(parent).map(Some),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(map_io(parent, err)),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = target;
        Ok(None)
    }
}

fn bound_dir_path(parent: &Path, parent_dir: Option<&File>) -> PathBuf {
    #[cfg(all(unix, target_os = "linux"))]
    if let Some(dir) = parent_dir {
        use std::os::unix::io::AsRawFd;
        let proc_dir = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        if proc_dir.exists() {
            return proc_dir;
        }
    }
    #[cfg(not(all(unix, target_os = "linux")))]
    let _ = parent_dir;
    parent.to_path_buf()
}

fn open_bound_read_file(
    canonical: &Path,
    existing_parent: Option<&File>,
) -> Result<File, PathPolicyError> {
    let parent = canonical.parent().ok_or_else(|| {
        PathPolicyError::InvalidPath(format!("缺少父目录：{}", canonical.display()))
    })?;
    let file_name = canonical.file_name().ok_or_else(|| {
        PathPolicyError::InvalidPath(format!("缺少文件名：{}", canonical.display()))
    })?;
    #[cfg(unix)]
    let owned_parent = if existing_parent.is_some() {
        None
    } else {
        Some(open_dir_no_follow(parent)?)
    };
    #[cfg(not(unix))]
    let owned_parent: Option<File> = None;
    let bound_parent = existing_parent.or(owned_parent.as_ref());
    verify_parent_dir_identity(parent, parent, bound_parent)?;
    #[cfg(test)]
    run_read_before_open_hook();
    verify_parent_dir_identity(parent, parent, bound_parent)?;

    let open_path = bound_dir_path(parent, bound_parent).join(file_name);
    let file = open_file_read_no_follow(&open_path).map_err(|err| map_open_io(canonical, err))?;
    let meta = file.metadata().map_err(|err| map_io(canonical, err))?;
    if !meta.is_file() {
        return Err(PathPolicyError::InvalidPath(format!(
            "读取路径必须是普通文件：{}",
            canonical.display()
        )));
    }
    verify_parent_dir_identity(parent, parent, bound_parent)?;
    Ok(file)
}

fn verify_parent_dir_identity(
    parent: &Path,
    expected_canonical_parent: &Path,
    parent_dir: Option<&File>,
) -> Result<(), PathPolicyError> {
    let meta = fs::symlink_metadata(parent).map_err(|err| map_io(parent, err))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(PathPolicyError::ForbiddenPath(format!(
            "父路径必须是真实目录：{}",
            parent.display()
        )));
    }
    let canonical = canonicalize_existing(parent).map_err(|err| map_io(parent, err))?;
    if !paths_equal_policy(&canonical, expected_canonical_parent) {
        return Err(PathPolicyError::ForbiddenPath(format!(
            "父目录在校验后发生变化：{}",
            parent.display()
        )));
    }
    #[cfg(unix)]
    if let Some(handle) = parent_dir {
        use std::os::unix::fs::MetadataExt;
        let handle_meta = handle.metadata().map_err(|err| map_io(parent, err))?;
        let current_meta = fs::symlink_metadata(parent).map_err(|err| map_io(parent, err))?;
        if current_meta.file_type().is_symlink()
            || !current_meta.is_dir()
            || handle_meta.dev() != current_meta.dev()
            || handle_meta.ino() != current_meta.ino()
        {
            return Err(PathPolicyError::ForbiddenPath(format!(
                "父目录句柄与路径身份不一致：{}",
                parent.display()
            )));
        }
    }
    #[cfg(not(unix))]
    let _ = parent_dir;
    Ok(())
}

fn create_temp_file(
    bound_dir: &Path,
    file_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, PathPolicyError> {
    let mut last_error: Option<io::Error> = None;
    for _ in 0..16 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = bound_dir.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), seq));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                let write_result = (|| -> io::Result<()> {
                    file.write_all(bytes)?;
                    file.sync_all()
                })();
                if let Err(err) = write_result {
                    let _ = fs::remove_file(&candidate);
                    return Err(map_io(&candidate, err));
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                last_error = Some(err);
            }
            Err(err) => return Err(map_io(&candidate, err)),
        }
    }
    let detail = last_error
        .map(|err| err.to_string())
        .unwrap_or_else(|| "无法生成唯一临时文件".to_string());
    Err(PathPolicyError::Io(format!(
        "创建字幕临时文件失败：{detail}"
    )))
}

fn atomic_write_bytes(
    target: &Path,
    bytes: &[u8],
    non_overwrite: bool,
    parent_dir: &Option<File>,
) -> Result<(), PathPolicyError> {
    let parent = target
        .parent()
        .ok_or_else(|| PathPolicyError::InvalidPath(format!("缺少父目录：{}", target.display())))?;
    if parent.as_os_str().is_empty() {
        return Err(PathPolicyError::InvalidPath(format!(
            "缺少父目录：{}",
            target.display()
        )));
    }
    verify_parent_dir_identity(parent, parent, parent_dir.as_ref())?;
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            PathPolicyError::InvalidPath(format!("目标缺少合法文件名：{}", target.display()))
        })?;

    let bound_dir = bound_dir_path(parent, parent_dir.as_ref());
    let bound_target = bound_dir.join(file_name);
    let tmp = create_temp_file(&bound_dir, file_name, bytes)?;

    #[cfg(test)]
    run_write_before_commit_hook();

    if let Err(err) = verify_parent_dir_identity(parent, parent, parent_dir.as_ref()) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = reject_symlink_or_non_file_target(&bound_target) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    if non_overwrite {
        // 全平台统一通过 hard_link 实现原子不覆写发布：目标已存在时原子返回 AlreadyExists，绝不暴露半写文件。
        match fs::hard_link(&tmp, &bound_target) {
            Ok(()) => {
                let _ = fs::remove_file(&tmp);
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp);
                if err.kind() == io::ErrorKind::AlreadyExists {
                    return Err(PathPolicyError::AlreadyExists(target.to_path_buf()));
                }
                return Err(map_io(target, err));
            }
        }
    } else if let Err(err) = fs::rename(&tmp, &bound_target) {
        let _ = fs::remove_file(&tmp);
        return Err(map_io(target, err));
    }
    if let Some(dir) = parent_dir {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Fixture {
        root: PathBuf,
        policy: McpPathPolicy,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let base = fs::canonicalize(std::env::temp_dir()).expect("temp_dir 应为有效绝对路径");
            let root = base.join(format!(
                "ocr-mcp-policy-test-{}-{}-{}",
                std::process::id(),
                nanos,
                seq
            ));
            fs::create_dir_all(root.join("tasks").join("task-1")).unwrap();
            fs::create_dir_all(root.join("config")).unwrap();
            fs::create_dir_all(root.join("logs")).unwrap();
            fs::create_dir_all(root.join("media")).unwrap();
            let policy =
                McpPathPolicy::new(root.join("tasks"), root.join("config"), root.join("logs"));
            Self { root, policy }
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.root.join(rel)
        }

        fn write_file(&self, rel: &str, bytes: &[u8]) -> PathBuf {
            let path = self.path(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn task_artifact_regions_and_fixed_root_artifacts() {
        let fixture = Fixture::new();
        let task_dir = fixture.policy.resolve_task_dir("task-1").unwrap();
        assert_eq!(task_dir, fixture.path("tasks/task-1"));

        let manifest0 = fixture
            .policy
            .resolve_task_artifact(&task_dir, 0, &TaskArtifactKind::Manifest)
            .unwrap();
        assert_eq!(manifest0, task_dir.join("manifest.json"));

        let manifest1 = fixture
            .policy
            .resolve_task_artifact(&task_dir, 1, &TaskArtifactKind::Manifest)
            .unwrap();
        assert_eq!(manifest1, task_dir.join("secondary/manifest.json"));

        let manifest2 = fixture
            .policy
            .resolve_task_artifact(&task_dir, 2, &TaskArtifactKind::Manifest)
            .unwrap();
        assert_eq!(manifest2, task_dir.join("region_3/manifest.json"));

        let results2 = fixture
            .policy
            .resolve_task_artifact(&task_dir, 2, &TaskArtifactKind::Results)
            .unwrap();
        assert_eq!(results2, task_dir.join("region_3/results.jsonl"));

        let run_settings = fixture
            .policy
            .resolve_task_artifact(&task_dir, 2, &TaskArtifactKind::RunSettings)
            .unwrap();
        assert_eq!(run_settings, task_dir.join("task_run_settings.json"));

        let output_srt = fixture
            .policy
            .resolve_task_artifact(&task_dir, 3, &TaskArtifactKind::OutputSrt)
            .unwrap();
        assert_eq!(output_srt, task_dir.join("output.srt"));

        let sec_frames = task_dir.join("secondary/frames");
        fs::create_dir_all(&sec_frames).unwrap();
        fs::write(
            task_dir.join("secondary/manifest.json"),
            r#"{"frames":[{"id":1,"image":"frames/000001.jpg"}]}"#,
        )
        .unwrap();
        fs::write(sec_frames.join("000001.jpg"), b"frame-sec-1").unwrap();

        let frame = fixture
            .policy
            .resolve_task_artifact(&task_dir, 1, &TaskArtifactKind::Frame(1))
            .unwrap();
        assert_eq!(frame, task_dir.join("secondary/frames/000001.jpg"));

        for kind in [
            TaskArtifactKind::PreOcrDecisions,
            TaskArtifactKind::DedupDecisions,
            TaskArtifactKind::VadSegments,
        ] {
            let resolved = fixture
                .policy
                .resolve_task_artifact(&task_dir, 1, &kind)
                .unwrap();
            assert!(resolved.starts_with(task_dir.join("secondary")));
        }
    }

    #[test]
    fn task_dir_name_and_symlink_escape_rejected() {
        let fixture = Fixture::new();
        for invalid in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "../tasks/task-1",
            "/abs",
            "task..1",
        ] {
            assert!(
                matches!(
                    fixture.policy.resolve_task_dir(invalid),
                    Err(PathPolicyError::InvalidPath(_))
                ),
                "应拒绝任务目录名 {invalid:?}"
            );
        }

        let outside = fixture.path("outside");
        fs::create_dir_all(&outside).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, fixture.path("tasks/escape")).unwrap();
            assert!(matches!(
                fixture.policy.resolve_task_dir("escape"),
                Err(PathPolicyError::ForbiddenPath(_))
            ));

            std::os::unix::fs::symlink(
                fixture.path("tasks/task-1"),
                fixture.path("tasks/inside-link"),
            )
            .unwrap();
            assert!(matches!(
                fixture.policy.resolve_task_dir("inside-link"),
                Err(PathPolicyError::ForbiddenPath(_))
            ));
        }
    }

    #[test]
    fn task_artifact_rejects_escape_and_bad_frames() {
        let fixture = Fixture::new();
        let task_dir = fixture.policy.resolve_task_dir("task-1").unwrap();
        let outside = fixture.path("outside");
        fs::create_dir_all(&outside).unwrap();

        assert!(matches!(
            fixture
                .policy
                .resolve_task_artifact(&outside, 0, &TaskArtifactKind::Manifest),
            Err(PathPolicyError::ForbiddenPath(_))
        ));
        assert!(matches!(
            fixture.policy.resolve_task_artifact(
                &fixture.path("tasks"),
                0,
                &TaskArtifactKind::Manifest
            ),
            Err(PathPolicyError::ForbiddenPath(_))
        ));

        fs::write(
            task_dir.join("manifest.json"),
            r#"{"frames":[
                {"id":1,"image":"frames/000001.jpg"},
                {"id":2,"image":"../x.jpg"},
                {"id":3,"image":"frames/../../x.jpg"},
                {"id":4,"image":"thumbnail2.png"},
                {"id":5,"image":"frames/CON.jpg"},
                {"id":6,"image":"frames\\000001.jpg"},
                {"id":7,"image":""}
            ]}"#,
        )
        .unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, task_dir.join("secondary")).unwrap();
            assert!(matches!(
                fixture
                    .policy
                    .resolve_task_artifact(&task_dir, 1, &TaskArtifactKind::Manifest),
                Err(PathPolicyError::ForbiddenPath(_))
            ));

            let frame_link = task_dir.join("frames");
            std::os::unix::fs::symlink(&outside, &frame_link).unwrap();
            assert!(matches!(
                fixture
                    .policy
                    .resolve_task_artifact(&task_dir, 0, &TaskArtifactKind::Frame(1)),
                Err(PathPolicyError::ForbiddenPath(_))
            ));
            fs::remove_file(&frame_link).unwrap();
        }

        fs::create_dir_all(task_dir.join("frames")).unwrap();
        for bad_id in [2u32, 3, 4, 5, 6, 7, 99] {
            assert!(
                fixture
                    .policy
                    .resolve_task_artifact(&task_dir, 0, &TaskArtifactKind::Frame(bad_id))
                    .is_err(),
                "应拒绝非法或未登记的 frame_id {bad_id}"
            );
        }
    }

    #[test]
    fn read_extensions_are_ascii_case_insensitive_whitelist() {
        let fixture = Fixture::new();
        let media = fixture.write_file("media/clip.MP4", b"video");
        assert_eq!(
            fixture.policy.validate_external_read_media(&media).unwrap(),
            media
        );
        let upper_mkv = fixture.write_file("media/clip.MkV", b"video");
        assert!(fixture
            .policy
            .validate_external_read_media(&upper_mkv)
            .is_ok());
        for ext in [
            "mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "m2ts", "flv", "wmv",
        ] {
            let path = fixture.write_file(&format!("media/ok.{ext}"), b"x");
            assert!(
                fixture.policy.validate_external_read_media(&path).is_ok(),
                "应允许媒体扩展名 .{ext}"
            );
        }
        for ext in ["json", "exe", "key", "txt", "srt"] {
            let path = fixture.write_file(&format!("media/bad.{ext}"), b"x");
            assert!(
                matches!(
                    fixture.policy.validate_external_read_media(&path),
                    Err(PathPolicyError::UnsupportedExtension(_))
                ),
                "媒体读取应拒绝 .{ext}"
            );
        }
        for ext in ["srt", "ass", "ssa", "vtt", "SRT"] {
            let path = fixture.write_file(&format!("media/sub.{ext}"), b"sub");
            assert!(
                fixture
                    .policy
                    .validate_external_read_subtitle(&path)
                    .is_ok(),
                "应允许字幕扩展名 .{ext}"
            );
        }
        for ext in ["json", "exe", "key", "mp4"] {
            let path = fixture.write_file(&format!("media/sub_bad.{ext}"), b"x");
            assert!(
                matches!(
                    fixture.policy.validate_external_read_subtitle(&path),
                    Err(PathPolicyError::UnsupportedExtension(_))
                ),
                "字幕读取应拒绝 .{ext}"
            );
        }
    }

    #[test]
    fn read_rejects_unc_device_reserved_relative_and_empty_paths() {
        let fixture = Fixture::new();
        for raw in [
            r"\\server\share\movie.mp4",
            "//server/share/movie.mp4",
            r"\\?\C:\movie.mp4",
            r"\\.\pipe\subtitle.srt",
            "//?/C:/movie.mp4",
            "//./pipe/subtitle.srt",
        ] {
            assert!(
                matches!(
                    fixture.policy.validate_external_read_media(Path::new(raw)),
                    Err(PathPolicyError::ForbiddenPath(_))
                ),
                "应拒绝特殊路径 {raw}"
            );
        }
        for raw in ["", "media/clip.mp4", "../clip.mp4", "subtitle.srt"] {
            assert!(
                matches!(
                    fixture.policy.validate_external_read_media(Path::new(raw)),
                    Err(PathPolicyError::InvalidPath(_))
                ),
                "应拒绝相对/空路径 {raw:?}"
            );
        }
        let nul = fixture.path("media/NUL.srt");
        assert!(matches!(
            fixture.policy.validate_external_read_subtitle(&nul),
            Err(PathPolicyError::ForbiddenPath(_))
        ));
        let com1 = fixture.path("media/com1.mp4");
        assert!(matches!(
            fixture.policy.validate_external_read_media(&com1),
            Err(PathPolicyError::ForbiddenPath(_))
        ));
        let traversal = fixture.path("media/../media/clip.mp4");
        assert!(matches!(
            fixture.policy.validate_external_read_media(&traversal),
            Err(PathPolicyError::InvalidPath(_))
        ));
    }

    #[test]
    fn read_rejects_forbidden_dirs_symlink_escape_and_non_files() {
        let fixture = Fixture::new();
        let config_file = fixture.write_file("config/settings.srt", b"secret");
        let log_file = fixture.write_file("logs/app.srt", b"log");
        let ssh_file = fixture.write_file(".ssh/id_rsa.srt", b"ssh");

        for path in [&config_file, &log_file, &ssh_file] {
            assert!(
                matches!(
                    fixture.policy.validate_external_read_subtitle(path),
                    Err(PathPolicyError::ForbiddenPath(_))
                ),
                "应拒绝直接访问受保护文件 {}",
                path.display()
            );
        }
        for path in [
            "/etc/foo.srt",
            "/proc/foo.srt",
            "/sys/foo.srt",
            "/dev/foo.srt",
            "/boot/foo.srt",
        ] {
            assert!(
                matches!(
                    fixture
                        .policy
                        .validate_external_read_subtitle(Path::new(path)),
                    Err(PathPolicyError::ForbiddenPath(_))
                ),
                "应拒绝系统敏感路径 {path}"
            );
        }

        let media = fixture.write_file("media/ok.srt", b"ok");
        let dir_path = fixture.path("media/dir.srt");
        fs::create_dir_all(&dir_path).unwrap();
        assert!(matches!(
            fixture.policy.validate_external_read_subtitle(&dir_path),
            Err(PathPolicyError::InvalidPath(_))
        ));

        #[cfg(unix)]
        {
            let to_config = fixture.path("media/link_config.srt");
            std::os::unix::fs::symlink(&config_file, &to_config).unwrap();
            assert!(matches!(
                fixture.policy.validate_external_read_subtitle(&to_config),
                Err(PathPolicyError::ForbiddenPath(_))
            ));

            let to_ssh = fixture.path("media/link_ssh.srt");
            std::os::unix::fs::symlink(&ssh_file, &to_ssh).unwrap();
            assert!(matches!(
                fixture.policy.validate_external_read_subtitle(&to_ssh),
                Err(PathPolicyError::ForbiddenPath(_))
            ));

            let to_log = fixture.path("media/link_log.srt");
            std::os::unix::fs::symlink(&log_file, &to_log).unwrap();
            assert!(matches!(
                fixture.policy.validate_external_read_subtitle(&to_log),
                Err(PathPolicyError::ForbiddenPath(_))
            ));

            let to_normal = fixture.path("media/link_ok.srt");
            std::os::unix::fs::symlink(&media, &to_normal).unwrap();
            assert!(matches!(
                fixture.policy.validate_external_read_subtitle(&to_normal),
                Err(PathPolicyError::InvalidPath(_))
            ));
        }
    }

    #[test]
    fn allowed_read_roots_are_enforced() {
        let mut fixture = Fixture::new();
        let inside = fixture.write_file("allowed/inside.srt", b"inside");
        let outside = fixture.write_file("media/outside.srt", b"outside");
        let allowed_root = fixture.path("allowed");
        fixture.policy.allowed_read_roots = vec![allowed_root.clone()];

        assert_eq!(
            fixture
                .policy
                .validate_external_read_subtitle(&inside)
                .unwrap(),
            inside
        );
        assert!(matches!(
            fixture.policy.validate_external_read_subtitle(&outside),
            Err(PathPolicyError::ForbiddenPath(_))
        ));

        #[cfg(unix)]
        {
            let escape = allowed_root.join("escape.srt");
            std::os::unix::fs::symlink(&outside, &escape).unwrap();
            assert!(matches!(
                fixture.policy.validate_external_read_subtitle(&escape),
                Err(PathPolicyError::ForbiddenPath(_))
            ));
        }
    }

    #[test]
    fn compute_revision_matches_sha256_vector() {
        assert_eq!(
            compute_bytes_revision(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let fixture = Fixture::new();
        let path = fixture.write_file("media/rev.srt", b"abc");
        assert_eq!(
            compute_file_revision(&path).unwrap(),
            compute_bytes_revision(b"abc")
        );
        assert!(matches!(
            compute_file_revision(&fixture.path("media/missing.srt")),
            Err(PathPolicyError::NotFound(_))
        ));
        let dir = fixture.path("media/dir.srt");
        fs::create_dir_all(&dir).unwrap();
        assert!(matches!(
            compute_file_revision(&dir),
            Err(PathPolicyError::InvalidPath(_))
        ));
    }

    #[test]
    fn subtitle_write_create_overwrite_and_optimistic_lock() {
        let fixture = Fixture::new();
        let target = fixture.path("out/nested/sub.srt");

        assert!(matches!(
            fixture
                .policy
                .atomic_write_subtitle_with_revision(&target, "new", Some("deadbeef")),
            Err(PathPolicyError::RevisionConflict(_))
        ));
        assert!(!target.exists());

        let rev1 = fixture
            .policy
            .atomic_write_subtitle_with_revision(&target, "第一版", None)
            .unwrap();
        assert_eq!(rev1, compute_bytes_revision("第一版".as_bytes()));
        assert_eq!(rev1.len(), 64);
        assert_eq!(fs::read_to_string(&target).unwrap(), "第一版");
        assert_eq!(compute_file_revision(&target).unwrap(), rev1);

        assert!(matches!(
            fixture
                .policy
                .atomic_write_subtitle_with_revision(&target, "第二版", None),
            Err(PathPolicyError::RevisionRequired(_))
        ));
        assert_eq!(fs::read_to_string(&target).unwrap(), "第一版");

        assert!(matches!(
            fixture.policy.atomic_write_subtitle_with_revision(
                &target,
                "第二版",
                Some("0000000000000000000000000000000000000000000000000000000000000000")
            ),
            Err(PathPolicyError::RevisionConflict(_))
        ));
        assert_eq!(fs::read_to_string(&target).unwrap(), "第一版");

        let rev2 = fixture
            .policy
            .atomic_write_subtitle_with_revision(&target, "第二版", Some(&rev1))
            .unwrap();
        assert_ne!(rev2, rev1);
        assert_eq!(rev2, compute_bytes_revision("第二版".as_bytes()));
        assert_eq!(fs::read_to_string(&target).unwrap(), "第二版");

        assert!(matches!(
            fixture
                .policy
                .validate_external_write_subtitle(&target, false),
            Err(PathPolicyError::AlreadyExists(_))
        ));
        assert!(fixture
            .policy
            .validate_external_write_subtitle(&target, true)
            .is_ok());

        let leftovers: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件：{leftovers:?}");
    }

    #[test]
    fn subtitle_write_rejects_bad_paths_extensions_and_symlinks() {
        let fixture = Fixture::new();
        for ext in ["json", "exe", "key", "ssa"] {
            let path = fixture.path(&format!("media/out.{ext}"));
            assert!(
                matches!(
                    fixture.policy.validate_external_write_subtitle(&path, true),
                    Err(PathPolicyError::UnsupportedExtension(_))
                ),
                "字幕写入应拒绝 .{ext}"
            );
        }
        for raw in [
            "",
            "relative.srt",
            "../escape.srt",
            r"\\server\share\x.srt",
            r"\\?\C:\x.srt",
            "//server/share/x.srt",
        ] {
            assert!(
                fixture
                    .policy
                    .validate_external_write_subtitle(Path::new(raw), true)
                    .is_err(),
                "应拒绝非法写入路径 {raw:?}"
            );
        }
        assert!(matches!(
            fixture
                .policy
                .validate_external_write_subtitle(&fixture.path("media/NUL.srt"), true),
            Err(PathPolicyError::ForbiddenPath(_))
        ));
        assert!(matches!(
            fixture
                .policy
                .validate_external_write_subtitle(&fixture.path(".ssh/authorized_keys.srt"), true),
            Err(PathPolicyError::ForbiddenPath(_))
        ));
        assert!(matches!(
            fixture
                .policy
                .validate_external_write_subtitle(&fixture.path("config/settings.srt"), true),
            Err(PathPolicyError::ForbiddenPath(_))
        ));
        assert!(matches!(
            fixture
                .policy
                .validate_external_write_subtitle(&fixture.path("logs/app.srt"), true),
            Err(PathPolicyError::ForbiddenPath(_))
        ));

        let dir_target = fixture.path("media/dir.srt");
        fs::create_dir_all(&dir_target).unwrap();
        assert!(fixture
            .policy
            .validate_external_write_subtitle(&dir_target, true)
            .is_err());

        #[cfg(unix)]
        {
            let config_file = fixture.write_file("config/secret.srt", b"secret");
            let symlink_target = fixture.path("media/link.srt");
            std::os::unix::fs::symlink(&config_file, &symlink_target).unwrap();
            assert!(fixture
                .policy
                .validate_external_write_subtitle(&symlink_target, true)
                .is_err());
            assert!(fixture
                .policy
                .atomic_write_subtitle_with_revision(&symlink_target, "x", Some("abc"))
                .is_err());

            let link_dir = fixture.path("media/linkdir");
            std::os::unix::fs::symlink(fixture.path("config"), &link_dir).unwrap();
            assert!(matches!(
                fixture
                    .policy
                    .validate_external_write_subtitle(&link_dir.join("x.srt"), true),
                Err(PathPolicyError::ForbiddenPath(_))
            ));

            let escape_dir = fixture.path("media/escape_dir");
            std::os::unix::fs::symlink("/etc", &escape_dir).unwrap();
            assert!(matches!(
                fixture
                    .policy
                    .validate_external_write_subtitle(&escape_dir.join("new.srt"), true),
                Err(PathPolicyError::ForbiddenPath(_))
            ));
        }
    }

    #[test]
    fn allowed_write_roots_are_enforced() {
        let mut fixture = Fixture::new();
        fs::create_dir_all(fixture.path("allowed_write")).unwrap();
        fixture.policy.allowed_write_roots = vec![fixture.path("allowed_write")];

        let inside = fixture.path("allowed_write/sub.srt");
        let rev = fixture
            .policy
            .atomic_write_subtitle_with_revision(&inside, "ok", None)
            .unwrap();
        assert!(fixture
            .policy
            .validate_external_write_subtitle(&inside, true)
            .is_ok());
        assert!(fixture
            .policy
            .atomic_write_subtitle_with_revision(&inside, "v2", Some(&rev))
            .is_ok());

        let outside = fixture.path("media/out.srt");
        assert!(matches!(
            fixture
                .policy
                .validate_external_write_subtitle(&outside, true),
            Err(PathPolicyError::ForbiddenPath(_))
        ));
        assert!(matches!(
            fixture
                .policy
                .atomic_write_subtitle_with_revision(&outside, "no", None),
            Err(PathPolicyError::ForbiddenPath(_))
        ));
        assert!(!outside.exists());

        #[cfg(unix)]
        {
            let outside_dir = fixture.path("outside_allowed");
            fs::create_dir_all(&outside_dir).unwrap();
            let link = fixture.path("allowed_write/escape");
            std::os::unix::fs::symlink(&outside_dir, &link).unwrap();
            assert!(matches!(
                fixture
                    .policy
                    .atomic_write_subtitle_with_revision(&link.join("x.srt"), "no", None),
                Err(PathPolicyError::ForbiddenPath(_))
            ));
        }
    }

    #[test]
    fn open_external_read_helpers_bind_handle() {
        use std::io::Read as _;

        let fixture = Fixture::new();
        let media = fixture.write_file("media/clip.mp4", b"video");
        let (resolved_media, mut media_file) =
            fixture.policy.open_external_read_media(&media).unwrap();
        assert_eq!(resolved_media, media);
        let mut media_content = String::new();
        media_file.read_to_string(&mut media_content).unwrap();
        assert_eq!(media_content, "video");

        let subtitle = fixture.write_file("media/sub.srt", b"sub");
        let (resolved_subtitle, mut subtitle_file) = fixture
            .policy
            .open_external_read_subtitle(&subtitle)
            .unwrap();
        assert_eq!(resolved_subtitle, subtitle);
        let mut subtitle_content = String::new();
        subtitle_file.read_to_string(&mut subtitle_content).unwrap();
        assert_eq!(subtitle_content, "sub");

        let dir = fixture.path("media/dir.srt");
        fs::create_dir_all(&dir).unwrap();
        assert!(matches!(
            fixture.policy.open_external_read_subtitle(&dir),
            Err(PathPolicyError::InvalidPath(_))
        ));

        #[cfg(unix)]
        {
            let link = fixture.path("media/link.mp4");
            std::os::unix::fs::symlink(&media, &link).unwrap();
            assert!(matches!(
                fixture.policy.open_external_read_media(&link),
                Err(PathPolicyError::InvalidPath(_))
            ));
        }
    }

    #[test]
    fn windows_protected_dirs_are_dynamic_and_case_insensitive() {
        let fixture = Fixture::new();
        let synthetic = vec![
            r"C:\Windows".to_string(),
            r"C:\ProgramData".to_string(),
            r"D:\CorpData".to_string(),
        ];
        for raw in [
            r"C:\Windows\System32\secret.mp4",
            r"c:/windows/system32/secret.mp4",
            r"\\?\C:\Windows\System32\secret.mp4",
            r"\\?\c:\programdata\app\sub.srt",
            r"\\?\D:\CorpData\vault\sub.srt",
            r"d:/corpdata/vault/sub.srt",
            r"D:\Windows\..\CorpData\vault\sub.srt",
        ] {
            assert!(
                matches!(
                    fixture
                        .policy
                        .check_forbidden_with_system_dirs(Path::new(raw), &synthetic),
                    Err(PathPolicyError::ForbiddenPath(_))
                ),
                "应拒绝受保护 Windows 路径别名 {raw}"
            );
        }
        for raw in [
            r"\\?\D:\CorpDataBackup\safe.mp4",
            r"D:\CorpDataBackup\safe.mp4",
            r"d:/Other/safe.srt",
        ] {
            assert!(
                fixture
                    .policy
                    .check_forbidden_with_system_dirs(Path::new(raw), &synthetic)
                    .is_ok(),
                "不应误伤非受保护路径 {raw}"
            );
        }
        assert!(policy_path_is_within(
            Path::new(r"\\?\C:\WINDOWS\System32\kernel32.dll"),
            Path::new(r"c:\windows")
        ));
        assert!(paths_equal_policy(
            Path::new(r"\\?\C:\Windows\"),
            Path::new(r"c:/windows")
        ));
        assert!(matches!(
            validate_common_candidate_with_system_dirs(
                Path::new(r"D:\CorpData\secret.mp4"),
                &synthetic
            ),
            Err(PathPolicyError::ForbiddenPath(_))
        ));
        assert!(matches!(
            validate_common_candidate_with_system_dirs(Path::new(r"\\?\C:\movie.mp4"), &synthetic),
            Err(PathPolicyError::ForbiddenPath(_))
        ));
        let dynamic = windows_sensitive_dirs();
        assert!(!dynamic.is_empty());
    }

    #[test]
    fn task_artifact_identity_and_frame_file_names() {
        use std::io::Read as _;

        let fixture = Fixture::new();
        fs::create_dir_all(fixture.path("tasks/task-2")).unwrap();
        let task_a = fixture.policy.resolve_task_dir("task-1").unwrap();
        let task_b = fixture.policy.resolve_task_dir("task-2").unwrap();
        assert_eq!(
            fixture.policy.verify_owned_task_dir(&task_a).unwrap(),
            task_a
        );
        assert_eq!(
            fixture.policy.verify_owned_task_dir(&task_b).unwrap(),
            task_b
        );
        assert!(matches!(
            fixture.policy.verify_owned_task_dir(&fixture.path("tasks")),
            Err(PathPolicyError::ForbiddenPath(_))
        ));
        fs::create_dir_all(task_a.join("secondary")).unwrap();
        assert!(matches!(
            fixture
                .policy
                .verify_owned_task_dir(&task_a.join("secondary")),
            Err(PathPolicyError::ForbiddenPath(_))
        ));

        let manifest_a = task_a.join("manifest.json");
        let manifest_b = task_b.join("manifest.json");
        fs::write(&manifest_a, b"A").unwrap();
        fs::write(&manifest_b, b"B").unwrap();
        let (opened_a, mut file_a) = fixture
            .policy
            .open_task_artifact_file(&task_a, 0, &TaskArtifactKind::Manifest)
            .unwrap();
        assert_eq!(opened_a, manifest_a);
        assert_ne!(opened_a, manifest_b);
        let mut content_a = String::new();
        file_a.read_to_string(&mut content_a).unwrap();
        assert_eq!(content_a, "A");

        let frames = task_a.join("frames");
        fs::create_dir_all(&frames).unwrap();
        fs::write(frames.join("000001.jpg"), b"frame-1").unwrap();
        fs::write(frames.join("thumbnail2.png"), b"unregistered-thumb").unwrap();
        fs::write(frames.join("notes.txt"), b"notes").unwrap();
        fs::write(frames.join("hack.json"), b"{}").unwrap();
        // 重新写入真实 manifest.json，仅登记 id=1 -> frames/000001.jpg（未登记 thumbnail2.png）。
        fs::write(
            &manifest_a,
            r#"{"frames":[{"id":1,"image":"frames/000001.jpg"}]}"#,
        )
        .unwrap();

        let (frame_path, mut frame_file) = fixture
            .policy
            .open_task_artifact_file(&task_a, 0, &TaskArtifactKind::Frame(1))
            .unwrap();
        assert_eq!(frame_path, frames.join("000001.jpg"));
        let mut frame_content = String::new();
        frame_file.read_to_string(&mut frame_content).unwrap();
        assert_eq!(frame_content, "frame-1");

        // 未在 manifest.frames 中登记的帧 ID（即使目录内存在 thumbnail2.png 等带数字图片）必须拒绝。
        assert!(matches!(
            fixture
                .policy
                .resolve_task_artifact(&task_a, 0, &TaskArtifactKind::Frame(2)),
            Err(PathPolicyError::NotFound(_))
        ));
        assert!(matches!(
            fixture
                .policy
                .open_task_artifact_file(&task_a, 0, &TaskArtifactKind::Frame(2)),
            Err(PathPolicyError::NotFound(_))
        ));

        // 即使 manifest 中篡改登记了 frames/ 目录外或非图片路径也必须拒绝。
        fs::write(
            &manifest_a,
            r#"{"frames":[
                {"id":1,"image":"frames/000001.jpg"},
                {"id":2,"image":"thumbnail2.png"},
                {"id":3,"image":"frames/notes.txt"},
                {"id":4,"image":"frames/hack.json"},
                {"id":5,"image":"frames/../manifest.json"}
            ]}"#,
        )
        .unwrap();
        assert!(fixture
            .policy
            .open_task_artifact_file(&task_a, 0, &TaskArtifactKind::Frame(1))
            .is_ok());
        for bad_id in [2u32, 3, 4, 5, 99] {
            assert!(
                fixture
                    .policy
                    .resolve_task_artifact(&task_a, 0, &TaskArtifactKind::Frame(bad_id))
                    .is_err(),
                "应拒绝未登记或越界帧条目 id={bad_id}"
            );
        }

        #[cfg(unix)]
        {
            let task_link = fixture.path("tasks/task-link");
            std::os::unix::fs::symlink(&task_b, &task_link).unwrap();
            assert!(matches!(
                fixture.policy.resolve_task_dir("task-link"),
                Err(PathPolicyError::ForbiddenPath(_))
            ));
            assert!(matches!(
                fixture.policy.verify_owned_task_dir(&task_link),
                Err(PathPolicyError::ForbiddenPath(_))
            ));
            assert!(matches!(
                fixture
                    .policy
                    .resolve_task_artifact(&task_link, 0, &TaskArtifactKind::Manifest),
                Err(PathPolicyError::ForbiddenPath(_))
            ));
            assert!(matches!(
                fixture
                    .policy
                    .open_task_artifact_file(&task_link, 0, &TaskArtifactKind::Manifest),
                Err(PathPolicyError::ForbiddenPath(_))
            ));

            fs::remove_file(&manifest_a).unwrap();
            std::os::unix::fs::symlink(&manifest_b, &manifest_a).unwrap();
            assert!(matches!(
                fixture
                    .policy
                    .resolve_task_artifact(&task_a, 0, &TaskArtifactKind::Manifest),
                Err(PathPolicyError::ForbiddenPath(_))
            ));
            assert!(matches!(
                fixture
                    .policy
                    .open_task_artifact_file(&task_a, 0, &TaskArtifactKind::Manifest),
                Err(PathPolicyError::ForbiddenPath(_))
            ));
        }
    }

    #[test]
    fn subtitle_write_concurrent() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let fixture = Fixture::new();
        let target = fixture.path("out/concurrent.srt");
        let base_rev = fixture
            .policy
            .atomic_write_subtitle_with_revision(&target, "base", None)
            .unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for content in ["save-A", "save-B"] {
            let policy = fixture.policy.clone();
            let target = target.clone();
            let rev = base_rev.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                policy.atomic_write_subtitle_with_revision(&target, content, Some(&rev))
            }));
        }
        let mut winners = Vec::new();
        let mut conflicts = 0usize;
        for handle in handles {
            match handle.join().unwrap() {
                Ok(rev) => winners.push(rev),
                Err(PathPolicyError::RevisionConflict(_)) => conflicts += 1,
                Err(other) => panic!("并发版本保存出现意外错误：{other:?}"),
            }
        }
        assert_eq!(winners.len(), 1);
        assert_eq!(conflicts, 1);
        let disk = fs::read(&target).unwrap();
        assert_eq!(compute_bytes_revision(&disk), winners[0]);
        assert!(matches!(
            fs::read_to_string(&target).unwrap().as_str(),
            "save-A" | "save-B"
        ));

        let fresh = fixture.path("out/fresh.srt");
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for content in ["create-A", "create-B"] {
            let policy = fixture.policy.clone();
            let target = fresh.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                policy.atomic_write_subtitle_with_revision(&target, content, None)
            }));
        }
        let mut winners = Vec::new();
        let mut failures = 0usize;
        for handle in handles {
            match handle.join().unwrap() {
                Ok(rev) => winners.push(rev),
                Err(PathPolicyError::AlreadyExists(_))
                | Err(PathPolicyError::RevisionRequired(_))
                | Err(PathPolicyError::RevisionConflict(_)) => failures += 1,
                Err(other) => panic!("并发新建保存出现意外错误：{other:?}"),
            }
        }
        assert_eq!(winners.len(), 1);
        assert_eq!(failures, 1);
        let disk = fs::read(&fresh).unwrap();
        assert_eq!(compute_bytes_revision(&disk), winners[0]);
        assert!(matches!(
            fs::read_to_string(&fresh).unwrap().as_str(),
            "create-A" | "create-B"
        ));
        let leftovers: Vec<_> = fs::read_dir(fresh.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件：{leftovers:?}");

        // 提交前暂停钩子/屏障断言：提交前目标文件不存在，提交后首次可见即为完整内容。
        let staged = fixture.path("out/staged.srt");
        let staged_check = staged.clone();
        WRITE_BEFORE_COMMIT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                assert!(
                    !staged_check.exists(),
                    "原子新建提交前目标文件绝不能存在（不得暴露空文件或半写内容）"
                );
                let tmp_count = fs::read_dir(staged_check.parent().unwrap())
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
                    .count();
                assert_eq!(tmp_count, 1, "提交前应已写好同步临时文件");
            }));
        });
        let staged_rev = fixture
            .policy
            .atomic_write_subtitle_with_revision(&staged, "full-staged-content", None)
            .unwrap();
        assert_eq!(fs::read_to_string(&staged).unwrap(), "full-staged-content");
        assert_eq!(compute_file_revision(&staged).unwrap(), staged_rev);

        // 冲突时（提交前目标已由并发胜出方落盘），hard_link 原子失败且旧内容完整不变、无残留临时文件。
        let raced = fixture.path("out/raced.srt");
        let raced_check = raced.clone();
        WRITE_BEFORE_COMMIT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                assert!(!raced_check.exists());
                fs::write(&raced_check, b"existing-winner").unwrap();
            }));
        });
        let race_err = fixture
            .policy
            .atomic_write_subtitle_with_revision(&raced, "loser-content", None)
            .unwrap_err();
        assert!(matches!(race_err, PathPolicyError::AlreadyExists(_)));
        assert_eq!(fs::read_to_string(&raced).unwrap(), "existing-winner");
        let raced_leftovers: Vec<_> = fs::read_dir(raced.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            raced_leftovers.is_empty(),
            "冲突失败后不应残留临时文件：{raced_leftovers:?}"
        );
    }

    #[test]
    fn directory_identity_binding_prevents_swap_read_and_write_pollution() {
        use std::io::Read as _;

        let fixture = Fixture::new();

        // 1) 读取路径：校验通过并绑定父目录句柄后，若目录被替换为替代目录，读取必须拒绝，绝不返回替代目录内容。
        let read_dir = fixture.path("media/swap_read");
        let read_backup = fixture.path("media/swap_read_backup");
        let read_file = read_dir.join("sub.srt");
        fs::create_dir_all(&read_dir).unwrap();
        fs::write(&read_file, b"original-content").unwrap();

        let dir_for_hook = read_dir.clone();
        let backup_for_hook = read_backup.clone();
        READ_BEFORE_OPEN_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                fs::rename(&dir_for_hook, &backup_for_hook).unwrap();
                fs::create_dir_all(&dir_for_hook).unwrap();
                fs::write(dir_for_hook.join("sub.srt"), b"replacement-evil-content").unwrap();
            }));
        });
        let read_err = fixture
            .policy
            .open_external_read_subtitle(&read_file)
            .unwrap_err();
        assert!(
            matches!(read_err, PathPolicyError::ForbiddenPath(_)),
            "目录身份变化时必须拒绝读取：{read_err:?}"
        );

        // 也验证未发生目录替换时正常读取仍返回绑定句柄内容。
        let normal_read = fixture.write_file("media/normal_read/sub.srt", b"clean-sub");
        let (_, mut normal_handle) = fixture
            .policy
            .open_external_read_subtitle(&normal_read)
            .unwrap();
        let mut text = String::new();
        normal_handle.read_to_string(&mut text).unwrap();
        assert_eq!(text, "clean-sub");

        // 2) 写入路径与失败清理：写好临时文件后、提交前若父目录被替换为替代目录，
        // 写入必须失败，且替代目录内既无目标文件也无任何临时文件残留（失败清理只发生在原目录句柄内）。
        let write_dir = fixture.path("out/swap_write");
        let write_backup = fixture.path("out/swap_write_backup");
        let write_target = write_dir.join("out.srt");
        fs::create_dir_all(&write_dir).unwrap();

        let w_dir_hook = write_dir.clone();
        let w_backup_hook = write_backup.clone();
        WRITE_BEFORE_COMMIT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                fs::rename(&w_dir_hook, &w_backup_hook).unwrap();
                fs::create_dir_all(&w_dir_hook).unwrap();
                fs::write(w_dir_hook.join("sentinel.txt"), b"untouched").unwrap();
            }));
        });
        let write_err = fixture
            .policy
            .atomic_write_subtitle_with_revision(&write_target, "should-not-pollute", None)
            .unwrap_err();
        assert!(
            matches!(write_err, PathPolicyError::ForbiddenPath(_)),
            "目录身份变化时写入必须失败：{write_err:?}"
        );
        // 替代目录中只有 sentinel.txt，绝无 out.srt 或 .tmp 文件。
        let replacement_entries: Vec<String> = fs::read_dir(&write_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            replacement_entries,
            vec!["sentinel.txt".to_string()],
            "替代目录不得被写入或失败清理污染：{replacement_entries:?}"
        );
        // 原目录中的临时文件也已清理干净。
        let backup_tmps: Vec<String> = fs::read_dir(&write_backup)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            backup_tmps.is_empty(),
            "原目录中的临时文件也应已清理：{backup_tmps:?}"
        );
    }
}
