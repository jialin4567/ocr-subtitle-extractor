use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::config::ApiConfig;
use crate::error::{OcrError, Result};
use crate::prompt;
use crate::stitch::{self, SpriteRow, StitchConfig};
use crate::types::{OcrMode, OcrResponse, Segment, SubtitleItem};

/// 失败行标记（文档要求：单条持续失败不阻塞整片）。
pub const OCR_FAILED_MARKER: &str = "[OCR_FAILED]";

// ---------------------------------------------------------------------------
// 请求体
// ---------------------------------------------------------------------------

/// 构造一次视觉请求：系统/用户 Prompt + base64 JPEG data URL。
pub fn build_chat_request(
    api: &ApiConfig,
    n: usize,
    mode: OcrMode,
    jpeg: &[u8],
) -> serde_json::Value {
    build_chat_request_with_language(api, n, mode, jpeg, None, false)
}

/// 与 [`build_chat_request`] 相同，但允许调用方抑制自动注入的思考关闭字段。
///
/// `suppress_auto_thinking` 为 true 时只保留用户显式配置的 `extra_body`，
/// 用于服务端拒绝 `enable_thinking` / `reasoning_effort` 后的一次性降级重试。
pub fn build_chat_request_with(
    api: &ApiConfig,
    n: usize,
    mode: OcrMode,
    jpeg: &[u8],
    suppress_auto_thinking: bool,
) -> serde_json::Value {
    build_chat_request_with_language(api, n, mode, jpeg, None, suppress_auto_thinking)
}

/// 完整构造视觉请求：额外携带 `en` 单语模式的目标语言（如“韩语”）。
pub fn build_chat_request_with_language(
    api: &ApiConfig,
    n: usize,
    mode: OcrMode,
    jpeg: &[u8],
    target_language: Option<&str>,
    suppress_auto_thinking: bool,
) -> serde_json::Value {
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
    let data_url = format!("data:image/jpeg;base64,{b64}");
    let mut body = serde_json::json!({
        "model": api.model,
        "temperature": 0,
        "stream": false,
        "messages": [
            {"role": "system", "content": prompt::SYSTEM_PROMPT},
            {"role": "user", "content": [
                {"type": "text", "text": prompt::user_message_with_language(n, mode, target_language)},
                {"type": "image_url", "image_url": {"url": data_url}},
            ]},
        ],
    });
    if api.json_object {
        body["response_format"] = serde_json::json!({"type": "json_object"});
    }
    if !suppress_auto_thinking {
        if let Some((key, value)) = auto_thinking_field(api) {
            body[key] = value;
        }
    }
    // 用户显式 extra_body 优先级最高，但绝不覆盖 messages（否则会破坏 Prompt）。
    if let Some(extra) = &api.extra_body {
        for (key, value) in extra {
            if key != "messages" {
                body[key.as_str()] = value.clone();
            }
        }
    }
    body
}

/// 构造纯文本 `chat/completions` 请求体（AI 审阅等非视觉场景）。
///
/// 复用与视觉请求相同的 `json_object`、`disable_thinking`、`extra_body` 策略。
pub fn build_text_chat_request(
    api: &ApiConfig,
    system: &str,
    user: &str,
    suppress_auto_thinking: bool,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "model": api.model,
        "temperature": 0,
        "stream": false,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
    });
    if api.json_object {
        body["response_format"] = serde_json::json!({"type": "json_object"});
    }
    if !suppress_auto_thinking {
        if let Some((key, value)) = auto_thinking_field(api) {
            body[key] = value;
        }
    }
    if let Some(extra) = &api.extra_body {
        for (key, value) in extra {
            if key != "messages" {
                body[key.as_str()] = value.clone();
            }
        }
    }
    body
}

/// 选择关闭思考的字段：DashScope/千问系用 `enable_thinking`，其余走
/// `reasoning_effort: "none"`；服务端不支持时由调用方自动降级移除。
fn auto_thinking_field(api: &ApiConfig) -> Option<(&'static str, serde_json::Value)> {
    if !api.disable_thinking {
        return None;
    }
    let base = api.base_url.to_ascii_lowercase();
    let model = api.model.to_ascii_lowercase();
    let dashscope_like = base.contains("dashscope")
        || base.contains("qianwen")
        || base.contains("aliyuncs")
        || model.contains("qwen");
    if dashscope_like {
        Some(("enable_thinking", serde_json::Value::Bool(false)))
    } else {
        Some((
            "reasoning_effort",
            serde_json::Value::String("none".to_string()),
        ))
    }
}

/// 服务端 400/422 响应文本是否明确指向思考相关字段不兼容。
pub fn thinking_related_rejection(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("enable_thinking") || lower.contains("reasoning_effort") {
        return true;
    }
    if !lower.contains("thinking") {
        return false;
    }
    [
        "extra_forbidden",
        "unrecognized",
        "unsupported",
        "not supported",
        "does not support",
        "unknown",
        "unexpected",
        "not allowed",
        "invalid",
        "不支持",
        "无效",
        "未知",
        "多余",
        "不识别",
        "参数",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// 服务端 400/422 响应文本是否明确指向 `response_format` / `json_object` 不兼容。
pub fn json_object_related_rejection(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "response_format",
        "json_object",
        "json mode",
        "json_mode",
        "structured",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// 剥离模型可能附带的代码块包裹（首行 ```` ```<lang>` 大小写不敏感）。
pub fn strip_code_fence(raw: &str) -> &str {
    let mut t = raw.trim();
    if let Some(rest) = t.strip_prefix("```") {
        // 去掉首行语言标记（如 json / JSON / Json）与其后的换行。
        let after_lang = rest.find('\n').map(|pos| &rest[pos + 1..]).unwrap_or("");
        t = if rest.starts_with('\n') || rest.starts_with('\r') {
            rest.trim_start_matches(['\r', '\n'])
        } else {
            // 若首段不是纯语言标记且没有换行，则整体视为裸代码块内容。
            let is_lang = rest
                .split(['\r', '\n'])
                .next()
                .map(|l| {
                    !l.trim().is_empty()
                        && l.trim()
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                })
                .unwrap_or(false);
            if is_lang {
                after_lang
            } else {
                rest
            }
        };
    }
    t.trim().strip_suffix("```").unwrap_or(t).trim()
}

/// 解析并校验一批模型输出；失败交由上层触发有界二分拆图。
pub fn parse_ocr_response(raw: &str, expected_n: usize) -> Result<OcrResponse> {
    let body = strip_code_fence(raw);
    let resp: OcrResponse =
        serde_json::from_str(body).map_err(|e| OcrError::Parse(format!("JSON 解析失败：{e}")))?;
    resp.validate_ids(expected_n)?;
    Ok(resp)
}

/// 轻量检测“疑似拼图跨格合并串行错位”（假设 `items` 已按 `id` 升序排列）。
///
/// 仅保留强串行特征：多帧批次中前部（索引 `0..len-1`）至少一项在任一槽位含 `\n`，
/// 且最后一个格子双槽位均为空，才视为疑似跨格合并导致尾格空缺；单帧、整批全空、
/// 正常尾空（前部无换行）以及中间隔格空帧均不触发，避免误判。
pub fn detect_suspicious_row_shift(items: &[SubtitleItem]) -> Option<&'static str> {
    if items.len() < 2 {
        return None;
    }
    let is_empty = |item: &SubtitleItem| item.zh.trim().is_empty() && item.en.trim().is_empty();
    let has_newline =
        |item: &SubtitleItem| item.zh.trim().contains('\n') || item.en.trim().contains('\n');
    let prefix_has_newline = items[..items.len() - 1].iter().any(has_newline);
    if prefix_has_newline && is_empty(&items[items.len() - 1]) {
        return Some("疑似拼图跨格合并导致尾格空缺（前部含换行且末格双槽位为空）");
    }
    None
}

// ---------------------------------------------------------------------------
// 重试配置
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RetryConfig {
    /// 429 指数退避基准（文档 2s）。
    pub rate_limit_base: Duration,
    /// 429 最大重试次数（文档 5）。
    pub rate_limit_max_retries: u32,
    /// 网络/超时/5xx 退避基准（文档 1s，序列 1/2/4s）。
    pub network_base: Duration,
    /// 网络类最大重试次数（文档 3）。
    pub network_max_retries: u32,
    /// 指数退避抖动比例（文档 ±20%）。
    pub jitter_ratio: f64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            rate_limit_base: Duration::from_secs(2),
            rate_limit_max_retries: 5,
            network_base: Duration::from_secs(1),
            network_max_retries: 3,
            jitter_ratio: 0.2,
        }
    }
}

impl RetryConfig {
    /// 单测/本地联调用：毫秒级退避，语义不变。
    pub fn fast() -> Self {
        Self {
            rate_limit_base: Duration::from_millis(5),
            rate_limit_max_retries: 5,
            network_base: Duration::from_millis(2),
            network_max_retries: 3,
            jitter_ratio: 0.0,
        }
    }
}

/// 主动 RPM 限速器：按 `60_000 / rpm` 毫秒的最小发包间隔平滑调度。
///
/// 在互斥锁内预约下一次允许发送的时间槽 `slot` 后立即释放锁，并在锁外分小步等待，
/// 避免低 RPM 并发场景下长睡眠持锁导致取消卡死；`None` / `Some(0)` 表示不限速。
#[derive(Debug, Clone)]
pub struct RpmLimiter {
    interval: Option<Duration>,
    last: Arc<Mutex<Option<Instant>>>,
}

impl RpmLimiter {
    const CANCEL_POLL_STEP: Duration = Duration::from_millis(50);

    pub fn new(rpm: Option<u32>) -> Self {
        let interval = match rpm {
            Some(n) if n > 0 => Some(Duration::from_millis(60_000 / n as u64)),
            _ => None,
        };
        Self {
            interval,
            last: Arc::new(Mutex::new(None)),
        }
    }

    /// 最小发包间隔；`None` 表示不限速。
    pub fn interval(&self) -> Option<Duration> {
        self.interval
    }

    /// 申请一次发送许可；支持协作式取消，立即中止排队并返回 `Err(OcrError::Cancelled)`。
    pub async fn acquire_or_cancel<F: Fn() -> bool>(&self, is_cancelled: F) -> Result<()> {
        if is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        let Some(interval) = self.interval else {
            return Ok(());
        };
        let slot = {
            let mut last = self.last.lock().await;
            // 持锁后再次检查取消，已取消时绝不推进时间槽。
            if is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let now = Instant::now();
            let slot = match *last {
                Some(prev) => (prev + interval).max(now),
                None => now,
            };
            *last = Some(slot);
            slot
        };
        while Instant::now() < slot {
            if is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let remaining = slot.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(remaining.min(Self::CANCEL_POLL_STEP)).await;
        }
        if is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        Ok(())
    }

    /// 申请一次发送许可；必要时睡眠到下一个可用时间点。
    pub async fn acquire(&self) {
        let _ = self.acquire_or_cancel(|| false).await;
    }
}

/// `Retry-After` 解析：支持秒数与 HTTP-date；解析失败返回 `None`。
pub fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    const MAX_SECS: f64 = 3600.0;
    let v = value.trim();
    if let Ok(secs) = v.parse::<f64>() {
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        return Some(Duration::from_secs_f64(secs.min(MAX_SECS)));
    }
    let at = httpdate::parse_http_date(v).ok()?;
    let delta = at.duration_since(now).unwrap_or(Duration::ZERO);
    (delta <= Duration::from_secs(MAX_SECS as u64)).then_some(delta)
}

fn jittered(base: Duration, ratio: f64) -> Duration {
    if ratio <= 0.0 {
        return base;
    }
    let seed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let rand = (seed % 10_000) as f64 / 10_000.0;
    let factor = (1.0 - ratio) + 2.0 * ratio * rand;
    base.mul_f64(factor.max(0.0))
}

// ---------------------------------------------------------------------------
// 结果类型
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

impl Usage {
    fn merge(&mut self, other: Usage) {
        self.prompt_tokens += other.prompt_tokens;
        self.completion_tokens += other.completion_tokens;
        self.total_tokens += other.total_tokens;
    }
}

/// 识别成功的一条字幕（按全局帧 id 对齐）。
#[derive(Debug, Clone)]
pub struct RecognizedSegment {
    pub global_id: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub zh: String,
    pub en: String,
}

