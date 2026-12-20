//! 本地回环 HTTP/1.1 媒体服务：白名单文件 Range 直出 + FFmpeg 实时 fragmented MP4 换壳/转流。
//!
//! 仅监听 `127.0.0.1:0`，通过随机 token 与 media_id 白名单对外提供受控播放地址。
#![allow(dead_code)]

use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ocr_core::ffmpeg::FfmpegTools;
use ocr_core::types::VideoMeta;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{ChildStdout, Command};

const MAX_REGISTERED_MEDIA: usize = 64;
const MAX_HEADER_BYTES: usize = 8 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_BUFFER_BYTES: usize = 64 * 1024;
const MAX_START_MS: u64 = 86_400_000_000;

type RngBytes = Arc<dyn Fn() -> Result<[u8; 16], String> + Send + Sync>;
type PreSpawnHook = Arc<
    dyn Fn(u64, String) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// 实时转流各阶段的超时配置，单测可注入短超时验证回收路径。
#[derive(Debug, Clone, Copy)]
pub struct StreamTimeouts {
    pub first_byte: Duration,
    pub idle_read: Duration,
    pub write_timeout: Duration,
}

impl Default for StreamTimeouts {
    fn default() -> Self {
        Self {
            first_byte: Duration::from_secs(10),
            idle_read: Duration::from_secs(30),
            write_timeout: Duration::from_secs(10),
        }
    }
}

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

/// 播放模式：浏览器原生直出 / 无损换壳转 AAC / 重编码转流。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackMode {
    Direct,
    Remux,
    Transcode,
}

/// 根据视频元数据与路径扩展名决定最合适的播放模式。
pub fn choose_playback_mode(meta: &VideoMeta) -> PlaybackMode {
    let ext = meta
        .path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();

    let container_tokens: Vec<String> = meta
        .container
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    let container_only_webm =
        !container_tokens.is_empty() && container_tokens.iter().all(|t| t == "webm");
    let is_webm = ext == "webm" || (ext != "mkv" && container_only_webm);
    let is_mp4 = !is_webm
        && (matches!(ext.as_str(), "mp4" | "m4v" | "mov")
            || container_tokens
                .iter()
                .any(|t| matches!(t.as_str(), "mp4" | "m4v" | "mov" | "quicktime")));

    let video = meta
        .codec
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let audio = meta
        .audio_codec
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase());

    if is_webm
        && matches!(video.as_str(), "vp8" | "vp9" | "av1")
        && matches!(audio.as_deref(), None | Some("opus") | Some("vorbis"))
    {
        return PlaybackMode::Direct;
    }

    if is_mp4
        && matches!(video.as_str(), "h264" | "avc1")
        && matches!(
            audio.as_deref(),
            None | Some("aac") | Some("mp3") | Some("flac")
        )
    {
        return PlaybackMode::Direct;
    }

    if matches!(video.as_str(), "h264" | "avc1") {
        return PlaybackMode::Remux;
    }

    PlaybackMode::Transcode
}

/// Direct 模式下根据路径扩展名返回响应 Content-Type。
pub fn content_type_for_direct(meta: &VideoMeta) -> &'static str {
    let ext = meta
        .path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    match ext.as_str() {
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        _ => "video/mp4",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeError {
    /// 合法语法但范围无法满足（含空文件、起点越界、零后缀）。
    Unsatisfiable,
    /// 语法非法、反转区间或不支持的多区间。
    Invalid,
}

fn parse_decimal_u64_saturating(s: &str) -> Result<u64, RangeError> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RangeError::Invalid);
    }
    let mut value = 0u64;
    for byte in s.bytes() {
        value = value
            .saturating_mul(10)
            .saturating_add(u64::from(byte - b'0'));
    }
    Ok(value)
}

/// 解析单区间 `Range` 头（`bytes=start-end` / `bytes=start-` / `bytes=-suffix`）。
pub fn parse_byte_range(header: &str, file_len: u64) -> Result<(u64, u64), RangeError> {
    let trimmed = header.trim();
    let bytes_part = trimmed
        .get(..6)
        .filter(|prefix| prefix.eq_ignore_ascii_case("bytes="))
        .map(|_| &trimmed[6..])
        .ok_or(RangeError::Invalid)?;

    if bytes_part.is_empty() || bytes_part.contains(',') {
        return Err(RangeError::Invalid);
    }

    let (start_str, end_str) = bytes_part.split_once('-').ok_or(RangeError::Invalid)?;

    if start_str.is_empty() {
        if end_str.is_empty() {
            return Err(RangeError::Invalid);
        }
        let suffix = parse_decimal_u64_saturating(end_str)?;
        if suffix == 0 || file_len == 0 {
            return Err(RangeError::Unsatisfiable);
        }
        let start = file_len.saturating_sub(suffix);
        return Ok((start, file_len - 1));
    }

    let start = parse_decimal_u64_saturating(start_str)?;
    if end_str.is_empty() {
        if file_len == 0 || start >= file_len {
            return Err(RangeError::Unsatisfiable);
        }
        return Ok((start, file_len - 1));
    }

    let end = parse_decimal_u64_saturating(end_str)?;
    if start > end {
        return Err(RangeError::Invalid);
    }
    if file_len == 0 || start >= file_len {
        return Err(RangeError::Unsatisfiable);
    }
    Ok((start, end.min(file_len - 1)))
}

#[derive(Debug, Clone)]
struct RegisteredMedia {
    path: PathBuf,
    mode: PlaybackMode,
    content_type: String,
    duration_ms: u64,
    last_access: u64,
    protected: bool,
}

#[derive(Debug)]
pub struct PlaybackRegistration {
    pub media_id: String,
    pub url: String,
    pub mode: PlaybackMode,
    pub seekable: bool,
}

struct ActiveStream {
    id: u64,
    cancel_tx: tokio::sync::watch::Sender<bool>,
}

struct ServiceState {
    closing: bool,
    registry: HashMap<String, RegisteredMedia>,
    active_streams: HashMap<String, ActiveStream>,
    next_stream_id: u64,
    next_access_seq: u64,
}

struct StreamAdmission {
    media: RegisteredMedia,
    stream_id: u64,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
}

enum AdmissionError {
    Closing,
    NotFound,
    InvalidStart,
}

struct Inner {
    port: u16,
    token: String,
    rng: RngBytes,
    state: Mutex<ServiceState>,
    timeouts: StreamTimeouts,
    pre_spawn_hook: Option<PreSpawnHook>,
    ffmpeg_resolver: Arc<dyn Fn() -> Option<FfmpegTools> + Send + Sync>,
    in_flight_streams: AtomicUsize,
    stream_done_notify: tokio::sync::Notify,
}

/// 已接纳流的生命周期守卫：仅在流处理路径（含子进程回收）结束后才递减计数并唤醒关停等待。
struct StreamInFlightGuard<'a> {
    inner: &'a Inner,
}

impl Drop for StreamInFlightGuard<'_> {
    fn drop(&mut self) {
        self.inner.in_flight_streams.fetch_sub(1, Ordering::SeqCst);
        self.inner.stream_done_notify.notify_waiters();
    }
}

impl Inner {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, ServiceState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn admit_stream(
        &self,
        media_id: &str,
        start_ms: u64,
    ) -> Result<StreamAdmission, AdmissionError> {
        let (admission, old_stream) = {
            let mut state = self.lock_state();
            if state.closing {
                return Err(AdmissionError::Closing);
            }
            let duration_ms = match state.registry.get(media_id) {
                Some(media) => media.duration_ms,
                None => return Err(AdmissionError::NotFound),
            };
            if duration_ms > 0 && start_ms >= duration_ms {
                return Err(AdmissionError::InvalidStart);
            }
            state.next_access_seq = state.next_access_seq.wrapping_add(1);
            let access_seq = state.next_access_seq;
            let media = {
                let entry = state
                    .registry
                    .get_mut(media_id)
                    .expect("registry entry checked above");
                entry.last_access = access_seq;
                entry.clone()
            };
            let stream_id = state.next_stream_id;
            state.next_stream_id = state.next_stream_id.wrapping_add(1);
            let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
            let old_stream = state.active_streams.insert(
                media_id.to_string(),
                ActiveStream {
                    id: stream_id,
                    cancel_tx,
                },
            );
            self.in_flight_streams.fetch_add(1, Ordering::SeqCst);
            (
                StreamAdmission {
                    media,
                    stream_id,
                    cancel_rx,
                },
                old_stream,
            )
        };
        if let Some(old_stream) = old_stream {
            let _ = old_stream.cancel_tx.send(true);
        }
        Ok(admission)
    }

    fn remove_active(&self, media_id: &str, stream_id: u64) {
        let mut state = self.lock_state();
        if state
            .active_streams
            .get(media_id)
            .map(|stream| stream.id == stream_id)
            .unwrap_or(false)
        {
            state.active_streams.remove(media_id);
        }
    }

