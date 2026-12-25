//! 持久化日志管线、动态脱敏与 tracing 接入底座。
//!
//! 本模块不依赖 Tauri / AppState：调用方通过 [`SecretRegistry`] 注入当前敏感串，
//! 日志在事件级完整构造后一次性脱敏，再进入有界队列异步写盘。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use tracing_subscriber::EnvFilter;

pub const DEFAULT_MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
pub const DEFAULT_MAX_BACKUPS: usize = 5;
pub const DEFAULT_QUEUE_CAPACITY: usize = 4096;
pub const MAX_QUERY_LIMIT: usize = 500;

const REDACTED: &str = "[REDACTED]";
const IMAGE_DATA_OMITTED: &str = "[IMAGE_DATA_OMITTED]";
const DEFAULT_LOG_FILTER: &str = "ocr_core=info,ocr_desktop=info,ocr_desktop_lib=info,warn";
const APP_LOG_FILE: &str = "app.jsonl";
const PANIC_LOG_FILE: &str = "panic.log";
const LOG_ID_META_FILE: &str = "log_id.meta";
const ID_RESERVE_BLOCK: u64 = 1024;
const TRUNCATED_SUFFIX: &str = "...[truncated]";
const MAX_RETAINED_PREV_GENERATIONS: usize = 2;
const SENSITIVE_FIELD_MARKERS: [&str; 6] = [
    "authorization",
    "apikey",
    "credential",
    "password",
    "secret",
    "token",
];

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 不可变密钥快照：仅在读锁下克隆 `Arc`，避免日志热路径持有业务锁。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretSnapshot {
    pub secrets: Vec<String>,
    patterns: Vec<SecretPattern>,
}