impl RecognizedSegment {
    pub fn to_segment(&self) -> Segment {
        Segment {
            start_ms: self.start_ms,
            end_ms: self.end_ms,
            zh: self.zh.clone(),
            en: self.en.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FailedRow {
    pub global_id: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub marker: &'static str,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct BatchOutcome {
    pub segments: Vec<RecognizedSegment>,
    pub failures: Vec<FailedRow>,
    pub usage: Usage,
    /// 本批实际发出的 HTTP 请求总数（含重试与二分拆批后的子请求）。
    pub requests: u32,
    /// 因解析 / ID 集合等结构性错误触发的二分拆批次数。
    pub splits: u32,
    /// 网络错误 / 429 / 5xx 触发的重试次数（不含拆批与协议降级重试）。
    pub retries: u32,
    pub latency: Duration,
    /// 本批出现模型返回格式错误（解析失败，触发拆图或单帧失败）的次数。
    pub parse_failures: u32,
}

/// 冒烟请求结果（`ocr smoke --send`）。
#[derive(Debug, Clone)]
pub struct SmokeResult {
    pub content: String,
    pub parsed: Option<OcrResponse>,
    pub parse_error: Option<String>,
    pub usage: Usage,
    pub latency: Duration,
    pub requests: u32,
}

// ---------------------------------------------------------------------------
// 内部错误：区分是否可拆图
// ---------------------------------------------------------------------------

enum ChunkError {
    /// 429 退避耗尽：不拆图，整批失败。
    RateLimited(String),
    /// 网络/超时/5xx 退避耗尽：整批失败。
    Network(String),
    /// 其他 HTTP 错误：整批失败。
    Http(String),
    /// JSON 或 id 集合错误：可二分拆图。
    Parse(String),
    /// 协作式取消。
    Cancelled,
}

fn chunk_error_summary(err: &ChunkError) -> String {
    match err {
        ChunkError::RateLimited(reason) => format!("429 退避耗尽：{reason}"),
        ChunkError::Network(reason) => format!("网络重试耗尽：{reason}"),
        ChunkError::Http(reason) => format!("HTTP 错误：{reason}"),
        ChunkError::Parse(reason) => format!("解析失败：{reason}"),
        ChunkError::Cancelled => "已取消".to_string(),
    }
}

struct ParsedChunk {
    segments: Vec<RecognizedSegment>,
    suspicious_reason: Option<&'static str>,
}

async fn sleep_or_cancel<F: Fn() -> bool>(
    delay: Duration,
    is_cancelled: &F,
) -> std::result::Result<(), ChunkError> {
    let deadline = Instant::now() + delay;
    while Instant::now() < deadline {
        if is_cancelled() {
            return Err(ChunkError::Cancelled);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(remaining.min(RpmLimiter::CANCEL_POLL_STEP)).await;
    }
    if is_cancelled() {
        return Err(ChunkError::Cancelled);
    }
    Ok(())
}

async fn run_or_cancel<T, Fut, F>(fut: Fut, is_cancelled: &F) -> std::result::Result<T, ChunkError>
where
    Fut: std::future::Future<Output = T>,
    F: Fn() -> bool,
{
    tokio::pin!(fut);
    loop {
        if is_cancelled() {
            return Err(ChunkError::Cancelled);
        }
        tokio::select! {
            res = &mut fut => return Ok(res),
            _ = tokio::time::sleep(RpmLimiter::CANCEL_POLL_STEP) => {}
        }
    }
}

/// 全片识别汇总（并发批次合并后）。
#[derive(Debug, Clone, Default)]
pub struct RecognizeReport {
    pub segments: Vec<RecognizedSegment>,
    pub failures: Vec<FailedRow>,
    pub usage: Usage,
    /// 全部批次累计 HTTP 请求数。
    pub requests: u32,
    /// 全部批次累计二分拆批次数。
    pub splits: u32,
    /// 全部批次累计网络 / 429 / 5xx 重试次数。
    pub retries: u32,
    pub latency: Duration,
    pub batches_total: usize,
    /// 整批失败（429/网络耗尽）的批次与原因，不阻塞其余批次。
    pub batch_errors: Vec<(u32, String)>,
}

/// 脱敏代理 URL，安全用于日志、`Debug` 与错误提示。
///
/// 去除首尾空白；空串返回 `""`；无合法 `scheme://` 时返回
/// `"<invalid-proxy-url>"`；authority 含 `userinfo@` 时替换为 `***@`，
/// 绝不输出原始用户名和密码。
pub fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return "<invalid-proxy-url>".into();
    };
    let scheme_valid = !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !scheme_valid {
        return "<invalid-proxy-url>".into();
    }
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(auth_end);
    let redacted_authority = match authority.rsplit_once('@') {
        Some((_, host)) if !host.is_empty() => format!("***@{host}"),
        Some(_) => "***@".to_string(),
        None => authority.to_string(),
    };
    format!("{scheme}://{redacted_authority}{tail}")
}

/// 构造带超时与可选代理的 HTTP 客户端，供 VLM 请求及桌面端连接测试复用。
///
/// `proxy_url` 为 `None`、空串或纯空白时保持默认直连行为；非空时仅允许
/// `http://`、`https://`、`socks5://`、`socks5h://`（大小写不敏感）。
pub fn build_http_client(timeout_secs: u64, proxy_url: Option<&str>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(timeout_secs.max(1)));
    if let Some(proxy) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = proxy.to_ascii_lowercase();
        let supported = ["http://", "https://", "socks5://", "socks5h://"]
            .iter()
            .any(|scheme| lower.starts_with(scheme));
        if !supported {
            return Err(OcrError::Config(
                "不支持的代理协议，仅支持 http://、https://、socks5://、socks5h://".into(),
            ));
        }
        let proxy = reqwest::Proxy::all(proxy)
            .map_err(|_| OcrError::Config("代理地址格式无效（请检查协议、主机与端口）".into()))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|_| OcrError::Api("构造 HTTP 客户端失败（请检查超时与代理配置）".into()))
}

/// OpenAI 兼容视觉客户端：`recognize_all` 内部用信号量控制并发（默认 4）。
#[derive(Clone)]
pub struct VlmClient {
    http: reqwest::Client,
    api: ApiConfig,
    retry: RetryConfig,
    stitch_cfg: StitchConfig,
    /// 是否仍在使用 `response_format`；服务端不支持时自动降级为 `false`。
    json_object: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 是否已停止自动注入思考关闭字段；服务端拒绝时全局降级为 `true`。
    suppress_thinking: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 主动 RPM 限速（与并发信号量、429 退避协同）。
    rate_limiter: RpmLimiter,
    /// 仅 `en` 单语模式生效的目标语言；`None` 表示“仅外文（自动）”。
    target_language: Option<String>,
}