    fn stop_stream_for(&self, media_id: &str) {
        let removed = {
            let mut state = self.lock_state();
            state.active_streams.remove(media_id)
        };
        if let Some(stream) = removed {
            let _ = stream.cancel_tx.send(true);
        }
    }

    fn stop_active_streams(&self) {
        let removed: Vec<ActiveStream> = {
            let mut state = self.lock_state();
            state
                .active_streams
                .drain()
                .map(|(_, stream)| stream)
                .collect()
        };
        for stream in removed {
            let _ = stream.cancel_tx.send(true);
        }
    }

    fn begin_shutdown(&self) {
        let removed: Vec<ActiveStream> = {
            let mut state = self.lock_state();
            state.closing = true;
            state
                .active_streams
                .drain()
                .map(|(_, stream)| stream)
                .collect()
        };
        for stream in removed {
            let _ = stream.cancel_tx.send(true);
        }
    }
}

/// 本地媒体 HTTP 服务句柄；Drop 时关闭监听并终止活跃流。
pub struct MediaServer {
    inner: Arc<Inner>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl MediaServer {
    pub async fn start(
        ffmpeg_resolver: Arc<dyn Fn() -> Option<FfmpegTools> + Send + Sync>,
    ) -> Result<Self, String> {
        Self::start_with_rng(ffmpeg_resolver, Arc::new(os_random_bytes_16)).await
    }

    /// 测试/嵌入可注入随机源；随机源失败时在绑定监听前直接返回 `Err`。
    pub async fn start_with_rng(
        ffmpeg_resolver: Arc<dyn Fn() -> Option<FfmpegTools> + Send + Sync>,
        rng: RngBytes,
    ) -> Result<Self, String> {
        Self::start_with_config(ffmpeg_resolver, rng, StreamTimeouts::default(), None).await
    }

    async fn start_with_config(
        ffmpeg_resolver: Arc<dyn Fn() -> Option<FfmpegTools> + Send + Sync>,
        rng: RngBytes,
        timeouts: StreamTimeouts,
        pre_spawn_hook: Option<PreSpawnHook>,
    ) -> Result<Self, String> {
        let token = random_hex_32(&rng)?;
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| format!("绑定本地媒体服务端口失败：{e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("读取本地媒体服务端口失败：{e}"))?
            .port();

        let inner = Arc::new(Inner {
            port,
            token,
            rng,
            state: Mutex::new(ServiceState {
                closing: false,
                registry: HashMap::new(),
                active_streams: HashMap::new(),
                next_stream_id: 1,
                next_access_seq: 1,
            }),
            timeouts,
            pre_spawn_hook,
            ffmpeg_resolver,
            in_flight_streams: AtomicUsize::new(0),
            stream_done_notify: tokio::sync::Notify::new(),
        });
        let accept_inner = inner.clone();
        let accept_task = tokio::spawn(async move {
            accept_loop(listener, accept_inner).await;
        });
        Ok(Self { inner, accept_task })
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    pub fn register(
        &self,
        path: PathBuf,
        mode: PlaybackMode,
        content_type: String,
        duration_ms: u64,
    ) -> Result<PlaybackRegistration, String> {
        let media_id = random_hex_32(&self.inner.rng)?;
        let canonical_key = path.canonicalize().unwrap_or_else(|_| path.clone());
        let mut removed_ids = Vec::new();
        let mut cancelled_streams: Vec<ActiveStream> = Vec::new();
        {
            let mut state = self.inner.lock_state();
            let existing_ids: Vec<String> = state
                .registry
                .iter()
                .filter(|(_, media)| {
                    media
                        .path
                        .canonicalize()
                        .unwrap_or_else(|_| media.path.clone())
                        == canonical_key
                })
                .map(|(id, _)| id.clone())
                .collect();

            // 仅“新路径”触发容量淘汰；同路径重新注册直接覆盖旧项。
            if existing_ids.is_empty() && state.registry.len() >= MAX_REGISTERED_MEDIA {
                let need = state.registry.len() - MAX_REGISTERED_MEDIA + 1;
                let mut candidates: Vec<(u64, String)> = state
                    .registry
                    .iter()
                    .filter(|(id, media)| {
                        !media.protected && !state.active_streams.contains_key(*id)
                    })
                    .map(|(id, media)| (media.last_access, id.clone()))
                    .collect();
                if candidates.len() < need {
                    return Err("media registry capacity exceeded".to_string());
                }
                candidates.sort();
                for (_, id) in candidates.into_iter().take(need) {
                    if state.registry.remove(&id).is_some() {
                        removed_ids.push(id);
                    }
                }
            }

            for id in existing_ids {
                state.registry.remove(&id);
                removed_ids.push(id);
            }
            state.next_access_seq = state.next_access_seq.wrapping_add(1);
            let access_seq = state.next_access_seq;
            state.registry.insert(
                media_id.clone(),
                RegisteredMedia {
                    path,
                    mode,
                    content_type,
                    duration_ms,
                    last_access: access_seq,
                    protected: false,
                },
            );
            for id in &removed_ids {
                if let Some(stream) = state.active_streams.remove(id) {
                    cancelled_streams.push(stream);
                }
            }
        }
        for stream in cancelled_streams {
            let _ = stream.cancel_tx.send(true);
        }

        let url = format!(
            "http://127.0.0.1:{}/media/{}?token={}",
            self.inner.port, media_id, self.inner.token
        );
        Ok(PlaybackRegistration {
            media_id,
            url,
            mode,
            seekable: mode == PlaybackMode::Direct,
        })
    }

    /// 标记媒体会话受保护（Direct 后续 Range 请求期间不被容量淘汰）。
    pub fn mark_active(&self, media_id: &str) -> bool {
        let mut state = self.inner.lock_state();
        if !state.registry.contains_key(media_id) {
            return false;
        }
        state.next_access_seq = state.next_access_seq.wrapping_add(1);
        let access_seq = state.next_access_seq;
        if let Some(media) = state.registry.get_mut(media_id) {
            media.protected = true;
            media.last_access = access_seq;
        }
        true
    }

    /// 解除显式会话保护。
    pub fn release_active(&self, media_id: &str) -> bool {
        let mut state = self.inner.lock_state();
        if let Some(media) = state.registry.get_mut(media_id) {
            media.protected = false;
            true
        } else {
            false
        }
    }

    pub fn build_stream_url(&self, media_id: &str, start_ms: Option<u64>) -> Option<String> {
        let exists = {
            let state = self.inner.lock_state();
            state.registry.contains_key(media_id)
        };
        if !exists {
            return None;
        }
        let mut url = format!(
            "http://127.0.0.1:{}/media/{}?token={}",
            self.inner.port, media_id, self.inner.token
        );
        if let Some(ms) = start_ms {
            url.push_str(&format!("&start_ms={ms}"));
        }
        Some(url)
    }

    pub fn stop_active_streams(&self) {
        self.inner.stop_active_streams();
    }

    pub fn stop_stream_for(&self, media_id: &str) {
        self.inner.stop_stream_for(media_id);
    }

    /// 禁止新流准入、取消所有已接纳流，并等待其子进程终止回收完成。
    ///
    /// 在 `timeout` 内全部回收完成时返回 `true`，否则返回 `false`。
    pub async fn shutdown_and_wait(&self, timeout: Duration) -> bool {
        self.inner.begin_shutdown();
        let wait_for_drain = async {
            loop {
                let notified = self.inner.stream_done_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.inner.in_flight_streams.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(timeout, wait_for_drain).await.is_ok()
    }
}

impl Drop for MediaServer {
    fn drop(&mut self) {
        self.inner.begin_shutdown();
        self.accept_task.abort();
    }
}

#[cfg(unix)]
fn os_random_bytes_16() -> Result<[u8; 16], String> {
    use std::io::Read;

    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("打开系统随机源 /dev/urandom 失败：{e}"))?;
    let mut bytes = [0u8; 16];
    file.read_exact(&mut bytes)
        .map_err(|e| format!("读取系统随机源 /dev/urandom 失败：{e}"))?;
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

fn random_hex_32(rng: &RngBytes) -> Result<String, String> {
    let bytes = rng()?;
    let hi = u64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes"));
    let lo = u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes"));
    Ok(format!("{hi:016x}{lo:016x}"))
}

async fn accept_loop(listener: TcpListener, inner: Arc<Inner>) {
    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let inner = inner.clone();
                tokio::spawn(async move {
                    handle_connection(stream, inner).await;
                });
            }
            Err(error) => {
                tracing::debug!(error = %error, "媒体服务接受连接失败");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

struct ParsedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

fn parse_request_head(buf: &[u8]) -> Result<ParsedRequest, ()> {
    let text = String::from_utf8_lossy(buf);
    let mut lines = text.lines();
    let request_line = lines.next().ok_or(())?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or(())?.to_string();
    let target = parts.next().ok_or(())?.to_string();
    let _version = parts.next().ok_or(())?;
    if parts.next().is_some() {
        return Err(());
    }

    let mut headers = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Ok(ParsedRequest {
        method,
        target,
        headers,
    })
}

async fn read_request_head(stream: &mut TcpStream) -> Result<Vec<u8>, ()> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let remaining = MAX_HEADER_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            return Err(());
        }
        let max_read = remaining.min(chunk.len());
        let n = stream.read(&mut chunk[..max_read]).await.map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.windows(2).any(|w| w == b"\n\n") {
            return Ok(buf);
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(());
        }
    }
}

fn extract_media_id(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/media/")?;
    if id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(id)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn query_lookup<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        if k == key {
            Some(v)
        } else {
            None
        }
    })
}

fn parse_start_ms_param(query: &str) -> Result<u64, ()> {
    let mut found: Option<&str> = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "start_ms" {
            found = Some(value);
            break;
        }
    }
    let Some(value) = found else {
        return Ok(0);
    };
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    let parsed = value.parse::<u64>().map_err(|_| ())?;
    if parsed > MAX_START_MS {
        return Err(());
    }
    Ok(parsed)
}