impl SecretSnapshot {
    fn max_secret_len(&self) -> usize {
        self.patterns
            .iter()
            .map(|pattern| pattern.text.len())
            .chain(self.secrets.iter().map(String::len))
            .max()
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SecretPattern {
    text: String,
    percent_hex_fold: bool,
}

#[derive(Debug, Default)]
struct SecretGenerationHistory {
    current: Vec<String>,
    previous: Vec<Vec<String>>,
}

impl SecretGenerationHistory {
    fn clean(raw: Vec<String>) -> Vec<String> {
        let mut cleaned = Vec::new();
        for secret in raw {
            if secret.len() < 4 || cleaned.iter().any(|existing| existing == &secret) {
                continue;
            }
            cleaned.push(secret);
        }
        cleaned
    }

    fn update(&mut self, raw: Vec<String>) {
        let cleaned = Self::clean(raw);
        if cleaned == self.current {
            return;
        }
        if !self.current.is_empty() {
            let old = std::mem::take(&mut self.current);
            self.previous.insert(0, old);
            self.previous.truncate(MAX_RETAINED_PREV_GENERATIONS);
        }
        self.current = cleaned;
    }

    fn effective_iter(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.current)
            .chain(self.previous.iter())
            .flat_map(|generation| generation.iter())
    }
}

#[derive(Debug, Default)]
struct SecretState {
    settings: SecretGenerationHistory,
    extra: SecretGenerationHistory,
}

/// 动态敏感值登记表：settings / extra 两个槽位在同一把写锁下串行更新，
/// 重复读侧只克隆不可变 `Arc<SecretSnapshot>`。
#[derive(Debug, Default)]
pub struct SecretRegistry {
    write_state: Mutex<SecretState>,
    snapshot: RwLock<Arc<SecretSnapshot>>,
}

impl SecretRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前不可变快照（临界区只做 `Arc::clone`）。
    pub fn snapshot(&self) -> Arc<SecretSnapshot> {
        self.snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 兼容入口：更新设置槽位的当前代密钥。
    pub fn update(&self, current_secrets: Vec<String>) {
        self.update_settings_secrets(current_secrets);
    }

    /// 更新设置槽位的当前代密钥；历史代按有界窗口独立保留。
    pub fn update_settings_secrets(&self, current_secrets: Vec<String>) {
        let mut state = self
            .write_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.settings.update(current_secrets);
        self.publish_locked(&state);
    }

    /// 更新额外槽位的当前代密钥，与 settings 槽位共享同一串行写锁。
    pub fn update_extra_secrets(&self, current_secrets: Vec<String>) {
        let mut state = self
            .write_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.extra.update(current_secrets);
        self.publish_locked(&state);
    }

    fn publish_locked(&self, state: &SecretState) {
        let next = Arc::new(build_secret_snapshot(state));
        *self
            .snapshot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
    }

    /// 对完整字符串执行一次性脱敏：
    /// - 登记簿中的敏感值及其 URL 编码变体替换为 `[REDACTED]`；
    /// - `Authorization: Bearer <token>`（大小写不敏感）中的 token 替换为 `[REDACTED]`；
    /// - `data:image/...;base64,...` 片段替换为 `[IMAGE_DATA_OMITTED]`；
    /// - 所有命中区间先合并重叠/相邻部分，再统一替换，避免重叠匹配残留尾串。
    pub fn redact(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let snapshot = self.snapshot();
        let mut intervals = Vec::new();
        for pattern in &snapshot.patterns {
            collect_pattern_intervals(text, pattern, RedactionKind::Redacted, &mut intervals);
        }
        collect_header_intervals(text, &mut intervals);
        if intervals.is_empty() {
            return text.to_string();
        }
        let merged = merge_intervals(intervals);
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0usize;
        for interval in merged {
            if cursor < interval.start {
                out.push_str(&text[cursor..interval.start]);
            }
            match interval.kind {
                RedactionKind::Redacted => out.push_str(REDACTED),
                RedactionKind::ImageData => out.push_str(IMAGE_DATA_OMITTED),
            }
            cursor = cursor.max(interval.end);
        }
        if cursor < text.len() {
            out.push_str(&text[cursor..]);
        }
        out
    }

    /// 有界前缀脱敏：只接触 `&input[..scan_end]`，返回（脱敏后的前缀文本，原始输入是否在
    /// `max_prefix_bytes` 处被截断）。任何起点 `< prefix_end` 的敏感匹配（含跨边界匹配）
    /// 都会被完整替换；任何起点 `>= prefix_end` 的原始字节都不会进入输出。
    pub fn redact_bounded_prefix(&self, input: &str, max_prefix_bytes: usize) -> (String, bool) {
        if input.is_empty() {
            return (String::new(), false);
        }
        let snapshot = self.snapshot();
        let prefix_end = floor_char_boundary(input, max_prefix_bytes.min(input.len()));
        let truncated = prefix_end < input.len();
        if prefix_end == 0 {
            return (String::new(), truncated);
        }
        let lookahead = snapshot.max_secret_len().max(64);
        let scan_end = ceil_char_boundary(input, prefix_end.saturating_add(lookahead));
        let scan_slice = &input[..scan_end];
        let mut intervals = Vec::new();
        for pattern in &snapshot.patterns {
            collect_pattern_intervals(scan_slice, pattern, RedactionKind::Redacted, &mut intervals);
        }
        collect_header_intervals(scan_slice, &mut intervals);
        if intervals.is_empty() {
            return (input[..prefix_end].to_string(), truncated);
        }
        let merged = merge_intervals(intervals);
        let mut out = String::with_capacity(prefix_end);
        let mut cursor = 0usize;
        for interval in merged {
            if interval.start >= prefix_end {
                break;
            }
            if cursor < interval.start {
                out.push_str(&input[cursor..interval.start]);
            }
            match interval.kind {
                RedactionKind::Redacted => out.push_str(REDACTED),
                RedactionKind::ImageData => out.push_str(IMAGE_DATA_OMITTED),
            }
            cursor = cursor.max(interval.end);
            if cursor >= prefix_end {
                break;
            }
        }
        if cursor < prefix_end {
            out.push_str(&input[cursor..prefix_end]);
        }
        (out, truncated)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedactionKind {
    Redacted,
    ImageData,
}

#[derive(Debug, Clone, Copy)]
struct RedactionInterval {
    start: usize,
    end: usize,
    kind: RedactionKind,
}

fn build_secret_snapshot(state: &SecretState) -> SecretSnapshot {
    let mut secrets = Vec::new();
    for slot in [&state.settings, &state.extra] {
        for secret in slot.effective_iter() {
            if !secrets.iter().any(|existing| existing == secret) {
                secrets.push(secret.clone());
            }
        }
    }
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut patterns = Vec::new();
    for secret in &secrets {
        push_unique_pattern(
            &mut patterns,
            SecretPattern {
                text: secret.clone(),
                percent_hex_fold: false,
            },
        );
        let encoded = percent_encode(secret);
        if encoded != *secret {
            push_unique_pattern(
                &mut patterns,
                SecretPattern {
                    text: encoded,
                    percent_hex_fold: true,
                },
            );
        }
    }
    SecretSnapshot { secrets, patterns }
}

fn push_unique_pattern(patterns: &mut Vec<SecretPattern>, pattern: SecretPattern) {
    if !pattern.text.is_empty() && !patterns.iter().any(|existing| existing == &pattern) {
        patterns.push(pattern);
    }
}

fn percent_encode(text: &str) -> String {
    const UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(UPPER[(byte >> 4) as usize] as char);
            out.push(UPPER[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn collect_pattern_intervals(
    text: &str,
    pattern: &SecretPattern,
    kind: RedactionKind,
    intervals: &mut Vec<RedactionInterval>,
) {
    if pattern.text.is_empty() {
        return;
    }
    let mut search_from = 0usize;
    while search_from < text.len() {
        let relative = if pattern.percent_hex_fold {
            find_percent_encoded(&text.as_bytes()[search_from..], pattern.text.as_bytes())
        } else {
            text[search_from..].find(&pattern.text)
        };
        let Some(relative) = relative else {
            break;
        };
        let start = search_from + relative;
        let end = start + pattern.text.len();
        intervals.push(RedactionInterval { start, end, kind });
        let step = text[start..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
        search_from = start + step;
    }
}

fn find_percent_encoded(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| matches_percent_encoded(window, needle))
}

fn matches_percent_encoded(haystack: &[u8], needle: &[u8]) -> bool {
    let mut index = 0usize;
    while index < needle.len() {
        if needle[index] == b'%'
            && index + 2 < needle.len()
            && needle[index + 1].is_ascii_hexdigit()
            && needle[index + 2].is_ascii_hexdigit()
        {
            if haystack[index] != b'%'
                || !haystack[index + 1].eq_ignore_ascii_case(&needle[index + 1])
                || !haystack[index + 2].eq_ignore_ascii_case(&needle[index + 2])
            {
                return false;
            }
            index += 3;
        } else {
            if haystack[index] != needle[index] {
                return false;
            }
            index += 1;
        }
    }
    true
}

fn collect_header_intervals(text: &str, intervals: &mut Vec<RedactionInterval>) {
    let lower = text.to_ascii_lowercase();
    let mut search_from = 0usize;
    while search_from < lower.len() {
        let Some(relative) = lower[search_from..].find("authorization") else {
            break;
        };
        let index = search_from + relative;
        if let Some((consumed, token_start)) = match_auth_bearer(&text[index..]) {
            intervals.push(RedactionInterval {
                start: index + token_start,
                end: index + consumed,
                kind: RedactionKind::Redacted,
            });
        }
        search_from = index + 1;
    }
    let mut search_from = 0usize;
    while search_from < lower.len() {
        let Some(relative) = lower[search_from..].find("data:image/") else {
            break;
        };
        let index = search_from + relative;
        if let Some(consumed) = match_image_data(&text[index..]) {
            intervals.push(RedactionInterval {
                start: index,
                end: index + consumed,
                kind: RedactionKind::ImageData,
            });
            search_from = index + consumed;
        } else {
            search_from = index + 1;
        }
    }
}

fn merge_intervals(mut intervals: Vec<RedactionInterval>) -> Vec<RedactionInterval> {
    intervals.sort_by_key(|interval| (interval.start, interval.end));
    let mut merged: Vec<RedactionInterval> = Vec::new();
    for interval in intervals {
        if let Some(last) = merged.last_mut() {
            if interval.start <= last.end {
                if interval.start == last.start && interval.kind == RedactionKind::ImageData {
                    last.kind = RedactionKind::ImageData;
                }
                if interval.end > last.end {
                    last.end = interval.end;
                }
                continue;
            }
        }
        merged.push(interval);
    }
    merged
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn starts_with_ascii_ci(text: &str, prefix: &str) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let hay = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

fn is_base64_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')
}

fn match_image_data(text: &str) -> Option<usize> {
    const PREFIX: &str = "data:image/";
    const BASE64_MARKER: &str = ";base64,";
    if !starts_with_ascii_ci(text, PREFIX) {
        return None;
    }
    let after_prefix = text.get(PREFIX.len()..)?;
    let marker_index = find_ascii_ci(after_prefix, BASE64_MARKER)?;
    let payload_start = PREFIX.len() + marker_index + BASE64_MARKER.len();
    let bytes = text.as_bytes();
    let mut end = payload_start;
    while end < bytes.len() && is_base64_byte(bytes[end]) {
        end += 1;
    }
    if end == payload_start {
        None
    } else {
        Some(end)
    }
}

fn is_bearer_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b':')
}

fn match_auth_bearer(text: &str) -> Option<(usize, usize)> {
    const HEADER: &str = "authorization";
    const SCHEME: &str = "bearer";
    if !starts_with_ascii_ci(text, HEADER) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut index = HEADER.len();
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
        index += 1;
    }
    if bytes.get(index) != Some(&b':') {
        return None;
    }
    index += 1;
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
        index += 1;
    }
    let rest = text.get(index..)?;
    if !starts_with_ascii_ci(rest, SCHEME) {
        return None;
    }
    index += SCHEME.len();
    let whitespace_start = index;
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
        index += 1;
    }
    if index == whitespace_start {
        return None;
    }
    let token_start = index;
    while index < bytes.len() && is_bearer_token_byte(bytes[index]) {
        index += 1;
    }
    if index == token_start {
        None
    } else {
        Some((index, token_start))
    }
}

/// 持久化日志条目：单行 JSONL 存储。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedLogRecord {
    pub id: u64,
    pub ts_ms: u64,
    pub level: String,
    pub target: String,
    pub source: String,
    pub task_id: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogPipelineStats {
    pub dropped_count: u64,
    pub write_error_count: u64,
    pub log_dir: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileLogQuery {
    pub level: Option<String>,
    pub task_id: Option<String>,
    pub keyword: Option<String>,
    pub since_id: Option<u64>,
    pub limit: Option<usize>,
}

struct AdmissionState {
    closed: bool,
    next_id: Option<u64>,
    reserved_until: u64,
    sender: Option<SyncSender<PersistedLogRecord>>,
}

struct PipelineInner {
    log_dir: PathBuf,
    max_file_bytes: u64,
    max_backups: usize,
    id_reserve_block: u64,
    secrets: Arc<SecretRegistry>,
    admission: Mutex<AdmissionState>,
    dropped_count: AtomicU64,
    write_error_count: Arc<AtomicU64>,
    rotation_lock: Arc<Mutex<()>>,
    writer_done: Arc<(Mutex<bool>, Condvar)>,
    writer_handle: Mutex<Option<JoinHandle<()>>>,
    #[cfg(test)]
    write_fail_next: Arc<AtomicBool>,
}

#[cfg(test)]
std::thread_local! {
    static FAIL_NEXT_ID_RESERVATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn fail_next_id_reservation_for_test() {
    FAIL_NEXT_ID_RESERVATION.with(|flag| flag.set(true));
}

/// 可克隆的轻量日志管线句柄。
#[derive(Clone)]
pub struct LogPipeline {
    inner: Arc<PipelineInner>,
}

impl LogPipeline {
    pub fn start(
        log_dir: PathBuf,
        max_file_bytes: u64,
        max_backups: usize,
        secrets: Arc<SecretRegistry>,
    ) -> Self {
        Self::start_with_reserve_block(
            log_dir,
            max_file_bytes,
            max_backups,
            secrets,
            ID_RESERVE_BLOCK,
        )
    }

    pub(crate) fn start_with_reserve_block(
        log_dir: PathBuf,
        max_file_bytes: u64,
        max_backups: usize,
        secrets: Arc<SecretRegistry>,
        id_reserve_block: u64,
    ) -> Self {
        let id_reserve_block = id_reserve_block.max(1);
        let _ = fs::create_dir_all(&log_dir);
        let (next_id, reserved_until) = initial_admission_ids(&log_dir, id_reserve_block);
        let (sender, receiver) = mpsc::sync_channel(DEFAULT_QUEUE_CAPACITY);
        let write_error_count = Arc::new(AtomicU64::new(0));
        let writer_done = Arc::new((Mutex::new(false), Condvar::new()));
        let rotation_lock = Arc::new(Mutex::new(()));
        #[cfg(test)]
        let write_fail_next = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let writer_write_fail_next = Some(Arc::clone(&write_fail_next));
        #[cfg(not(test))]
        let writer_write_fail_next: Option<Arc<AtomicBool>> = None;

        let writer_error_count = Arc::clone(&write_error_count);
        let writer_done_for_thread = Arc::clone(&writer_done);
        let writer_rotation_lock = Arc::clone(&rotation_lock);
        let writer_log_dir = log_dir.clone();
        let spawn_result = std::thread::Builder::new()
            .name("ocr-log-writer".to_string())
            .spawn(move || {
                writer_loop(
                    receiver,
                    writer_log_dir,
                    max_file_bytes,
                    max_backups,
                    writer_error_count,
                    writer_rotation_lock,
                    writer_done_for_thread,
                    writer_write_fail_next,
                );
            });
        let writer_handle = match spawn_result {
            Ok(handle) => Some(handle),
            Err(_) => {
                write_error_count.fetch_add(1, Ordering::Relaxed);
                let (lock, _) = &*writer_done;
                *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
                None
            }
        };

        Self {
            inner: Arc::new(PipelineInner {
                log_dir,
                max_file_bytes,
                max_backups,
                id_reserve_block,
                secrets,
                admission: Mutex::new(AdmissionState {
                    closed: false,
                    next_id,
                    reserved_until,
                    sender: Some(sender),
                }),
                dropped_count: AtomicU64::new(0),
                write_error_count,
                rotation_lock,
                writer_done,
                writer_handle: Mutex::new(writer_handle),
                #[cfg(test)]
                write_fail_next,
            }),
        }
    }

    /// 无目录、无后台线程、不写盘的内存占位管线，仅分配单调递增 ID。
    pub fn noop(secrets: Arc<SecretRegistry>) -> Self {
        Self {
            inner: Arc::new(PipelineInner {
                log_dir: PathBuf::new(),
                max_file_bytes: u64::MAX,
                max_backups: 0,
                id_reserve_block: ID_RESERVE_BLOCK,
                secrets,
                admission: Mutex::new(AdmissionState {
                    closed: false,
                    next_id: Some(1),
                    reserved_until: u64::MAX,
                    sender: None,
                }),
                dropped_count: AtomicU64::new(0),
                write_error_count: Arc::new(AtomicU64::new(0)),
                rotation_lock: Arc::new(Mutex::new(())),
                writer_done: Arc::new((Mutex::new(true), Condvar::new())),
                writer_handle: Mutex::new(None),
                #[cfg(test)]
                write_fail_next: Arc::new(AtomicBool::new(false)),
            }),
        }
    }

    pub fn next_event_id(&self) -> Option<u64> {
        let mut state = self
            .inner
            .admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.allocate_log_id(&mut state).ok()
    }

    pub fn secrets(&self) -> &Arc<SecretRegistry> {
        &self.inner.secrets
    }

    /// 记录应用日志：构造完整条目并一次性脱敏，再在准入边界内原子分配 ID 并入队。
    /// 若 ID 块预留失败则返回 `None`，禁止向下游发布 `id = 0` 哨兵事件。
    pub fn record_app_log(
        &self,
        level: &str,
        task_id: Option<String>,
        message: &str,
    ) -> Option<PersistedLogRecord> {
        let secrets = &self.inner.secrets;
        let prepared = PersistedLogRecord {
            id: 0,
            ts_ms: now_ms(),
            level: normalize_level(level),
            target: "ocr_desktop".to_string(),
            source: "app".to_string(),
            task_id: task_id.map(|id| secrets.redact(&id)),
            message: secrets.redact(message),
        };
        self.submit_prepared(prepared)
    }

    fn record_tracing_log(
        &self,
        level: &str,
        target: String,
        task_id: Option<String>,
        message: String,
    ) -> Option<PersistedLogRecord> {
        let prepared = PersistedLogRecord {
            id: 0,
            ts_ms: now_ms(),
            level: level.to_string(),
            target,
            source: "tracing".to_string(),
            task_id,
            message,
        };
        self.submit_prepared(prepared)
    }

    fn allocate_log_id(&self, state: &mut AdmissionState) -> Result<u64, ()> {
        let Some(current_next) = state.next_id else {
            self.inner.write_error_count.fetch_add(1, Ordering::Relaxed);
            return Err(());
        };
        if current_next > state.reserved_until {
            match reserve_log_id_block(
                &self.inner.log_dir,
                current_next,
                self.inner.id_reserve_block,
            ) {
                Ok((next_id, reserved_until)) => {
                    state.next_id = Some(next_id);
                    state.reserved_until = reserved_until;
                }
                Err(_) => {
                    self.inner.write_error_count.fetch_add(1, Ordering::Relaxed);
                    return Err(());
                }
            }
        }
        let Some(id) = state.next_id else {
            self.inner.write_error_count.fetch_add(1, Ordering::Relaxed);
            return Err(());
        };
        state.next_id = id.checked_add(1);
        Ok(id)
    }

    fn submit_prepared(&self, mut record: PersistedLogRecord) -> Option<PersistedLogRecord> {
        let max_file_bytes = self.inner.max_file_bytes;
        let mut state = self
            .inner
            .admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            self.inner.dropped_count.fetch_add(1, Ordering::Relaxed);
            let id = self.allocate_log_id(&mut state).ok()?;
            record.id = id;
            return Some(record);
        }
        let Ok(id) = self.allocate_log_id(&mut state) else {
            self.inner.dropped_count.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        record.id = id;
        if !fit_record_to_size(&mut record, max_file_bytes) {
            self.inner.dropped_count.fetch_add(1, Ordering::Relaxed);
            return Some(record);
        }
        let Some(sender) = state.sender.as_ref() else {
            return Some(record);
        };
        if sender.try_send(record.clone()).is_err() {
            self.inner.dropped_count.fetch_add(1, Ordering::Relaxed);
        }
        Some(record)
    }

    /// 在准入边界内原子关闭入队并丢弃 sender，等待后台线程排空已接受记录后退出。
    /// 持久化 ID 水位严格单调前进，退出时不回写低水位。
    pub fn flush_and_shutdown(&self, timeout: Duration) -> bool {
        {
            let mut state = self
                .inner
                .admission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closed = true;
            let sender = state.sender.take();
            drop(sender);
        }
        let (lock, condvar) = &*self.inner.writer_done;
        let finished = {
            let guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (guard, _) = condvar
                .wait_timeout_while(guard, timeout, |done| !*done)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard
        };
        if finished {
            let handle = self
                .inner
                .writer_handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(handle) = handle {
                let _ = handle.join();
            }
        }
        finished
    }

    pub fn stats(&self) -> LogPipelineStats {
        LogPipelineStats {
            dropped_count: self.inner.dropped_count.load(Ordering::Relaxed),
            write_error_count: self.inner.write_error_count.load(Ordering::Relaxed),
            log_dir: self.inner.log_dir.clone(),
        }
    }

    #[cfg(test)]
    fn fail_next_write(&self) {
        self.inner.write_fail_next.store(true, Ordering::SeqCst);
    }

    /// 读取轮转归档与当前日志：按 id 去重升序排序后应用过滤与游标/窗口截断。
    ///
    /// 未指定 `since_id` 时返回匹配项中最新的 `limit` 条；指定 `since_id` 时作为
    /// 增量游标，返回 `id > since_id` 的最早 `limit` 条。
    pub fn query_file_logs(&self, filter: &FileLogQuery) -> Vec<PersistedLogRecord> {
        let limit = filter.limit.unwrap_or(MAX_QUERY_LIMIT).min(MAX_QUERY_LIMIT);
        if limit == 0 {
            return Vec::new();
        }
        self.query_file_logs_inner(filter, None).0
    }

    /// 先对每条文件日志执行脱敏，再按级别、任务、关键词与游标过滤，最后应用 `limit` 窗口，
    /// 并返回是否仍有更多匹配记录。
    pub fn query_file_logs_redacted(
        &self,
        filter: &FileLogQuery,
        registry: &SecretRegistry,
    ) -> (Vec<PersistedLogRecord>, bool) {
        self.query_file_logs_inner(filter, Some(registry))
    }

    fn query_file_logs_inner(
        &self,
        filter: &FileLogQuery,
        registry: Option<&SecretRegistry>,
    ) -> (Vec<PersistedLogRecord>, bool) {
        let limit = filter.limit.unwrap_or(MAX_QUERY_LIMIT).min(MAX_QUERY_LIMIT);
        if self.inner.log_dir.as_os_str().is_empty() {
            return (Vec::new(), false);
        }
        let keyword_lower = filter
            .keyword
            .as_deref()
            .filter(|keyword| !keyword.is_empty())
            .map(str::to_lowercase);
        let level_filter = filter
            .level
            .as_deref()
            .map(str::trim)
            .filter(|level| !level.is_empty());
        let cursor_mode = filter.since_id.is_some();

        let files: Vec<File> = {
            let _rotation_guard = self
                .inner
                .rotation_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut files = Vec::with_capacity(self.inner.max_backups + 1);
            for index in (1..=self.inner.max_backups).rev() {
                if let Ok(file) = File::open(self.inner.log_dir.join(format!("app.{index}.jsonl")))
                {
                    files.push(file);
                }
            }
            if let Ok(file) = File::open(self.inner.log_dir.join(APP_LOG_FILE)) {
                files.push(file);
            }
            files
        };

        let mut by_id: BTreeMap<u64, PersistedLogRecord> = BTreeMap::new();
        for file in files {
            let mut reader = BufReader::new(file);
            let mut buffer = Vec::new();
            loop {
                buffer.clear();
                match reader.read_until(b'\n', &mut buffer) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
                let Ok(line) = std::str::from_utf8(&buffer) else {
                    continue;
                };
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(record) = serde_json::from_str::<PersistedLogRecord>(line) else {
                    continue;
                };
                by_id.entry(record.id).or_insert(record);
            }
        }

        let mut filtered = by_id.into_values().filter_map(|mut record| {
            if let Some(registry) = registry {
                record.level = registry.redact(&record.level);
                record.target = registry.redact(&record.target);
                record.source = registry.redact(&record.source);
                record.task_id = record.task_id.map(|value| registry.redact(&value));
                record.message = registry.redact(&record.message);
            }
            if let Some(level) = level_filter {
                if !record.level.eq_ignore_ascii_case(level) {
                    return None;
                }
            }
            if let Some(task_id) = filter.task_id.as_deref() {
                if record.task_id.as_deref() != Some(task_id) {
                    return None;
                }
            }
            if let Some(since_id) = filter.since_id {
                if record.id <= since_id {
                    return None;
                }
            }
            if let Some(keyword) = &keyword_lower {
                if !record.message.to_lowercase().contains(keyword) {
                    return None;
                }
            }
            Some(record)
        });

        if limit == 0 {
            let has_more = filtered.next().is_some();
            return (Vec::new(), has_more);
        }

        if cursor_mode {
            let selected: Vec<PersistedLogRecord> = filtered.by_ref().take(limit).collect();
            let has_more = filtered.next().is_some();
            (selected, has_more)
        } else {
            let mut records: VecDeque<PersistedLogRecord> = VecDeque::with_capacity(limit.min(64));
            let mut has_more = false;
            for record in filtered {
                if records.len() == limit {
                    records.pop_front();
                    has_more = true;
                }
                records.push_back(record);
            }
            (records.into_iter().collect(), has_more)
        }
    }
}

fn normalize_log_dir_key(log_dir: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut current = Some(log_dir);
    while let Some(path) = current {
        if let Ok(canon) = fs::canonicalize(path) {
            let mut result = canon;
            for component in missing.into_iter().rev() {
                result.push(component);
            }
            return result;
        }
        match (path.file_name(), path.parent()) {
            (Some(name), Some(parent)) if !parent.as_os_str().is_empty() => {
                missing.push(name.to_os_string());
                current = Some(parent);
            }
            _ => break,
        }
    }
    log_dir.to_path_buf()
}

fn with_dir_lock<T>(log_dir: &Path, f: impl FnOnce() -> T) -> T {
    static DIR_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let registry = DIR_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let key = normalize_log_dir_key(log_dir);
    let lock = {
        let mut map = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
    };
    let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    f()
}

fn initial_admission_ids(log_dir: &Path, reserve_block: u64) -> (Option<u64>, u64) {
    match reserve_log_id_block(log_dir, 1, reserve_block) {
        Ok((next_id, reserved_until)) => (Some(next_id), reserved_until),
        Err(_) => (Some(1), 0),
    }
}

fn read_log_id_meta(log_dir: &Path) -> io::Result<Option<u64>> {
    match fs::read_to_string(log_dir.join(LOG_ID_META_FILE)) {
        Ok(content) => {
            let trimmed = content.trim();
            let val = trimmed.parse::<u128>().map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid log_id.meta: {err}"),
                )
            })?;
            if val == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "log_id.meta value must be >= 1",
                ));
            }
            u64::try_from(val)
                .map(Some)
                .map_err(|_| io::Error::other("log id space exhausted"))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn reserve_log_id_block(
    log_dir: &Path,
    requested_next_id: u64,
    block: u64,
) -> io::Result<(u64, u64)> {
    #[cfg(test)]
    if FAIL_NEXT_ID_RESERVATION.with(|flag| flag.replace(false)) {
        return Err(io::Error::other("injected log id reservation failure"));
    }
    if log_dir.as_os_str().is_empty() {
        return Ok((requested_next_id.max(1), u64::MAX));
    }
    with_dir_lock(log_dir, || {
        let persisted_next = read_log_id_meta(log_dir)?.unwrap_or(0);
        let scanned_next =
            scan_next_log_id(log_dir).ok_or_else(|| io::Error::other("log id space exhausted"))?;
        let next_id = requested_next_id
            .max(scanned_next)
            .max(persisted_next)
            .max(1);
        let block = block.max(1);
        let reserved_until = next_id.saturating_add(block - 1);
        let next_unreserved = u128::from(reserved_until) + 1;
        write_log_id_meta(log_dir, next_unreserved)?;
        Ok((next_id, reserved_until))
    })
}

