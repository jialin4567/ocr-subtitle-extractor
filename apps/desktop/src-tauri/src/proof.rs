//! 字幕校对工作台后端：文件读写的 Tauri Command、词典目录、AI 审阅编排。
//!
//! 纯逻辑分别位于 [`crate::proof_subtitle`]、[`crate::proof_dict`]、
//! [`crate::proof_review`]，本模块只负责 IO、状态与事件。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ocr_core::config::ApiConfig;
use ocr_core::vlm::{
    build_http_client, build_text_chat_request, thinking_related_rejection, RpmLimiter,
};
use serde_json::Value;
use tauri::{AppHandle, Emitter, State};

use crate::dto::{
    redact_secret, DictionaryInfoDto, DictionaryListDto, DownloadDictionaryResult, IpcError,
    IpcResult, LoadSubtitleResult, ReviewProgressPayload, SaveSubtitleRequest, SaveSubtitleResult,
    Settings, SpellcheckRequest, SpellcheckResult, StartAiReviewRequest, StartAiReviewResult,
    SubtitleCueDto,
};
use crate::proof_dict::{
    append_ignored_word, builtin_dictionary, declared_word_count, download_url, load_ignored_words,
    resolve_dictionary_dir, spellcheck_text, DictionaryData, BUILTIN_DICTIONARIES,
    MAX_DICTIONARY_BYTES,
};
use crate::proof_review::{
    batch_range, build_user_prompt, parse_review_response, plan_batch_indices, total_batches,
    REVIEW_SYSTEM_PROMPT,
};
use crate::proof_subtitle::{parse_subtitle, render};
use crate::state::AppState;

/// AI 审阅批次进度事件名。
pub const EVENT_REVIEW_PROGRESS: &str = "proof://review_progress";

const MIN_BATCH_SIZE: usize = 5;
const MAX_BATCH_SIZE: usize = 200;
const MAX_REVIEW_CONCURRENCY: usize = 32;

// ---------------------------------------------------------------------------
// 文件辅助
// ---------------------------------------------------------------------------

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 同目录临时文件 → fsync → rename，失败时清理临时文件。
fn write_atomic(path: &Path, bytes: &[u8]) -> IpcResult<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|err| {
        IpcError::new("io", format!("创建目录失败（{}）：{err}", parent.display()))
    })?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "subtitle".into());
    let tmp = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));

    let write_result = (|| -> IpcResult<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|err| IpcError::new("io", format!("创建临时文件失败：{err}")))?;
        file.write_all(bytes)
            .map_err(|err| IpcError::new("io", format!("写入文件失败：{err}")))?;
        file.sync_all()
            .map_err(|err| IpcError::new("io", format!("同步文件失败：{err}")))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    std::fs::rename(&tmp, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        IpcError::new("io", format!("替换文件失败（{}）：{err}", path.display()))
    })?;
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn dictionary_dir(state: &AppState) -> PathBuf {
    let default_data_dir = state
        .default_tasks_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state.default_tasks_root.clone());
    resolve_dictionary_dir(&state.exe_dir, &default_data_dir, cfg!(not(test)))
}

/// 语言代码只允许 ASCII 字母/数字/下划线/连字符，阻止路径穿越。
fn validate_lang_code(code: &str) -> IpcResult<String> {
    let code = code.trim();
    if code.is_empty() {
        return Err(IpcError::new("config", "缺少语言代码").with_hint("例如 en_US"));
    }
    if !code
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(IpcError::new("config", format!("非法语言代码：{code}")));
    }
    Ok(code.to_string())
}

// ---------------------------------------------------------------------------
// 字幕读写
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn load_subtitle_file(path: String) -> IpcResult<LoadSubtitleResult> {
    let target = PathBuf::from(path);
    tauri::async_runtime::spawn_blocking(move || {
        let bytes = std::fs::read(&target).map_err(|err| {
            IpcError::new("io", format!("读取字幕失败（{}）：{err}", target.display()))
        })?;
        let text = String::from_utf8(bytes).map_err(|_| {
            IpcError::new(
                "parse",
                format!("字幕文件不是合法 UTF-8：{}", target.display()),
            )
            .with_hint("请先转换为 UTF-8 编码（可带 BOM）")
        })?;
        let cues = parse_subtitle(&text, Some(&target));
        Ok(LoadSubtitleResult {
            path: target.display().to_string(),
            cues,
        })
    })
    .await
    .map_err(|err| IpcError::new("io", format!("读取字幕任务异常：{err}")))?
}