async fn send_status(stream: &mut TcpStream, status: &str, extra_headers: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\n{extra_headers}Cache-Control: no-store\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn handle_connection(mut stream: TcpStream, inner: Arc<Inner>) {
    let head = match tokio::time::timeout(HEADER_TIMEOUT, read_request_head(&mut stream)).await {
        Ok(Ok(head)) => head,
        _ => {
            send_status(&mut stream, "400 Bad Request", "").await;
            return;
        }
    };
    let request = match parse_request_head(&head) {
        Ok(request) => request,
        Err(()) => {
            send_status(&mut stream, "400 Bad Request", "").await;
            return;
        }
    };

    if request.method != "GET" && request.method != "HEAD" {
        send_status(
            &mut stream,
            "405 Method Not Allowed",
            "Allow: GET, HEAD\r\n",
        )
        .await;
        return;
    }

    let (path, query) = match request.target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (request.target.as_str(), ""),
    };
    let media_id = match extract_media_id(path) {
        Some(id) => id.to_string(),
        None => {
            send_status(&mut stream, "403 Forbidden", "").await;
            return;
        }
    };

    let token_ok = query_lookup(query, "token")
        .map(|token| constant_time_eq(token.as_bytes(), inner.token.as_bytes()))
        .unwrap_or(false);
    if !token_ok {
        send_status(&mut stream, "403 Forbidden", "").await;
        return;
    }

    let media = {
        let mut state = inner.lock_state();
        if state.registry.contains_key(&media_id) {
            state.next_access_seq = state.next_access_seq.wrapping_add(1);
            let access_seq = state.next_access_seq;
            let entry = state
                .registry
                .get_mut(&media_id)
                .expect("registry entry checked above");
            entry.last_access = access_seq;
            Some(entry.clone())
        } else {
            None
        }
    };
    let Some(media) = media else {
        send_status(&mut stream, "404 Not Found", "").await;
        return;
    };

    match media.mode {
        PlaybackMode::Direct => {
            let range_headers: Vec<String> = if request.method == "HEAD" {
                Vec::new()
            } else {
                request
                    .headers
                    .iter()
                    .filter(|(name, _)| name == "range")
                    .map(|(_, value)| value.clone())
                    .collect()
            };
            serve_direct(stream, &media, &request.method, &range_headers).await;
        }
        PlaybackMode::Remux | PlaybackMode::Transcode => {
            let start_ms = match parse_start_ms_param(query) {
                Ok(ms) => ms,
                Err(()) => {
                    send_status(&mut stream, "400 Bad Request", "").await;
                    return;
                }
            };
            if request.method == "HEAD" {
                if media.duration_ms > 0 && start_ms >= media.duration_ms {
                    send_status(&mut stream, "400 Bad Request", "").await;
                    return;
                }
                let head = "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nAccept-Ranges: none\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.shutdown().await;
                return;
            }
            serve_streaming(stream, &inner, &media_id, start_ms).await;
        }
    }
}

async fn serve_direct(
    mut stream: TcpStream,
    media: &RegisteredMedia,
    method: &str,
    range_headers: &[String],
) {
    let mut file = match tokio::fs::File::open(&media.path).await {
        Ok(file) => file,
        Err(_) => {
            send_status(&mut stream, "500 Internal Server Error", "").await;
            return;
        }
    };
    let total = match file.metadata().await {
        Ok(meta) => meta.len(),
        Err(_) => {
            send_status(&mut stream, "500 Internal Server Error", "").await;
            return;
        }
    };

    let is_head = method == "HEAD";
    let partial = !is_head && !range_headers.is_empty();
    let (start, end) = if is_head || range_headers.is_empty() {
        if total == 0 {
            (0, 0)
        } else {
            (0, total - 1)
        }
    } else if range_headers.len() > 1 {
        send_status(
            &mut stream,
            "416 Range Not Satisfiable",
            &format!("Content-Range: bytes */{total}\r\n"),
        )
        .await;
        return;
    } else {
        match parse_byte_range(&range_headers[0], total) {
            Ok((start, end)) => (start, end),
            Err(_) => {
                send_status(
                    &mut stream,
                    "416 Range Not Satisfiable",
                    &format!("Content-Range: bytes */{total}\r\n"),
                )
                .await;
                return;
            }
        }
    };
    let content_len = if total == 0 && !partial {
        0
    } else {
        end - start + 1
    };

    let status = if partial {
        "HTTP/1.1 206 Partial Content"
    } else {
        "HTTP/1.1 200 OK"
    };
    let mut head = format!(
        "{status}\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\n",
        media.content_type
    );
    if partial {
        head.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {content_len}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
    ));
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    if method == "HEAD" {
        let _ = stream.shutdown().await;
        return;
    }
    if content_len == 0 {
        let _ = stream.shutdown().await;
        return;
    }
    if start > 0 && file.seek(SeekFrom::Start(start)).await.is_err() {
        return;
    }

    let mut remaining = content_len;
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let n = match file.read(&mut buf[..want]).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if let Err(error) = stream.write_all(&buf[..n]).await {
            if matches!(
                error.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ) {
                return;
            }
            return;
        }
        remaining -= n as u64;
    }
    let _ = stream.shutdown().await;
}

enum ReadOutcome {
    Data(usize),
    Eof,
    Failed,
    Cancelled,
    TimedOut,
}

enum WriteOutcome {
    Ok,
    Failed,
    Cancelled,
    TimedOut,
}

enum StreamOutcome {
    Finished,
    Cancelled,
    FirstByteTimeout,
    FirstByteFailed,
    ServerError,
}

async fn wait_for_cancel(cancel_rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    loop {
        if cancel_rx.changed().await.is_err() {
            return;
        }
        if *cancel_rx.borrow() {
            return;
        }
    }
}

async fn read_stream_with_timeout(
    stdout: &mut ChildStdout,
    buf: &mut [u8],
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    timeout: Duration,
) -> ReadOutcome {
    if *cancel_rx.borrow() {
        return ReadOutcome::Cancelled;
    }
    let read_fut = tokio::time::timeout(timeout, stdout.read(buf));
    tokio::pin!(read_fut);
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel_rx) => ReadOutcome::Cancelled,
        result = &mut read_fut => match result {
            Ok(Ok(0)) => ReadOutcome::Eof,
            Ok(Ok(n)) => ReadOutcome::Data(n),
            Ok(Err(_)) => ReadOutcome::Failed,
            Err(_) => ReadOutcome::TimedOut,
        },
    }
}

async fn write_stream_with_timeout(
    stream: &mut TcpStream,
    data: &[u8],
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    timeout: Duration,
) -> WriteOutcome {
    if *cancel_rx.borrow() {
        return WriteOutcome::Cancelled;
    }
    let write_fut = tokio::time::timeout(timeout, stream.write_all(data));
    tokio::pin!(write_fut);
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel_rx) => WriteOutcome::Cancelled,
        result = &mut write_fut => match result {
            Ok(Ok(())) => WriteOutcome::Ok,
            Ok(Err(_)) => WriteOutcome::Failed,
            Err(_) => WriteOutcome::TimedOut,
        },
    }
}