fn write_log_id_meta(log_dir: &Path, next_unreserved: u128) -> io::Result<()> {
    static META_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
    fs::create_dir_all(log_dir)?;
    let final_path = log_dir.join(LOG_ID_META_FILE);
    let seq = META_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = log_dir.join(format!(
        "{LOG_ID_META_FILE}.tmp-{}-{}-{}",
        std::process::id(),
        now_ms(),
        seq
    ));
    let write_result = (|| -> io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(format!("{next_unreserved}\n").as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, &final_path)?;
        #[cfg(unix)]
        {
            if let Ok(dir) = File::open(log_dir) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

fn scan_next_log_id(log_dir: &Path) -> Option<u64> {
    let mut max_id = 0u64;
    let Ok(entries) = fs::read_dir(log_dir) else {
        return Some(1);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let is_candidate =
            name == APP_LOG_FILE || (name.starts_with("app.") && name.ends_with(".jsonl"));
        if !is_candidate {
            continue;
        }
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            let Ok(line) = std::str::from_utf8(&buffer) else {
                continue;
            };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(record) = serde_json::from_str::<PersistedLogRecord>(line) {
                max_id = max_id.max(record.id);
            }
        }
    }
    max_id.checked_add(1)
}

fn jsonl_line_len(record: &PersistedLogRecord) -> Option<usize> {
    serde_json::to_string(record)
        .ok()
        .map(|line| line.len() + 1)
}

fn fit_record_to_size(record: &mut PersistedLogRecord, max_file_bytes: u64) -> bool {
    let max_bytes = usize::try_from(max_file_bytes).unwrap_or(usize::MAX);
    let fits = |candidate: &PersistedLogRecord| {
        jsonl_line_len(candidate).is_some_and(|len| len <= max_bytes)
    };
    if fits(record) {
        return true;
    }
    let original = std::mem::take(&mut record.message);
    if !fits(record) {
        return false;
    }
    let boundaries: Vec<usize> = original
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(original.len()))
        .collect();
    let char_count = boundaries.len().saturating_sub(1);
    record.message = TRUNCATED_SUFFIX.to_string();
    if !fits(record) {
        record.message.clear();
        return true;
    }
    let mut low = 0usize;
    let mut high = char_count;
    let mut best = 0usize;
    while low <= high {
        let mid = low + (high - low) / 2;
        let candidate = format!("{}{}", &original[..boundaries[mid]], TRUNCATED_SUFFIX);
        record.message = candidate;
        if fits(record) {
            best = mid;
            low = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            high = mid - 1;
        }
    }
    record.message = format!("{}{}", &original[..boundaries[best]], TRUNCATED_SUFFIX);
    true
}

fn normalize_level(level: &str) -> String {
    match level.trim().to_ascii_lowercase().as_str() {
        "warn" | "warning" => "WARN",
        "error" => "ERROR",
        "debug" | "trace" => "DEBUG",
        _ => "INFO",
    }
    .to_string()
}

fn normalize_tracing_level(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "ERROR",
        Level::WARN => "WARN",
        Level::INFO => "INFO",
        Level::DEBUG | Level::TRACE => "DEBUG",
    }
}

#[allow(clippy::too_many_arguments)]
fn writer_loop(
    receiver: Receiver<PersistedLogRecord>,
    log_dir: PathBuf,
    max_file_bytes: u64,
    max_backups: usize,
    write_error_count: Arc<AtomicU64>,
    rotation_lock: Arc<Mutex<()>>,
    writer_done: Arc<(Mutex<bool>, Condvar)>,
    write_fail_next: Option<Arc<AtomicBool>>,
) {
    let mut writer = FileWriter::new(log_dir, max_file_bytes, max_backups, rotation_lock);
    while let Ok(record) = receiver.recv() {
        if let Some(flag) = write_fail_next.as_ref() {
            if flag.swap(false, Ordering::SeqCst) {
                write_error_count.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        }
        if writer.write_record(&record).is_err() {
            write_error_count.fetch_add(1, Ordering::Relaxed);
        }
    }
    drop(writer);
    let (lock, condvar) = &*writer_done;
    *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
    condvar.notify_all();
}

struct FileWriter {
    log_dir: PathBuf,
    max_file_bytes: u64,
    max_backups: usize,
    rotation_lock: Arc<Mutex<()>>,
    file: Option<File>,
    current_size: u64,
}

impl FileWriter {
    fn new(
        log_dir: PathBuf,
        max_file_bytes: u64,
        max_backups: usize,
        rotation_lock: Arc<Mutex<()>>,
    ) -> Self {
        Self {
            log_dir,
            max_file_bytes,
            max_backups,
            rotation_lock,
            file: None,
            current_size: 0,
        }
    }

    fn write_record(&mut self, record: &PersistedLogRecord) -> io::Result<()> {
        let mut line = serde_json::to_string(record).map_err(io::Error::other)?;
        line.push('\n');
        let line_bytes = line.as_bytes();
        if line_bytes.len() as u64 > self.max_file_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "log record exceeds max_file_bytes",
            ));
        }
        fs::create_dir_all(&self.log_dir)?;
        if self.file.is_none() {
            let rotation_lock = Arc::clone(&self.rotation_lock);
            let _guard = rotation_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.open_current()?;
        }
        if self.current_size > 0
            && self.current_size.saturating_add(line_bytes.len() as u64) > self.max_file_bytes
        {
            let rotation_lock = Arc::clone(&self.rotation_lock);
            let _guard = rotation_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.rotate()?;
            self.open_current()?;
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("log file not open"))?;
        if let Err(err) = file.write_all(line_bytes) {
            self.file = None;
            self.current_size = 0;
            return Err(err);
        }
        self.current_size = self.current_size.saturating_add(line_bytes.len() as u64);
        Ok(())
    }

    fn open_current(&mut self) -> io::Result<()> {
        let path = self.log_dir.join(APP_LOG_FILE);
        let mut options = OpenOptions::new();
        options.create(true).read(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        let mut size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        if size > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                if size.saturating_add(1) <= self.max_file_bytes {
                    file.write_all(b"\n")?;
                    size = size.saturating_add(1);
                } else if self.max_backups > 0 {
                    self.file = None;
                    self.current_size = 0;
                    rotate_log_files(&self.log_dir, self.max_backups)?;
                    return self.open_current();
                } else {
                    size = truncate_unterminated_tail(&mut file, size)?;
                }
            }
        }
        self.file = Some(file);
        self.current_size = size;
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        self.current_size = 0;
        rotate_log_files(&self.log_dir, self.max_backups)
    }
}

fn truncate_unterminated_tail(file: &mut File, size: u64) -> io::Result<u64> {
    const CHUNK_BYTES: u64 = 8192;
    let mut position = size;
    let mut buffer = Vec::new();
    while position > 0 {
        let read_len = position.min(CHUNK_BYTES);
        let start = position - read_len;
        file.seek(SeekFrom::Start(start))?;
        buffer.resize(read_len as usize, 0);
        file.read_exact(&mut buffer)?;
        if let Some(offset) = buffer.iter().rposition(|&byte| byte == b'\n') {
            let keep = start + offset as u64 + 1;
            file.set_len(keep)?;
            file.seek(SeekFrom::End(0))?;
            return Ok(keep);
        }
        position = start;
    }
    file.set_len(0)?;
    file.seek(SeekFrom::End(0))?;
    Ok(0)
}