#[tauri::command]
pub async fn save_subtitle_file(req: SaveSubtitleRequest) -> IpcResult<SaveSubtitleResult> {
    let target = PathBuf::from(&req.path);
    let cue_count = req.cues.len();
    let rendered = render(&req.cues, req.format);
    tauri::async_runtime::spawn_blocking(move || {
        let mut bytes = Vec::with_capacity(rendered.len() + 3);
        if req.bom {
            bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        }
        bytes.extend_from_slice(rendered.as_bytes());
        write_atomic(&target, &bytes)?;
        Ok(SaveSubtitleResult {
            path: target.display().to_string(),
            cue_count,
        })
    })
    .await
    .map_err(|err| IpcError::new("io", format!("保存字幕任务异常：{err}")))?
}

// ---------------------------------------------------------------------------
// 词典管理 / 拼写检查
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn list_dictionaries(state: State<'_, Arc<AppState>>) -> IpcResult<DictionaryListDto> {
    let dir = dictionary_dir(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let mut dictionaries = Vec::with_capacity(BUILTIN_DICTIONARIES.len());
        for spec in BUILTIN_DICTIONARIES {
            let path = dir.join(format!("{}.dic", spec.code));
            let meta = std::fs::metadata(&path).ok().filter(|meta| meta.is_file());
            let word_count = meta.as_ref().and_then(|_| {
                std::fs::read(&path)
                    .ok()
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .and_then(|text| declared_word_count(&text))
            });
            dictionaries.push(DictionaryInfoDto {
                code: spec.code.to_string(),
                name: spec.name.to_string(),
                installed: meta.is_some(),
                word_count,
                file_size_bytes: meta.map(|meta| meta.len()),
            });
        }
        Ok(DictionaryListDto {
            install_dir: dir.display().to_string(),
            dictionaries,
        })
    })
    .await
    .map_err(|err| IpcError::new("io", format!("读取词典列表任务异常：{err}")))?
}

fn format_size_limit(max_bytes: usize) -> String {
    if max_bytes >= 1024 * 1024 && max_bytes % (1024 * 1024) == 0 {
        format!("{} MiB", max_bytes / (1024 * 1024))
    } else {
        format!("{max_bytes} 字节")
    }
}

async fn fetch_dictionary_bytes(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> IpcResult<Vec<u8>> {
    let mut response = client.get(url).send().await.map_err(|err| {
        IpcError::new("api", format!("下载词典失败：{err}")).with_hint("检查网络或代理设置后重试")
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(
            IpcError::new("api", format!("下载词典失败：HTTP {}", status.as_u16()))
                .with_hint("稍后重试，或手动把 .dic 文件放入词典目录"),
        );
    }
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(IpcError::new(
                "api",
                format!(
                    "词典文件过大（{len} 字节），超过 {} 安全上限",
                    format_size_limit(max_bytes)
                ),
            ));
        }
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| IpcError::new("api", format!("读取词典响应失败：{err}")))?
    {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(IpcError::new(
                "api",
                format!(
                    "词典响应超过 {} 安全上限，已中止下载",
                    format_size_limit(max_bytes)
                ),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[tauri::command]
pub async fn download_dictionary(
    state: State<'_, Arc<AppState>>,
    code: String,
) -> IpcResult<DownloadDictionaryResult> {
    let spec = builtin_dictionary(&code).ok_or_else(|| {
        IpcError::new("config", format!("未知的词典代码：{code}")).with_hint(format!(
            "可选：{}",
            BUILTIN_DICTIONARIES
                .iter()
                .map(|spec| spec.code)
                .collect::<Vec<_>>()
                .join(" / ")
        ))
    })?;
    let dir = dictionary_dir(&state);
    let url = download_url(spec);
    let proxy_url = state.settings_snapshot().effective_api().proxy_url_opt();
    let client = build_http_client(120, proxy_url.as_deref()).map_err(IpcError::from)?;
    let bytes = fetch_dictionary_bytes(&client, &url, MAX_DICTIONARY_BYTES).await?;
    let dictionary =
        DictionaryData::from_dic_bytes(&bytes).map_err(|msg| IpcError::new("parse", msg))?;
    let word_count = dictionary.word_count();
    let file_size_bytes = bytes.len() as u64;
    let path = dir.join(format!("{}.dic", spec.code));
    let save_path = path.clone();
    tauri::async_runtime::spawn_blocking(move || write_atomic(&save_path, &bytes))
        .await
        .map_err(|err| IpcError::new("io", format!("保存词典任务异常：{err}")))??;
    Ok(DownloadDictionaryResult {
        code: spec.code.to_string(),
        path: path.display().to_string(),
        word_count,
        file_size_bytes,
    })
}

#[tauri::command]
pub async fn spellcheck_cues(
    state: State<'_, Arc<AppState>>,
    req: SpellcheckRequest,
) -> IpcResult<SpellcheckResult> {
    let lang_code = validate_lang_code(&req.lang_code)?;
    let dir = dictionary_dir(&state);
    let cues = req.cues;
    tauri::async_runtime::spawn_blocking(move || {
        let dictionary_path = dir.join(format!("{lang_code}.dic"));
        let raw = std::fs::read(&dictionary_path).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                IpcError::new("dictionary_missing", format!("词典 {lang_code} 尚未安装"))
                    .with_hint("先在校对工作台下载该语言词典")
            } else {
                IpcError::new(
                    "io",
                    format!("读取词典失败（{}）：{err}", dictionary_path.display()),
                )
            }
        })?;
        let text = String::from_utf8_lossy(&raw);
        let dictionary = DictionaryData::from_dic_text(&text);
        if dictionary.word_count() == 0 {
            return Err(IpcError::new(
                "parse",
                format!("词典 {lang_code} 内容为空或格式无效"),
            ));
        }
        let ignored = load_ignored_words(&dir.join("ignored_words.txt"));
        let mut issues = Vec::new();
        for (position, cue) in cues.iter().enumerate() {
            let cue_index = if cue.index > 0 {
                cue.index
            } else {
                position + 1
            };
            issues.extend(spellcheck_text(cue_index, &cue.text, &dictionary, &ignored));
        }
        Ok(SpellcheckResult { issues })
    })
    .await
    .map_err(|err| IpcError::new("io", format!("拼写检查任务异常：{err}")))?
}

#[tauri::command]
pub async fn add_ignored_word(state: State<'_, Arc<AppState>>, word: String) -> IpcResult<()> {
    let dir = dictionary_dir(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let path = dir.join("ignored_words.txt");
        append_ignored_word(&path, &word)
            .map(|_| ())
            .map_err(|err| IpcError::new("io", format!("写入忽略词失败：{err}")))
    })
    .await
    .map_err(|err| IpcError::new("io", format!("写入忽略词任务异常：{err}")))?
}