async fn run_stream_child(
    stream: &mut TcpStream,
    stdout: &mut ChildStdout,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    timeouts: &StreamTimeouts,
) -> StreamOutcome {
    if *cancel_rx.borrow() {
        return StreamOutcome::Cancelled;
    }
    let mut buf = vec![0u8; STREAM_BUFFER_BYTES];
    let first_n =
        match read_stream_with_timeout(stdout, &mut buf, cancel_rx, timeouts.first_byte).await {
            ReadOutcome::Data(n) => n,
            ReadOutcome::Cancelled => return StreamOutcome::Cancelled,
            ReadOutcome::TimedOut => return StreamOutcome::FirstByteTimeout,
            ReadOutcome::Eof | ReadOutcome::Failed => return StreamOutcome::FirstByteFailed,
        };

    let head = "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nAccept-Ranges: none\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n";
    match write_stream_with_timeout(stream, head.as_bytes(), cancel_rx, timeouts.write_timeout)
        .await
    {
        WriteOutcome::Ok => {}
        WriteOutcome::Cancelled => return StreamOutcome::Cancelled,
        WriteOutcome::Failed | WriteOutcome::TimedOut => return StreamOutcome::Finished,
    }
    match write_stream_with_timeout(stream, &buf[..first_n], cancel_rx, timeouts.write_timeout)
        .await
    {
        WriteOutcome::Ok => {}
        WriteOutcome::Cancelled => return StreamOutcome::Cancelled,
        WriteOutcome::Failed | WriteOutcome::TimedOut => return StreamOutcome::Finished,
    }

    loop {
        match read_stream_with_timeout(stdout, &mut buf, cancel_rx, timeouts.idle_read).await {
            ReadOutcome::Data(n) => {
                match write_stream_with_timeout(
                    stream,
                    &buf[..n],
                    cancel_rx,
                    timeouts.write_timeout,
                )
                .await
                {
                    WriteOutcome::Ok => {}
                    WriteOutcome::Cancelled => return StreamOutcome::Cancelled,
                    WriteOutcome::Failed | WriteOutcome::TimedOut => {
                        return StreamOutcome::Finished
                    }
                }
            }
            ReadOutcome::Cancelled => return StreamOutcome::Cancelled,
            ReadOutcome::Eof | ReadOutcome::Failed | ReadOutcome::TimedOut => {
                return StreamOutcome::Finished;
            }
        }
    }
}