impl VlmClient {
    pub fn new(api: ApiConfig, retry: RetryConfig, stitch_cfg: StitchConfig) -> Result<Self> {
        api.validate()?;
        let rate_limiter = RpmLimiter::new(api.rpm);
        let http = build_http_client(api.timeout_secs, api.proxy_url.as_deref())?;
        let json_object = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(api.json_object));
        let suppress_thinking = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        Ok(Self {
            http,
            api,
            retry,
            stitch_cfg,
            json_object,
            suppress_thinking,
            rate_limiter,
            target_language: None,
        })
    }

    /// 设置 `en` 单语模式的目标语言（链式调用）；空串按未指定处理。
    pub fn with_target_language(mut self, target_language: Option<String>) -> Self {
        self.target_language = target_language
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self
    }

    /// 当前主动限速的最小发包间隔（测试与日志使用）。
    pub fn rpm_interval(&self) -> Option<Duration> {
        self.rate_limiter.interval()
    }

    pub fn endpoint(&self) -> String {
        self.api.chat_completions_url()
    }

    /// 全片识别：按 `batch_size` 切批，用信号量限制并发；单批失败仅记录，不中断整片。
    pub async fn recognize_all(
        &self,
        rows: &[SpriteRow],
        mode: OcrMode,
    ) -> Result<RecognizeReport> {
        self.recognize_all_with_cancel(rows, mode, || false).await
    }

    /// 支持协作式取消的全片识别。
    pub async fn recognize_all_with_cancel<F>(
        &self,
        rows: &[SpriteRow],
        mode: OcrMode,
        is_cancelled: F,
    ) -> Result<RecognizeReport>
    where
        F: Fn() -> bool + Send + Sync + Clone + 'static,
    {
        if rows.is_empty() {
            return Ok(RecognizeReport::default());
        }
        let batch = self.stitch_cfg.batch_size.max(1);
        let chunks: Vec<Vec<SpriteRow>> = rows.chunks(batch).map(<[SpriteRow]>::to_vec).collect();
        let batches_total = chunks.len();
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(
            self.api.concurrency.max(1) as usize,
        ));
        let client = std::sync::Arc::new(self.clone());
        let mut set = tokio::task::JoinSet::new();
        for (index, chunk) in chunks.into_iter().enumerate() {
            let semaphore = semaphore.clone();
            let client = client.clone();
            let is_cancelled = is_cancelled.clone();
            set.spawn(async move {
                let _permit = semaphore.acquire_owned().await;
                let result = client
                    .recognize_batch_with_cancel(&chunk, mode, is_cancelled)
                    .await;
                (index, result)
            });
        }

        let mut finished: Vec<(usize, Result<BatchOutcome>)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            let item = joined.map_err(|e| OcrError::Api(format!("识别任务异常终止：{e}")))?;
            finished.push(item);
        }
        finished.sort_by_key(|(index, _)| *index);

        let mut report = RecognizeReport {
            batches_total,
            ..Default::default()
        };
        for (index, result) in finished {
            match result {
                Ok(outcome) => {
                    report.segments.extend(outcome.segments);
                    report.failures.extend(outcome.failures);
                    report.usage.merge(outcome.usage);
                    report.requests += outcome.requests;
                    report.splits += outcome.splits;
                    report.retries += outcome.retries;
                    report.latency += outcome.latency;
                }
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Err(e) => {
                    tracing::error!(batch = index, error = %e, "批次失败，继续后续批次");
                    report.batch_errors.push((index as u32, e.to_string()));
                }
            }
        }
        Ok(report)
    }

    /// 单批识别：内部按 `batch_size` 切分，并处理 429/网络重试与有界二分拆图。
    pub async fn recognize_batch(&self, rows: &[SpriteRow], mode: OcrMode) -> Result<BatchOutcome> {
        self.recognize_batch_with_cancel(rows, mode, || false).await
    }

    /// 支持协作式取消的单批识别；取消时立即中止限速排队/退避等待并返回 `Err(OcrError::Cancelled)`。
    pub async fn recognize_batch_with_cancel<F>(
        &self,
        rows: &[SpriteRow],
        mode: OcrMode,
        is_cancelled: F,
    ) -> Result<BatchOutcome>
    where
        F: Fn() -> bool + Send + Sync,
    {
        if is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        if rows.is_empty() {
            return Ok(BatchOutcome::default());
        }
        let batch = self.stitch_cfg.batch_size.max(1);
        let chunks: Vec<Vec<SpriteRow>> = rows.chunks(batch).map(<[SpriteRow]>::to_vec).collect();
        let mut outcome = BatchOutcome::default();

        for chunk in chunks {
            if is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            match self
                .process_chunk_tree(&chunk, mode, &mut outcome, &is_cancelled, true)
                .await
            {
                Ok(segments) => outcome.segments.extend(segments),
                Err(ChunkError::Cancelled) => return Err(OcrError::Cancelled),
                Err(ChunkError::RateLimited(reason)) => {
                    return Err(OcrError::Api(format!("429 退避耗尽（不拆图）：{reason}")));
                }
                Err(ChunkError::Network(reason)) => {
                    return Err(OcrError::Api(format!("网络重试耗尽：{reason}")));
                }
                Err(ChunkError::Http(reason)) => return Err(OcrError::Api(reason)),
                Err(ChunkError::Parse(reason)) => return Err(OcrError::Parse(reason)),
            }
        }
        Ok(outcome)
    }

    /// 处理单个批次（含结构性解析错误的有界二分拆图与疑似串行的单层复核）。
    ///
    /// `allow_shift_recheck` 仅在原始批次为 true；复核子批固定为 false，严禁因
    /// 疑似串行递归再拆。复核子批出现不可恢复错误时回退父批已校验结果。
    async fn process_chunk_tree<F: Fn() -> bool + Send + Sync>(
        &self,
        chunk: &[SpriteRow],
        mode: OcrMode,
        outcome: &mut BatchOutcome,
        is_cancelled: &F,
        allow_shift_recheck: bool,
    ) -> std::result::Result<Vec<RecognizedSegment>, ChunkError> {
        if is_cancelled() {
            return Err(ChunkError::Cancelled);
        }
        let started = Instant::now();
        let result = self
            .try_chunk_once(chunk, mode, outcome, is_cancelled)
            .await;
        outcome.latency += started.elapsed();

        match result {
            Ok(parsed) => {
                let ParsedChunk {
                    segments: parent_segments,
                    suspicious_reason,
                } = parsed;
                let Some(reason) = suspicious_reason else {
                    return Ok(parent_segments);
                };
                if !allow_shift_recheck {
                    tracing::debug!(
                        reason,
                        rows = chunk.len(),
                        "疑似串行特征命中但处于禁止递归复核的子批，保留当前结果"
                    );
                    return Ok(parent_segments);
                }
                if chunk.len() < 2 {
                    return Ok(parent_segments);
                }

                let mid = chunk.len() / 2;
                let (left, right) = chunk.split_at(mid);
                outcome.splits += 1;
                tracing::warn!(
                    reason,
                    rows = chunk.len(),
                    left_rows = mid,
                    right_rows = right.len(),
                    "疑似拼图跨格合并串行特征命中，触发单层二分复核"
                );

                let failures_before = outcome.failures.len();
                let left_result =
                    Box::pin(self.process_chunk_tree(left, mode, outcome, is_cancelled, false))
                        .await;
                let right_result =
                    Box::pin(self.process_chunk_tree(right, mode, outcome, is_cancelled, false))
                        .await;

                match (left_result, right_result) {
                    (Err(ChunkError::Cancelled), _) | (_, Err(ChunkError::Cancelled)) => {
                        Err(ChunkError::Cancelled)
                    }
                    (Ok(mut left_segments), Ok(mut right_segments))
                        if outcome.failures.len() == failures_before =>
                    {
                        left_segments.append(&mut right_segments);
                        tracing::warn!(
                            reason,
                            rows = chunk.len(),
                            "疑似串行复核成功，采用两子批合并后的细粒度结果"
                        );
                        Ok(left_segments)
                    }
                    (left_result, right_result) => {
                        // 复核失败或新增失败行不污染父批结果：回滚复核期间新增的失败行，
                        // 保留真实请求/usage/重试/拆分/结构解析失败统计，无损回退已校验父批。
                        let added_failures = outcome.failures.len().saturating_sub(failures_before);
                        outcome.failures.truncate(failures_before);
                        let left_error = left_result
                            .err()
                            .map(|e| chunk_error_summary(&e))
                            .unwrap_or_default();
                        let right_error = right_result
                            .err()
                            .map(|e| chunk_error_summary(&e))
                            .unwrap_or_default();
                        if !left_error.is_empty() || !right_error.is_empty() {
                            tracing::warn!(
                                reason,
                                rows = chunk.len(),
                                left_error = %left_error,
                                right_error = %right_error,
                                added_failures,
                                "疑似串行复核子批报错，回滚新增失败行并无损回退采用已通过校验的父批结果"
                            );
                        }
                        if added_failures > 0 {
                            tracing::warn!(
                                reason,
                                rows = chunk.len(),
                                left_error = %left_error,
                                right_error = %right_error,
                                added_failures,
                                "疑似串行复核子批新增失败行，已回滚并无损回退采用已通过校验的父批结果"
                            );
                        }
                        Ok(parent_segments)
                    }
                }
            }
            Err(ChunkError::Parse(reason)) => {
                // 记录模型返回格式错误/整批解析失败，供识别总计日志统计真实失败批数。
                outcome.parse_failures += 1;
                if chunk.len() > 1 {
                    // 有界二分：仅结构性硬错误（非法 JSON / ID 缺失重复越界 / 缺 content）
                    // 才拆批；普通字幕文本（相邻重复、多行、混语种）绝不进入此分支。
                    outcome.splits += 1;
                    let mid = chunk.len() / 2;
                    let (left, right) = chunk.split_at(mid);
                    tracing::warn!(reason = %reason, from = chunk.len(), "解析失败，触发二分拆图");
                    let mut left_segments =
                        Box::pin(self.process_chunk_tree(left, mode, outcome, is_cancelled, false))
                            .await?;
                    let mut right_segments = Box::pin(self.process_chunk_tree(
                        right,
                        mode,
                        outcome,
                        is_cancelled,
                        false,
                    ))
                    .await?;
                    left_segments.append(&mut right_segments);
                    Ok(left_segments)
                } else {
                    let row = &chunk[0];
                    outcome.failures.push(FailedRow {
                        global_id: row.global_id,
                        start_ms: row.start_ms,
                        end_ms: row.end_ms,
                        marker: OCR_FAILED_MARKER,
                        reason,
                    });
                    Ok(Vec::new())
                }
            }
            Err(other) => Err(other),
        }
    }

    async fn try_chunk_once<F: Fn() -> bool + Send + Sync>(
        &self,
        chunk: &[SpriteRow],
        mode: OcrMode,
        outcome: &mut BatchOutcome,
        is_cancelled: &F,
    ) -> std::result::Result<ParsedChunk, ChunkError> {
        if is_cancelled() {
            return Err(ChunkError::Cancelled);
        }
        // 拼图与空白帧前置拦截是 CPU/IO 密集操作，移出异步执行线程。
        let rows = chunk.to_vec();
        let stitch_cfg = self.stitch_cfg;
        let prepared =
            tokio::task::spawn_blocking(move || stitch::prepare_sprite_chunk(&rows, &stitch_cfg))
                .await
                .map_err(|e| ChunkError::Http(format!("拼图任务异常：{e}")))?
                .map_err(|e| ChunkError::Http(format!("拼图渲染失败：{e}")))?;

        let mut ordered: Vec<(usize, RecognizedSegment)> = Vec::with_capacity(chunk.len());
        for idx in prepared.blank_indices {
            if let Some(row) = chunk.get(idx) {
                ordered.push((
                    idx,
                    RecognizedSegment {
                        global_id: row.global_id,
                        start_ms: row.start_ms,
                        end_ms: row.end_ms,
                        zh: String::new(),
                        en: String::new(),
                    },
                ));
            }
        }

        let mut suspicious_reason = None;
        if let Some(sprite) = prepared.sprite {
            let active_n = prepared.active_indices.len();
            let (content, usage) = self
                .send_chat(&sprite.jpeg, active_n, mode, is_cancelled, outcome)
                .await?;
            outcome.usage.merge(usage);

            let mut parsed = parse_ocr_response(&content, active_n)
                .map_err(|e| ChunkError::Parse(e.to_string()))?;

            // 模型可能乱序返回；先按 item.id（1-based 局部序号）排序。
            // 注意：相邻帧相同文本、合法三行/中英混排都是正常数据形态，
            // 不得据此判定为解析错误，否则会误触发重发与二分拆批。
            parsed.items.sort_by_key(|item| item.id);
            suspicious_reason = detect_suspicious_row_shift(&parsed.items);

            for item in parsed.items {
                let Some(pos) = (item.id as usize).checked_sub(1) else {
                    continue;
                };
                let Some(&orig_idx) = prepared.active_indices.get(pos) else {
                    continue;
                };
                let Some(row) = chunk.get(orig_idx) else {
                    continue;
                };
                ordered.push((
                    orig_idx,
                    RecognizedSegment {
                        global_id: row.global_id,
                        start_ms: row.start_ms,
                        end_ms: row.end_ms,
                        zh: item.zh,
                        en: item.en,
                    },
                ));
            }
        }

        ordered.sort_by_key(|(idx, _)| *idx);
        Ok(ParsedChunk {
            segments: ordered.into_iter().map(|(_, seg)| seg).collect(),
            suspicious_reason,
        })
    }

    /// 构造请求体；`json_object` / `suppress_thinking` 覆盖运行时降级开关。
    fn make_body(
        &self,
        jpeg: &[u8],
        n: usize,
        mode: OcrMode,
        json_object: bool,
        suppress_thinking: bool,
    ) -> Value {
        let mut api = self.api.clone();
        api.json_object = json_object;
        build_chat_request_with_language(
            &api,
            n,
            mode,
            jpeg,
            self.target_language.as_deref(),
            suppress_thinking,
        )
    }

    /// 发送一次（含重试）请求，返回 (模型原文, usage)。
    ///
    /// 实际请求数与网络重试次数直接累计到 `outcome`，确保响应缺 content 等
    /// 发送阶段错误也能计入本批总请求数。
    async fn send_chat<F: Fn() -> bool + Send + Sync>(
        &self,
        jpeg: &[u8],
        n: usize,
        mode: OcrMode,
        is_cancelled: &F,
        outcome: &mut BatchOutcome,
    ) -> std::result::Result<(String, Usage), ChunkError> {
        use std::sync::atomic::Ordering;
        let mut use_json = self.api.json_object && self.json_object.load(Ordering::SeqCst);
        let mut suppress_thinking = self.suppress_thinking.load(Ordering::SeqCst);
        let mut body = self.make_body(jpeg, n, mode, use_json, suppress_thinking);
        let url = self.endpoint();
        let mut rate_attempt = 0u32;
        let mut net_attempt = 0u32;

        loop {
            // 每次实际发包（含重试）前先申请 RPM 令牌，取消时立即退出、不发包。
            self.rate_limiter
                .acquire_or_cancel(is_cancelled)
                .await
                .map_err(|_| ChunkError::Cancelled)?;
            outcome.requests += 1;
            let response = run_or_cancel(
                self.http
                    .post(&url)
                    .bearer_auth(&self.api.api_key)
                    .json(&body)
                    .send(),
                is_cancelled,
            )
            .await?;

            match response {
                Ok(resp) => {
                    let status = resp.status();
                    if status.as_u16() == 429 {
                        if rate_attempt >= self.retry.rate_limit_max_retries {
                            return Err(ChunkError::RateLimited(format!(
                                "已重试 {} 次",
                                rate_attempt
                            )));
                        }
                        let header = resp
                            .headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|v| parse_retry_after(v, SystemTime::now()));
                        let delay = header.unwrap_or_else(|| {
                            jittered(
                                self.retry
                                    .rate_limit_base
                                    .mul_f64(2f64.powi(rate_attempt as i32)),
                                self.retry.jitter_ratio,
                            )
                        });
                        tracing::warn!(?delay, "收到 429，按 Retry-After/指数退避");
                        sleep_or_cancel(delay, is_cancelled).await?;
                        rate_attempt += 1;
                        outcome.retries += 1;
                        continue;
                    }

                    // 服务端拒绝思考关闭字段：仅移除自动注入字段并立即重试一次，
                    // 避免 `enable_thinking` / `reasoning_effort` 阻塞任务。
                    if matches!(status.as_u16(), 400 | 422) {
                        let raw = run_or_cancel(resp.text(), is_cancelled)
                            .await?
                            .unwrap_or_default();
                        if self.api.disable_thinking
                            && !suppress_thinking
                            && thinking_related_rejection(&raw)
                        {
                            tracing::warn!(%status, "服务端拒绝思考关闭字段，自动降级重试");
                            suppress_thinking = true;
                            self.suppress_thinking.store(true, Ordering::SeqCst);
                            body = self.make_body(jpeg, n, mode, use_json, suppress_thinking);
                            continue;
                        }
                        // 不支持 json_object 的服务端常用 400/422：仅在明确与 response_format 相关时去掉重试。
                        if use_json && json_object_related_rejection(&raw) {
                            tracing::warn!(%status, "服务端拒绝 response_format，自动降级重试");
                            use_json = false;
                            self.json_object.store(false, Ordering::SeqCst);
                            body = self.make_body(jpeg, n, mode, false, suppress_thinking);
                            continue;
                        }
                        return Err(ChunkError::Http(http_error_message(status.as_u16(), &raw)));
                    }

                    if status.is_server_error() {
                        if net_attempt >= self.retry.network_max_retries {
                            return Err(ChunkError::Network(format!("HTTP {status}")));
                        }
                        let delay = jittered(
                            self.retry
                                .network_base
                                .mul_f64(2f64.powi(net_attempt as i32)),
                            self.retry.jitter_ratio,
                        );
                        tracing::warn!(?delay, %status, "5xx，退避重试");
                        sleep_or_cancel(delay, is_cancelled).await?;
                        net_attempt += 1;
                        outcome.retries += 1;
                        continue;
                    }

                    // 响应体读取失败（超时/断连）同样进入网络重试。
                    match run_or_cancel(resp.text(), is_cancelled).await? {
                        Ok(raw) => {
                            if !status.is_success() {
                                return Err(ChunkError::Http(http_error_message(
                                    status.as_u16(),
                                    &raw,
                                )));
                            }
                            let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                            if response_has_error(&value) {
                                return Err(ChunkError::Http(http_error_message(
                                    status.as_u16(),
                                    &raw,
                                )));
                            }
                            let content = extract_message_content(&value).ok_or_else(|| {
                                ChunkError::Parse(format!(
                                    "响应缺少 choices[0].message.content：{}",
                                    truncate(&raw, 200)
                                ))
                            })?;
                            let usage = usage_from(&value["usage"]);
                            return Ok((content, usage));
                        }
                        Err(e) => {
                            if net_attempt >= self.retry.network_max_retries {
                                return Err(ChunkError::Network(format!("读取响应失败：{e}")));
                            }
                            let delay = jittered(
                                self.retry
                                    .network_base
                                    .mul_f64(2f64.powi(net_attempt as i32)),
                                self.retry.jitter_ratio,
                            );
                            tracing::warn!(?delay, error = %e, "读取响应失败，退避重试");
                            sleep_or_cancel(delay, is_cancelled).await?;
                            net_attempt += 1;
                            outcome.retries += 1;
                        }
                    }
                }
                Err(e) => {
                    if net_attempt >= self.retry.network_max_retries {
                        return Err(ChunkError::Network(e.to_string()));
                    }
                    let delay = jittered(
                        self.retry
                            .network_base
                            .mul_f64(2f64.powi(net_attempt as i32)),
                        self.retry.jitter_ratio,
                    );
                    tracing::warn!(?delay, error = %e, "网络错误，退避重试");
                    sleep_or_cancel(delay, is_cancelled).await?;
                    net_attempt += 1;
                    outcome.retries += 1;
                }
            }
        }
    }

    /// 冒烟：发一次真实请求并返回原文/解析结果/token 统计。
    pub async fn smoke(&self, jpeg: &[u8], n: usize, mode: OcrMode) -> Result<SmokeResult> {
        use std::sync::atomic::Ordering;
        // 测试连接可能传入内置样图或很小的预览图，统一补边到模型最小尺寸。
        let jpeg = stitch::ensure_min_bounds(jpeg)?;
        let mut use_json = self.api.json_object && self.json_object.load(Ordering::SeqCst);
        let mut suppress_thinking = self.suppress_thinking.load(Ordering::SeqCst);
        let mut body = self.make_body(&jpeg, n, mode, use_json, suppress_thinking);
        let started = Instant::now();
        let mut requests = 0u32;
        let mut rate_attempt = 0u32;
        let mut net_attempt = 0u32;

        let (content, usage) = loop {
            requests += 1;
            // 每次实际发包（含重试）前先申请 RPM 令牌。
            self.rate_limiter.acquire().await;
            let resp = self
                .http
                .post(self.endpoint())
                .bearer_auth(&self.api.api_key)
                .json(&body)
                .send()
                .await;
            match resp {
                Ok(r) if r.status().as_u16() == 429 => {
                    if rate_attempt >= self.retry.rate_limit_max_retries {
                        return Err(OcrError::Api("429 退避耗尽".into()));
                    }
                    let header = r
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| parse_retry_after(v, SystemTime::now()));
                    let delay = header.unwrap_or_else(|| {
                        jittered(
                            self.retry
                                .rate_limit_base
                                .mul_f64(2f64.powi(rate_attempt as i32)),
                            self.retry.jitter_ratio,
                        )
                    });
                    tokio::time::sleep(delay).await;
                    rate_attempt += 1;
                    continue;
                }
                Ok(r) if matches!(r.status().as_u16(), 400 | 422) => {
                    let status = r.status();
                    let raw = r.text().await.unwrap_or_default();
                    if self.api.disable_thinking
                        && !suppress_thinking
                        && thinking_related_rejection(&raw)
                    {
                        suppress_thinking = true;
                        self.suppress_thinking.store(true, Ordering::SeqCst);
                        body = self.make_body(&jpeg, n, mode, use_json, suppress_thinking);
                        continue;
                    }
                    if use_json && json_object_related_rejection(&raw) {
                        use_json = false;
                        self.json_object.store(false, Ordering::SeqCst);
                        body = self.make_body(&jpeg, n, mode, false, suppress_thinking);
                        continue;
                    }
                    return Err(OcrError::Api(http_error_message(status.as_u16(), &raw)));
                }
                Ok(r) if r.status().is_server_error() => {
                    if net_attempt >= self.retry.network_max_retries {
                        return Err(OcrError::Api(format!("HTTP {}", r.status())));
                    }
                    let delay = jittered(
                        self.retry
                            .network_base
                            .mul_f64(2f64.powi(net_attempt as i32)),
                        self.retry.jitter_ratio,
                    );
                    tokio::time::sleep(delay).await;
                    net_attempt += 1;
                    continue;
                }
                Ok(r) => {
                    let status = r.status();
                    let raw = match r.text().await {
                        Ok(raw) => raw,
                        Err(e) => {
                            if net_attempt >= self.retry.network_max_retries {
                                return Err(OcrError::Api(format!("读取响应失败：{e}")));
                            }
                            let delay = jittered(
                                self.retry
                                    .network_base
                                    .mul_f64(2f64.powi(net_attempt as i32)),
                                self.retry.jitter_ratio,
                            );
                            tokio::time::sleep(delay).await;
                            net_attempt += 1;
                            continue;
                        }
                    };
                    if !status.is_success() {
                        return Err(OcrError::Api(http_error_message(status.as_u16(), &raw)));
                    }
                    let value: Value = serde_json::from_str(&raw)
                        .map_err(|e| OcrError::Api(format!("响应不是 JSON：{e}")))?;
                    if response_has_error(&value) {
                        return Err(OcrError::Api(http_error_message(status.as_u16(), &raw)));
                    }
                    break (extract_content(&value)?, usage_from(&value["usage"]));
                }
                Err(e) => {
                    if net_attempt >= self.retry.network_max_retries {
                        return Err(OcrError::Api(format!("网络错误：{e}")));
                    }
                    let delay = jittered(
                        self.retry
                            .network_base
                            .mul_f64(2f64.powi(net_attempt as i32)),
                        self.retry.jitter_ratio,
                    );
                    tokio::time::sleep(delay).await;
                    net_attempt += 1;
                    continue;
                }
            }
        };

        let parsed = parse_ocr_response(&content, n);
        let (parsed, parse_error) = match parsed {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(e.to_string())),
        };
        Ok(SmokeResult {
            content,
            parsed,
            parse_error,
            usage,
            latency: started.elapsed(),
            requests,
        })
    }
}