fn rotate_log_files(log_dir: &Path, max_backups: usize) -> io::Result<()> {
    if max_backups == 0 {
        return match fs::remove_file(log_dir.join(APP_LOG_FILE)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
    }
    let oldest = log_dir.join(format!("app.{max_backups}.jsonl"));
    match fs::remove_file(&oldest) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    for index in (1..max_backups).rev() {
        let from = log_dir.join(format!("app.{index}.jsonl"));
        let to = log_dir.join(format!("app.{}.jsonl", index + 1));
        match fs::rename(&from, &to) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    let from = log_dir.join(APP_LOG_FILE);
    match fs::rename(&from, log_dir.join("app.1.jsonl")) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub type ImportantLogCallback = Arc<dyn Fn(&PersistedLogRecord) + Send + Sync>;

fn is_sensitive_field(name: &str) -> bool {
    let normalized: String = name
        .chars()
        .filter(|ch| !matches!(ch, '_' | '-'))
        .collect::<String>()
        .to_ascii_lowercase();
    SENSITIVE_FIELD_MARKERS
        .iter()
        .any(|marker| normalized.contains(marker))
}

#[derive(Default)]
struct EventVisitor {
    message: Option<String>,
    task_id: Option<String>,
    fields: Vec<String>,
}

impl EventVisitor {
    fn start_field(&mut self, field: &Field) -> bool {
        let name = field.name();
        if !is_sensitive_field(name) {
            return false;
        }
        if name == "message" {
            self.message = Some(REDACTED.to_string());
        } else {
            self.fields.push(format!("{name}={REDACTED}"));
        }
        true
    }

    fn push_value(&mut self, name: &str, rendered: String) {
        if name == "message" {
            self.message = Some(rendered);
            return;
        }
        if name == "task_id" {
            self.task_id = Some(rendered.clone());
        }
        self.fields.push(format!("{name}={rendered}"));
    }
}

impl Visit for EventVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if self.start_field(field) {
            return;
        }
        self.push_value(field.name(), format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if self.start_field(field) {
            return;
        }
        self.push_value(field.name(), value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if self.start_field(field) {
            return;
        }
        self.push_value(field.name(), value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if self.start_field(field) {
            return;
        }
        self.push_value(field.name(), value.to_string());
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        if self.start_field(field) {
            return;
        }
        self.push_value(field.name(), value.to_string());
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        if self.start_field(field) {
            return;
        }
        self.push_value(field.name(), value.to_string());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        if self.start_field(field) {
            return;
        }
        self.push_value(field.name(), value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        if self.start_field(field) {
            return;
        }
        self.push_value(field.name(), value.to_string());
    }

    fn record_bytes(&mut self, field: &Field, value: &[u8]) {
        if self.start_field(field) {
            return;
        }
        self.push_value(field.name(), String::from_utf8_lossy(value).into_owned());
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        if self.start_field(field) {
            return;
        }
        self.push_value(field.name(), value.to_string());
    }
}

/// 将 `tracing` 事件采集、整体脱敏并写入持久化管线。
pub struct TracingLogLayer {
    pipeline: LogPipeline,
    on_important: Option<ImportantLogCallback>,
}

impl TracingLogLayer {
    pub fn new(pipeline: LogPipeline, on_important: Option<ImportantLogCallback>) -> Self {
        Self {
            pipeline,
            on_important,
        }
    }
}

impl<S> Layer<S> for TracingLogLayer
where
    S: Subscriber,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = EventVisitor::default();
        event.record(&mut visitor);
        let mut message = visitor.message.unwrap_or_default();
        if !visitor.fields.is_empty() {
            if !message.is_empty() {
                message.push(' ');
            }
            message.push_str(&visitor.fields.join(" "));
        }
        let secrets = self.pipeline.secrets();
        let message = secrets.redact(&message);
        let task_id = visitor.task_id.map(|task_id| secrets.redact(&task_id));
        let Some(record) = self.pipeline.record_tracing_log(
            normalize_tracing_level(event.metadata().level()),
            event.metadata().target().to_string(),
            task_id,
            message,
        ) else {
            return;
        };
        if record.level == "WARN" || record.level == "ERROR" {
            if let Some(callback) = &self.on_important {
                callback(&record);
            }
        }
    }
}

fn escape_panic_inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

fn format_panic_line(ts_ms: u64, thread: &str, location: &str, payload: &str) -> String {
    format!(
        "[{ts_ms}] [PANIC] thread={} location={} message={}",
        escape_panic_inline(thread),
        escape_panic_inline(location),
        escape_panic_inline(payload)
    )
}

fn build_panic_line(
    secrets: &SecretRegistry,
    ts_ms: u64,
    thread: &str,
    location: &str,
    payload: &str,
) -> String {
    let thread = secrets.redact(thread);
    let location = secrets.redact(location);
    let payload = secrets.redact(payload);
    format_panic_line(ts_ms, &thread, &location, &payload)
}

fn ensure_panic_permissions(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

fn append_panic_line_with<F>(log_dir: &Path, line: &str, set_permissions: &F) -> io::Result<()>
where
    F: Fn(&File) -> io::Result<()> + ?Sized,
{
    fs::create_dir_all(log_dir)?;
    let path = log_dir.join(PANIC_LOG_FILE);
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    set_permissions(&file)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
fn append_panic_line(log_dir: &Path, line: &str) -> io::Result<()> {
    append_panic_line_with(log_dir, line, &ensure_panic_permissions)
}

fn install_panic_hook_with<F>(log_dir: PathBuf, secrets: Arc<SecretRegistry>, set_permissions: F)
where
    F: Fn(&File) -> io::Result<()> + Send + Sync + 'static,
{
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|location| {
                format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            })
            .unwrap_or_else(|| "<unknown>".to_string());
        let payload = if let Some(payload) = info.payload().downcast_ref::<&str>() {
            (*payload).to_string()
        } else if let Some(payload) = info.payload().downcast_ref::<String>() {
            payload.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let thread = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_string();
        let line = build_panic_line(&secrets, now_ms(), &thread, &location, &payload);
        let _ = append_panic_line_with(&log_dir, &line, &set_permissions);
        previous(info);
    }));
}

/// 安装 panic hook：包装已有 hook，尽力以独立最小路径追加脱敏后的 panic 记录到
/// `<log_dir>/panic.log`，不等待后台队列或业务锁。
pub fn install_panic_hook(log_dir: PathBuf, secrets: Arc<SecretRegistry>) {
    install_panic_hook_with(log_dir, secrets, ensure_panic_permissions);
}

/// 安装全局 tracing subscriber；初始化失败返回诊断信息而不 panic，默认过滤规则可由
/// `RUST_LOG` 覆盖。
pub fn init_global_tracing(
    pipeline: Arc<LogPipeline>,
    on_important: Option<ImportantLogCallback>,
) -> Result<(), String> {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    let layer = TracingLogLayer::new((*pipeline).clone(), on_important);
    tracing_subscriber::registry()
        .with(filter)
        .with(layer)
        .try_init()
        .map_err(|err| format!("初始化全局 tracing 日志失败：{err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempLogDir {
        path: PathBuf,
    }

    impl TempLogDir {
        fn new() -> Self {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ocr-logging-test-{}-{}-{}",
                std::process::id(),
                now_ms(),
                id
            ));
            fs::create_dir_all(&path).expect("create temp log dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempLogDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn test_pipeline(
        dir: &TempLogDir,
        max_file_bytes: u64,
        max_backups: usize,
    ) -> (LogPipeline, Arc<SecretRegistry>) {
        let secrets = Arc::new(SecretRegistry::new());
        let pipeline = LogPipeline::start(
            dir.path().to_path_buf(),
            max_file_bytes,
            max_backups,
            Arc::clone(&secrets),
        );
        (pipeline, secrets)
    }

    #[test]
    fn secret_registry_redacts_and_keeps_previous_generation() {
        let registry = SecretRegistry::new();
        assert_eq!(registry.redact("plain text"), "plain text");

        registry.update(vec![
            "sk-old-secret-123".to_string(),
            "sk-old-secret-123".to_string(),
            String::new(),
            "abc".to_string(),
            "sk-long-key".to_string(),
        ]);
        assert_eq!(
            registry.redact("a sk-old-secret-123 b abc c sk-long-key"),
            "a [REDACTED] b abc c [REDACTED]"
        );

        registry.update(vec!["sk-new-secret-456".to_string()]);
        assert_eq!(
            registry.redact("old=sk-old-secret-123 new=sk-new-secret-456"),
            "old=[REDACTED] new=[REDACTED]"
        );

        let longest = SecretRegistry::new();
        longest.update(vec!["abcd12".to_string(), "abcd123456".to_string()]);
        assert_eq!(longest.redact("token=abcd123456"), "token=[REDACTED]");
    }

    #[test]
    fn secret_registry_redacts_authorization_and_image_data() {
        let registry = SecretRegistry::new();
        let input = "Authorization: Bearer tok_ABC-123.xyz\n\
                     body data:image/png;base64,iVBORw0KGgoAAAANSUhEUg== tail\n\
                     authorization: bearer zzz-999 data:image/jpeg;base64,/9j/4AAQSkZJRg==";
        let redacted = registry.redact(input);
        assert!(redacted.contains("Authorization: Bearer [REDACTED]"));
        assert!(redacted.contains("authorization: bearer [REDACTED]"));
        assert!(redacted.contains("body [IMAGE_DATA_OMITTED] tail"));
        assert!(redacted.contains("[IMAGE_DATA_OMITTED]"));
        assert!(!redacted.contains("tok_ABC-123.xyz"));
        assert!(!redacted.contains("iVBORw0KGgo"));
        assert!(!redacted.contains("zzz-999"));
        assert!(!redacted.contains("/9j/4AAQSkZJRg"));
    }

    #[test]
    fn record_app_log_redacts_and_assigns_increasing_ids() {
        let dir = TempLogDir::new();
        let (pipeline, secrets) = test_pipeline(&dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        secrets.update(vec!["api-secret-value".to_string()]);

        let first = pipeline
            .record_app_log(
                "warn",
                Some("task-9".to_string()),
                "failed api-secret-value Authorization: Bearer top-secret-token",
            )
            .expect("first log record");
        let second = pipeline
            .record_app_log("info", None, "all good")
            .expect("second log record");

        assert_eq!(first.level, "WARN");
        assert_eq!(first.source, "app");
        assert_eq!(first.target, "ocr_desktop");
        assert_eq!(first.task_id.as_deref(), Some("task-9"));
        assert!(first.id >= 1);
        assert_eq!(second.id, first.id + 1);
        assert!(first.ts_ms > 0);
        assert!(first.message.contains("[REDACTED]"));
        assert!(!first.message.contains("api-secret-value"));
        assert!(!first.message.contains("top-secret-token"));

        assert!(pipeline.flush_and_shutdown(Duration::from_secs(2)));
        let stats = pipeline.stats();
        assert_eq!(stats.dropped_count, 0);
        assert_eq!(stats.write_error_count, 0);
        assert_eq!(stats.log_dir, dir.path());

        let all = pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(all.len(), 2);
        assert_eq!(all[0], first);
        assert_eq!(all[1], second);

        let warn_only = pipeline.query_file_logs(&FileLogQuery {
            level: Some("warn".to_string()),
            ..Default::default()
        });
        assert_eq!(warn_only, vec![first.clone()]);

        let by_task = pipeline.query_file_logs(&FileLogQuery {
            task_id: Some("task-9".to_string()),
            ..Default::default()
        });
        assert_eq!(by_task, vec![first.clone()]);

        let by_keyword = pipeline.query_file_logs(&FileLogQuery {
            keyword: Some("FAILED".to_string()),
            ..Default::default()
        });
        assert_eq!(by_keyword, vec![first.clone()]);

        let after_since = pipeline.query_file_logs(&FileLogQuery {
            since_id: Some(first.id),
            ..Default::default()
        });
        assert_eq!(after_since, vec![second.clone()]);

        let latest_one = pipeline.query_file_logs(&FileLogQuery {
            limit: Some(1),
            ..Default::default()
        });
        assert_eq!(latest_one, vec![second]);
    }

    #[test]
    fn pipeline_rotates_and_queries_archives() {
        let dir = TempLogDir::new();
        let (pipeline, _secrets) = test_pipeline(&dir, 280, 3);
        let mut written = Vec::new();
        for index in 0..12 {
            let message = format!("payload-{index:03}-{}", "x".repeat(48));
            written.push(
                pipeline
                    .record_app_log("INFO", None, &message)
                    .expect("rotation record"),
            );
        }
        assert!(pipeline.flush_and_shutdown(Duration::from_secs(2)));

        assert!(dir.path().join("app.jsonl").is_file());
        for backup in 1..=3 {
            assert!(
                dir.path().join(format!("app.{backup}.jsonl")).is_file(),
                "missing app.{backup}.jsonl"
            );
        }
        assert!(!dir.path().join("app.4.jsonl").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["app.jsonl", "app.1.jsonl", "app.2.jsonl", "app.3.jsonl"] {
                let mode = fs::metadata(dir.path().join(name))
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "unexpected permissions for {name}");
            }
        }

        let queried = pipeline.query_file_logs(&FileLogQuery::default());
        assert!(!queried.is_empty());
        assert_eq!(queried.last().map(|record| record.id), Some(12));
        assert!(queried.windows(2).all(|pair| pair[0].id < pair[1].id));
        assert!(queried.len() < written.len());
    }

    #[test]
    fn pipeline_concurrent_writes_do_not_block_and_keep_unique_ids() {
        let dir = TempLogDir::new();
        let (pipeline, secrets) = test_pipeline(&dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        secrets.update(vec!["concurrent-secret".to_string()]);

        let mut handles = Vec::new();
        for worker in 0..4 {
            let pipeline = pipeline.clone();
            handles.push(std::thread::spawn(move || {
                let mut ids = Vec::new();
                for index in 0..50 {
                    let record = pipeline
                        .record_app_log(
                            "INFO",
                            Some(format!("task-{worker}")),
                            &format!("worker {worker} item {index} concurrent-secret"),
                        )
                        .expect("concurrent record");
                    ids.push(record.id);
                }
                ids
            }));
        }
        let mut ids = Vec::new();
        for handle in handles {
            ids.extend(handle.join().expect("worker thread"));
        }
        assert!(pipeline.flush_and_shutdown(Duration::from_secs(3)));
        assert_eq!(pipeline.stats().dropped_count, 0);
        assert_eq!(pipeline.stats().write_error_count, 0);

        let mut ids_sorted = ids;
        ids_sorted.sort_unstable();
        assert_eq!(ids_sorted, (1..=200).collect::<Vec<u64>>());

        let queried = pipeline.query_file_logs(&FileLogQuery {
            limit: Some(500),
            ..Default::default()
        });
        assert_eq!(queried.len(), 200);
        assert_eq!(
            queried
                .iter()
                .map(|record| record.id)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            200
        );
        assert!(queried
            .iter()
            .all(|record| record.message.contains("[REDACTED]")
                && !record.message.contains("concurrent-secret")));
    }

    #[test]
    fn pipeline_queue_full_increments_dropped_count() {
        assert_eq!(DEFAULT_QUEUE_CAPACITY, 4096);
        let (sender, receiver) = mpsc::sync_channel::<PersistedLogRecord>(1);
        let pipeline = LogPipeline {
            inner: Arc::new(PipelineInner {
                log_dir: PathBuf::from("/tmp/unused-log-dir"),
                max_file_bytes: DEFAULT_MAX_FILE_BYTES,
                max_backups: DEFAULT_MAX_BACKUPS,
                id_reserve_block: ID_RESERVE_BLOCK,
                secrets: Arc::new(SecretRegistry::new()),
                admission: Mutex::new(AdmissionState {
                    closed: false,
                    next_id: Some(1),
                    reserved_until: u64::MAX,
                    sender: Some(sender),
                }),
                dropped_count: AtomicU64::new(0),
                write_error_count: Arc::new(AtomicU64::new(0)),
                rotation_lock: Arc::new(Mutex::new(())),
                writer_done: Arc::new((Mutex::new(true), Condvar::new())),
                writer_handle: Mutex::new(None),
                #[cfg(test)]
                write_fail_next: Arc::new(AtomicBool::new(false)),
            }),
        };

        let first = pipeline
            .record_app_log("INFO", None, "first buffered")
            .expect("first buffered record");
        let second = pipeline
            .record_app_log("INFO", None, "second dropped")
            .expect("second dropped record");
        let third = pipeline
            .record_app_log("INFO", None, "third dropped")
            .expect("third dropped record");
        assert_eq!(first.id + 1, second.id);
        assert_eq!(second.id + 1, third.id);
        assert_eq!(pipeline.stats().dropped_count, 2);
        let buffered = receiver.try_recv().expect("first record buffered");
        assert_eq!(buffered.id, first.id);
        assert!(receiver.try_recv().is_err());
        assert!(pipeline.flush_and_shutdown(Duration::from_millis(10)));
    }

    #[test]
    fn query_file_logs_skips_corrupt_lines_and_filters() {
        let dir = TempLogDir::new();
        let make =
            |id: u64, level: &str, task_id: Option<&str>, message: &str| PersistedLogRecord {
                id,
                ts_ms: 1_700_000_000_000 + id,
                level: level.to_string(),
                target: "ocr_desktop".to_string(),
                source: "app".to_string(),
                task_id: task_id.map(str::to_string),
                message: message.to_string(),
            };
        let archive = make(1, "INFO", Some("task-a"), "older disk error");
        let current_2 = make(2, "WARN", None, "partial warning");
        let current_3 = make(3, "ERROR", Some("task-b"), "Disk ERROR happened");
        let current_4 = make(4, "INFO", None, "healthy");

        fs::write(
            dir.path().join("app.1.jsonl"),
            format!(
                "{}\n{{broken json}}\n",
                serde_json::to_string(&archive).unwrap()
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("app.jsonl"),
            format!(
                "{}\nnot-json\n{{\"id\":99,\n\n{}\n{}\n",
                serde_json::to_string(&current_2).unwrap(),
                serde_json::to_string(&current_3).unwrap(),
                serde_json::to_string(&current_4).unwrap(),
            ),
        )
        .unwrap();

        let secrets = Arc::new(SecretRegistry::new());
        let pipeline =
            LogPipeline::start(dir.path().to_path_buf(), DEFAULT_MAX_FILE_BYTES, 5, secrets);

        let all = pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(
            all,
            vec![
                archive.clone(),
                current_2.clone(),
                current_3.clone(),
                current_4.clone()
            ]
        );

        let by_level = pipeline.query_file_logs(&FileLogQuery {
            level: Some("error".to_string()),
            ..Default::default()
        });
        assert_eq!(by_level, vec![current_3.clone()]);

        let by_task = pipeline.query_file_logs(&FileLogQuery {
            task_id: Some("task-b".to_string()),
            ..Default::default()
        });
        assert_eq!(by_task, vec![current_3.clone()]);

        let by_keyword = pipeline.query_file_logs(&FileLogQuery {
            keyword: Some("ERROR".to_string()),
            ..Default::default()
        });
        assert_eq!(by_keyword, vec![archive.clone(), current_3.clone()]);

        let after_since = pipeline.query_file_logs(&FileLogQuery {
            since_id: Some(1),
            ..Default::default()
        });
        assert_eq!(
            after_since,
            vec![current_2.clone(), current_3.clone(), current_4.clone()]
        );

        let after_since_limited = pipeline.query_file_logs(&FileLogQuery {
            since_id: Some(1),
            limit: Some(2),
            ..Default::default()
        });
        assert_eq!(
            after_since_limited,
            vec![current_2.clone(), current_3.clone()]
        );

        let latest_two = pipeline.query_file_logs(&FileLogQuery {
            limit: Some(2),
            ..Default::default()
        });
        assert_eq!(latest_two, vec![current_3, current_4]);

        let zero_limit = pipeline.query_file_logs(&FileLogQuery {
            limit: Some(0),
            ..Default::default()
        });
        assert!(zero_limit.is_empty());
        let over_limit = pipeline.query_file_logs(&FileLogQuery {
            limit: Some(MAX_QUERY_LIMIT + 100),
            ..Default::default()
        });
        assert_eq!(over_limit.len(), 4);
        assert!(pipeline.flush_and_shutdown(Duration::from_secs(2)));
    }

    #[test]
    fn tracing_layer_redacts_sensitive_fields_and_notifies_important() {
        let dir = TempLogDir::new();
        let (pipeline, secrets) = test_pipeline(&dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        secrets.update(vec!["tracing-secret-xyz".to_string()]);

        let important = Arc::new(Mutex::new(Vec::<PersistedLogRecord>::new()));
        let captured = Arc::clone(&important);
        let callback: ImportantLogCallback = Arc::new(move |record| {
            captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(record.clone());
        });
        let layer = TracingLogLayer::new(pipeline.clone(), Some(callback));
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                task_id = "t-1",
                api_key = "raw-api-key",
                authorization = "Bearer raw-auth",
                normal_field = 7,
                "hello tracing-secret-xyz"
            );
            tracing::warn!(
                password = "pw-secret",
                "warn Authorization: Bearer bearer-xyz"
            );
        });

        assert!(pipeline.flush_and_shutdown(Duration::from_secs(2)));
        let records = pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(records.len(), 2);

        let info = &records[0];
        assert_eq!(info.level, "INFO");
        assert_eq!(info.source, "tracing");
        assert_eq!(info.task_id.as_deref(), Some("t-1"));
        assert!(info.message.contains("hello [REDACTED]"));
        assert!(info.message.contains("api_key=[REDACTED]"));
        assert!(info.message.contains("authorization=[REDACTED]"));
        assert!(info.message.contains("task_id=t-1"));
        assert!(info.message.contains("normal_field=7"));
        assert!(!info.message.contains("raw-api-key"));
        assert!(!info.message.contains("raw-auth"));
        assert!(!info.message.contains("tracing-secret-xyz"));

        let warn = &records[1];
        assert_eq!(warn.level, "WARN");
        assert!(warn.message.contains("password=[REDACTED]"));
        assert!(warn.message.contains("Authorization: Bearer [REDACTED]"));
        assert!(!warn.message.contains("pw-secret"));
        assert!(!warn.message.contains("bearer-xyz"));

        let important = important
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(important.len(), 1);
        assert_eq!(important[0].id, warn.id);
        assert_eq!(important[0].level, "WARN");
    }

    #[test]
    fn flush_and_shutdown_is_idempotent() {
        let dir = TempLogDir::new();
        let (pipeline, _secrets) = test_pipeline(&dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        pipeline.record_app_log("INFO", None, "flush me");
        assert!(pipeline.flush_and_shutdown(Duration::from_secs(2)));
        assert!(pipeline.flush_and_shutdown(Duration::from_secs(1)));
        assert!(pipeline.flush_and_shutdown(Duration::from_millis(1)));

        let records = pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].message, "flush me");

        pipeline.record_app_log("INFO", None, "after shutdown");
        assert_eq!(pipeline.stats().dropped_count, 1);
    }

    #[test]
    fn writer_errors_increment_write_error_count_without_panicking() {
        let dir = TempLogDir::new();
        let blocked = dir.path().join("blocked");
        fs::write(&blocked, b"not a directory").unwrap();
        let log_dir = blocked.join("logs");
        let secrets = Arc::new(SecretRegistry::new());
        let pipeline = LogPipeline::start(
            log_dir,
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_BACKUPS,
            secrets,
        );
        pipeline.record_app_log("ERROR", None, "disk should fail");
        assert!(pipeline.flush_and_shutdown(Duration::from_secs(2)));
        assert!(pipeline.stats().write_error_count >= 1);
        assert!(pipeline
            .query_file_logs(&FileLogQuery::default())
            .is_empty());
    }

    #[test]
    fn panic_log_appends_redacted_line() {
        let dir = TempLogDir::new();
        let secrets = Arc::new(SecretRegistry::new());
        secrets.update(vec!["panic-secret-value".to_string()]);
        let line = format_panic_line(
            1_700_000_000_000,
            "main",
            "src/main.rs:12:3",
            "boom panic-secret-value\nsecond line",
        );
        let redacted = secrets.redact(&line);
        append_panic_line(dir.path(), &redacted).unwrap();
        append_panic_line(dir.path(), &redacted).unwrap();

        let content = fs::read_to_string(dir.path().join("panic.log")).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("[PANIC]"));
        assert!(lines[0].contains("thread=main"));
        assert!(lines[0].contains("location=src/main.rs:12:3"));
        assert!(lines[0].contains("[REDACTED]"));
        assert!(!content.contains("panic-secret-value"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join("panic.log"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn log_redaction_boundaries() {
        assert!(is_sensitive_field("apiKey"));
        assert!(is_sensitive_field("x-api-key"));
        assert!(is_sensitive_field("X_API_KEY"));
        assert!(is_sensitive_field("credential"));
        assert!(is_sensitive_field("Authorization"));
        assert!(!is_sensitive_field("message"));
        assert!(!is_sensitive_field("normal_field"));

        let overlap = SecretRegistry::new();
        overlap.update(vec!["ABCDEF".to_string(), "DEFGHI".to_string()]);
        assert_eq!(
            overlap.redact("prefix ABCDEFGHI suffix"),
            "prefix [REDACTED] suffix"
        );

        let encoded = SecretRegistry::new();
        let secret = "sk+a/b=c d";
        encoded.update(vec![secret.to_string()]);
        let upper = "sk%2Ba%2Fb%3Dc%20d";
        let lower = "sk%2ba%2fb%3dc%20d";
        let input = format!("raw={secret} upper={upper} lower={lower}");
        assert_eq!(
            encoded.redact(&input),
            "raw=[REDACTED] upper=[REDACTED] lower=[REDACTED]"
        );
        assert_eq!(encoded.redact("key=sk%2Ba%2fb%3Dc%20d"), "key=[REDACTED]");
        assert_eq!(
            encoded.redact("key=SK%2Ba%2fb%3Dc%20d"),
            "key=SK%2Ba%2fb%3Dc%20d"
        );
    }

    #[test]
    fn redact_bounded_prefix_never_scans_full_input_and_redacts_boundary_matches() {
        let registry = SecretRegistry::new();
        let huge = "x".repeat(5_000_000);
        let (bounded, truncated) = registry.redact_bounded_prefix(&huge, 4096);
        assert!(truncated);
        assert_eq!(bounded.len(), 4096);
        assert!(
            bounded.capacity() <= 4096 + 64,
            "有界前缀脱敏不得按完整 5MB 输入分配：capacity={}",
            bounded.capacity()
        );

        let secret = "ZZ-SECRET-TOKEN-9876543210-END";
        registry.update_settings_secrets(vec![secret.to_string()]);
        let input = format!("{}{}{}", "a".repeat(4090), secret, "b".repeat(5_000_000));
        let (redacted, truncated) = registry.redact_bounded_prefix(&input, 4096);
        assert!(truncated);
        assert!(
            redacted.len() <= 4096 + secret.len() + 64,
            "跨界敏感串脱敏输出应有界：len={}",
            redacted.len()
        );
        assert!(redacted.contains("[REDACTED]"));
        for start in 0..=secret.len() - 4 {
            let fragment = &secret[start..start + 4];
            assert!(
                !redacted.contains(fragment),
                "跨界敏感串片段泄露：{fragment}"
            );
        }
    }

    #[test]
    fn secret_publication_and_rotation() {
        use std::sync::Barrier;

        let registry = Arc::new(SecretRegistry::new());
        let barrier = Arc::new(Barrier::new(2));
        let rounds = 40usize;

        let settings_registry = Arc::clone(&registry);
        let settings_barrier = Arc::clone(&barrier);
        let settings_thread = std::thread::spawn(move || {
            for round in 0..rounds {
                settings_barrier.wait();
                let secrets = (0..8)
                    .map(|item| format!("settings-{round:02}-{item:02}-secret"))
                    .collect();
                settings_registry.update_settings_secrets(secrets);
            }
            settings_barrier.wait();
            settings_registry.update_settings_secrets(vec!["settings-final-secret".to_string()]);
        });

        let extra_registry = Arc::clone(&registry);
        let extra_barrier = Arc::clone(&barrier);
        let extra_thread = std::thread::spawn(move || {
            for round in 0..rounds {
                extra_barrier.wait();
                let secrets = (0..8)
                    .map(|item| format!("extra-{round:02}-{item:02}-secret"))
                    .collect();
                extra_registry.update_extra_secrets(secrets);
            }
            extra_barrier.wait();
            extra_registry.update_extra_secrets(vec!["extra-final-secret".to_string()]);
        });

        settings_thread.join().expect("settings updater");
        extra_thread.join().expect("extra updater");
        assert_eq!(
            registry.redact("settings-final-secret extra-final-secret"),
            "[REDACTED] [REDACTED]"
        );
        let snapshot = registry.snapshot();
        assert!(snapshot
            .secrets
            .iter()
            .any(|secret| secret == "settings-final-secret"));
        assert!(snapshot
            .secrets
            .iter()
            .any(|secret| secret == "extra-final-secret"));
        assert!(snapshot.secrets.len() <= 2 * (1 + 2 * 8));

        let rotating = SecretRegistry::new();
        for secret in ["gen-A-0001", "gen-B-0002", "gen-C-0003", "gen-D-0004"] {
            rotating.update_settings_secrets(vec![secret.to_string()]);
        }
        let redacted = rotating.redact("A=gen-A-0001 B=gen-B-0002 C=gen-C-0003 D=gen-D-0004");
        assert!(redacted.contains("A=gen-A-0001"));
        assert!(redacted.contains("B=[REDACTED]"));
        assert!(redacted.contains("C=[REDACTED]"));
        assert!(redacted.contains("D=[REDACTED]"));
        let rotated_snapshot = rotating.snapshot();
        assert!(!rotated_snapshot
            .secrets
            .iter()
            .any(|secret| secret == "gen-A-0001"));
        assert_eq!(rotated_snapshot.secrets.len(), 3);

        for index in 0..100 {
            rotating.update_settings_secrets(vec![format!("gen-{index:03}-secret")]);
        }
        assert!(rotating.snapshot().secrets.len() <= 3);
    }

    #[test]
    fn file_log_cursor_boundaries() {
        use std::sync::Barrier;

        fn read_disk_jsonl_records(dir: &Path) -> Vec<PersistedLogRecord> {
            let mut records = Vec::new();
            let Ok(entries) = fs::read_dir(dir) else {
                return records;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !(name == APP_LOG_FILE || (name.starts_with("app.") && name.ends_with(".jsonl")))
                {
                    continue;
                }
                let content = fs::read_to_string(&path).expect("read app jsonl file");
                for line in content.lines() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    if let Ok(record) = serde_json::from_str::<PersistedLogRecord>(line) {
                        records.push(record);
                    }
                }
            }
            records
        }

        let restart_dir = TempLogDir::new();
        let (first_pipeline, _) = test_pipeline(&restart_dir, 280, 2);
        for index in 0..15 {
            let message = format!("first-{index:02}-{}", "x".repeat(60));
            first_pipeline
                .record_app_log("INFO", None, &message)
                .expect("first pipeline record");
        }
        assert!(first_pipeline.flush_and_shutdown(Duration::from_secs(2)));
        let meta_after_first = read_log_id_meta(restart_dir.path())
            .expect("read meta")
            .expect("meta after first shutdown");
        assert_eq!(meta_after_first, 1 + ID_RESERVE_BLOCK);
        let before = first_pipeline.query_file_logs(&FileLogQuery {
            limit: Some(MAX_QUERY_LIMIT),
            ..Default::default()
        });
        let previous_max = before
            .iter()
            .map(|record| record.id)
            .max()
            .expect("retained records");
        assert_eq!(previous_max, 15);

        let (restarted, _) = test_pipeline(&restart_dir, 280, 2);
        let next = restarted
            .record_app_log("INFO", None, "after restart")
            .expect("restarted record");
        assert!(next.id > previous_max);
        assert_eq!(next.id, meta_after_first);
        assert!(restarted.flush_and_shutdown(Duration::from_secs(2)));
        let resumed = restarted.query_file_logs(&FileLogQuery {
            since_id: Some(previous_max),
            ..Default::default()
        });
        assert_eq!(resumed, vec![next.clone()]);
        let exhausted = restarted.query_file_logs(&FileLogQuery {
            since_id: Some(next.id),
            ..Default::default()
        });
        assert!(exhausted.is_empty());

        let concurrent_dir = TempLogDir::new();
        let (pipeline, _) = test_pipeline(&concurrent_dir, 300, 128);
        let accepted_ids = Arc::new(Mutex::new(Vec::new()));
        let barrier = Arc::new(Barrier::new(3));
        let total_per_producer = 25usize;
        let mut handles = Vec::new();
        for worker in 0..2usize {
            let pipeline = pipeline.clone();
            let barrier = Arc::clone(&barrier);
            let ids = Arc::clone(&accepted_ids);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for index in 0..total_per_producer {
                    let padding = if worker == 0 {
                        "a".repeat(30)
                    } else {
                        "b".repeat(90)
                    };
                    let record = pipeline
                        .record_app_log(
                            "INFO",
                            Some(format!("worker-{worker}")),
                            &format!("worker-{worker}-item-{index:03}-{padding}"),
                        )
                        .expect("concurrent producer record");
                    ids.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(record.id);
                    std::thread::yield_now();
                }
            }));
        }
        barrier.wait();
        let expected_total = 2 * total_per_producer;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut observed = Vec::new();
        let mut last_id: Option<u64> = Some(0);
        while observed.len() < expected_total && std::time::Instant::now() < deadline {
            let batch = pipeline.query_file_logs(&FileLogQuery {
                since_id: last_id,
                limit: Some(1),
                ..Default::default()
            });
            if let Some(record) = batch.first() {
                assert!(record.id > last_id.unwrap_or(0));
                last_id = Some(record.id);
                observed.push(record.id);
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        for handle in handles {
            handle.join().expect("producer");
        }
        while observed.len() < expected_total && std::time::Instant::now() < deadline {
            let batch = pipeline.query_file_logs(&FileLogQuery {
                since_id: last_id,
                limit: Some(1),
                ..Default::default()
            });
            if let Some(record) = batch.first() {
                assert!(record.id > last_id.unwrap_or(0));
                last_id = Some(record.id);
                observed.push(record.id);
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(pipeline.flush_and_shutdown(Duration::from_secs(2)));
        assert_eq!(pipeline.stats().dropped_count, 0);
        let mut expected = accepted_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        expected.sort_unstable();
        assert_eq!(observed, expected);

        // (a) 已对外返回但写盘失败的 ID 在重启后不得复用，且未执行 flush_and_shutdown 时同样成立。
        for with_shutdown in [true, false] {
            let write_fail_dir = TempLogDir::new();
            let (write_fail_pipeline, _) =
                test_pipeline(&write_fail_dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
            let persisted = write_fail_pipeline
                .record_app_log("INFO", None, "persisted-before-failure")
                .expect("persisted record");
            assert!(persisted.id >= 1);
            let persist_deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                let found = read_disk_jsonl_records(write_fail_dir.path())
                    .iter()
                    .any(|record| record.id == persisted.id);
                if found {
                    break;
                }
                assert!(
                    std::time::Instant::now() < persist_deadline,
                    "first record should persist before injecting write failure"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            write_fail_pipeline.fail_next_write();
            let failed = write_fail_pipeline
                .record_app_log("INFO", None, "write-fails-after-return")
                .expect("id assigned before write failure");
            let last_seen = failed.id;
            assert!(last_seen > persisted.id);
            let err_deadline = std::time::Instant::now() + Duration::from_secs(2);
            while write_fail_pipeline.stats().write_error_count == 0 {
                assert!(
                    std::time::Instant::now() < err_deadline,
                    "injected write failure should be observed"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            if with_shutdown {
                assert!(write_fail_pipeline.flush_and_shutdown(Duration::from_secs(2)));
            } else {
                drop(write_fail_pipeline);
            }
            let disk_records = read_disk_jsonl_records(write_fail_dir.path());
            assert!(
                !disk_records.iter().any(|record| record.id == last_seen),
                "写盘失败的 ID {last_seen} 不得出现在 app*.jsonl 中"
            );

            let (recovered_pipeline, _) =
                test_pipeline(&write_fail_dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
            let after_failure = recovered_pipeline
                .record_app_log("INFO", None, "after write-failure restart")
                .expect("recovered record");
            assert!(after_failure.id > last_seen);
            assert!(recovered_pipeline.flush_and_shutdown(Duration::from_secs(2)));
            let resumed_after_failure = recovered_pipeline.query_file_logs(&FileLogQuery {
                since_id: Some(last_seen),
                ..Default::default()
            });
            assert_eq!(resumed_after_failure, vec![after_failure]);
        }

        // (b) 确定性满队列夹具：最后一个已返回但被拒收入队的 ID 重启后不得复用，
        // 同时验证预留块耗尽且写预留失败时显式返回 None（不返回 id = 0 哨兵）。
        let full_queue_dir = TempLogDir::new();
        let (next_id, reserved_until) = initial_admission_ids(full_queue_dir.path(), 1);
        let (sender, receiver) = mpsc::sync_channel::<PersistedLogRecord>(1);
        let full_queue_pipeline = LogPipeline {
            inner: Arc::new(PipelineInner {
                log_dir: full_queue_dir.path().to_path_buf(),
                max_file_bytes: DEFAULT_MAX_FILE_BYTES,
                max_backups: DEFAULT_MAX_BACKUPS,
                id_reserve_block: 1,
                secrets: Arc::new(SecretRegistry::new()),
                admission: Mutex::new(AdmissionState {
                    closed: false,
                    next_id,
                    reserved_until,
                    sender: Some(sender),
                }),
                dropped_count: AtomicU64::new(0),
                write_error_count: Arc::new(AtomicU64::new(0)),
                rotation_lock: Arc::new(Mutex::new(())),
                writer_done: Arc::new((Mutex::new(true), Condvar::new())),
                writer_handle: Mutex::new(None),
                #[cfg(test)]
                write_fail_next: Arc::new(AtomicBool::new(false)),
            }),
        };
        let accepted = full_queue_pipeline
            .record_app_log("INFO", None, "accepted into full queue")
            .expect("accepted record");
        assert_eq!(accepted.id, 1);
        FAIL_NEXT_ID_RESERVATION.with(|flag| flag.set(true));
        let reserve_failed =
            full_queue_pipeline.record_app_log("INFO", None, "reservation failure");
        assert!(reserve_failed.is_none());
        let rejected = full_queue_pipeline
            .record_app_log("INFO", None, "rejected by full queue")
            .expect("rejected record");
        assert!(rejected.id > accepted.id);
        let last_rejected_id = rejected.id;
        assert_eq!(full_queue_pipeline.stats().dropped_count, 2);
        assert_eq!(full_queue_pipeline.stats().write_error_count, 1);
        let buffered = receiver.try_recv().expect("accepted record buffered");
        assert_eq!(buffered.id, accepted.id);
        assert!(receiver.try_recv().is_err());
        drop(full_queue_pipeline);
        assert!(
            !read_disk_jsonl_records(full_queue_dir.path())
                .iter()
                .any(|record| record.id == last_rejected_id || record.id == 0),
            "满队列拒绝与预留失败记录不得出现在磁盘 JSONL 中"
        );

        let (after_full_queue, _) =
            test_pipeline(&full_queue_dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        let first_new = after_full_queue
            .record_app_log("INFO", None, "first after full-queue restart")
            .expect("first after full-queue restart");
        assert!(first_new.id > last_rejected_id);
        assert!(after_full_queue.flush_and_shutdown(Duration::from_secs(2)));
        let queried_after_full_queue = after_full_queue.query_file_logs(&FileLogQuery {
            since_id: Some(last_rejected_id),
            ..Default::default()
        });
        assert_eq!(queried_after_full_queue, vec![first_new]);

        // (c) High 3 边界反例 1：耗尽预留块并连续两次注入预留失败，
        // 外部日志与 on_important 回调均不得新增带事件 ID 的记录，恢复后首个可见 ID 严格递增。
        let reserve_fail_dir = TempLogDir::new();
        let reserve_fail_pipeline = LogPipeline::start_with_reserve_block(
            reserve_fail_dir.path().to_path_buf(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_BACKUPS,
            Arc::new(SecretRegistry::new()),
            2,
        );
        let important_events = Arc::new(Mutex::new(Vec::<PersistedLogRecord>::new()));
        let external_events = Arc::new(Mutex::new(Vec::<PersistedLogRecord>::new()));
        let important_sink = Arc::clone(&important_events);
        let important_cb: ImportantLogCallback = Arc::new(move |record| {
            important_sink
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(record.clone());
        });
        let layer = TracingLogLayer::new(reserve_fail_pipeline.clone(), Some(important_cb));
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!("before-exhaust-warn");
            let second_visible = reserve_fail_pipeline
                .record_app_log("INFO", None, "before-exhaust-app")
                .expect("second visible record");
            external_events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(second_visible.clone());
            let last_visible_id = second_visible.id;
            assert_eq!(last_visible_id, 2);
            assert_eq!(
                important_events
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len(),
                1
            );

            // 预留块 (1..=2) 已耗尽，连续两次注入预留失败。
            FAIL_NEXT_ID_RESERVATION.with(|flag| flag.set(true));
            tracing::error!("reserve-fail-tracing-1");
            FAIL_NEXT_ID_RESERVATION.with(|flag| flag.set(true));
            if let Some(unexpected) =
                reserve_fail_pipeline.record_app_log("ERROR", None, "reserve-fail-app-2")
            {
                external_events
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(unexpected);
            }

            assert_eq!(
                important_events
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len(),
                1,
                "预留失败不得触发 on_important 回调"
            );
            assert_eq!(
                external_events
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len(),
                1,
                "预留失败不得向外部日志新增带事件 ID 的记录"
            );
            assert_eq!(reserve_fail_pipeline.stats().write_error_count, 2);
            assert_eq!(reserve_fail_pipeline.stats().dropped_count, 2);

            // 恢复预留后首个可见 ID 必须严格大于此前最后一个可见 ID。
            tracing::warn!("after-reserve-recovery");
            let important_guard = important_events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(important_guard.len(), 2);
            assert!(important_guard[1].id > last_visible_id);
        });
        assert!(reserve_fail_pipeline.flush_and_shutdown(Duration::from_secs(2)));
        let disk_after_reserve_fail = read_disk_jsonl_records(reserve_fail_dir.path());
        assert_eq!(
            disk_after_reserve_fail
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(disk_after_reserve_fail
            .iter()
            .all(|r| r.id != 0 && !r.message.contains("reserve-fail")));

        // (d) High 3 边界反例 2：同目录先启动 A 再启动 B，令 B 返回一个未落盘的 ID，
        // A 正常退出而 B 不执行 flush_and_shutdown 即终止；磁盘水位不得下降、该 ID 未落盘，
        // 重启后首个 ID 严格大于 B 已返回的 ID。
        let shared_dir = TempLogDir::new();
        let (instance_a, _) =
            test_pipeline(&shared_dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        let a_rec = instance_a
            .record_app_log("INFO", None, "a-persisted")
            .expect("instance A record");
        let a_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !read_disk_jsonl_records(shared_dir.path())
            .iter()
            .any(|r| r.id == a_rec.id)
        {
            assert!(
                std::time::Instant::now() < a_deadline,
                "instance A record should persist"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        let (instance_b, _) =
            test_pipeline(&shared_dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        let meta_after_b_start = read_log_id_meta(shared_dir.path())
            .expect("read meta after B start")
            .expect("meta after instance B start");
        instance_b.fail_next_write();
        let b_unpersisted = instance_b
            .record_app_log("INFO", None, "b-unpersisted")
            .expect("instance B should return reserved ID");
        assert!(b_unpersisted.id > a_rec.id);
        let b_err_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while instance_b.stats().write_error_count == 0 {
            assert!(
                std::time::Instant::now() < b_err_deadline,
                "instance B injected write failure should complete"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        assert!(instance_a.flush_and_shutdown(Duration::from_secs(2)));
        let meta_after_a_exit = read_log_id_meta(shared_dir.path())
            .expect("read meta after A exit")
            .expect("meta after instance A exit");
        assert!(
            meta_after_a_exit >= meta_after_b_start,
            "A 正常退出不得回写压低 B 已推进的磁盘水位: {meta_after_a_exit} < {meta_after_b_start}"
        );

        // B 不执行 flush_and_shutdown 即终止。
        drop(instance_b);
        let meta_after_b_drop = read_log_id_meta(shared_dir.path())
            .expect("read meta after B drop")
            .expect("meta after instance B drop");
        assert!(
            meta_after_b_drop >= meta_after_b_start,
            "B 异常退出后磁盘水位不得下降"
        );
        let shared_disk_records = read_disk_jsonl_records(shared_dir.path());
        assert!(
            !shared_disk_records.iter().any(|r| r.id == b_unpersisted.id),
            "B 的未落盘 ID {} 不得出现在 app*.jsonl 中",
            b_unpersisted.id
        );

        let (instance_c, _) =
            test_pipeline(&shared_dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        let c_rec = instance_c
            .record_app_log("INFO", None, "c-after-ab")
            .expect("instance C record");
        assert!(
            c_rec.id > b_unpersisted.id,
            "重启后首个 ID {} 必须严格大于 B 已返回的 ID {}",
            c_rec.id,
            b_unpersisted.id
        );
        assert!(instance_c.flush_and_shutdown(Duration::from_secs(2)));
    }

    #[test]
    fn corrupt_log_id_meta_refuses_allocation_without_overwriting() {
        let dir = TempLogDir::new();
        let existing = PersistedLogRecord {
            id: 20,
            ts_ms: 1_700_000_000_000,
            level: "INFO".to_string(),
            target: "ocr_desktop".to_string(),
            source: "app".to_string(),
            task_id: None,
            message: "existing-20".to_string(),
        };
        fs::write(
            dir.path().join(APP_LOG_FILE),
            format!("{}\n", serde_json::to_string(&existing).unwrap()),
        )
        .unwrap();
        fs::write(dir.path().join(LOG_ID_META_FILE), "corrupt\n").unwrap();

        let (pipeline, _) = test_pipeline(&dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        assert!(pipeline
            .record_app_log("INFO", None, "should-fail-corrupt-meta")
            .is_none());
        assert_eq!(pipeline.stats().write_error_count, 1);
        assert_eq!(pipeline.stats().dropped_count, 1);
        assert_eq!(
            fs::read_to_string(dir.path().join(LOG_ID_META_FILE)).unwrap(),
            "corrupt\n"
        );
        assert!(pipeline.flush_and_shutdown(Duration::from_secs(2)));

        fs::write(dir.path().join(LOG_ID_META_FILE), "101\n").unwrap();
        let (recovered, _) = test_pipeline(&dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        let record = recovered
            .record_app_log("INFO", None, "after-valid-meta-restored")
            .expect("valid meta should allocate");
        assert!(record.id >= 101);
        assert!(recovered.flush_and_shutdown(Duration::from_secs(2)));
    }

    #[test]
    fn log_id_exhaustion_at_u64_max_never_repeats_and_persists_across_restart() {
        let dir = TempLogDir::new();
        fs::write(
            dir.path().join(LOG_ID_META_FILE),
            format!("{}\n", u64::MAX - 1),
        )
        .unwrap();

        let (pipeline, _) = test_pipeline(&dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        let first = pipeline
            .record_app_log("INFO", None, "near-max-1")
            .expect("u64::MAX - 1 should allocate");
        let second = pipeline
            .record_app_log("INFO", None, "near-max-2")
            .expect("u64::MAX should allocate");
        assert_eq!(first.id, u64::MAX - 1);
        assert_eq!(second.id, u64::MAX);
        assert!(pipeline
            .record_app_log("INFO", None, "exhausted-1")
            .is_none());
        assert!(pipeline
            .record_app_log("INFO", None, "exhausted-2")
            .is_none());
        assert_eq!(pipeline.stats().write_error_count, 2);
        assert_eq!(pipeline.stats().dropped_count, 2);
        assert!(pipeline.flush_and_shutdown(Duration::from_secs(2)));

        let (restarted, _) = test_pipeline(&dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        assert!(restarted
            .record_app_log("INFO", None, "exhausted-after-restart")
            .is_none());
        assert!(restarted.flush_and_shutdown(Duration::from_secs(2)));
    }

    #[test]
    fn log_shutdown_admission_boundary() {
        use std::sync::Barrier;
        use std::time::Instant;

        let dir = TempLogDir::new();
        let (pipeline, _) = test_pipeline(&dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        let barrier = Arc::new(Barrier::new(3));
        let total_calls = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for worker in 0..2usize {
            let pipeline = pipeline.clone();
            let barrier = Arc::clone(&barrier);
            let total_calls = Arc::clone(&total_calls);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for index in 0..200 {
                    let record = pipeline
                        .record_app_log(
                            "INFO",
                            Some(format!("worker-{worker}")),
                            &format!("shutdown-boundary-{worker}-{index:03}"),
                        )
                        .expect("shutdown boundary record");
                    assert!(record.id > 0);
                    total_calls.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_micros(200));
                }
            }));
        }
        barrier.wait();
        std::thread::sleep(Duration::from_millis(2));
        let started = Instant::now();
        assert!(pipeline.flush_and_shutdown(Duration::from_secs(1)));
        assert!(started.elapsed() < Duration::from_secs(1));
        for handle in handles {
            handle.join().expect("producer");
        }

        let total = total_calls.load(Ordering::Relaxed);
        let dropped = pipeline.stats().dropped_count;
        assert!(dropped > 0);
        assert_eq!(pipeline.stats().write_error_count, 0);
        let persisted = pipeline.query_file_logs(&FileLogQuery {
            limit: Some(MAX_QUERY_LIMIT),
            ..Default::default()
        });
        assert_eq!(total - dropped, persisted.len() as u64);
        assert!(persisted.windows(2).all(|pair| pair[0].id < pair[1].id));
        assert!(pipeline.flush_and_shutdown(Duration::from_millis(1)));
    }

    #[test]
    fn log_file_recovery_and_size_boundaries() {
        let dir = TempLogDir::new();
        let valid = PersistedLogRecord {
            id: 7,
            ts_ms: 1_700_000_000_000,
            level: "INFO".to_string(),
            target: "ocr_desktop".to_string(),
            source: "app".to_string(),
            task_id: None,
            message: "before crash".to_string(),
        };
        fs::write(
            dir.path().join(APP_LOG_FILE),
            format!(
                "{}\n{{\"id\":999,\"ts_ms\":1,\"level\":\"INFO\"",
                serde_json::to_string(&valid).expect("serialize valid")
            ),
        )
        .expect("write corrupt tail");
        let (recovered, _) = test_pipeline(&dir, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_BACKUPS);
        let appended = recovered
            .record_app_log("INFO", None, "after recovery")
            .expect("appended after recovery");
        assert_eq!(appended.id, 8);
        assert!(recovered.flush_and_shutdown(Duration::from_secs(2)));
        let queried = recovered.query_file_logs(&FileLogQuery::default());
        assert_eq!(queried, vec![valid, appended.clone()]);
        let content = fs::read_to_string(dir.path().join(APP_LOG_FILE)).expect("read app log");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 3);
        let last: PersistedLogRecord = serde_json::from_str(lines[2]).expect("last line valid");
        assert_eq!(last, appended);

        let empty_dir = TempLogDir::new();
        fs::write(empty_dir.path().join(APP_LOG_FILE), b"").expect("create empty log");
        let (empty_pipeline, _) = test_pipeline(&empty_dir, 256, DEFAULT_MAX_BACKUPS);
        let first = empty_pipeline
            .record_app_log("INFO", None, "empty-file-first")
            .expect("empty file first record");
        assert_eq!(first.id, 1);
        assert!(empty_pipeline.flush_and_shutdown(Duration::from_secs(2)));
        let empty_content =
            fs::read_to_string(empty_dir.path().join(APP_LOG_FILE)).expect("read empty log");
        assert_eq!(empty_content.lines().count(), 1);
        assert!(empty_content.ends_with('\n'));

        let rotation_dir = TempLogDir::new();
        let max_bytes = 256u64;
        let max_backups = 5usize;
        let (rotation_pipeline, _) = test_pipeline(&rotation_dir, max_bytes, max_backups);
        let mut last_id = 0u64;
        for index in 0..24 {
            let record = rotation_pipeline
                .record_app_log(
                    "INFO",
                    None,
                    &format!("rotation-item-{index:02}-{}", "z".repeat(40)),
                )
                .expect("rotation item record");
            last_id = record.id;
        }
        assert!(rotation_pipeline.flush_and_shutdown(Duration::from_secs(2)));
        assert_eq!(rotation_pipeline.stats().write_error_count, 0);
        assert_eq!(rotation_pipeline.stats().dropped_count, 0);
        for index in 1..=max_backups {
            assert!(rotation_dir
                .path()
                .join(format!("app.{index}.jsonl"))
                .is_file());
        }
        assert!(!rotation_dir.path().join("app.6.jsonl").exists());
        for entry in fs::read_dir(rotation_dir.path())
            .expect("read rotation dir")
            .flatten()
        {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name == APP_LOG_FILE || (name.starts_with("app.") && name.ends_with(".jsonl"))) {
                continue;
            }
            let len = fs::metadata(&path).expect("log metadata").len();
            assert!(len <= max_bytes, "{name} exceeded size limit: {len}");
            let content = fs::read_to_string(&path).expect("read log file");
            for line in content.lines() {
                serde_json::from_str::<PersistedLogRecord>(line).expect("valid log line");
            }
        }
        let rotated = rotation_pipeline.query_file_logs(&FileLogQuery {
            limit: Some(MAX_QUERY_LIMIT),
            ..Default::default()
        });
        assert!(!rotated.is_empty());
        assert_eq!(rotated.last().map(|record| record.id), Some(last_id));
        assert!(rotated.windows(2).all(|pair| pair[0].id < pair[1].id));

        let truncation_dir = TempLogDir::new();
        let max_truncated_bytes = 240u64;
        let (truncation_pipeline, _) = test_pipeline(&truncation_dir, max_truncated_bytes, 2);
        let original = format!("敏感信息-{}tail", "内容".repeat(80));
        let truncated = truncation_pipeline
            .record_app_log("INFO", Some("task-utf8".to_string()), &original)
            .expect("truncated record");
        assert!(truncated.message.ends_with(TRUNCATED_SUFFIX));
        assert!(truncated.message.starts_with("敏感信息-"));
        assert!(truncated.message.len() < original.len());
        assert!(!truncated.message.contains("tail"));
        assert!(truncation_pipeline.flush_and_shutdown(Duration::from_secs(2)));
        assert_eq!(truncation_pipeline.stats().write_error_count, 0);
        let truncation_content = fs::read_to_string(truncation_dir.path().join(APP_LOG_FILE))
            .expect("read truncated log");
        assert!(truncation_content.len() <= max_truncated_bytes as usize);
        assert_eq!(truncation_content.lines().count(), 1);
        let parsed: PersistedLogRecord =
            serde_json::from_str(truncation_content.trim()).expect("parse truncated");
        assert_eq!(parsed, truncated);

        let tiny_dir = TempLogDir::new();
        let (tiny_pipeline, _) = test_pipeline(&tiny_dir, 32, 2);
        tiny_pipeline.record_app_log("INFO", None, "cannot fit in tiny file");
        assert!(tiny_pipeline.flush_and_shutdown(Duration::from_secs(2)));
        assert_eq!(tiny_pipeline.stats().dropped_count, 1);
        assert!(tiny_pipeline
            .query_file_logs(&FileLogQuery::default())
            .is_empty());
        assert!(fs::metadata(tiny_dir.path().join(APP_LOG_FILE))
            .map(|meta| meta.len() == 0)
            .unwrap_or(true));

        let full_dir = TempLogDir::new();
        let full_max = 256u64;
        let full_valid = PersistedLogRecord {
            id: 7,
            ts_ms: 1_700_000_000_000,
            level: "INFO".to_string(),
            target: "ocr_desktop".to_string(),
            source: "app".to_string(),
            task_id: None,
            message: "before full corrupt tail".to_string(),
        };
        let valid_part = format!(
            "{}\n",
            serde_json::to_string(&full_valid).expect("serialize valid")
        );
        assert!(valid_part.len() < full_max as usize);
        let tail_len = full_max as usize - valid_part.len();
        let corrupt_tail = format!(
            "{{\"id\":999,\"message\":\"{}",
            "x".repeat(tail_len.saturating_sub(22))
        );
        let corrupt_tail = format!(
            "{corrupt_tail}{}",
            "x".repeat(tail_len - corrupt_tail.len())
        );
        assert_eq!(valid_part.len() + corrupt_tail.len(), full_max as usize);
        assert!(!corrupt_tail.ends_with('\n'));
        fs::write(
            full_dir.path().join(APP_LOG_FILE),
            format!("{valid_part}{corrupt_tail}"),
        )
        .expect("write full app log");
        let (full_pipeline, _) = test_pipeline(&full_dir, full_max, 1);
        let appended = full_pipeline
            .record_app_log("INFO", None, "after full-tail recovery")
            .expect("full tail recovery record");
        assert!(full_pipeline.flush_and_shutdown(Duration::from_secs(2)));
        assert_eq!(full_pipeline.stats().write_error_count, 0);
        let current_len = fs::metadata(full_dir.path().join(APP_LOG_FILE))
            .expect("current log metadata")
            .len();
        let archive_len = fs::metadata(full_dir.path().join("app.1.jsonl"))
            .expect("archive log metadata")
            .len();
        assert!(
            current_len <= full_max,
            "current log exceeded limit: {current_len}"
        );
        assert!(
            archive_len <= full_max,
            "archive log exceeded limit: {archive_len}"
        );
        let full_queried = full_pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(full_queried, vec![full_valid.clone(), appended]);

        let zero_backup_dir = TempLogDir::new();
        let zero_valid = PersistedLogRecord {
            message: "a".to_string(),
            ..full_valid.clone()
        };
        let zero_valid_part = format!(
            "{}\n",
            serde_json::to_string(&zero_valid).expect("serialize zero valid")
        );
        assert!(zero_valid_part.len() < full_max as usize);
        let zero_tail_len = full_max as usize - zero_valid_part.len();
        let zero_tail = format!(
            "{{\"broken\":\"{}",
            "y".repeat(zero_tail_len.saturating_sub(12))
        );
        let zero_tail = format!("{zero_tail}{}", "y".repeat(zero_tail_len - zero_tail.len()));
        assert_eq!(zero_valid_part.len() + zero_tail.len(), full_max as usize);
        assert!(!zero_tail.ends_with('\n'));
        fs::write(
            zero_backup_dir.path().join(APP_LOG_FILE),
            format!("{zero_valid_part}{zero_tail}"),
        )
        .expect("write zero-backup full app log");
        let (zero_backup_pipeline, _) = test_pipeline(&zero_backup_dir, full_max, 0);
        let zero_appended = zero_backup_pipeline
            .record_app_log("INFO", None, "b")
            .expect("zero backup record");
        assert!(zero_backup_pipeline.flush_and_shutdown(Duration::from_secs(2)));
        assert_eq!(zero_backup_pipeline.stats().write_error_count, 0);
        assert!(!zero_backup_dir.path().join("app.1.jsonl").exists());
        assert!(
            fs::metadata(zero_backup_dir.path().join(APP_LOG_FILE))
                .expect("zero-backup log metadata")
                .len()
                <= full_max
        );
        let zero_queried = zero_backup_pipeline.query_file_logs(&FileLogQuery::default());
        assert_eq!(zero_queried, vec![zero_valid, zero_appended]);
    }

    #[test]
    fn noop_pipeline_assigns_monotonic_ids_without_disk() {
        let secrets = Arc::new(SecretRegistry::new());
        let pipeline = LogPipeline::noop(secrets);
        let first = pipeline
            .record_app_log("INFO", None, "memory only")
            .expect("noop first");
        let second = pipeline
            .record_app_log("WARN", None, "memory only two")
            .expect("noop second");
        assert_eq!(first.id, 1);
        assert_eq!(second.id, 2);
        assert_eq!(pipeline.stats().dropped_count, 0);
        assert!(pipeline
            .query_file_logs(&FileLogQuery::default())
            .is_empty());
        assert!(pipeline.flush_and_shutdown(Duration::from_millis(10)));
        assert!(pipeline.flush_and_shutdown(Duration::from_millis(10)));
    }

    #[test]
    fn panic_log_privacy_boundaries() {
        use std::sync::atomic::AtomicBool;

        static PANIC_HOOK_TEST_LOCK: Mutex<()> = Mutex::new(());

        let dir = TempLogDir::new();
        let failed = append_panic_line_with(dir.path(), "must-not-write", &|_file: &File| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "simulated permission failure",
            ))
        });
        assert!(failed.is_err());
        assert_eq!(
            fs::metadata(dir.path().join(PANIC_LOG_FILE))
                .map(|meta| meta.len())
                .unwrap_or(0),
            0
        );

        let secrets = Arc::new(SecretRegistry::new());
        secrets.update(vec![
            "secret-line1\nsecret-line2".to_string(),
            "loc-line1\nloc-line2".to_string(),
        ]);
        let line = build_panic_line(
            &secrets,
            1_700_000_000_000,
            "main",
            "src/loc-line1\nloc-line2.rs",
            "boom secret-line1\nsecret-line2 end\r\nrest",
        );
        assert!(!line.contains('\n'));
        assert!(!line.contains('\r'));
        assert!(!line.contains("secret-line1"));
        assert!(!line.contains("secret-line2"));
        assert!(!line.contains("secret-line1\\nsecret-line2"));
        assert!(!line.contains("loc-line1"));
        assert!(!line.contains("loc-line2"));
        assert!(!line.contains("loc-line1\\nloc-line2"));
        assert!(line.contains("[REDACTED]"));

        let _guard = PANIC_HOOK_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let original_hook = std::panic::take_hook();
        let previous_called = Arc::new(AtomicBool::new(false));
        let previous_hook_flag = Arc::clone(&previous_called);
        std::panic::set_hook(Box::new(move |_| {
            previous_hook_flag.store(true, Ordering::SeqCst);
        }));
        let hook_dir = TempLogDir::new();
        install_panic_hook_with(
            hook_dir.path().to_path_buf(),
            Arc::clone(&secrets),
            |_file: &File| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated permission failure",
                ))
            },
        );
        let panic_result = std::panic::catch_unwind(|| {
            panic!("boom secret-line1\nsecret-line2");
        });
        std::panic::set_hook(original_hook);
        assert!(panic_result.is_err());
        assert!(previous_called.load(Ordering::SeqCst));
        assert_eq!(
            fs::metadata(hook_dir.path().join(PANIC_LOG_FILE))
                .map(|meta| meta.len())
                .unwrap_or(0),
            0
        );
    }
}