async fn serve_streaming(mut stream: TcpStream, inner: &Arc<Inner>, media_id: &str, start_ms: u64) {
    let admission = match inner.admit_stream(media_id, start_ms) {
        Ok(admission) => admission,
        Err(AdmissionError::Closing) => {
            send_status(&mut stream, "503 Service Unavailable", "").await;
            return;
        }
        Err(AdmissionError::NotFound) => {
            send_status(&mut stream, "404 Not Found", "").await;
            return;
        }
        Err(AdmissionError::InvalidStart) => {
            send_status(&mut stream, "400 Bad Request", "").await;
            return;
        }
    };
    let StreamAdmission {
        media,
        stream_id,
        mut cancel_rx,
    } = admission;
    let in_flight_guard = StreamInFlightGuard {
        inner: inner.as_ref(),
    };

    let Some(tools) = (inner.ffmpeg_resolver)() else {
        inner.remove_active(media_id, stream_id);
        send_status(&mut stream, "500 Internal Server Error", "").await;
        return;
    };

    let start_secs = format!("{}.{:03}", start_ms / 1000, start_ms % 1000);
    let mut cmd: Command = Command::from(tools.command(&tools.ffmpeg));
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-ss")
        .arg(&start_secs)
        .arg("-i")
        .arg(&media.path)
        .arg("-map")
        .arg("0:v:0")
        .arg("-map")
        .arg("0:a:0?");
    match media.mode {
        PlaybackMode::Remux => {
            cmd.args([
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "-b:a",
                "160k",
                "-ac",
                "2",
                "-movflags",
                "frag_keyframe+empty_moov+default_base_moof",
                "-f",
                "mp4",
                "pipe:1",
            ]);
        }
        PlaybackMode::Transcode => {
            cmd.args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-crf",
                "24",
                "-pix_fmt",
                "yuv420p",
                "-vf",
                "scale='min(1280,iw)':-2",
                "-c:a",
                "aac",
                "-b:a",
                "128k",
                "-ac",
                "2",
                "-movflags",
                "frag_keyframe+empty_moov+default_base_moof",
                "-f",
                "mp4",
                "pipe:1",
            ]);
        }
        PlaybackMode::Direct => {}
    }
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    if *cancel_rx.borrow() {
        inner.remove_active(media_id, stream_id);
        return;
    }
    if let Some(hook) = &inner.pre_spawn_hook {
        let hook_fut = hook(stream_id, media_id.to_string());
        tokio::pin!(hook_fut);
        tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancel_rx) => {
                inner.remove_active(media_id, stream_id);
                return;
            }
            _ = &mut hook_fut => {}
        }
    }
    if *cancel_rx.borrow() {
        inner.remove_active(media_id, stream_id);
        return;
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(error = %error, "启动 FFmpeg 媒体流失败");
            inner.remove_active(media_id, stream_id);
            send_status(&mut stream, "500 Internal Server Error", "").await;
            return;
        }
    };

    let outcome = match child.stdout.take() {
        Some(mut stdout) => {
            run_stream_child(&mut stream, &mut stdout, &mut cancel_rx, &inner.timeouts).await
        }
        None => StreamOutcome::ServerError,
    };

    let _ = child.start_kill();
    let _ = child.wait().await;
    inner.remove_active(media_id, stream_id);
    drop(in_flight_guard);

    match outcome {
        StreamOutcome::Finished | StreamOutcome::Cancelled => {
            let _ = stream.shutdown().await;
        }
        StreamOutcome::FirstByteTimeout => {
            let _ = tokio::time::timeout(
                inner.timeouts.write_timeout,
                send_status(&mut stream, "504 Gateway Timeout", ""),
            )
            .await;
        }
        StreamOutcome::FirstByteFailed => {
            let _ = tokio::time::timeout(
                inner.timeouts.write_timeout,
                send_status(&mut stream, "502 Bad Gateway", ""),
            )
            .await;
        }
        StreamOutcome::ServerError => {
            let _ = tokio::time::timeout(
                inner.timeouts.write_timeout,
                send_status(&mut stream, "500 Internal Server Error", ""),
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    fn make_meta(path: &str, codec: &str, container: &str, audio: Option<&str>) -> VideoMeta {
        VideoMeta {
            path: PathBuf::from(path),
            width: 1920,
            height: 1080,
            duration_ms: 1000,
            fps: 30.0,
            bit_depth: None,
            codec: Some(codec.to_string()),
            pix_fmt: None,
            container: Some(container.to_string()),
            audio_codec: audio.map(ToString::to_string),
            subtitle_streams: Vec::new(),
        }
    }

    #[test]
    fn choose_playback_mode_matrix() {
        let cases = [
            (
                "mp4_h264_aac_is_direct",
                make_meta(
                    "/tmp/movie.mp4",
                    "h264",
                    "mov,mp4,m4a,3gp,3g2,mj2",
                    Some("aac"),
                ),
                PlaybackMode::Direct,
            ),
            (
                "mp4_h264_no_audio_is_direct",
                make_meta("/tmp/movie.mp4", "h264", "mov,mp4,m4a,3gp,3g2,mj2", None),
                PlaybackMode::Direct,
            ),
            (
                "mp4_h264_ac3_is_remux",
                make_meta(
                    "/tmp/movie.mp4",
                    "h264",
                    "mov,mp4,m4a,3gp,3g2,mj2",
                    Some("ac3"),
                ),
                PlaybackMode::Remux,
            ),
            (
                "mkv_h264_aac_is_remux_not_webm_direct",
                make_meta("/tmp/movie.mkv", "h264", "matroska,webm", Some("aac")),
                PlaybackMode::Remux,
            ),
            (
                "mkv_hevc_dts_is_transcode",
                make_meta("/tmp/movie.mkv", "hevc", "matroska,webm", Some("dts")),
                PlaybackMode::Transcode,
            ),
            (
                "webm_vp9_opus_is_direct",
                make_meta("/tmp/movie.webm", "vp9", "matroska,webm", Some("opus")),
                PlaybackMode::Direct,
            ),
        ];

        for (name, meta, expected) in cases {
            assert_eq!(choose_playback_mode(&meta), expected, "case {name} failed");
        }
    }

    #[test]
    fn parse_byte_range_boundaries() {
        // 常规闭区间
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Ok((0, 99)));
        assert_eq!(parse_byte_range("bytes=0-0", 1000), Ok((0, 0)));
        // 结束位置越界时按 RFC 截断到文件末尾
        assert_eq!(parse_byte_range("bytes=900-2000", 1000), Ok((900, 999)));
        // 开放后缀
        assert_eq!(parse_byte_range("bytes=4-", 100), Ok((4, 99)));
        // suffix
        assert_eq!(parse_byte_range("bytes=-10", 100), Ok((90, 99)));
        assert_eq!(parse_byte_range("bytes=-999", 100), Ok((0, 99)));
        // 空文件
        assert_eq!(
            parse_byte_range("bytes=0-", 0),
            Err(RangeError::Unsatisfiable)
        );
        assert_eq!(
            parse_byte_range("bytes=-10", 0),
            Err(RangeError::Unsatisfiable)
        );
        // 越界 416
        assert_eq!(
            parse_byte_range("bytes=100-", 100),
            Err(RangeError::Unsatisfiable)
        );
        assert_eq!(
            parse_byte_range("bytes=9999-", 100),
            Err(RangeError::Unsatisfiable)
        );
        // 反转非法
        assert_eq!(
            parse_byte_range("bytes=20-10", 100),
            Err(RangeError::Invalid)
        );
        // 多区间不支持
        assert_eq!(
            parse_byte_range("bytes=0-1,4-5", 100),
            Err(RangeError::Invalid)
        );
        // 前缀/语法非法
        assert_eq!(parse_byte_range("items=0-1", 100), Err(RangeError::Invalid));
        assert_eq!(
            parse_byte_range("bytes=0-1-2", 100),
            Err(RangeError::Invalid)
        );
        // 严格十进制数字：拒绝正号与内嵌空白，前缀大小写无关
        assert_eq!(
            parse_byte_range("bytes=+1-2", 100),
            Err(RangeError::Invalid)
        );
        assert_eq!(
            parse_byte_range("bytes=1 - 2", 100),
            Err(RangeError::Invalid)
        );
        assert_eq!(parse_byte_range("BYTES=1-2", 100), Ok((1, 2)));
        assert_eq!(
            parse_byte_range("bytes=-0", 100),
            Err(RangeError::Unsatisfiable)
        );
        // 超大数字饱和处理，避免转换溢出
        assert_eq!(
            parse_byte_range("bytes=0-999999999999999999999999999999", 100),
            Ok((0, 99))
        );
        assert_eq!(
            parse_byte_range("bytes=999999999999999999999999999999-", 100),
            Err(RangeError::Unsatisfiable)
        );
        assert_eq!(
            parse_byte_range("bytes=-999999999999999999999999999999", 100),
            Ok((0, 99))
        );
    }

    static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempFileGuard(PathBuf);

    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    struct TestFixture {
        server: MediaServer,
        _temp: TempFileGuard,
        media_id: String,
        token: String,
        data: Vec<u8>,
    }

    async fn make_fixture() -> TestFixture {
        let data: Vec<u8> =
            b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".to_vec();
        let unique = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ocr_media_server_test_{}_{}.mp4",
            std::process::id(),
            unique
        ));
        std::fs::write(&path, &data).expect("写入临时媒体文件失败");
        let temp = TempFileGuard(path.clone());

        let server = MediaServer::start(Arc::new(|| None))
            .await
            .expect("启动 MediaServer 失败");
        let registration = server
            .register(
                path,
                PlaybackMode::Direct,
                "video/mp4".to_string(),
                data.len() as u64,
            )
            .expect("注册媒体失败");
        let token = registration
            .url
            .split("token=")
            .nth(1)
            .expect("注册 URL 缺少 token")
            .to_string();
        TestFixture {
            server,
            _temp: temp,
            media_id: registration.media_id,
            token,
            data,
        }
    }

    async fn send_raw(port: u16, request: &str) -> Vec<u8> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接媒体服务失败");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("写入请求失败");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .await
            .expect("读取响应失败");
        response
    }

    fn split_response(response: &[u8]) -> (String, Vec<u8>) {
        let header_end = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("响应缺少头部结束标记");
        let head = String::from_utf8_lossy(&response[..header_end]).to_string();
        let body = response[header_end + 4..].to_vec();
        (head, body)
    }

    fn assert_common_headers(head: &str) {
        assert!(
            head.to_ascii_lowercase().contains("connection: close"),
            "响应缺少 Connection: close：\n{head}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("cache-control: no-store"),
            "响应缺少 Cache-Control: no-store：\n{head}"
        );
    }

    #[tokio::test]
    async fn tcp_request_with_wrong_token_returns_403() {
        let fixture = make_fixture().await;
        let request = format!(
            "GET /media/{}?token=wrong HTTP/1.1\r\nHost: localhost\r\n\r\n",
            fixture.media_id
        );
        let response = send_raw(fixture.server.port(), &request).await;
        let (head, _) = split_response(&response);
        assert!(head.starts_with("HTTP/1.1 403 Forbidden"), "{head}");
        assert_common_headers(&head);
    }

    #[tokio::test]
    async fn tcp_request_with_unregistered_id_returns_404() {
        let fixture = make_fixture().await;
        let request = format!(
            "GET /media/not-registered?token={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
            fixture.token
        );
        let response = send_raw(fixture.server.port(), &request).await;
        let (head, _) = split_response(&response);
        assert!(head.starts_with("HTTP/1.1 404 Not Found"), "{head}");
        assert_common_headers(&head);
    }

    #[tokio::test]
    async fn tcp_request_with_non_get_head_method_returns_405() {
        let fixture = make_fixture().await;
        for method in ["POST", "PUT", "DELETE"] {
            let request = format!(
                "{method} /media/{}?token={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
                fixture.media_id, fixture.token
            );
            let response = send_raw(fixture.server.port(), &request).await;
            let (head, _) = split_response(&response);
            assert!(
                head.starts_with("HTTP/1.1 405 Method Not Allowed"),
                "{method}: {head}"
            );
            assert_common_headers(&head);
        }
    }

    #[tokio::test]
    async fn tcp_head_has_no_body_and_get_returns_full_file() {
        let fixture = make_fixture().await;
        let port = fixture.server.port();

        let head_request = format!(
            "HEAD /media/{}?token={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
            fixture.media_id, fixture.token
        );
        let head_response = send_raw(port, &head_request).await;
        let (head, body) = split_response(&head_response);
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        assert!(head.contains("Accept-Ranges: bytes"), "{head}");
        assert!(
            head.contains(&format!("Content-Length: {}", fixture.data.len())),
            "{head}"
        );
        assert_common_headers(&head);
        assert!(body.is_empty(), "HEAD 不应返回 body");

        let get_request = format!(
            "GET /media/{}?token={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
            fixture.media_id, fixture.token
        );
        let get_response = send_raw(port, &get_request).await;
        let (head, body) = split_response(&get_response);
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        assert_common_headers(&head);
        assert_eq!(body, fixture.data);
    }

    #[tokio::test]
    async fn tcp_range_request_returns_206_with_exact_content_range() {
        let fixture = make_fixture().await;
        let request = format!(
            "GET /media/{}?token={} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=4-11\r\n\r\n",
            fixture.media_id, fixture.token
        );
        let response = send_raw(fixture.server.port(), &request).await;
        let (head, body) = split_response(&response);
        assert!(head.starts_with("HTTP/1.1 206 Partial Content"), "{head}");
        assert!(
            head.contains(&format!("Content-Range: bytes 4-11/{}", fixture.data.len())),
            "{head}"
        );
        assert!(head.contains("Content-Length: 8"), "{head}");
        assert_common_headers(&head);
        assert_eq!(body, &fixture.data[4..12]);
        assert_eq!(body.len(), 8);
    }

    #[tokio::test]
    async fn direct_range_head_ignores_valid_and_out_of_range_headers() {
        let fixture = make_fixture().await;
        for range in ["bytes=0-3", "bytes=9999-"] {
            let request = format!(
                "HEAD /media/{}?token={} HTTP/1.1\r\nHost: localhost\r\nRange: {range}\r\n\r\n",
                fixture.media_id, fixture.token
            );
            let response = send_raw(fixture.server.port(), &request).await;
            let (head, body) = split_response(&response);
            assert!(head.starts_with("HTTP/1.1 200 OK"), "{range}: {head}");
            assert!(head.contains("Accept-Ranges: bytes"), "{range}: {head}");
            assert!(
                head.contains(&format!("Content-Length: {}", fixture.data.len())),
                "{range}: {head}"
            );
            assert!(
                !head.to_ascii_lowercase().contains("content-range:"),
                "{range}: {head}"
            );
            assert_common_headers(&head);
            assert!(body.is_empty(), "{range}: HEAD 不应返回 body");
        }
    }

    #[tokio::test]
    async fn direct_range_get_rejects_duplicate_and_multi_range_with_416() {
        let fixture = make_fixture().await;
        let duplicate_request = format!(
            "GET /media/{}?token={} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-3\r\nRange: bytes=4-7\r\n\r\n",
            fixture.media_id, fixture.token
        );
        let multi_request = format!(
            "GET /media/{}?token={} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-1,4-5\r\n\r\n",
            fixture.media_id, fixture.token
        );
        for (label, request) in [("duplicate", duplicate_request), ("multi", multi_request)] {
            let response = send_raw(fixture.server.port(), &request).await;
            let (head, body) = split_response(&response);
            assert!(
                head.starts_with("HTTP/1.1 416 Range Not Satisfiable"),
                "{label}: {head}"
            );
            assert!(
                head.contains(&format!("Content-Range: bytes */{}", fixture.data.len())),
                "{label}: {head}"
            );
            assert_common_headers(&head);
            assert!(body.is_empty(), "{label}: 416 不应返回 body");
        }
    }

    #[tokio::test]
    async fn direct_range_parse_rejects_signed_numbers_and_accepts_uppercase_prefix() {
        assert_eq!(
            parse_byte_range("bytes=+1-2", 100),
            Err(RangeError::Invalid)
        );
        assert_eq!(
            parse_byte_range("bytes=1 - 2", 100),
            Err(RangeError::Invalid)
        );
        assert_eq!(parse_byte_range("bytes=-+1", 100), Err(RangeError::Invalid));
        assert_eq!(parse_byte_range("bytes=+1-", 100), Err(RangeError::Invalid));
        assert_eq!(parse_byte_range("BYTES=1-2", 100), Ok((1, 2)));

        let fixture = make_fixture().await;
        let request = format!(
            "GET /media/{}?token={} HTTP/1.1\r\nHost: localhost\r\nRange: BYTES=1-2\r\n\r\n",
            fixture.media_id, fixture.token
        );
        let response = send_raw(fixture.server.port(), &request).await;
        let (head, body) = split_response(&response);
        assert!(head.starts_with("HTTP/1.1 206 Partial Content"), "{head}");
        assert_eq!(body, fixture.data[1..3].to_vec());
    }

    #[tokio::test]
    async fn tcp_out_of_range_request_returns_416() {
        let fixture = make_fixture().await;
        let request = format!(
            "GET /media/{}?token={} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=9999-\r\n\r\n",
            fixture.media_id, fixture.token
        );
        let response = send_raw(fixture.server.port(), &request).await;
        let (head, _) = split_response(&response);
        assert!(
            head.starts_with("HTTP/1.1 416 Range Not Satisfiable"),
            "{head}"
        );
        assert!(
            head.contains(&format!("Content-Range: bytes */{}", fixture.data.len())),
            "{head}"
        );
        assert_common_headers(&head);
    }

    #[test]
    fn os_randomness_generates_32_lower_hex_chars_without_fallback() {
        let bytes = os_random_bytes_16().expect("读取操作系统随机源失败");
        assert_eq!(bytes.len(), 16);
        let bytes_again = os_random_bytes_16().expect("再次读取操作系统随机源失败");
        assert_ne!(bytes, bytes_again, "操作系统随机源不应返回相同字节");

        let ok_rng: RngBytes = Arc::new(os_random_bytes_16);
        let hex = random_hex_32(&ok_rng).expect("生成 token 失败");
        assert_eq!(hex.len(), 32);
        assert!(
            hex.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "token 必须是 32 位小写十六进制：{hex}"
        );

        let failing: RngBytes = Arc::new(|| Err("injected os rng failure".to_string()));
        assert_eq!(
            random_hex_32(&failing),
            Err("injected os rng failure".to_string())
        );
    }

    #[tokio::test]
    async fn os_randomness_start_and_register_propagate_failures() {
        let failing_start: RngBytes = Arc::new(|| Err("injected token rng failure".to_string()));
        let err = match MediaServer::start_with_rng(Arc::new(|| None), failing_start).await {
            Ok(_) => panic!("随机源失败时 start 必须返回 Err"),
            Err(err) => err,
        };
        assert!(err.contains("injected token rng failure"), "{err}");

        // 调用 1=token，调用 2=首个媒体 ID（成功），调用 3 起失败
        let calls = Arc::new(AtomicU64::new(0));
        let calls_for_rng = calls.clone();
        let sequenced_rng: RngBytes = Arc::new(move || {
            let call = calls_for_rng.fetch_add(1, Ordering::Relaxed);
            if call >= 2 {
                Err("injected media id failure".to_string())
            } else {
                let mut bytes = [0u8; 16];
                bytes[0] = (call + 1) as u8;
                Ok(bytes)
            }
        });
        let server = MediaServer::start_with_rng(Arc::new(|| None), sequenced_rng)
            .await
            .expect("注入随机源首次启动应成功");
        let first = server
            .register(
                PathBuf::from("/tmp/os_randomness_first.mp4"),
                PlaybackMode::Direct,
                "video/mp4".to_string(),
                1000,
            )
            .expect("首个媒体注册应成功");
        assert_eq!(server.inner.lock_state().registry.len(), 1);

        let err = server
            .register(
                PathBuf::from("/tmp/os_randomness_second.mp4"),
                PlaybackMode::Direct,
                "video/mp4".to_string(),
                1000,
            )
            .expect_err("媒体 ID 随机源失败时 register 必须返回 Err");
        assert!(err.contains("injected media id failure"), "{err}");
        let state = server.inner.lock_state();
        assert_eq!(state.registry.len(), 1, "失败注册不得改动注册表");
        assert!(state.registry.contains_key(&first.media_id));
    }

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn registration_capacity_protects_active_session_and_evicts_lru() {
        let unique = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "ocr_media_capacity_protect_{}_{}",
            std::process::id(),
            unique
        ));
        std::fs::create_dir_all(&base).expect("创建临时目录失败");
        let _dir = TempDirGuard(base.clone());
        let protected_path = base.join("protected.mp4");
        let data = b"0123456789abcdef".to_vec();
        std::fs::write(&protected_path, &data).expect("写入受保护临时媒体失败");

        let server = MediaServer::start(Arc::new(|| None))
            .await
            .expect("启动 MediaServer 失败");
        let protected = server
            .register(
                protected_path,
                PlaybackMode::Direct,
                "video/mp4".to_string(),
                data.len() as u64,
            )
            .expect("注册受保护媒体失败");
        assert!(server.mark_active(&protected.media_id));

        let mut ids = vec![protected.media_id.clone()];
        for i in 1..MAX_REGISTERED_MEDIA {
            let reg = server
                .register(
                    base.join(format!("dummy_{i}.mp4")),
                    PlaybackMode::Direct,
                    "video/mp4".to_string(),
                    1000,
                )
                .expect("注册容量填充媒体失败");
            ids.push(reg.media_id);
        }
        assert_eq!(
            server.inner.lock_state().registry.len(),
            MAX_REGISTERED_MEDIA
        );

        let extra = server
            .register(
                base.join("extra.mp4"),
                PlaybackMode::Direct,
                "video/mp4".to_string(),
                1000,
            )
            .expect("容量满时淘汰未保护项后应注册成功");
        assert_eq!(
            server.inner.lock_state().registry.len(),
            MAX_REGISTERED_MEDIA
        );
        assert!(
            server.build_stream_url(&protected.media_id, None).is_some(),
            "受保护会话不得被淘汰"
        );
        assert!(server.build_stream_url(&extra.media_id, None).is_some());
        assert!(
            server.build_stream_url(&ids[1], None).is_none(),
            "应淘汰最久未使用的非保护项"
        );
        assert!(server.build_stream_url(&ids[2], None).is_some());

        let token = protected
            .url
            .split("token=")
            .nth(1)
            .expect("注册 URL 缺少 token")
            .to_string();
        let request = format!(
            "GET /media/{}?token={} HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-3\r\n\r\n",
            protected.media_id, token
        );
        let response = send_raw(server.port(), &request).await;
        let (head, body) = split_response(&response);
        assert!(head.starts_with("HTTP/1.1 206 Partial Content"), "{head}");
        assert_common_headers(&head);
        assert_eq!(body, data[0..4].to_vec());
    }

    #[tokio::test]
    async fn registration_capacity_rejects_when_all_entries_protected() {
        let unique = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "ocr_media_capacity_full_{}_{}",
            std::process::id(),
            unique
        ));
        let server = MediaServer::start(Arc::new(|| None))
            .await
            .expect("启动 MediaServer 失败");

        let mut ids = Vec::new();
        for i in 0..MAX_REGISTERED_MEDIA {
            let reg = server
                .register(
                    base.join(format!("full_{i}.mp4")),
                    PlaybackMode::Direct,
                    "video/mp4".to_string(),
                    1000,
                )
                .expect("注册受保护媒体失败");
            assert!(server.mark_active(&reg.media_id));
            ids.push(reg.media_id);
        }

        let err = server
            .register(
                base.join("overflow.mp4"),
                PlaybackMode::Direct,
                "video/mp4".to_string(),
                1000,
            )
            .expect_err("全部受保护时注册第 65 项必须返回 Err");
        assert_eq!(err, "media registry capacity exceeded");

        let state = server.inner.lock_state();
        assert_eq!(state.registry.len(), MAX_REGISTERED_MEDIA);
        assert!(state.registry.values().all(|media| media.protected));
        for id in &ids {
            assert!(state.registry.contains_key(id), "原注册项应完整保留：{id}");
        }
    }

    #[cfg(unix)]
    struct StreamTestEnv {
        server: Option<MediaServer>,
        inner: Arc<Inner>,
        _dir: TempDirGuard,
        input_path: PathBuf,
        pid_file: PathBuf,
        spawn_log: PathBuf,
        media_id: String,
        token: String,
        gate: Arc<tokio::sync::Notify>,
        entered: Arc<tokio::sync::Notify>,
        resolver_calls: Arc<AtomicU64>,
    }

    #[cfg(unix)]
    impl StreamTestEnv {
        async fn new(
            script_body: &str,
            timeouts: StreamTimeouts,
            pause_first: bool,
            duration_ms: u64,
        ) -> Self {
            use std::os::unix::fs::PermissionsExt;

            let unique = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "ocr_media_stream_test_{}_{}",
                std::process::id(),
                unique
            ));
            std::fs::create_dir_all(&dir).expect("创建流测试临时目录失败");
            let dir_guard = TempDirGuard(dir.clone());
            let pid_file = dir.join("script.pid");
            let spawn_log = dir.join("spawn.log");
            let script = dir.join("ffmpeg-stub.sh");
            let content = format!(
                "#!/bin/sh\necho $$ > \"{}\"\necho run >> \"{}\"\n{}\n",
                pid_file.display(),
                spawn_log.display(),
                script_body
            );
            std::fs::write(&script, content).expect("写入测试脚本失败");
            let mut perms = std::fs::metadata(&script)
                .expect("读取测试脚本元数据失败")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).expect("设置测试脚本权限失败");

            let gate = Arc::new(tokio::sync::Notify::new());
            let entered = Arc::new(tokio::sync::Notify::new());
            let hook: Option<PreSpawnHook> = if pause_first {
                let gate = gate.clone();
                let entered = entered.clone();
                Some(Arc::new(move |stream_id, _media_id| {
                    let gate = gate.clone();
                    let entered = entered.clone();
                    Box::pin(async move {
                        if stream_id == 1 {
                            entered.notify_one();
                            gate.notified().await;
                        }
                    })
                }))
            } else {
                None
            };

            let tools = FfmpegTools {
                ffmpeg: script.clone(),
                ffprobe: script.clone(),
            };
            let resolver_calls = Arc::new(AtomicU64::new(0));
            let calls = resolver_calls.clone();
            let resolver: Arc<dyn Fn() -> Option<FfmpegTools> + Send + Sync> =
                Arc::new(move || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Some(tools.clone())
                });
            let server = MediaServer::start_with_config(
                resolver,
                Arc::new(os_random_bytes_16),
                timeouts,
                hook,
            )
            .await
            .expect("启动测试 MediaServer 失败");
            let input_path = dir.join("input.mkv");
            let registration = server
                .register(
                    input_path.clone(),
                    PlaybackMode::Remux,
                    "video/mp4".to_string(),
                    duration_ms,
                )
                .expect("注册测试流媒体失败");
            let token = registration
                .url
                .split("token=")
                .nth(1)
                .expect("注册 URL 缺少 token")
                .to_string();
            let inner = server.inner.clone();
            Self {
                server: Some(server),
                inner,
                _dir: dir_guard,
                input_path,
                pid_file,
                spawn_log,
                media_id: registration.media_id,
                token,
                gate,
                entered,
                resolver_calls,
            }
        }

        fn request(&self, query_suffix: &str) -> String {
            format!(
                "GET /media/{}?token={}{} HTTP/1.1\r\nHost: localhost\r\n\r\n",
                self.media_id, self.token, query_suffix
            )
        }

        fn spawn_count(&self) -> usize {
            std::fs::read_to_string(&self.spawn_log)
                .map(|text| text.lines().filter(|line| !line.is_empty()).count())
                .unwrap_or(0)
        }

        fn active_len(&self) -> usize {
            self.inner.lock_state().active_streams.len()
        }
    }

    #[cfg(unix)]
    async fn wait_for_pid_file(path: &std::path::Path) -> u32 {
        for _ in 0..55 {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    return pid;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("测试子进程未写入 pid 文件：{}", path.display());
    }

    #[cfg(target_os = "linux")]
    fn unix_process_alive(pid: u32) -> bool {
        std::path::Path::new("/proc").join(pid.to_string()).exists()
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn unix_process_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    #[cfg(unix)]
    async fn wait_process_gone(pid: u32) {
        for _ in 0..55 {
            if !unix_process_alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("测试子进程未被回收：pid={pid}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_ownership_pause_superseded_by_new_request() {
        let env =
            StreamTestEnv::new("printf 'BBBB'", StreamTimeouts::default(), true, 10_000).await;
        let port = env.server.as_ref().expect("server").port();

        let request_a = env.request("");
        let task_a = tokio::spawn(async move { send_raw(port, &request_a).await });
        tokio::time::timeout(Duration::from_secs(2), env.entered.notified())
            .await
            .expect("请求 A 未进入接纳后暂停点");
        assert_eq!(env.active_len(), 1, "请求 A 应已预留活跃槽位");

        let request_b = env.request("");
        let task_b = tokio::spawn(async move { send_raw(port, &request_b).await });
        let response_b = tokio::time::timeout(Duration::from_secs(3), task_b)
            .await
            .expect("请求 B 超时")
            .expect("请求 B 任务失败");
        let (head_b, body_b) = split_response(&response_b);
        assert!(head_b.starts_with("HTTP/1.1 200 OK"), "{head_b}");
        assert_eq!(body_b, b"BBBB".to_vec());

        env.gate.notify_one();
        let response_a = tokio::time::timeout(Duration::from_secs(3), task_a)
            .await
            .expect("请求 A 未结束")
            .expect("请求 A 任务失败");
        assert!(
            !response_a.starts_with(b"HTTP/1.1 200 OK"),
            "A 不应输出 200：{response_a:?}"
        );

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(env.spawn_count(), 1, "仅 B 应启动一次子进程");
        assert_eq!(env.active_len(), 0, "B 完成后活跃记录应清空");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_ownership_stop_stream_for_cancels_pending_request() {
        let env =
            StreamTestEnv::new("exec sleep 30", StreamTimeouts::default(), true, 10_000).await;
        let port = env.server.as_ref().expect("server").port();
        let request_a = env.request("");
        let task_a = tokio::spawn(async move { send_raw(port, &request_a).await });
        tokio::time::timeout(Duration::from_secs(2), env.entered.notified())
            .await
            .expect("请求 A 未进入接纳后暂停点");

        env.server
            .as_ref()
            .expect("server")
            .stop_stream_for(&env.media_id);
        env.gate.notify_one();

        let response_a = tokio::time::timeout(Duration::from_secs(3), task_a)
            .await
            .expect("请求 A 未结束")
            .expect("请求 A 任务失败");
        assert!(
            !response_a.starts_with(b"HTTP/1.1 200 OK"),
            "被停止的 A 不应输出 200：{response_a:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(env.spawn_count(), 0, "A 不应启动子进程");
        assert_eq!(env.active_len(), 0, "活跃记录应清空");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_ownership_reregister_revokes_pending_request() {
        let env =
            StreamTestEnv::new("exec sleep 30", StreamTimeouts::default(), true, 10_000).await;
        let port = env.server.as_ref().expect("server").port();
        let request_a = env.request("");
        let task_a = tokio::spawn(async move { send_raw(port, &request_a).await });
        tokio::time::timeout(Duration::from_secs(2), env.entered.notified())
            .await
            .expect("请求 A 未进入接纳后暂停点");

        let new_registration = env
            .server
            .as_ref()
            .expect("server")
            .register(
                env.input_path.clone(),
                PlaybackMode::Remux,
                "video/mp4".to_string(),
                10_000,
            )
            .expect("同路径重新注册失败");
        env.gate.notify_one();

        let response_a = tokio::time::timeout(Duration::from_secs(3), task_a)
            .await
            .expect("请求 A 未结束")
            .expect("请求 A 任务失败");
        assert!(
            !response_a.starts_with(b"HTTP/1.1 200 OK"),
            "被替换的 A 不应输出 200：{response_a:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(env.spawn_count(), 0, "A 不应启动子进程");
        assert_eq!(env.active_len(), 0, "活跃记录应清空");
        let server = env.server.as_ref().expect("server");
        assert!(server.build_stream_url(&env.media_id, None).is_none());
        assert!(server
            .build_stream_url(&new_registration.media_id, None)
            .is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_ownership_drop_cancels_pending_request() {
        let mut env =
            StreamTestEnv::new("exec sleep 30", StreamTimeouts::default(), true, 10_000).await;
        let port = env.server.as_ref().expect("server").port();
        let request_a = env.request("");
        let task_a = tokio::spawn(async move { send_raw(port, &request_a).await });
        tokio::time::timeout(Duration::from_secs(2), env.entered.notified())
            .await
            .expect("请求 A 未进入接纳后暂停点");

        let inner = env.inner.clone();
        let server = env.server.take().expect("server");
        drop(server);
        env.gate.notify_one();

        let response_a = tokio::time::timeout(Duration::from_secs(3), task_a)
            .await
            .expect("请求 A 未结束")
            .expect("请求 A 任务失败");
        assert!(
            !response_a.starts_with(b"HTTP/1.1 200 OK"),
            "Drop 后的 A 不应输出 200：{response_a:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(env.spawn_count(), 0, "A 不应启动子进程");
        let state = inner.lock_state();
        assert!(state.closing, "Drop 后应进入 closing 状态");
        assert_eq!(state.active_streams.len(), 0, "活跃记录应清空");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_cleanup_first_byte_timeout_reaps_child() {
        let timeouts = StreamTimeouts {
            first_byte: Duration::from_millis(300),
            idle_read: Duration::from_millis(300),
            write_timeout: Duration::from_secs(1),
        };
        let env = StreamTestEnv::new("exec sleep 30", timeouts, false, 10_000).await;
        let port = env.server.as_ref().expect("server").port();
        let request = env.request("");
        let response = tokio::time::timeout(Duration::from_secs(3), send_raw(port, &request))
            .await
            .expect("首包超时响应不应挂起");
        let (head, _body) = split_response(&response);
        assert!(head.starts_with("HTTP/1.1 504 Gateway Timeout"), "{head}");
        assert_eq!(env.active_len(), 0, "超时后活跃记录应清空");
        let pid = wait_for_pid_file(&env.pid_file).await;
        wait_process_gone(pid).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_cleanup_half_closed_client_receives_full_stream() {
        let timeouts = StreamTimeouts {
            first_byte: Duration::from_secs(2),
            idle_read: Duration::from_secs(2),
            write_timeout: Duration::from_secs(2),
        };
        let env = StreamTestEnv::new(
            "sleep 0.15\nprintf 'half-close-ok'",
            timeouts,
            false,
            10_000,
        )
        .await;
        let port = env.server.as_ref().expect("server").port();
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接媒体服务失败");
        let request = env.request("");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("写入请求失败");
        stream.shutdown().await.expect("客户端写半关闭失败");

        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut response))
            .await
            .expect("半关闭读取超时")
            .expect("读取响应失败");
        let (head, body) = split_response(&response);
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        assert_eq!(body, b"half-close-ok".to_vec());
        assert_eq!(env.active_len(), 0, "流结束后活跃记录应清空");
        let pid = wait_for_pid_file(&env.pid_file).await;
        wait_process_gone(pid).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_startup_rejects_invalid_start_ms_without_starting_ffmpeg() {
        let env = StreamTestEnv::new("exec sleep 30", StreamTimeouts::default(), false, 0).await;
        let port = env.server.as_ref().expect("server").port();
        for query_suffix in [
            "&start_ms=18446744073709551615",
            "&start_ms=abc",
            "&start_ms=",
            "&start_ms=86400000001",
        ] {
            let request = env.request(query_suffix);
            let response = send_raw(port, &request).await;
            let (head, _body) = split_response(&response);
            assert!(
                head.starts_with("HTTP/1.1 400 Bad Request"),
                "{query_suffix}: {head}"
            );
        }
        assert_eq!(
            env.resolver_calls.load(Ordering::Relaxed),
            0,
            "非法 start_ms 不应解析 FFmpeg"
        );
        assert_eq!(env.spawn_count(), 0, "非法 start_ms 不应启动 FFmpeg");
        assert_eq!(env.active_len(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_startup_rejects_start_ms_at_or_beyond_duration() {
        let env = StreamTestEnv::new("exec sleep 30", StreamTimeouts::default(), false, 1000).await;
        let port = env.server.as_ref().expect("server").port();
        for query_suffix in ["&start_ms=1000", "&start_ms=5000"] {
            let request = env.request(query_suffix);
            let response = send_raw(port, &request).await;
            let (head, _body) = split_response(&response);
            assert!(
                head.starts_with("HTTP/1.1 400 Bad Request"),
                "{query_suffix}: {head}"
            );
        }
        assert_eq!(
            env.resolver_calls.load(Ordering::Relaxed),
            0,
            "超界 start_ms 不应解析 FFmpeg"
        );
        assert_eq!(env.spawn_count(), 0, "超界 start_ms 不应启动 FFmpeg");
        assert_eq!(env.active_len(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_startup_nonzero_exit_before_output_returns_502() {
        let timeouts = StreamTimeouts {
            first_byte: Duration::from_secs(2),
            idle_read: Duration::from_secs(2),
            write_timeout: Duration::from_secs(1),
        };
        let env = StreamTestEnv::new("exit 1", timeouts, false, 0).await;
        let port = env.server.as_ref().expect("server").port();
        let request = env.request("");
        let response = tokio::time::timeout(Duration::from_secs(3), send_raw(port, &request))
            .await
            .expect("502 响应超时");
        let (head, _body) = split_response(&response);
        assert!(head.starts_with("HTTP/1.1 502 Bad Gateway"), "{head}");
        assert_eq!(env.active_len(), 0, "退出后活跃记录应清空");
        let pid = wait_for_pid_file(&env.pid_file).await;
        wait_process_gone(pid).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn playback_shutdown_waits_for_running_child_exit() {
        let env = StreamTestEnv::new(
            "printf 'ok'; exec sleep 30",
            StreamTimeouts::default(),
            false,
            10_000,
        )
        .await;
        let port = env.server.as_ref().expect("server").port();

        let mut client = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接媒体服务失败");
        client
            .write_all(env.request("").as_bytes())
            .await
            .expect("写入请求失败");

        let mut received: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 512];
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let n = client.read(&mut chunk).await.expect("读取响应失败");
                assert!(n > 0, "响应提前结束：{received:?}");
                received.extend_from_slice(&chunk[..n]);
                if let Some(body_start) = received
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .map(|i| i + 4)
                {
                    if received[body_start..].windows(2).any(|w| w == b"ok") {
                        break;
                    }
                }
            }
        })
        .await
        .expect("等待首包超时");

        let pid = wait_for_pid_file(&env.pid_file).await;
        assert!(
            unix_process_alive(pid),
            "子进程应在流运行期间存活：pid={pid}"
        );

        let server = env.server.as_ref().expect("server");
        let drained = tokio::time::timeout(
            Duration::from_secs(5),
            server.shutdown_and_wait(Duration::from_secs(3)),
        )
        .await
        .expect("shutdown_and_wait 不应挂起");
        assert!(drained, "运行中的流应在超时前完成回收");
        assert!(
            !unix_process_alive(pid),
            "shutdown_and_wait 返回时子进程应已终止并回收：pid={pid}"
        );
        assert_eq!(env.inner.in_flight_streams.load(Ordering::SeqCst), 0);
        assert_eq!(env.active_len(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn playback_shutdown_blocks_pending_and_new_streams_without_spawning() {
        let mut env =
            StreamTestEnv::new("exec sleep 30", StreamTimeouts::default(), true, 10_000).await;
        let port = env.server.as_ref().expect("server").port();

        let request_a = env.request("");
        let task_a = tokio::spawn(async move { send_raw(port, &request_a).await });
        tokio::time::timeout(Duration::from_secs(2), env.entered.notified())
            .await
            .expect("请求 A 未进入接纳后暂停点");
        assert_eq!(env.active_len(), 1, "A 应已预留活跃槽位");
        assert_eq!(env.inner.in_flight_streams.load(Ordering::SeqCst), 1);

        let server = Arc::new(env.server.take().expect("server"));
        let shutdown_server = Arc::clone(&server);
        let shutdown_task = tokio::spawn(async move {
            shutdown_server
                .shutdown_and_wait(Duration::from_secs(3))
                .await
        });

        let closing_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !env.inner.lock_state().closing {
            assert!(
                tokio::time::Instant::now() < closing_deadline,
                "shutdown_and_wait 未进入 closing 状态"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        env.gate.notify_one();

        let request_b = env.request("");
        let response_b = tokio::time::timeout(Duration::from_secs(3), send_raw(port, &request_b))
            .await
            .expect("请求 B 超时");
        let (head_b, _body_b) = split_response(&response_b);
        assert!(
            head_b.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{head_b}"
        );

        let response_a = tokio::time::timeout(Duration::from_secs(3), task_a)
            .await
            .expect("请求 A 未结束")
            .expect("请求 A 任务失败");
        assert!(
            !response_a.starts_with(b"HTTP/1.1 200 OK"),
            "被关停取消的 A 不应输出 200：{response_a:?}"
        );

        let shutdown_result = tokio::time::timeout(Duration::from_secs(3), shutdown_task)
            .await
            .expect("shutdown_and_wait 任务超时")
            .expect("shutdown_and_wait 任务失败");
        assert!(shutdown_result, "关停等待应正常返回 true");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(env.spawn_count(), 0, "A/B 均不应启动子进程");
        assert_eq!(env.active_len(), 0);
        assert_eq!(env.inner.in_flight_streams.load(Ordering::SeqCst), 0);
    }
}