fn response_has_error(value: &Value) -> bool {
    value.get("error").is_some_and(|e| !e.is_null())
}

fn extract_message_content(value: &Value) -> Option<String> {
    let content = value.pointer("/choices/0/message/content")?;
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => {
            let mut joined = String::new();
            let mut found = false;
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    joined.push_str(text);
                    found = true;
                } else if let Some(text) = part.as_str() {
                    joined.push_str(text);
                    found = true;
                }
            }
            found.then_some(joined)
        }
        _ => None,
    }
}

fn extract_content(value: &Value) -> Result<String> {
    extract_message_content(value)
        .ok_or_else(|| OcrError::Api("响应缺少 choices[0].message.content".into()))
}

fn usage_from(value: &Value) -> Usage {
    Usage {
        prompt_tokens: value["prompt_tokens"].as_u64().unwrap_or(0),
        completion_tokens: value["completion_tokens"].as_u64().unwrap_or(0),
        total_tokens: value["total_tokens"].as_u64().unwrap_or(0),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max).collect();
        format!("{t}…")
    }
}

/// 响应体是否表明额度/余额已耗尽。
pub fn quota_exhausted(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("insufficient_quota")
        || lower.contains("free quota exhausted")
        || lower.contains("quota exhausted")
}

/// 统一构造 HTTP 错误文本：保留 `HTTP <status>：<body>` 前缀，并在额度耗尽时附加中文提示。
///
/// 只拼接一次前缀，避免 `API 请求失败：API 请求失败：...` 之类的重复。
pub fn http_error_message(status: u16, raw: &str) -> String {
    let detail = truncate(raw, 300);
    let mut message = if detail.trim().is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}：{detail}")
    };
    if quota_exhausted(raw) {
        message.push_str(
            "\n提示：API 免费额度已用完或余额不足，请前往服务商控制台充值或关闭“仅使用免费额度”模式",
        );
    }
    message
}

/// 供调用方把 `[OCR_FAILED]` 行转成占位字幕段。
pub fn failed_rows_to_segments(failures: &[FailedRow]) -> Vec<Segment> {
    failures
        .iter()
        .map(|f| Segment {
            start_ms: f.start_ms,
            end_ms: f.end_ms,
            zh: f.marker.to_string(),
            en: String::new(),
        })
        .collect()
}