// ---------------------------------------------------------------------------
// AI 审阅
// ---------------------------------------------------------------------------

/// 审阅任务取消表：所有批次共享同一个原子取消标记。
#[derive(Default)]
pub struct ReviewRegistry {
    jobs: Mutex<HashMap<String, Arc<AtomicBool>>>,
    seq: AtomicU64,
}

impl ReviewRegistry {
    fn register(&self) -> (String, Arc<AtomicBool>) {
        let id = format!(
            "review-{}-{}",
            now_ms(),
            self.seq.fetch_add(1, Ordering::Relaxed) + 1
        );
        let flag = Arc::new(AtomicBool::new(false));
        self.jobs
            .lock()
            .unwrap()
            .insert(id.clone(), Arc::clone(&flag));
        (id, flag)
    }

    fn cancel(&self, review_id: &str) -> bool {
        match self.jobs.lock().unwrap().get(review_id) {
            Some(flag) => {
                flag.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    fn finish(&self, review_id: &str) {
        self.jobs.lock().unwrap().remove(review_id);
    }
}

/// 供应商解析顺序：显式 `profile_id` → 审阅档 → OCR 档 → 旧 `api`。
pub fn resolve_review_api(settings: &Settings, explicit: Option<&str>) -> crate::dto::ApiSettings {
    let find = |id: Option<&str>| {
        id.map(str::trim)
            .filter(|id| !id.is_empty())
            .and_then(|id| settings.profiles.iter().find(|profile| profile.id == id))
    };
    find(explicit)
        .or_else(|| find(settings.active_review_profile_id.as_deref()))
        .or_else(|| settings.active_ocr_profile())
        .map(|profile| profile.api.clone())
        .unwrap_or_else(|| settings.api.clone())
}

fn apply_model_override(api: &mut crate::dto::ApiSettings, model: Option<&str>) {
    if let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) {
        api.model = model.to_string();
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ReviewUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
}

impl ReviewUsage {
    fn add(&mut self, other: ReviewUsage) {
        self.prompt_tokens += other.prompt_tokens;
        self.completion_tokens += other.completion_tokens;
        self.total_tokens += other.total_tokens;
    }
}

#[derive(Debug)]
struct BatchOutcome {
    batch_index: usize,
    result: Result<(String, ReviewUsage), ReviewFailure>,
}

fn clamp_review_concurrency(value: usize) -> usize {
    value.clamp(1, MAX_REVIEW_CONCURRENCY)
}

fn clamp_review_batch_size(value: usize) -> usize {
    value.clamp(MIN_BATCH_SIZE, MAX_BATCH_SIZE)
}

#[derive(Debug)]
enum ReviewFailure {
    Cancelled,
    Failed(String),
}

async fn wait_cancelled(flag: Arc<AtomicBool>) {
    while !flag.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn send_and_read(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    body: &Value,
    cancel: &Arc<AtomicBool>,
) -> Result<(u16, String), ReviewFailure> {
    let future = async {
        let mut req = client.post(url);
        let key = api_key.trim();
        if !key.is_empty() {
            req = req.bearer_auth(key);
        }
        let response = req
            .json(body)
            .send()
            .await
            .map_err(|err| ReviewFailure::Failed(format!("请求失败：{err}")))?;
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|err| ReviewFailure::Failed(format!("读取响应失败：{err}")))?;
        Ok((status, text))
    };
    tokio::select! {
        result = future => result,
        _ = wait_cancelled(Arc::clone(cancel)) => Err(ReviewFailure::Cancelled),
    }
}

async fn request_text(
    client: &reqwest::Client,
    api: &ApiConfig,
    system: &str,
    user: &str,
    suppress_auto_thinking: bool,
    cancel: &Arc<AtomicBool>,
) -> Result<(u16, String), ReviewFailure> {
    let url = api.chat_completions_url();
    let mut suppress_thinking = suppress_auto_thinking;
    let mut cfg = api.clone();

    for _ in 0..2 {
        let body = build_text_chat_request(&cfg, system, user, suppress_thinking);
        let (status, text) = send_and_read(client, &url, &cfg.api_key, &body, cancel).await?;
        if (200..300).contains(&status) {
            return Ok((status, text));
        }
        if !suppress_thinking && thinking_related_rejection(&text) {
            // 服务端拒绝思考相关字段时，移除自动注入字段重试。
            suppress_thinking = true;
            continue;
        }
        if matches!(status, 400 | 422) && cfg.json_object {
            // 部分中转不支持 response_format: json_object，自动降级重试。
            cfg.json_object = false;
            continue;
        }
        return Ok((status, text));
    }

    let body = build_text_chat_request(&cfg, system, user, suppress_thinking);
    send_and_read(client, &url, &cfg.api_key, &body, cancel).await
}

fn extract_content(raw: &str) -> Option<String> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let content = value.pointer("/choices/0/message/content")?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let parts = content.as_array()?;
    let joined: String = parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("");
    (!joined.is_empty()).then_some(joined)
}

fn parse_usage(raw: &str) -> ReviewUsage {
    let value: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let prompt_tokens = value
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = value
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = value
        .pointer("/usage/total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(prompt_tokens + completion_tokens);
    ReviewUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
    }
}

async fn call_review_batch(
    client: &reqwest::Client,
    api: &ApiConfig,
    cues: &[SubtitleCueDto],
    language: Option<&str>,
    cancel: &Arc<AtomicBool>,
) -> Result<(String, ReviewUsage), ReviewFailure> {
    let user = build_user_prompt(cues, language);
    let (status, text) =
        request_text(client, api, REVIEW_SYSTEM_PROMPT, &user, false, cancel).await?;
    if !(200..300).contains(&status) {
        return Err(ReviewFailure::Failed(format!(
            "HTTP {status}：{}",
            truncate_chars(&text, 500)
        )));
    }
    let usage = parse_usage(&text);
    let content = extract_content(&text)
        .ok_or_else(|| ReviewFailure::Failed("响应缺少 choices[0].message.content".into()))?;
    Ok((content, usage))
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

fn emit_progress(app: &AppHandle, payload: &ReviewProgressPayload) {
    let _ = app.emit(EVENT_REVIEW_PROGRESS, payload);
}

#[allow(clippy::too_many_arguments)]
async fn run_review(
    app: AppHandle,
    api: ApiConfig,
    cues: Vec<SubtitleCueDto>,
    batch_size: usize,
    total: usize,
    selected: Vec<usize>,
    language: Option<String>,
    review_id: String,
    cancel: Arc<AtomicBool>,
    concurrency: usize,
) {
    run_review_core(
        api,
        cues,
        batch_size,
        total,
        selected,
        language,
        review_id,
        cancel,
        concurrency,
        |payload| emit_progress(&app, payload),
    )
    .await;
}

/// 并发执行选中的审阅批次：信号量限制在途请求数，JoinSet 汇总结果。
/// 每批完成/失败立即累加 Token 并发出进度事件，`done: true` 只在全部结束后发一次。
#[allow(clippy::too_many_arguments)]
async fn run_review_core<F>(
    api: ApiConfig,
    cues: Vec<SubtitleCueDto>,
    batch_size: usize,
    total: usize,
    selected: Vec<usize>,
    language: Option<String>,
    review_id: String,
    cancel: Arc<AtomicBool>,
    concurrency: usize,
    emit: F,
) where
    F: Fn(&ReviewProgressPayload),
{
    let client = match build_http_client(api.timeout_secs, api.proxy_url.as_deref()) {
        Ok(client) => client,
        Err(err) => {
            if let Some(batch_index) = selected.first().copied() {
                emit(&ReviewProgressPayload {
                    review_id,
                    batch_index,
                    total_batches: total,
                    suggestions: Vec::new(),
                    tokens: 0,
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    error: Some(format!("创建 HTTP 客户端失败：{err}")),
                    done: true,
                    cancelled: false,
                });
            }
            return;
        }
    };

    let api = Arc::new(api);
    let cues = Arc::new(cues);
    let language = Arc::new(language);
    let limiter = RpmLimiter::new(api.rpm);
    let semaphore = Arc::new(tokio::sync::Semaphore::new(clamp_review_concurrency(
        concurrency,
    )));
    let mut tasks = tokio::task::JoinSet::new();
    let mut last_index = selected.first().copied().unwrap_or(0);

    for batch_index in selected.iter().copied() {
        let client = client.clone();
        let api = Arc::clone(&api);
        let cues = Arc::clone(&cues);
        let language = Arc::clone(&language);
        let cancel = Arc::clone(&cancel);
        let limiter = limiter.clone();
        let semaphore = Arc::clone(&semaphore);
        tasks.spawn(async move {
            let result = async {
                let _permit = semaphore
                    .acquire_owned()
                    .await
                    .map_err(|_| ReviewFailure::Cancelled)?;
                if cancel.load(Ordering::SeqCst) {
                    return Err(ReviewFailure::Cancelled);
                }
                limiter
                    .acquire_or_cancel(|| cancel.load(Ordering::SeqCst))
                    .await
                    .map_err(|_| ReviewFailure::Cancelled)?;
                let range = batch_range(batch_index, batch_size, cues.len());
                let batch = cues[range].to_vec();
                call_review_batch(&client, &api, &batch, language.as_deref(), &cancel).await
            }
            .await;
            BatchOutcome {
                batch_index,
                result,
            }
        });
    }

    let mut usage = ReviewUsage::default();
    let mut cancelled = false;

    while let Some(joined) = tasks.join_next().await {
        let outcome = match joined {
            Ok(outcome) => outcome,
            Err(err) => {
                // 任务 panic 时仅上报错误；最终仍由末尾统一发出唯一的 done 事件。
                emit(&ReviewProgressPayload {
                    review_id: review_id.clone(),
                    batch_index: last_index,
                    total_batches: total,
                    suggestions: Vec::new(),
                    tokens: usage.total_tokens,
                    prompt_tokens: usage.prompt_tokens,
                    completion_tokens: usage.completion_tokens,
                    error: Some(format!("审阅任务异常退出：{err}")),
                    done: false,
                    cancelled: false,
                });
                continue;
            }
        };
        last_index = outcome.batch_index;
        match outcome.result {
            Ok((raw, batch_usage)) => {
                usage.add(batch_usage);
                let range = batch_range(outcome.batch_index, batch_size, cues.len());
                let batch = cues[range].to_vec();
                let (suggestions, error) =
                    match parse_review_response(&raw, &batch, &review_id, outcome.batch_index) {
                        Ok(suggestions) => (suggestions, None),
                        Err(err) => (Vec::new(), Some(err)),
                    };
                emit(&ReviewProgressPayload {
                    review_id: review_id.clone(),
                    batch_index: outcome.batch_index,
                    total_batches: total,
                    suggestions,
                    tokens: usage.total_tokens,
                    prompt_tokens: usage.prompt_tokens,
                    completion_tokens: usage.completion_tokens,
                    error,
                    done: false,
                    cancelled: false,
                });
            }
            Err(ReviewFailure::Cancelled) => {
                cancelled = true;
            }
            Err(ReviewFailure::Failed(err)) => {
                emit(&ReviewProgressPayload {
                    review_id: review_id.clone(),
                    batch_index: outcome.batch_index,
                    total_batches: total,
                    suggestions: Vec::new(),
                    tokens: usage.total_tokens,
                    prompt_tokens: usage.prompt_tokens,
                    completion_tokens: usage.completion_tokens,
                    error: Some(redact_secret(&err, &api.api_key)),
                    done: false,
                    cancelled: false,
                });
            }
        }
    }

    // 所有选中批次均已收尾；无论成功、失败还是取消，都只在此处发出终态。
    emit(&ReviewProgressPayload {
        review_id,
        batch_index: last_index,
        total_batches: total,
        suggestions: Vec::new(),
        tokens: usage.total_tokens,
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        error: None,
        done: true,
        cancelled: cancelled || cancel.load(Ordering::SeqCst),
    });
}

fn empty_review_done_payload(review_id: String, total_batches: usize) -> ReviewProgressPayload {
    ReviewProgressPayload {
        review_id,
        batch_index: 0,
        total_batches,
        suggestions: Vec::new(),
        tokens: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
        error: None,
        done: true,
        cancelled: false,
    }
}

#[tauri::command]
pub async fn start_ai_review(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    registry: State<'_, Arc<ReviewRegistry>>,
    req: StartAiReviewRequest,
) -> IpcResult<StartAiReviewResult> {
    let settings = state.settings_snapshot();
    let mut api_settings = resolve_review_api(&settings, req.profile_id.as_deref());
    apply_model_override(&mut api_settings, req.model_override.as_deref());
    api_settings.validate()?;

    let batch_size = clamp_review_batch_size(req.batch_size.unwrap_or(settings.review_batch_size));
    let concurrency =
        clamp_review_concurrency(req.concurrency.unwrap_or(settings.review_concurrency));
    let total = total_batches(req.cues.len(), batch_size);
    let selected = plan_batch_indices(total, req.batch_indices.as_deref())
        .map_err(|err| IpcError::new("config", err))?;
    let language = req
        .language
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    let (review_id, cancel) = registry.register();
    if total == 0 || selected.is_empty() {
        emit_progress(&app, &empty_review_done_payload(review_id.clone(), total));
        registry.finish(&review_id);
        return Ok(StartAiReviewResult {
            review_id,
            total_batches: total,
        });
    }

    let api = api_settings.to_api_config();
    let cues = req.cues;
    let registry = Arc::clone(registry.inner());
    let task_app = app.clone();
    let task_review_id = review_id.clone();
    tauri::async_runtime::spawn(async move {
        run_review(
            task_app,
            api,
            cues,
            batch_size,
            total,
            selected,
            language,
            task_review_id.clone(),
            cancel,
            concurrency,
        )
        .await;
        registry.finish(&task_review_id);
    });

    Ok(StartAiReviewResult {
        review_id,
        total_batches: total,
    })
}

#[tauri::command(rename_all = "snake_case")]
pub async fn cancel_ai_review(
    registry: State<'_, Arc<ReviewRegistry>>,
    review_id: String,
) -> IpcResult<bool> {
    Ok(registry.cancel(&review_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{ApiSettings, ProviderProfileDto};
    use crate::proof_subtitle::{parse_srt, BOM_CHAR};

    fn profile(id: &str, model: &str) -> ProviderProfileDto {
        ProviderProfileDto {
            id: id.into(),
            name: id.into(),
            api: ApiSettings {
                base_url: "https://example.com/v1".into(),
                api_key: "sk-test-123456".into(),
                model: model.into(),
                ..Default::default()
            },
            input_cost_per_million: None,
            output_cost_per_million: None,
            currency: "CNY".into(),
        }
    }

    fn settings_with_profiles() -> Settings {
        let mut settings = Settings::default();
        settings.api.model = "legacy-model".into();
        settings.profiles.push(profile("ocr", "ocr-model"));
        settings.profiles.push(profile("review", "review-model"));
        settings.active_ocr_profile_id = Some("ocr".into());
        settings.active_review_profile_id = Some("review".into());
        settings
    }

    #[test]
    fn review_api_resolution_follows_documented_precedence() {
        let mut settings = settings_with_profiles();
        assert_eq!(
            resolve_review_api(&settings, Some("ocr")).model,
            "ocr-model"
        );
        assert_eq!(resolve_review_api(&settings, None).model, "review-model");

        settings.active_review_profile_id = Some("missing".into());
        assert_eq!(resolve_review_api(&settings, None).model, "ocr-model");

        settings.active_ocr_profile_id = None;
        assert_eq!(resolve_review_api(&settings, None).model, "legacy-model");
    }

    #[test]
    fn model_override_is_trimmed_and_ignored_when_blank() {
        let mut api = ApiSettings {
            model: "base".into(),
            ..Default::default()
        };
        apply_model_override(&mut api, Some("  custom  "));
        assert_eq!(api.model, "custom");
        apply_model_override(&mut api, Some("   "));
        assert_eq!(api.model, "custom");
        apply_model_override(&mut api, None);
        assert_eq!(api.model, "custom");
    }

    #[test]
    fn lang_code_rejects_path_traversal() {
        assert!(validate_lang_code("en_US").is_ok());
        assert!(validate_lang_code("en-GB").is_ok());
        assert!(validate_lang_code("../evil").is_err());
        assert!(validate_lang_code("").is_err());
    }

    #[test]
    fn usage_parser_reads_openai_shape_and_falls_back_to_sum() {
        let usage = parse_usage(r#"{"usage":{"prompt_tokens":10,"completion_tokens":5}}"#);
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 15);
        assert_eq!(parse_usage("not json").total_tokens, 0);
    }

    #[test]
    fn content_extraction_handles_string_and_array_shapes() {
        let raw = r#"{"choices":[{"message":{"content":"{\"suggestions\":[]}"}}]}"#;
        assert_eq!(
            extract_content(raw).as_deref(),
            Some("{\"suggestions\":[]}")
        );
        let raw = r#"{"choices":[{"message":{"content":[{"text":"a"},{"text":"b"}]}}]}"#;
        assert_eq!(extract_content(raw).as_deref(), Some("ab"));
        assert!(extract_content("{}").is_none());
    }

    #[test]
    fn bom_char_is_stripped_by_srt_parser_and_bom_write_roundtrips() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-proof-write-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.srt");
        let cues = vec![SubtitleCueDto {
            index: 1,
            start_ms: 0,
            end_ms: 1000,
            text: "你好".into(),
        }];
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(render(&cues, crate::dto::SubtitleFormat::Srt).as_bytes());
        write_atomic(&path, &bytes).unwrap();
        let loaded = std::fs::read_to_string(&path).unwrap();
        assert!(loaded.starts_with(BOM_CHAR));
        assert_eq!(parse_srt(&loaded).len(), 1);
        assert!(!dir.read_dir().unwrap().any(|entry| entry
            .map(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
            .unwrap_or(false)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn request_text_sends_bearer_auth_and_downgrades_json_or_thinking() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut results = Vec::new();
            for step in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut req_bytes = Vec::new();
                let mut buf = [0u8; 2048];
                loop {
                    let n = socket.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    req_bytes.extend_from_slice(&buf[..n]);
                    if let Some(hdr_end) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&req_bytes[..hdr_end]);
                        let content_len = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if req_bytes.len() >= hdr_end + 4 + content_len {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&req_bytes).to_string();
                let has_auth = req
                    .to_ascii_lowercase()
                    .contains("authorization: bearer sk-secret-123");
                let has_reasoning = req.contains("reasoning_effort");
                results.push((has_auth, has_reasoning));
                let (status, body) = if step == 0 {
                    (
                        "400 Bad Request",
                        r#"{"error":"unknown parameter: reasoning_effort"}"#,
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"choices":[{"message":{"content":"{\"suggestions\":[]}"}}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(resp.as_bytes()).await.unwrap();
            }
            results
        });

        let api = ApiConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-secret-123".into(),
            model: "review-model".into(),
            ..Default::default()
        };
        let client = reqwest::Client::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let (status, text) = request_text(&client, &api, "sys", "usr", false, &cancel)
            .await
            .unwrap();
        assert_eq!(status, 200);
        assert_eq!(
            extract_content(&text).as_deref(),
            Some("{\"suggestions\":[]}")
        );
        let results = server.await.unwrap();
        assert_eq!(results, vec![(true, true), (true, false)]);
    }

    #[tokio::test]
    async fn concurrent_review_aggregates_tokens_and_emits_done_only_once() {
        use std::collections::HashSet;
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        const BATCHES: usize = 6;
        const BATCH_SIZE: usize = 5;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let server = {
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            tokio::spawn(async move {
                for _ in 0..BATCHES {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let active = Arc::clone(&active);
                    let max_active = Arc::clone(&max_active);
                    tokio::spawn(async move {
                        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_active.fetch_max(current, Ordering::SeqCst);
                        let mut req_bytes = Vec::new();
                        let mut buf = [0u8; 2048];
                        loop {
                            let n = socket.read(&mut buf).await.unwrap();
                            if n == 0 {
                                break;
                            }
                            req_bytes.extend_from_slice(&buf[..n]);
                            if let Some(hdr_end) =
                                req_bytes.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                let headers = String::from_utf8_lossy(&req_bytes[..hdr_end]);
                                let content_len = headers
                                    .lines()
                                    .find_map(|line| {
                                        let (k, v) = line.split_once(':')?;
                                        k.trim()
                                            .eq_ignore_ascii_case("content-length")
                                            .then(|| v.trim().parse::<usize>().ok())
                                            .flatten()
                                    })
                                    .unwrap_or(0);
                                if req_bytes.len() >= hdr_end + 4 + content_len {
                                    break;
                                }
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        let body = r#"{"choices":[{"message":{"content":"{\"suggestions\":[]}"}}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        socket.write_all(resp.as_bytes()).await.unwrap();
                        active.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            })
        };

        let cues: Vec<SubtitleCueDto> = (0..BATCHES * BATCH_SIZE)
            .map(|i| SubtitleCueDto {
                index: i + 1,
                start_ms: i as u64 * 1_000,
                end_ms: (i as u64 + 1) * 1_000,
                text: format!("line {i}"),
            })
            .collect();
        let api = ApiConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-review-123456".into(),
            model: "review-model".into(),
            timeout_secs: 5,
            ..Default::default()
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let cancel = Arc::new(AtomicBool::new(false));
        let selected: Vec<usize> = (0..BATCHES).collect();

        run_review_core(
            api,
            cues,
            BATCH_SIZE,
            BATCHES,
            selected,
            None,
            "review-concurrent".into(),
            cancel,
            3,
            move |payload| sink.lock().unwrap().push(payload.clone()),
        )
        .await;

        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("测试 HTTP 服务应在超时前完成")
            .unwrap();

        let events = events.lock().unwrap();
        assert_eq!(events.len(), BATCHES + 1, "{events:?}");
        let done: Vec<_> = events.iter().filter(|event| event.done).collect();
        assert_eq!(done.len(), 1, "done 事件必须且只能触发一次");
        assert!(events.last().unwrap().done, "done 必须是最后一条事件");
        assert!(!done[0].cancelled);

        let final_event = events.last().unwrap();
        assert_eq!(final_event.total_batches, BATCHES);
        assert_eq!(final_event.tokens, BATCHES as u64 * 15);
        assert_eq!(final_event.prompt_tokens, BATCHES as u64 * 10);
        assert_eq!(final_event.completion_tokens, BATCHES as u64 * 5);

        let completed: HashSet<usize> = events
            .iter()
            .filter(|event| !event.done)
            .map(|event| event.batch_index)
            .collect();
        assert_eq!(completed.len(), BATCHES);
        assert!(events
            .iter()
            .filter(|event| !event.done)
            .all(|event| event.tokens > 0 && event.tokens <= BATCHES as u64 * 15));

        let peak = max_active.load(Ordering::SeqCst);
        assert!(
            (2..=3).contains(&peak),
            "并发审阅应同时发出 2~3 个请求，实际峰值 {peak}"
        );
    }

    #[test]
    fn empty_review_done_payload_matches_terminal_event_shape() {
        let payload = empty_review_done_payload("review-empty".into(), 2);
        assert_eq!(payload.review_id, "review-empty");
        assert_eq!(payload.batch_index, 0);
        assert_eq!(payload.total_batches, 2);
        assert!(payload.suggestions.is_empty());
        assert_eq!(payload.tokens, 0);
        assert_eq!(payload.prompt_tokens, 0);
        assert_eq!(payload.completion_tokens, 0);
        assert!(payload.error.is_none());
        assert!(payload.done);
        assert!(!payload.cancelled);
    }

    #[tokio::test]
    async fn fetch_dictionary_bytes_enforces_content_length_and_streaming_limits_and_proxy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 1. Content-Length 预检超限中止。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = socket.read(&mut buf).await;
            let resp =
                "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n1\nhello\n";
            let _ = socket.write_all(resp.as_bytes()).await;
        });
        let client = build_http_client(5, None).unwrap();
        let err = fetch_dictionary_bytes(&client, &format!("http://{addr}/index.dic"), 32)
            .await
            .unwrap_err();
        assert_eq!(err.code, "api");
        assert!(err.message.contains("安全上限"), "{err:?}");
        let _ = server.await;

        // 2. 无 Content-Length 时流式分块累加超限中止。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = socket.read(&mut buf).await;
            let chunk = "1234567890abcdef1234567890abcdef";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{chunk}\r\n{:x}\r\n{chunk}\r\n0\r\n\r\n",
                chunk.len(),
                chunk.len()
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        });
        let err = fetch_dictionary_bytes(&client, &format!("http://{addr}/index.dic"), 40)
            .await
            .unwrap_err();
        assert_eq!(err.code, "api");
        assert!(err.message.contains("安全上限"), "{err:?}");
        let _ = server.await;

        // 3. 复用用户代理配置完成词典下载与解析校验。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let proxy_server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(
                req.starts_with("GET http://dict.example.test/index.dic "),
                "应通过代理转发请求：{req}"
            );
            let body = "2\nhello\nworld/S\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });
        let proxy_url = format!("http://{proxy_addr}");
        let proxied_client = build_http_client(5, Some(&proxy_url)).unwrap();
        let bytes = fetch_dictionary_bytes(
            &proxied_client,
            "http://dict.example.test/index.dic",
            MAX_DICTIONARY_BYTES,
        )
        .await
        .unwrap();
        let dict = DictionaryData::from_dic_bytes(&bytes).unwrap();
        assert_eq!(dict.word_count(), 2);
        assert!(dict.contains("hello"));
        proxy_server.await.unwrap();
    }
}