/// 兼容旧调用：仅做文本合并（保留给非 HTTP 场景）。
pub fn merge_items(items: &[SubtitleItem], base_id: u32) -> Vec<SubtitleItem> {
    items
        .iter()
        .enumerate()
        .map(|(i, item)| SubtitleItem {
            id: base_id + i as u32,
            zh: item.zh.clone(),
            en: item.en.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn api_for(base: &str) -> ApiConfig {
        ApiConfig {
            base_url: base.to_string(),
            api_key: "test-key".into(),
            model: "mock-vl".into(),
            concurrency: 4,
            timeout_secs: 10,
            json_object: true,
            ..Default::default()
        }
    }

    struct MockServer {
        base: String,
        hits: Arc<AtomicUsize>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    /// 极简 HTTP mock：按请求序号与原始 body 决定响应。
    async fn start_mock<F>(handler: F) -> MockServer
    where
        F: Fn(usize, &str) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                let counter = counter.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let (headers_end, body_len) = loop {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = find_headers_end(&buf) {
                            let body_len = content_length(&buf[..pos]);
                            break (pos, body_len);
                        }
                    };
                    while buf.len() < headers_end + body_len {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(&buf[headers_end..]).to_string();
                    let index = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    let (status, headers, resp_body) = handler(index, &body);
                    // 状态 299 约定：声明超长 Content-Length 后提前断开，模拟响应体中断。
                    let advertised = if status == 299 {
                        resp_body.len() + 10_000
                    } else {
                        resp_body.len()
                    };
                    let mut out = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {advertised}\r\nConnection: close\r\n",
                        if status == 200 || status == 299 { 200 } else { status },
                        if status == 200 || status == 299 { "OK" } else { "ERR" },
                    );
                    for (k, v) in headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str("\r\n");
                    out.push_str(&resp_body);
                    let _ = stream.write_all(out.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        MockServer {
            base: format!("http://{addr}"),
            hits,
            handle,
        }
    }

    fn find_headers_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
    }

    fn content_length(head: &[u8]) -> usize {
        let text = String::from_utf8_lossy(head);
        text.lines()
            .find_map(|l| {
                let l = l.to_ascii_lowercase();
                l.strip_prefix("content-length:")
                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
            })
            .unwrap_or(0)
    }

    fn chat_response(items: &str, prompt_tokens: u64) -> String {
        serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": format!("{{\"items\":{items}}}")}}],
            "usage": {
                "prompt_tokens": prompt_tokens,
                "completion_tokens": 7,
                "total_tokens": prompt_tokens + 7
            }
        })
        .to_string()
    }

    fn rows(count: usize, dir: &std::path::Path) -> Vec<SpriteRow> {
        (0..count)
            .map(|i| {
                let path = dir.join(format!("r{i}.png"));
                let mut img = image::RgbImage::from_pixel(160, 40, image::Rgb([0, 0, 0]));
                for y in 10..30 {
                    for x in 10..40 {
                        img.put_pixel(x, y, image::Rgb([255, 255, 255]));
                    }
                }
                img.save(&path).unwrap();
                SpriteRow {
                    global_id: 10 + i as u32,
                    image: path,
                    start_ms: i as u64 * 1000,
                    end_ms: i as u64 * 1000 + 900,
                }
            })
            .collect()
    }

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-vlm-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn success_parses_items_and_usage() {
        let server = start_mock(|_, body| {
            let n = if body.contains("本批共 2 行") {
                2
            } else {
                1
            };
            let items = if n == 2 {
                r#"[{"id":1,"zh":"你好","en":""},{"id":2,"zh":"再见","en":""}]"#
            } else {
                r#"[{"id":1,"zh":"你好","en":""}]"#
            };
            (200, vec![], chat_response(items, 100))
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(2, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.segments.len(), 2);
        assert_eq!(outcome.segments[0].zh, "你好");
        assert_eq!(outcome.segments[0].start_ms, 0);
        assert_eq!(outcome.failures.len(), 0);
        assert_eq!(outcome.usage.total_tokens, 107);
        assert_eq!(outcome.requests, 1);
        assert_eq!(outcome.splits, 0);
        assert_eq!(outcome.retries, 0);
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rate_limit_backs_off_without_splitting() {
        let server = start_mock(|index, _body| {
            if index <= 2 {
                (429, vec![("Retry-After".into(), "0".into())], "{}".into())
            } else {
                let items = r#"[{"id":1,"zh":"一","en":""},{"id":2,"zh":"二","en":""}]"#;
                (200, vec![], chat_response(items, 10))
            }
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(2, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.segments.len(), 2);
        // 若被拆图，请求数会明显多于 3
        assert_eq!(outcome.requests, 3, "429 后不得拆图");
        assert_eq!(outcome.splits, 0, "429 不得触发拆批");
        assert_eq!(outcome.retries, 2, "两次 429 应计为重试");
        assert_eq!(server.hits.load(Ordering::SeqCst), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn malformed_json_triggers_bounded_split() {
        let server = start_mock(|index, body| {
            if index == 1 {
                (200, vec![], chat_response("not-json-at-all", 5))
            } else {
                let n = if body.contains("本批共 1 行") {
                    1
                } else {
                    2
                };
                let items = if n == 1 {
                    r#"[{"id":1,"zh":"单","en":""}]"#
                } else {
                    r#"[{"id":1,"zh":"甲","en":""},{"id":2,"zh":"乙","en":""}]"#
                };
                (200, vec![], chat_response(items, 5))
            }
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(2, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.segments.len(), 2);
        assert_eq!(outcome.requests, 3, "1 次整批 + 2 次半批");
        assert_eq!(outcome.splits, 1, "非法 JSON 应触发一次二分拆批");
        assert_eq!(outcome.retries, 0, "解析错误不应计为网络重试");
        assert_eq!(outcome.failures.len(), 0);
        assert_eq!(outcome.segments[0].start_ms, 0);
        assert_eq!(outcome.segments[1].start_ms, 1000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_content_splits_and_counts_all_requests() {
        let server = start_mock(|index, _body| {
            if index == 1 {
                // 缺少 choices[0].message.content：结构性硬错误，应拆批而非当成正常文本。
                let missing = serde_json::json!({
                    "choices": [{"message": {"role": "assistant"}}],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6}
                });
                (200, vec![], missing.to_string())
            } else {
                let one = r#"[{"id":1,"zh":"单","en":""}]"#;
                (200, vec![], chat_response(one, 5))
            }
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(2, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.requests, 3, "缺 content 的那次请求也必须计入");
        assert_eq!(outcome.splits, 1, "缺 content 应触发一次二分拆批");
        assert_eq!(outcome.retries, 0);
        assert_eq!(outcome.segments.len(), 2);
        assert!(outcome.failures.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn id_mismatch_triggers_split() {
        let server = start_mock(|index, _body| {
            if index == 1 {
                let bad = r#"[{"id":1,"zh":"甲","en":""},{"id":3,"zh":"乙","en":""}]"#;
                (200, vec![], chat_response(bad, 5))
            } else {
                let one = r#"[{"id":1,"zh":"单","en":""}]"#;
                (200, vec![], chat_response(one, 5))
            }
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(2, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.requests, 3);
        assert_eq!(outcome.splits, 1, "ID 越界/缺失应触发一次二分拆批");
        assert_eq!(outcome.retries, 0);
        assert_eq!(outcome.segments.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn duplicate_ids_trigger_split_and_recover() {
        let server = start_mock(|index, _body| {
            if index == 1 {
                let bad = r#"[{"id":1,"zh":"甲","en":""},{"id":1,"zh":"乙","en":""}]"#;
                (200, vec![], chat_response(bad, 5))
            } else {
                let one = r#"[{"id":1,"zh":"单","en":""}]"#;
                (200, vec![], chat_response(one, 5))
            }
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(2, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.requests, 3, "1 次整批 + 2 次半批");
        assert_eq!(outcome.splits, 1, "重复 ID 应触发一次二分拆批");
        assert_eq!(outcome.retries, 0);
        assert_eq!(outcome.segments.len(), 2);
        assert!(outcome.failures.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn single_frame_failure_is_marked_and_does_not_abort() {
        let server = start_mock(|_, _| (200, vec![], chat_response("oops", 3))).await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(1, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].marker, OCR_FAILED_MARKER);
        assert_eq!(outcome.failures[0].global_id, 10);
        assert_eq!(outcome.requests, 1, "单帧不再拆图");
        assert_eq!(outcome.splits, 0);
        assert_eq!(outcome.retries, 0);
        let segs = failed_rows_to_segments(&outcome.failures);
        assert_eq!(segs[0].zh, OCR_FAILED_MARKER);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recognize_all_aggregates_batches_in_order() {
        let server = start_mock(|_, _| {
            let items = r#"[{"id":1,"zh":"行","en":""}]"#;
            (200, vec![], chat_response(items, 10))
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(3, &dir);
        let report = client
            .recognize_all(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(report.batches_total, 3);
        assert_eq!(report.segments.len(), 3);
        assert_eq!(report.requests, 3);
        assert_eq!(report.usage.total_tokens, 51);
        assert!(report.batch_errors.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rpm_limiter_enforces_interval_and_none_does_not_block() {
        // 6000 RPM = 10ms 最小间隔；连续三次申请至少跨过两个间隔。
        let limiter = RpmLimiter::new(Some(6000));
        assert_eq!(limiter.interval(), Some(Duration::from_millis(10)));
        let started = Instant::now();
        for _ in 0..3 {
            limiter.acquire().await;
        }
        assert!(
            started.elapsed() >= Duration::from_millis(18),
            "连续请求间隔未被限制：{:?}",
            started.elapsed()
        );

        // None / Some(0) 不限速，不得引入额外等待。
        for rpm in [None, Some(0)] {
            let limiter = RpmLimiter::new(rpm);
            assert_eq!(limiter.interval(), None);
            let started = Instant::now();
            for _ in 0..20 {
                limiter.acquire().await;
            }
            assert!(
                started.elapsed() < Duration::from_millis(50),
                "不限速路径不应阻塞：{:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn quota_error_message_adds_actionable_hint_once() {
        let raw = r#"{"error":{"code":"insufficient_quota","message":"Free quota exhausted"}}"#;
        let msg = http_error_message(403, raw);
        assert!(msg.starts_with("HTTP 403："), "{msg}");
        assert!(msg.contains("免费额度已用完或余额不足"), "{msg}");
        assert!(msg.contains("充值或关闭"), "{msg}");
        assert_eq!(msg.matches("HTTP 403").count(), 1, "前缀重复：{msg}");
        assert!(!msg.contains("API 请求失败"), "不应重复错误前缀：{msg}");

        let plain = http_error_message(500, "boom");
        assert_eq!(plain, "HTTP 500：boom");
        assert!(!quota_exhausted("boom"));
    }

    #[test]
    fn retry_after_supports_seconds_and_http_date() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(parse_retry_after("3", now), Some(Duration::from_secs(3)));
        assert_eq!(parse_retry_after("0", now), Some(Duration::ZERO));
        let date = httpdate::fmt_http_date(now + Duration::from_secs(10));
        let parsed = parse_retry_after(&date, now).unwrap();
        assert!(parsed <= Duration::from_secs(10) && parsed >= Duration::from_secs(9));
        assert_eq!(parse_retry_after("not-a-date", now), None);
        assert_eq!(parse_retry_after("NaN", now), None);
        assert_eq!(parse_retry_after("inf", now), None);
        assert_eq!(parse_retry_after("-5", now), None);
        assert_eq!(
            parse_retry_after("1e9", now),
            Some(Duration::from_secs(3600))
        );
    }

    #[test]
    fn code_fence_is_case_insensitive() {
        assert_eq!(strip_code_fence("```JSON\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(strip_code_fence("```json\n{\"a\":1}"), "{\"a\":1}");
        assert_eq!(strip_code_fence("{\"a\":1}"), "{\"a\":1}");
    }

    #[tokio::test]
    async fn out_of_order_items_follow_item_id() {
        let server = start_mock(|_, _| {
            let items = r#"[{"id":2,"zh":"第二","en":""},{"id":1,"zh":"第一","en":""}]"#;
            (200, vec![], chat_response(items, 5))
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(2, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.segments.len(), 2);
        assert_eq!(outcome.segments[0].global_id, 10);
        assert_eq!(outcome.segments[0].zh, "第一");
        assert_eq!(outcome.segments[1].global_id, 11);
        assert_eq!(outcome.segments[1].zh, "第二");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn response_format_rejected_downgrades_and_retries() {
        let server = start_mock(|index, body| {
            if index == 1 {
                assert!(
                    body.contains("response_format"),
                    "首次应携带 response_format"
                );
                (
                    400,
                    vec![],
                    r#"{"error":{"message":"response_format json_object is unsupported"}}"#.into(),
                )
            } else {
                assert!(!body.contains("response_format"), "降级后不得再携带");
                let items = r#"[{"id":1,"zh":"降级","en":""}]"#;
                (200, vec![], chat_response(items, 5))
            }
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(1, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.segments.len(), 1);
        assert_eq!(outcome.requests, 2);
        assert_eq!(outcome.splits, 0);
        assert_eq!(outcome.retries, 0, "协议降级不计为网络重试");
        // 同一客户端的后续批次也应保持降级。
        let outcome2 = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome2.requests, 1);
        assert_eq!(outcome2.splits, 0);
        assert_eq!(outcome2.retries, 0);
        assert_eq!(server.hits.load(Ordering::SeqCst), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn truncated_response_body_is_retried() {
        let server = start_mock(|index, _| {
            if index == 1 {
                (299, vec![], "{\"choices\":[".into())
            } else {
                let items = r#"[{"id":1,"zh":"重试成功","en":""}]"#;
                (200, vec![], chat_response(items, 5))
            }
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(1, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.segments[0].zh, "重试成功");
        assert_eq!(outcome.requests, 2);
        assert_eq!(outcome.splits, 0);
        assert_eq!(outcome.retries, 1, "响应体中断应计为一次网络重试");
        assert_eq!(server.hits.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rate_limit_exhaustion_fails_batch_without_splitting() {
        let server =
            start_mock(|_, _| (429, vec![("Retry-After".into(), "0".into())], "{}".into())).await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(2, &dir);
        let err = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap_err();
        assert!(matches!(err, OcrError::Api(_)), "实际：{err}");
        // 初始 1 次 + 5 次重试；不得拆图。
        assert_eq!(server.hits.load(Ordering::SeqCst), 6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_carries_data_url_and_json_mode() {
        let api = ApiConfig {
            model: "m".into(),
            ..Default::default()
        };
        let body = build_chat_request(&api, 2, OcrMode::Zh, &[0xFF, 0xD8, 0xFF]);
        let url = body["messages"][1]["content"][1]["image_url"]["url"]
            .as_str()
            .unwrap();
        assert!(url.starts_with("data:image/jpeg;base64,"));
        assert_eq!(body["response_format"]["type"], "json_object");
    }

    #[test]
    fn text_request_reuses_json_thinking_and_extra_body_policy() {
        let api = ApiConfig {
            model: "review-model".into(),
            base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
            ..Default::default()
        };
        let body = build_text_chat_request(&api, "system", "user", false);
        assert_eq!(body["model"], serde_json::json!("review-model"));
        assert_eq!(body["temperature"], serde_json::json!(0));
        assert_eq!(body["messages"][0]["content"], serde_json::json!("system"));
        assert_eq!(body["messages"][1]["content"], serde_json::json!("user"));
        assert_eq!(body["response_format"]["type"], "json_object");
        assert_eq!(body["enable_thinking"], serde_json::json!(false));

        // 降级重试（suppress）时移除自动思考字段，但保留用户 extra_body。
        let mut extra = serde_json::Map::new();
        extra.insert("custom_field".into(), serde_json::json!(7));
        extra.insert("messages".into(), serde_json::json!([{"role": "user"}]));
        let api = ApiConfig {
            model: "review-model".into(),
            extra_body: Some(extra),
            ..Default::default()
        };
        let body = build_text_chat_request(&api, "s", "u", true);
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("enable_thinking").is_none());
        assert_eq!(body["custom_field"], serde_json::json!(7));
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn thinking_field_is_injected_per_provider() {
        // 千问 / DashScope 系：enable_thinking=false。
        for model in ["qwen", "qwen-vl-max"] {
            let api = ApiConfig {
                model: model.into(),
                ..Default::default()
            };
            let body = build_chat_request(&api, 1, OcrMode::Zh, &[]);
            assert_eq!(body["enable_thinking"], serde_json::json!(false), "{model}");
            assert!(body.get("reasoning_effort").is_none());
        }
        for base in [
            "https://dashscope.aliyuncs.com/v1",
            "https://qianwen.example.com",
        ] {
            let api = ApiConfig {
                base_url: base.into(),
                model: "generic".into(),
                ..Default::default()
            };
            let body = build_chat_request(&api, 1, OcrMode::Zh, &[]);
            assert_eq!(body["enable_thinking"], serde_json::json!(false), "{base}");
        }
        // 其他兼容接口：reasoning_effort=none。
        let api = ApiConfig {
            base_url: "https://api.example.com/v1".into(),
            model: "gpt-vision".into(),
            ..Default::default()
        };
        let body = build_chat_request(&api, 1, OcrMode::Zh, &[]);
        assert_eq!(body["reasoning_effort"], serde_json::json!("none"));
        assert!(body.get("enable_thinking").is_none());
    }

    #[test]
    fn target_language_is_injected_only_for_en_mode() {
        let api = ApiConfig::default();
        let body = build_chat_request_with_language(&api, 3, OcrMode::En, &[], Some("韩语"), false);
        let text = body["messages"][1]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("只提取画面中的韩语字幕并填入 en"), "{text}");

        let body = build_chat_request_with_language(&api, 3, OcrMode::En, &[], None, false);
        let text = body["messages"][1]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("外语/非中文字幕"), "{text}");

        // auto 模式不得注入目标语言限定。
        let body =
            build_chat_request_with_language(&api, 3, OcrMode::Auto, &[], Some("韩语"), false);
        let text = body["messages"][1]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("自动识别"), "{text}");
        assert!(!text.contains("韩语"), "{text}");
    }

    #[test]
    fn allow_thinking_skips_auto_fields_and_extra_body_wins() {
        let api = ApiConfig {
            model: "qwen-vl".into(),
            disable_thinking: false,
            ..Default::default()
        };
        let body = build_chat_request(&api, 1, OcrMode::Zh, &[]);
        assert!(body.get("enable_thinking").is_none());
        assert!(body.get("reasoning_effort").is_none());

        let mut extra = serde_json::Map::new();
        extra.insert("reasoning_effort".into(), serde_json::json!("high"));
        extra.insert("messages".into(), serde_json::json!([{"role": "user"}]));
        extra.insert("custom_field".into(), serde_json::json!(42));
        let api = ApiConfig {
            model: "gpt-vision".into(),
            extra_body: Some(extra),
            ..Default::default()
        };
        let body = build_chat_request(&api, 1, OcrMode::Zh, &[]);
        // extra_body 覆盖自动注入值。
        assert_eq!(body["reasoning_effort"], serde_json::json!("high"));
        assert_eq!(body["custom_field"], serde_json::json!(42));
        // 但绝不能覆盖 messages。
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn thinking_rejection_markers_are_recognized() {
        for text in [
            "Unrecognized request argument: enable_thinking",
            "reasoning_effort is not supported",
            "{\"code\":\"extra_forbidden\",\"message\":\"thinking\"}",
            "不支持的参数：enable_thinking",
            "不支持的参数：thinking",
        ] {
            assert!(thinking_related_rejection(text), "{text}");
        }
        for unrelated in [
            "unsupported image format",
            "Unrecognized request argument: response_format",
            "{\"code\":\"extra_forbidden\",\"message\":\"response_format\"}",
            "不支持的参数：response_format",
            "不支持的参数",
            "content_filter triggered while thinking about policy",
        ] {
            assert!(!thinking_related_rejection(unrelated), "{unrelated}");
        }
    }

    #[test]
    fn json_object_rejection_markers_are_recognized() {
        for text in [
            "response_format is not supported",
            "json_object is unsupported for this model",
            "Structured output is not supported",
        ] {
            assert!(json_object_related_rejection(text), "{text}");
        }
        for unrelated in [
            "content_filter triggered",
            "invalid model: foo",
            "Unrecognized request argument: enable_thinking",
        ] {
            assert!(!json_object_related_rejection(unrelated), "{unrelated}");
        }
    }

    #[tokio::test]
    async fn rejected_thinking_field_downgrades_and_retries_once() {
        let server = start_mock(|index, body| {
            if index == 1 {
                assert!(
                    body.contains("enable_thinking"),
                    "首次应携带 enable_thinking：{body}"
                );
                (
                    400,
                    vec![],
                    "{\"error\":\"Unrecognized request argument: enable_thinking\"}".into(),
                )
            } else {
                assert!(
                    !body.contains("enable_thinking"),
                    "降级后不得再携带：{body}"
                );
                let items = r#"[{"id":1,"zh":"降级","en":""}]"#;
                (200, vec![], chat_response(items, 5))
            }
        })
        .await;
        let dir = temp_dir();
        let mut api = api_for(&server.base);
        api.model = "qwen-vl".into();
        let client = VlmClient::new(
            api,
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(1, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.segments.len(), 1);
        assert_eq!(outcome.requests, 2);

        // 同一客户端后续批次应直接使用降级后的请求体。
        let outcome2 = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome2.requests, 1);
        assert_eq!(server.hits.load(Ordering::SeqCst), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn low_rpm_concurrent_acquire_or_cancel_aborts_immediately() {
        use std::sync::atomic::AtomicBool;

        // RPM=1 → 最小间隔 60s；并发等待期间取消必须在毫秒级返回，绝不能持锁睡满 60s。
        let limiter = RpmLimiter::new(Some(1));
        assert_eq!(limiter.interval(), Some(Duration::from_secs(60)));
        let cancel = Arc::new(AtomicBool::new(false));

        // 首个请求立即拿到时间槽。
        limiter
            .acquire_or_cancel(|| cancel.load(Ordering::Relaxed))
            .await
            .unwrap();

        let mut join = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let limiter = limiter.clone();
            let cancel = cancel.clone();
            join.spawn(async move {
                limiter
                    .acquire_or_cancel(|| cancel.load(Ordering::Relaxed))
                    .await
            });
        }

        // 让并发任务都进入锁外分段等待，再触发取消。
        tokio::time::sleep(Duration::from_millis(60)).await;
        let cancel_started = Instant::now();
        cancel.store(true, Ordering::Relaxed);

        let mut results = Vec::new();
        while let Some(res) = join.join_next().await {
            results.push(res.unwrap());
        }
        assert_eq!(results.len(), 4);
        assert!(
            results
                .iter()
                .all(|r| matches!(r, Err(OcrError::Cancelled))),
            "并发等待取消均应返回 Cancelled：{results:?}"
        );
        assert!(
            cancel_started.elapsed() < Duration::from_millis(500),
            "取消响应过慢：{:?}",
            cancel_started.elapsed()
        );

        // 已取消状态再调用不得推进时间槽；恢复未取消并新建限速器验证互不干扰。
        let fresh = RpmLimiter::new(Some(60)); // 1s 间隔
        fresh.acquire_or_cancel(|| false).await.unwrap();
        let before = *fresh.last.lock().await;
        assert!(matches!(
            fresh.acquire_or_cancel(|| true).await,
            Err(OcrError::Cancelled)
        ));
        let after = *fresh.last.lock().await;
        assert_eq!(before, after, "已取消调用不得推进时间槽");
    }

    #[tokio::test]
    async fn vlm_client_low_rpm_concurrent_cancel_stops_queued_requests() {
        use std::sync::atomic::AtomicBool;

        let server = start_mock(|_, _| {
            let items = r#"[{"id":1,"zh":"ok","en":""}]"#;
            (200, vec![], chat_response(items, 10))
        })
        .await;
        let dir = temp_dir();
        let mut api = api_for(&server.base);
        api.rpm = Some(1); // 60s 间隔
        api.concurrency = 4;
        let client = Arc::new(
            VlmClient::new(
                api,
                RetryConfig::fast(),
                StitchConfig {
                    width: 480,
                    label_width: 60,
                    batch_size: 1,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let rows = rows(4, &dir);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut join = tokio::task::JoinSet::new();
        for row in rows {
            let client = client.clone();
            let cancel = cancel.clone();
            join.spawn(async move {
                client
                    .recognize_batch_with_cancel(&[row], OcrMode::Bilingual, move || {
                        cancel.load(Ordering::Relaxed)
                    })
                    .await
            });
        }

        // 等首包发出后取消，其余 3 批排队任务应在 500ms 内全部以 Cancelled 退出且不再发包。
        let wait_started = Instant::now();
        while server.hits.load(Ordering::SeqCst) == 0
            && wait_started.elapsed() < Duration::from_secs(2)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);

        let cancel_started = Instant::now();
        cancel.store(true, Ordering::Relaxed);
        let mut ok_count = 0usize;
        let mut cancelled_count = 0usize;
        while let Some(res) = join.join_next().await {
            match res.unwrap() {
                Ok(_) => ok_count += 1,
                Err(OcrError::Cancelled) => cancelled_count += 1,
                Err(other) => panic!("不应返回非取消错误：{other}"),
            }
        }
        assert_eq!(ok_count, 1);
        assert_eq!(cancelled_count, 3);
        assert_eq!(
            server.hits.load(Ordering::SeqCst),
            1,
            "取消后不得继续排队发包"
        );
        assert!(cancel_started.elapsed() < Duration::from_millis(500));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_near_black_row(dir: &std::path::Path, name: &str, global_id: u32) -> SpriteRow {
        let path = dir.join(name);
        let img = image::RgbImage::from_pixel(160, 40, image::Rgb([10, 10, 10]));
        img.save(&path).unwrap();
        SpriteRow {
            global_id,
            image: path,
            start_ms: global_id as u64 * 1000,
            end_ms: global_id as u64 * 1000 + 500,
        }
    }

    #[tokio::test]
    async fn blank_frames_are_intercepted_before_vlm_and_restored_by_id() {
        let server = start_mock(|_, body| {
            assert!(
                body.contains("本批共 2 行"),
                "空白帧应已被拦截，只发送 2 行：{body}"
            );
            let items = r#"[{"id":1,"zh":"首行","en":""},{"id":2,"zh":"尾行","en":""}]"#;
            (200, vec![], chat_response(items, 10))
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 4,
                ..Default::default()
            },
        )
        .unwrap();

        let mut list = rows(2, &dir);
        let blank = write_near_black_row(&dir, "blank.png", 99);
        let mixed = vec![list.remove(0), blank, list.remove(0)];

        let outcome = client.recognize_batch(&mixed, OcrMode::Auto).await.unwrap();
        assert_eq!(outcome.requests, 1);
        assert_eq!(outcome.splits, 0);
        assert_eq!(outcome.retries, 0);
        assert_eq!(outcome.segments.len(), 3);
        assert_eq!(outcome.segments[0].global_id, 10);
        assert_eq!(outcome.segments[0].zh, "首行");
        assert_eq!(outcome.segments[1].global_id, 99);
        assert_eq!(
            (
                outcome.segments[1].zh.as_str(),
                outcome.segments[1].en.as_str()
            ),
            ("", "")
        );
        assert_eq!(outcome.segments[2].global_id, 11);
        assert_eq!(outcome.segments[2].zh, "尾行");

        // 全空白批次直接短路，不发任何 HTTP 请求。
        let hits_before = server.hits.load(Ordering::SeqCst);
        let only_blanks = vec![
            write_near_black_row(&dir, "b1.png", 101),
            write_near_black_row(&dir, "b2.png", 102),
        ];
        let blank_outcome = client
            .recognize_batch(&only_blanks, OcrMode::Auto)
            .await
            .unwrap();
        assert_eq!(blank_outcome.requests, 0);
        assert_eq!(blank_outcome.splits, 0);
        assert_eq!(blank_outcome.retries, 0);
        assert_eq!(server.hits.load(Ordering::SeqCst), hits_before);
        assert_eq!(blank_outcome.segments.len(), 2);
        assert!(blank_outcome
            .segments
            .iter()
            .all(|s| s.zh.is_empty() && s.en.is_empty()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn adjacent_duplicate_subtitles_never_split_across_modes() {
        // 相邻帧出现完全相同的字幕是正常数据形态（pipeline 会正常合并），
        // 绝不因此判定解析错误或触发二分拆批。
        let server = start_mock(|_seq, body| {
            let n = body
                .split("本批共 ")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1);
            let items: Vec<serde_json::Value> = (1..=n)
                .map(|i| serde_json::json!({"id": i, "zh": "重复台词", "en": ""}))
                .collect();
            (
                200,
                vec![],
                chat_response(&serde_json::Value::Array(items).to_string(), 20),
            )
        })
        .await;

        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 12,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(12, &dir);

        for mode in [OcrMode::Zh, OcrMode::Auto, OcrMode::Bilingual] {
            let outcome = client.recognize_batch(&rows, mode).await.unwrap();
            assert_eq!(outcome.requests, 1, "{mode:?} 只应发 1 次请求");
            assert_eq!(outcome.splits, 0, "{mode:?} 不得拆批");
            assert_eq!(outcome.retries, 0, "{mode:?} 不得重试");
            assert!(outcome.failures.is_empty(), "{mode:?}");
            assert_eq!(outcome.segments.len(), 12, "{mode:?}");
            assert!(outcome.segments.iter().all(|s| s.zh == "重复台词"));
        }
        assert_eq!(server.hits.load(Ordering::SeqCst), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn legal_multiline_and_mixed_brand_content_never_split() {
        // 合法 3 行字幕 + 中文行内英文品牌名：均为正常形态，不得触发拆批。
        let server = start_mock(|_seq, body| {
            let n = body
                .split("本批共 ")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1);
            let items: Vec<serde_json::Value> = if n == 3 {
                vec![
                    serde_json::json!({"id": 1, "zh": "第一行\n第二行\n第三行", "en": ""}),
                    serde_json::json!({"id": 2, "zh": "我去 Apple\n买手机", "en": ""}),
                    serde_json::json!({"id": 3, "zh": "正常下一句", "en": ""}),
                ]
            } else {
                (1..=n)
                    .map(|i| serde_json::json!({"id": i, "zh": format!("拆分后-{i}"), "en": ""}))
                    .collect()
            };
            (
                200,
                vec![],
                chat_response(&serde_json::Value::Array(items).to_string(), 10),
            )
        })
        .await;

        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 3,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(3, &dir);

        for mode in [OcrMode::Auto, OcrMode::Bilingual] {
            let outcome = client.recognize_batch(&rows, mode).await.unwrap();
            assert_eq!(outcome.requests, 1, "{mode:?} 只应发 1 次请求");
            assert_eq!(outcome.splits, 0, "{mode:?} 不得拆批");
            assert_eq!(outcome.retries, 0, "{mode:?} 不得重试");
            assert!(outcome.failures.is_empty());
            assert_eq!(outcome.segments.len(), 3);
            assert_eq!(outcome.segments[0].zh, "第一行\n第二行\n第三行");
            assert_eq!(outcome.segments[1].zh, "我去 Apple\n买手机");
            assert_eq!(outcome.segments[2].zh, "正常下一句");
        }
        assert_eq!(server.hits.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sub_item(id: u32, zh: &str, en: &str) -> SubtitleItem {
        SubtitleItem {
            id,
            zh: zh.into(),
            en: en.into(),
        }
    }

    fn batch_rows_in_body(body: &str) -> usize {
        body.split("本批共 ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
    }

    #[test]
    fn detect_suspicious_row_shift_edge_cases() {
        // 单帧永不触发（含多行/空串），避免真实无字幕单帧被误判为失败。
        assert_eq!(detect_suspicious_row_shift(&[]), None);
        assert_eq!(
            detect_suspicious_row_shift(&[sub_item(1, "a\nb", "")]),
            None
        );
        assert_eq!(detect_suspicious_row_shift(&[sub_item(1, "", "")]), None);

        // 整批全空直接放行。
        assert_eq!(
            detect_suspicious_row_shift(&[
                sub_item(1, "", ""),
                sub_item(2, "  ", ""),
                sub_item(3, "", " \t"),
            ]),
            None
        );

        // 取消规则 B：仅末尾为空、前部无换行不得触发。
        assert_eq!(
            detect_suspicious_row_shift(&[sub_item(1, "唯一", ""), sub_item(2, " ", "")]),
            None
        );
        assert_eq!(
            detect_suspicious_row_shift(&[
                sub_item(1, "第一句", ""),
                sub_item(2, "第二句", ""),
                sub_item(3, "", ""),
            ]),
            None
        );

        // 强串行特征：前部含 \n 且末尾格子双槽位为空（zh / en 均适用）。
        let expected = "疑似拼图跨格合并导致尾格空缺（前部含换行且末格双槽位为空）";
        assert_eq!(
            detect_suspicious_row_shift(&[
                sub_item(1, "第一句\n第二句", ""),
                sub_item(2, "第三句", ""),
                sub_item(3, "", ""),
            ]),
            Some(expected)
        );
        assert_eq!(
            detect_suspicious_row_shift(&[sub_item(1, "", "line1\nline2"), sub_item(2, "", " "),]),
            Some(expected)
        );

        // 纯换行/空白的换行不是有效内部换行，不得误触发。
        assert_eq!(
            detect_suspicious_row_shift(&[sub_item(1, "\n", ""), sub_item(2, "", "")]),
            None
        );
        assert_eq!(
            detect_suspicious_row_shift(&[sub_item(1, "  \n  ", ""), sub_item(2, "", "")]),
            None
        );
        assert_eq!(
            detect_suspicious_row_shift(&[sub_item(1, "", "\n"), sub_item(2, "", "")]),
            None
        );

        // 正常含 \n 但末尾非空：不触发。
        assert_eq!(
            detect_suspicious_row_shift(&[
                sub_item(1, "第一行\n第二行", ""),
                sub_item(2, "下一句", ""),
            ]),
            None
        );

        // 中间隔格空帧且末尾非空：不得误判为串行。
        assert_eq!(
            detect_suspicious_row_shift(&[
                sub_item(1, "上行\n下行", ""),
                sub_item(2, "正常字幕", ""),
                sub_item(3, "", ""),
                sub_item(4, "下一句", ""),
            ]),
            None
        );

        // 中间单空但前面没有 \n：不触发。
        assert_eq!(
            detect_suspicious_row_shift(&[
                sub_item(1, "第一句", ""),
                sub_item(2, "", ""),
                sub_item(3, "第三句", ""),
            ]),
            None
        );
    }

    #[tokio::test]
    async fn normal_trailing_blank_does_not_trigger_recheck() {
        // 正常尾空（前部无 \n）直接保留原结果，不触发复核、拆批或解析失败。
        let server = start_mock(|_, body| {
            assert_eq!(batch_rows_in_body(body), 2);
            let items = r#"[{"id":1,"zh":"唯一一句","en":""},{"id":2,"zh":"","en":""}]"#;
            (200, vec![], chat_response(items, 10))
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 2,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(2, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();

        assert_eq!(outcome.requests, 1);
        assert_eq!(outcome.splits, 0);
        assert_eq!(outcome.parse_failures, 0);
        assert_eq!(outcome.retries, 0);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.segments.len(), 2);
        assert_eq!(outcome.segments[0].zh, "唯一一句");
        assert_eq!(outcome.segments[1].zh, "");
        assert_eq!(outcome.segments[1].en, "");
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn middle_blank_with_multiline_does_not_trigger_recheck() {
        // 前部多行但中间隔格空帧、末尾非空：不触发疑似串行复核。
        let server = start_mock(|_, body| {
            assert_eq!(batch_rows_in_body(body), 4);
            let items = r#"[{"id":1,"zh":"上行\n下行","en":""},{"id":2,"zh":"正常字幕","en":""},{"id":3,"zh":"","en":""},{"id":4,"zh":"下一句","en":""}]"#;
            (200, vec![], chat_response(items, 10))
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 4,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(4, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();

        assert_eq!(outcome.requests, 1);
        assert_eq!(outcome.splits, 0);
        assert_eq!(outcome.parse_failures, 0);
        assert_eq!(outcome.retries, 0);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.segments.len(), 4);
        let texts: Vec<&str> = outcome.segments.iter().map(|s| s.zh.as_str()).collect();
        assert_eq!(texts, ["上行\n下行", "正常字幕", "", "下一句"]);
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn suspicious_row_shift_triggers_single_recheck_and_recovers_four_rows() {
        // 复现真实串行错位：前两句并入 id=1（含 \n），后续整体上移，末尾补空。
        let server = start_mock(|index, body| {
            let n = batch_rows_in_body(body);
            let items = match (index, n) {
                (1, 4) => {
                    r#"[{"id":1,"zh":"第一句\n第二句","en":""},{"id":2,"zh":"第三句","en":""},{"id":3,"zh":"第四句","en":""},{"id":4,"zh":"","en":""}]"#
                }
                (2, 2) => {
                    r#"[{"id":1,"zh":"第一句","en":""},{"id":2,"zh":"第二句","en":""}]"#
                }
                (3, 2) => {
                    r#"[{"id":1,"zh":"第三句","en":""},{"id":2,"zh":"第四句","en":""}]"#
                }
                _ => panic!("异常请求：index={index}, rows={n}"),
            };
            (200, vec![], chat_response(items, 10))
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 4,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(4, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();

        assert_eq!(outcome.requests, 3, "1 次整批 + 2 次半批复核");
        assert_eq!(outcome.splits, 1, "疑似串行应触发一次单层二分复核");
        assert_eq!(outcome.parse_failures, 0, "疑似串行不得污染解析失败统计");
        assert_eq!(outcome.retries, 0);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.segments.len(), 4);
        let texts: Vec<&str> = outcome.segments.iter().map(|s| s.zh.as_str()).collect();
        assert_eq!(texts, ["第一句", "第二句", "第三句", "第四句"]);
        let spans: Vec<(u64, u64)> = outcome
            .segments
            .iter()
            .map(|s| (s.start_ms, s.end_ms))
            .collect();
        assert_eq!(spans, [(0, 900), (1000, 1900), (2000, 2900), (3000, 3900)]);
        // usage：父批 1 次 + 两子批各 1 次，真实累加。
        assert_eq!(outcome.usage.total_tokens, 3 * 17);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recheck_sub_batch_with_same_feature_never_recurses() {
        // 父批命中强串行特征，但右半子批仍满足“前格含 \n 且尾格空”；
        // 子批 allow_shift_recheck=false，不得继续递归复核。
        let server = start_mock(|index, body| {
            let n = batch_rows_in_body(body);
            let items = match (index, n) {
                (1, 4) => {
                    r#"[{"id":1,"zh":"正常一","en":""},{"id":2,"zh":"正常二","en":""},{"id":3,"zh":"真实双行\n第二行","en":""},{"id":4,"zh":"","en":""}]"#
                }
                (2, 2) => r#"[{"id":1,"zh":"正常一","en":""},{"id":2,"zh":"正常二","en":""}]"#,
                (3, 2) => {
                    r#"[{"id":1,"zh":"真实双行\n第二行","en":""},{"id":2,"zh":"","en":""}]"#
                }
                _ => panic!("异常请求（疑似递归复核）：index={index}, rows={n}"),
            };
            (200, vec![], chat_response(items, 10))
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 4,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(4, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();

        assert_eq!(outcome.requests, 3, "仅父批触发 1 层复核，不得继续拆分");
        assert_eq!(outcome.splits, 1);
        assert_eq!(outcome.parse_failures, 0);
        assert_eq!(outcome.retries, 0);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.segments.len(), 4);
        let texts: Vec<&str> = outcome.segments.iter().map(|s| s.zh.as_str()).collect();
        assert_eq!(texts, ["正常一", "正常二", "真实双行\n第二行", ""]);
        assert_eq!(server.hits.load(Ordering::SeqCst), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recheck_sub_batch_failure_falls_back_to_parent_without_error() {
        // 复核子批遇不可恢复 HTTP 错误：不得向上报错或丢弃父批，无损回退父批结果。
        let parent_items = r#"[{"id":1,"zh":"第一句\n第二句","en":""},{"id":2,"zh":"第三句","en":""},{"id":3,"zh":"第四句","en":""},{"id":4,"zh":"","en":""}]"#;
        let server = start_mock(move |_index, body| {
            if batch_rows_in_body(body) == 4 {
                (200, vec![], chat_response(parent_items, 10))
            } else {
                (400, vec![], r#"{"error":{"message":"bad request"}}"#.into())
            }
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 4,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(4, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();

        assert_eq!(outcome.requests, 3, "父批 1 次 + 两个复核子批各 1 次");
        assert_eq!(outcome.splits, 1);
        assert_eq!(outcome.parse_failures, 0);
        assert_eq!(outcome.retries, 0);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.segments.len(), 4);
        let texts: Vec<&str> = outcome.segments.iter().map(|s| s.zh.as_str()).collect();
        assert_eq!(texts, ["第一句\n第二句", "第三句", "第四句", ""]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recheck_new_failed_row_rolls_back_and_falls_back_to_parent() {
        // 复核左子批结构解析失败拆到单帧产生 FailedRow（子批仍返回 Ok），右子批正常；
        // 复核期间新增失败行必须回滚，并无损回退父批，同时保留真实 usage/解析/拆分统计。
        let server = start_mock(|index, body| {
            let n = batch_rows_in_body(body);
            match (index, n) {
                (1, 4) => (
                    200,
                    vec![],
                    chat_response(
                        r#"[{"id":1,"zh":"第一句\n第二句","en":""},{"id":2,"zh":"第三句","en":""},{"id":3,"zh":"第四句","en":""},{"id":4,"zh":"","en":""}]"#,
                        10,
                    ),
                ),
                (2, 2) => (200, vec![], chat_response("not-json", 20)),
                (3, 1) => (200, vec![], chat_response("not-json", 30)),
                (4, 1) => (
                    200,
                    vec![],
                    chat_response(r#"[{"id":1,"zh":"第二句","en":""}]"#, 40),
                ),
                (5, 2) => (
                    200,
                    vec![],
                    chat_response(
                        r#"[{"id":1,"zh":"第三句","en":""},{"id":2,"zh":"第四句","en":""}]"#,
                        50,
                    ),
                ),
                _ => panic!("异常请求：index={index}, rows={n}"),
            }
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 4,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(4, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();

        assert_eq!(outcome.requests, 5, "父批 + 左复核/拆单帧 3 次 + 右复核");
        assert_eq!(outcome.splits, 2, "疑似复核 1 次 + 左子批结构拆批 1 次");
        assert_eq!(
            outcome.parse_failures, 2,
            "左子批 2 格解析失败 + 单帧解析失败各计 1 次"
        );
        assert_eq!(outcome.retries, 0);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.segments.len(), 4);
        let texts: Vec<&str> = outcome.segments.iter().map(|s| s.zh.as_str()).collect();
        assert_eq!(texts, ["第一句\n第二句", "第三句", "第四句", ""]);
        let gids: Vec<u32> = outcome.segments.iter().map(|s| s.global_id).collect();
        assert_eq!(gids, [10, 11, 12, 13]);
        let spans: Vec<(u64, u64)> = outcome
            .segments
            .iter()
            .map(|s| (s.start_ms, s.end_ms))
            .collect();
        assert_eq!(spans, [(0, 900), (1000, 1900), (2000, 2900), (3000, 3900)]);
        assert_eq!(
            outcome.usage.total_tokens, 185,
            "已消耗的真实 usage 必须保留"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recheck_failed_row_plus_http_error_rolls_back_and_keeps_usage() {
        // 复核左子批产生 FailedRow 且返回 Ok，右子批 HTTP 500 重试耗尽：
        // 回滚失败行、无损回退父批，并保留左子批真实 usage 与右子批重试计数。
        let server = start_mock(|index, body| {
            let n = batch_rows_in_body(body);
            match (index, n) {
                (1, 4) => (
                    200,
                    vec![],
                    chat_response(
                        r#"[{"id":1,"zh":"第一句\n第二句","en":""},{"id":2,"zh":"第三句","en":""},{"id":3,"zh":"第四句","en":""},{"id":4,"zh":"","en":""}]"#,
                        10,
                    ),
                ),
                (2, 2) => (200, vec![], chat_response("not-json", 20)),
                (3, 1) => (200, vec![], chat_response("not-json", 30)),
                (4, 1) => (200, vec![], chat_response("not-json", 40)),
                (5..=8, 2) => (
                    500,
                    vec![],
                    r#"{"error":{"message":"server error"}}"#.into(),
                ),
                _ => panic!("异常请求：index={index}, rows={n}"),
            }
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 4,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(4, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();

        assert_eq!(
            outcome.requests, 8,
            "父批 + 左复核/拆单帧 3 次 + 右复核重试 4 次"
        );
        assert_eq!(outcome.splits, 2);
        assert_eq!(outcome.parse_failures, 3);
        assert_eq!(outcome.retries, 3, "右子批 500 重试次数必须保留");
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.segments.len(), 4);
        let texts: Vec<&str> = outcome.segments.iter().map(|s| s.zh.as_str()).collect();
        assert_eq!(texts, ["第一句\n第二句", "第三句", "第四句", ""]);
        let spans: Vec<(u64, u64)> = outcome
            .segments
            .iter()
            .map(|s| (s.start_ms, s.end_ms))
            .collect();
        assert_eq!(spans, [(0, 900), (1000, 1900), (2000, 2900), (3000, 3900)]);
        assert_eq!(
            outcome.usage.total_tokens, 128,
            "左子批已成功响应的 usage 必须保留"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn structural_split_sub_batches_never_trigger_shift_recheck() {
        // 原始 4 格批次结构解析失败拆成 2 + 2 后，即使 2 格子批满足
        // “前格含 \n 且尾格空”，子批 allow_shift_recheck 固定为 false，不得再复核。
        let server = start_mock(|index, body| {
            let n = batch_rows_in_body(body);
            match (index, n) {
                (1, 4) => (200, vec![], chat_response("not-json", 10)),
                (2, 2) => (
                    200,
                    vec![],
                    chat_response(
                        r#"[{"id":1,"zh":"双行\n第二行","en":""},{"id":2,"zh":"","en":""}]"#,
                        20,
                    ),
                ),
                (3, 2) => (
                    200,
                    vec![],
                    chat_response(
                        r#"[{"id":1,"zh":"第三句","en":""},{"id":2,"zh":"第四句","en":""}]"#,
                        30,
                    ),
                ),
                _ => panic!("异常请求（子批不得再复核）：index={index}, rows={n}"),
            }
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                batch_size: 4,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(4, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();

        assert_eq!(outcome.requests, 3, "父批结构失败 1 次 + 2 格子批各 1 次");
        assert_eq!(outcome.splits, 1, "仅结构拆批 1 次，子批不得疑似复核再拆");
        assert_eq!(outcome.parse_failures, 1);
        assert_eq!(outcome.retries, 0);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.segments.len(), 4);
        let texts: Vec<&str> = outcome.segments.iter().map(|s| s.zh.as_str()).collect();
        assert_eq!(texts, ["双行\n第二行", "", "第三句", "第四句"]);
        assert_eq!(outcome.usage.total_tokens, 81);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_http_client_accepts_supported_proxy_schemes_and_direct() {
        for proxy in [None, Some(""), Some("   ")] {
            assert!(
                build_http_client(15, proxy).is_ok(),
                "直连应可构建：{proxy:?}"
            );
        }
        for proxy in [
            "http://127.0.0.1:7890",
            "https://127.0.0.1:7890",
            "socks5://127.0.0.1:7891",
            "socks5h://127.0.0.1:7891",
            "HTTP://127.0.0.1:7890",
            "SOCKS5H://127.0.0.1:7891",
            "  socks5://127.0.0.1:7891  ",
        ] {
            assert!(
                build_http_client(15, Some(proxy)).is_ok(),
                "受支持代理应可构建：{proxy}"
            );
        }
    }

    #[test]
    fn build_http_client_rejects_unsupported_proxy_schemes() {
        for proxy in [
            "ftp://127.0.0.1:21",
            "127.0.0.1:7890",
            "socks4://127.0.0.1:1080",
        ] {
            let err = build_http_client(15, Some(proxy)).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("代理") && msg.contains("协议"),
                "非法代理应返回明确中文错误（{proxy}）：{msg}"
            );
        }
    }

    #[test]
    fn redact_proxy_url_strips_credentials() {
        assert_eq!(redact_proxy_url(""), "");
        assert_eq!(redact_proxy_url("   "), "");
        assert_eq!(redact_proxy_url("127.0.0.1:7890"), "<invalid-proxy-url>");
        assert_eq!(redact_proxy_url("://bad"), "<invalid-proxy-url>");
        assert_eq!(
            redact_proxy_url("http://alice:supersecret@127.0.0.1:7890"),
            "http://***@127.0.0.1:7890"
        );
        assert_eq!(
            redact_proxy_url("  socks5://alice:supersecret@127.0.0.1:1080  "),
            "socks5://***@127.0.0.1:1080"
        );
        assert_eq!(
            redact_proxy_url("http://127.0.0.1:7890"),
            "http://127.0.0.1:7890"
        );
        for raw in [
            "http://alice:supersecret@127.0.0.1:7890",
            "socks4://alice:supersecret@127.0.0.1:1080",
            "http://alice:supersecret@127.0.0.1:badport",
        ] {
            let redacted = redact_proxy_url(raw);
            assert!(!redacted.contains("alice"), "{redacted}");
            assert!(!redacted.contains("supersecret"), "{redacted}");
        }
    }

    #[test]
    fn proxy_errors_never_leak_credentials() {
        for proxy in [
            "socks4://alice:supersecret@127.0.0.1:1080",
            "ftp://alice:supersecret@127.0.0.1:21",
            "http://alice:supersecret@127.0.0.1:badport",
            "alice:supersecret@127.0.0.1:7890",
        ] {
            let err = build_http_client(15, Some(proxy))
                .expect_err(&format!("应拒绝非法代理：{proxy}"))
                .to_string();
            assert!(!err.contains("alice"), "错误不得泄漏用户名：{err}");
            assert!(!err.contains("supersecret"), "错误不得泄漏密码：{err}");
        }
    }

    fn sample_jpeg() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(32, 32, image::Rgb([12, 34, 56]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Jpeg)
            .unwrap();
        buf.into_inner()
    }

    #[tokio::test]
    async fn unrelated_400_does_not_disable_json_object() {
        let server = start_mock(|_, _| {
            (
                400,
                vec![],
                r#"{"error":{"code":"content_filter","message":"invalid model or content policy"}}"#
                    .into(),
            )
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(1, &dir);
        let err = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap_err();
        assert!(matches!(err, OcrError::Api(_)), "实际：{err}");
        assert_eq!(
            server.hits.load(Ordering::SeqCst),
            1,
            "无关 400 不得降级重试"
        );
        assert!(
            client.json_object.load(Ordering::SeqCst),
            "无关 400 不得关闭 json_object"
        );

        let jpeg = sample_jpeg();
        let smoke_err = client.smoke(&jpeg, 1, OcrMode::Zh).await;
        assert!(matches!(smoke_err, Err(OcrError::Api(_))));
        assert_eq!(
            server.hits.load(Ordering::SeqCst),
            2,
            "smoke 也不得降级重试"
        );
        assert!(
            client.json_object.load(Ordering::SeqCst),
            "smoke 收到无关 400 也不得关闭 json_object"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn http_200_with_error_payload_fails_without_splitting() {
        let server = start_mock(|_, _| {
            (
                200,
                vec![],
                r#"{"error":{"code":"insufficient_quota","message":"quota exhausted"}}"#.into(),
            )
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(4, &dir);
        let err = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap_err();
        assert!(matches!(err, OcrError::Api(_)), "实际：{err}");
        assert_eq!(
            server.hits.load(Ordering::SeqCst),
            1,
            "200 错误体不得触发二分拆批"
        );

        let jpeg = sample_jpeg();
        let smoke_err = client.smoke(&jpeg, 1, OcrMode::Zh).await.unwrap_err();
        assert!(matches!(smoke_err, OcrError::Api(_)));
        assert_eq!(server.hits.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn array_content_parts_are_concatenated_in_order() {
        let server = start_mock(|_, _| {
            let body = serde_json::json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": [
                            {"type": "thinking", "thinking": "ignored"},
                            {"type": "text", "text": r#"{"items":[{"id":1,"#},
                            {"type": "text", "text": r#""zh":"数组文本","en":"array"}]}"#}
                        ]
                    }
                }],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
            })
            .to_string();
            (200, vec![], body)
        })
        .await;
        let dir = temp_dir();
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = rows(1, &dir);
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.segments.len(), 1);
        assert_eq!(outcome.segments[0].zh, "数组文本");
        assert_eq!(outcome.segments[0].en, "array");

        let jpeg = sample_jpeg();
        let smoke = client.smoke(&jpeg, 1, OcrMode::Bilingual).await.unwrap();
        assert_eq!(smoke.parsed.unwrap().items[0].zh, "数组文本");
        assert_eq!(server.hits.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
