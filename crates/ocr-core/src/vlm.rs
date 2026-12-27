use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use image::{ImageFormat, Rgb, RgbImage};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::config::ApiConfig;
use crate::error::{OcrError, Result};
use crate::prompt;
use crate::stitch::{self, SpriteRow, StitchConfig};
use crate::types::{
    normalize_style_rule, OcrMode, OcrResponse, Segment, StyleRuleIntent, SubtitleItem,
};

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
    build_vision_chat_body(
        api,
        prompt::SYSTEM_PROMPT,
        &prompt::user_message_with_language(n, mode, target_language),
        jpeg,
        suppress_auto_thinking,
    )
}

/// 带区域视觉样式规则的可失败视觉请求构造入口。
///
/// 非法 `style_rule` 显式返回错误，绝不降级为无筛选；`style_rule` 为 `None`
/// 时输出与 [`build_chat_request_with_language`] 逐字节一致。
pub fn build_chat_request_with_options(
    api: &ApiConfig,
    n: usize,
    mode: OcrMode,
    jpeg: &[u8],
    target_language: Option<&str>,
    style_rule: Option<&str>,
    suppress_auto_thinking: bool,
) -> std::result::Result<Value, String> {
    let system = prompt::system_prompt_with_style_rule(style_rule)?;
    let user = prompt::user_message_with_options(n, mode, target_language, style_rule)?;
    Ok(build_vision_chat_body(
        api,
        system.as_ref(),
        &user,
        jpeg,
        suppress_auto_thinking,
    ))
}

fn build_vision_chat_body(
    api: &ApiConfig,
    system: &str,
    user: &str,
    jpeg: &[u8],
    suppress_auto_thinking: bool,
) -> serde_json::Value {
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
    let data_url = format!("data:image/jpeg;base64,{b64}");
    let mut body = serde_json::json!({
        "model": api.model,
        "temperature": 0,
        "stream": false,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": [
                {"type": "text", "text": user},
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

// ---------------------------------------------------------------------------
// 区域视觉样式分析器（独立 JSON 通道、解码前安全护栏与拼图标签）
// ---------------------------------------------------------------------------

/// 单张样本/对比图压缩体积上限（2MB）。
pub const MAX_STYLE_SAMPLE_BYTES: usize = 2 * 1024 * 1024;
/// 单张样本/对比图宽高上限。
pub const MAX_STYLE_SAMPLE_DIM: u32 = 4096;
/// 单张样本/对比图解码像素上限。
pub const MAX_STYLE_SAMPLE_PIXELS: u64 = 4_000_000;
/// 一次分析全部输入图的解码像素总预算。
pub const MAX_STYLE_TOTAL_INPUT_PIXELS: u64 = 12_000_000;
/// 样式分析拼图最大宽度。
pub const MAX_STYLE_STITCH_WIDTH: u32 = 1280;
/// 样式分析拼图最大高度。
pub const MAX_STYLE_STITCH_HEIGHT: u32 = 3200;

const STYLE_LABEL_BANNER_HEIGHT: u32 = 32;
const STYLE_LABEL_BG_SAMPLE: Rgb<u8> = Rgb([24, 72, 140]);
const STYLE_LABEL_BG_CONTRAST: Rgb<u8> = Rgb([140, 52, 20]);

/// 样式分析请求：1~3 张主样本图 + 0~2 张可选对比图。
#[derive(Debug, Clone)]
pub struct StyleRuleAnalyzeRequest {
    pub intent: StyleRuleIntent,
    pub sample_images: Vec<Vec<u8>>,
    pub contrast_images: Vec<Vec<u8>>,
}

/// 样式分析结果：中性特征 + 确定性渲染的对称白/黑名单规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleRuleAnalyzeResult {
    pub usable: bool,
    pub visual_traits: String,
    pub contrast_traits: String,
    pub warning: String,
    pub style_rule: Option<String>,
    pub exclude_style_rule: Option<String>,
    pub keep_style_rule: Option<String>,
    pub auto_apply: bool,
}

/// 独立构造样式分析请求体；不复用 OCR 的 `make_body`。
///
/// `extra_body` 中的 `response_format` 显式让位于运行时降级状态：
/// - `json_object == true` 时强制 `response_format: {"type":"json_object"}`；
/// - `json_object == false` 时从请求体彻底剔除 `response_format`，避免死循环。
#[allow(clippy::too_many_arguments)]
pub fn build_style_analyze_request(
    api: &ApiConfig,
    jpeg: &[u8],
    intent: StyleRuleIntent,
    sample_count: usize,
    contrast_count: usize,
    json_object: bool,
    suppress_auto_thinking: bool,
) -> Value {
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
    let data_url = format!("data:image/jpeg;base64,{b64}");
    let user = prompt::style_analyzer_user_message(intent, sample_count, contrast_count);
    let mut body = serde_json::json!({
        "model": api.model,
        "temperature": 0,
        "stream": false,
        "messages": [
            {"role": "system", "content": prompt::STYLE_ANALYZER_SYSTEM_PROMPT},
            {"role": "user", "content": [
                {"type": "text", "text": user},
                {"type": "image_url", "image_url": {"url": data_url}},
            ]},
        ],
    });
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
    if json_object {
        body["response_format"] = serde_json::json!({"type": "json_object"});
    } else if let Some(map) = body.as_object_mut() {
        map.remove("response_format");
    }
    body
}

fn sniff_style_image_format(bytes: &[u8]) -> std::result::Result<ImageFormat, String> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Ok(ImageFormat::Jpeg);
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok(ImageFormat::Png);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok(ImageFormat::WebP);
    }
    Err("仅支持 JPEG / PNG / WebP 格式".to_string())
}

/// 单张输入图解码时的明确资源上限（字节）。
const STYLE_DECODE_MAX_ALLOC: u64 = 64 * 1024 * 1024;

fn style_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_STYLE_SAMPLE_DIM);
    limits.max_image_height = Some(MAX_STYLE_SAMPLE_DIM);
    limits.max_alloc = Some(STYLE_DECODE_MAX_ALLOC);
    limits
}

#[derive(Clone, Default)]
struct StyleCancelToken {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl StyleCancelToken {
    fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn check_style_cancel(cancel: &StyleCancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(OcrError::Cancelled)
    } else {
        Ok(())
    }
}

async fn wait_style_cancelled<F>(is_cancelled: &F, token: &StyleCancelToken)
where
    F: Fn() -> bool,
{
    loop {
        if is_cancelled() {
            token.cancel();
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[derive(Debug, Clone, Copy)]
struct StyleStitchInput<'a> {
    label: &'a str,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StyleStitchItemLayout {
    width: u32,
    height: u32,
    banner_y: u32,
    image_x: u32,
    image_y: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StyleStitchLayout {
    canvas_width: u32,
    canvas_height: u32,
    label_min_width: u32,
    items: Vec<StyleStitchItemLayout>,
}

impl StyleStitchLayout {
    fn validate(&self, inputs: &[StyleStitchInput<'_>]) -> std::result::Result<(), String> {
        if self.canvas_width == 0 || self.canvas_width > MAX_STYLE_STITCH_WIDTH {
            return Err(format!(
                "画布宽度 {} 超出上限 {}",
                self.canvas_width, MAX_STYLE_STITCH_WIDTH
            ));
        }
        if self.canvas_height == 0 || self.canvas_height > MAX_STYLE_STITCH_HEIGHT {
            return Err(format!(
                "画布高度 {} 超出上限 {}",
                self.canvas_height, MAX_STYLE_STITCH_HEIGHT
            ));
        }
        let pixels = self.canvas_width as u64 * self.canvas_height as u64;
        if pixels > MAX_STYLE_SAMPLE_PIXELS {
            return Err(format!(
                "画布总像素 {pixels} 超出上限 {MAX_STYLE_SAMPLE_PIXELS}"
            ));
        }
        if self.label_min_width == 0 || self.label_min_width > self.canvas_width {
            return Err(format!(
                "标签所需宽度 {} 超出画布宽度 {}",
                self.label_min_width, self.canvas_width
            ));
        }
        if self.items.len() != inputs.len() {
            return Err("拼图布局条目数量与输入不一致".to_string());
        }
        for (index, (item, input)) in self.items.iter().zip(inputs.iter()).enumerate() {
            if item.width == 0 || item.height == 0 {
                return Err(format!("第 {} 张图缩放后尺寸非法", index + 1));
            }
            if item.width > input.width || item.height > input.height {
                return Err(format!("第 {} 张图缩放后尺寸超过原图", index + 1));
            }
            if item.width > MAX_STYLE_STITCH_WIDTH || item.height > MAX_STYLE_STITCH_HEIGHT {
                return Err(format!("第 {} 张图缩放后尺寸超出拼图上限", index + 1));
            }
            let banner_end = item
                .banner_y
                .checked_add(STYLE_LABEL_BANNER_HEIGHT)
                .ok_or_else(|| format!("第 {} 张图标签位置溢出", index + 1))?;
            if banner_end > self.canvas_height {
                return Err(format!("第 {} 张图标签超出画布范围", index + 1));
            }
            let image_end_x = item
                .image_x
                .checked_add(item.width)
                .ok_or_else(|| format!("第 {} 张图横向位置溢出", index + 1))?;
            let image_end_y = item
                .image_y
                .checked_add(item.height)
                .ok_or_else(|| format!("第 {} 张图纵向位置溢出", index + 1))?;
            if image_end_x > self.canvas_width || image_end_y > self.canvas_height {
                return Err(format!("第 {} 张图超出画布范围", index + 1));
            }
        }
        Ok(())
    }
}

fn style_scaled_dimension(original: u32, scale: f64) -> u32 {
    let scaled = (original as f64 * scale).floor();
    if scaled.is_finite() && scaled >= 1.0 {
        (scaled as u32).clamp(1, original)
    } else {
        1
    }
}

fn build_style_stitch_layout_for_scale(
    inputs: &[StyleStitchInput<'_>],
    scale: f64,
    label_min_width: u32,
) -> Result<StyleStitchLayout> {
    let mut canvas_width = label_min_width.max(1);
    let mut target_dims = Vec::with_capacity(inputs.len());
    for input in inputs {
        let width = style_scaled_dimension(input.width, scale);
        let height = style_scaled_dimension(input.height, scale);
        canvas_width = canvas_width.max(width);
        target_dims.push((width, height));
    }
    let mut y = 0u64;
    let mut items = Vec::with_capacity(inputs.len());
    for (width, height) in target_dims {
        let banner_y_u64 = y;
        let image_y_u64 = banner_y_u64
            .checked_add(STYLE_LABEL_BANNER_HEIGHT as u64)
            .ok_or_else(|| OcrError::Media("样式分析拼图高度溢出".to_string()))?;
        y = image_y_u64
            .checked_add(height as u64)
            .ok_or_else(|| OcrError::Media("样式分析拼图高度溢出".to_string()))?;
        let banner_y = u32::try_from(banner_y_u64)
            .map_err(|_| OcrError::Media("样式分析拼图高度非法".to_string()))?;
        let image_y = u32::try_from(image_y_u64)
            .map_err(|_| OcrError::Media("样式分析拼图高度非法".to_string()))?;
        let image_x = canvas_width.saturating_sub(width) / 2;
        items.push(StyleStitchItemLayout {
            width,
            height,
            banner_y,
            image_x,
            image_y,
        });
    }
    if y == 0 || y > u32::MAX as u64 {
        return Err(OcrError::Media("样式分析拼图高度非法".to_string()));
    }
    Ok(StyleStitchLayout {
        canvas_width,
        canvas_height: y as u32,
        label_min_width,
        items,
    })
}

fn compute_style_stitch_layout(inputs: &[StyleStitchInput<'_>]) -> Result<StyleStitchLayout> {
    if inputs.is_empty() {
        return Err(OcrError::Media("样式分析拼图缺少图片".to_string()));
    }
    if inputs
        .iter()
        .any(|input| input.width == 0 || input.height == 0)
    {
        return Err(OcrError::Config("样式分析图片宽高非法".to_string()));
    }
    let banners_total = (inputs.len() as u64)
        .checked_mul(STYLE_LABEL_BANNER_HEIGHT as u64)
        .ok_or_else(|| OcrError::Media("样式分析拼图高度溢出".to_string()))?;
    if banners_total >= MAX_STYLE_STITCH_HEIGHT as u64 {
        return Err(OcrError::Media("样式分析拼图标签高度超出预算".to_string()));
    }
    let available_height = MAX_STYLE_STITCH_HEIGHT as u64 - banners_total;
    let longest_label_units = inputs
        .iter()
        .map(|input| input.label.chars().count() as u64 * 6)
        .max()
        .unwrap_or(0)
        .saturating_sub(1);
    let label_min_width = u32::try_from(longest_label_units.saturating_add(6))
        .unwrap_or(MAX_STYLE_STITCH_WIDTH)
        .clamp(1, MAX_STYLE_STITCH_WIDTH);

    let mut scale = 1.0_f64;
    for _ in 0..64 {
        let layout = build_style_stitch_layout_for_scale(inputs, scale, label_min_width)?;
        let pixels = layout.canvas_width as u64 * layout.canvas_height as u64;
        if layout.canvas_width <= MAX_STYLE_STITCH_WIDTH
            && layout.canvas_height <= MAX_STYLE_STITCH_HEIGHT
            && pixels <= MAX_STYLE_SAMPLE_PIXELS
        {
            layout
                .validate(inputs)
                .map_err(|e| OcrError::Media(format!("样式分析拼图布局校验失败：{e}")))?;
            return Ok(layout);
        }

        let mut factor = 1.0_f64;
        if layout.canvas_width > MAX_STYLE_STITCH_WIDTH {
            let max_width = layout
                .items
                .iter()
                .map(|item| item.width)
                .max()
                .unwrap_or(1);
            factor = factor.min(MAX_STYLE_STITCH_WIDTH as f64 / max_width.max(1) as f64);
        }
        if layout.canvas_height > MAX_STYLE_STITCH_HEIGHT {
            let image_height_sum: u64 = layout.items.iter().map(|item| item.height as u64).sum();
            if image_height_sum > 0 {
                factor = factor.min(available_height as f64 / image_height_sum as f64);
            }
        }
        if pixels > MAX_STYLE_SAMPLE_PIXELS {
            factor = factor.min((MAX_STYLE_SAMPLE_PIXELS as f64 / pixels as f64).sqrt());
        }
        let factor = if factor.is_finite() && factor > 0.0 {
            factor
        } else {
            0.5
        };
        // 留出整数取整余量，确保布局单调收敛到预算内。
        let next_scale = scale * (factor.min(0.999_999) * 0.995).max(1e-6);
        if !next_scale.is_finite() || next_scale >= scale {
            return Err(OcrError::Media("样式分析拼图无法收敛到预算内".to_string()));
        }
        scale = next_scale;
    }
    Err(OcrError::Media(
        "样式分析拼图布局迭代次数超出上限".to_string(),
    ))
}

fn prepare_style_analysis_jpeg(
    req: &StyleRuleAnalyzeRequest,
    cancel: &StyleCancelToken,
) -> Result<Vec<u8>> {
    check_style_cancel(cancel)?;
    let sample_count = req.sample_images.len();
    let contrast_count = req.contrast_images.len();
    if !(1..=3).contains(&sample_count) {
        return Err(OcrError::Config(format!(
            "样式分析主样本图数量必须为 1~3 张，当前 {sample_count} 张"
        )));
    }
    if contrast_count > 2 {
        return Err(OcrError::Config(format!(
            "样式分析对比图数量必须为 0~2 张，当前 {contrast_count} 张"
        )));
    }

    let mut listed: Vec<(String, bool, &Vec<u8>)> =
        Vec::with_capacity(sample_count + contrast_count);
    for (index, bytes) in req.sample_images.iter().enumerate() {
        listed.push((format!("SAMPLE-{}", index + 1), true, bytes));
    }
    for (index, bytes) in req.contrast_images.iter().enumerate() {
        listed.push((format!("CONTRAST-{}", index + 1), false, bytes));
    }

    struct Inspected<'a> {
        label: String,
        is_sample: bool,
        bytes: &'a Vec<u8>,
        format: ImageFormat,
        width: u32,
        height: u32,
    }

    let mut inspected = Vec::with_capacity(listed.len());
    let mut total_pixels: u64 = 0;
    for (label, is_sample, bytes) in listed {
        check_style_cancel(cancel)?;
        if bytes.is_empty() {
            return Err(OcrError::Config(format!("{label} 图片为空")));
        }
        if bytes.len() > MAX_STYLE_SAMPLE_BYTES {
            return Err(OcrError::Config(format!(
                "{label} 图片体积 {} 字节超过上限 {} 字节",
                bytes.len(),
                MAX_STYLE_SAMPLE_BYTES
            )));
        }
        let format = sniff_style_image_format(bytes)
            .map_err(|reason| OcrError::Config(format!("{label} 格式不受支持：{reason}")))?;
        // 必须先只读取头部尺寸，通过全部预算校验后再完整解码，防解压炸弹 OOM。
        let mut reader =
            image::ImageReader::with_format(std::io::Cursor::new(bytes.as_slice()), format);
        reader.limits(style_decode_limits());
        let (width, height) = match reader.into_dimensions() {
            Ok(dims) => dims,
            Err(image::ImageError::Limits(err)) => {
                return Err(OcrError::Config(format!(
                    "{label} 图片尺寸超过上限 {MAX_STYLE_SAMPLE_DIM}x{MAX_STYLE_SAMPLE_DIM}（{err}）"
                )));
            }
            Err(e) => {
                return Err(OcrError::Media(format!("{label} 读取图片尺寸失败：{e}")));
            }
        };
        check_style_cancel(cancel)?;
        if width == 0 || height == 0 {
            return Err(OcrError::Config(format!(
                "{label} 图片宽高非法：{width}x{height}"
            )));
        }
        if width > MAX_STYLE_SAMPLE_DIM || height > MAX_STYLE_SAMPLE_DIM {
            return Err(OcrError::Config(format!(
                "{label} 图片尺寸 {width}x{height} 超过上限 {MAX_STYLE_SAMPLE_DIM}x{MAX_STYLE_SAMPLE_DIM}"
            )));
        }
        let pixels = (width as u64)
            .checked_mul(height as u64)
            .ok_or_else(|| OcrError::Config(format!("{label} 像素数溢出")))?;
        if pixels > MAX_STYLE_SAMPLE_PIXELS {
            return Err(OcrError::Config(format!(
                "{label} 像素数 {pixels} 超过单图上限 {MAX_STYLE_SAMPLE_PIXELS}"
            )));
        }
        total_pixels = total_pixels
            .checked_add(pixels)
            .ok_or_else(|| OcrError::Config("样式分析输入总像素数溢出".to_string()))?;
        inspected.push(Inspected {
            label,
            is_sample,
            bytes,
            format,
            width,
            height,
        });
    }
    check_style_cancel(cancel)?;
    if total_pixels > MAX_STYLE_TOTAL_INPUT_PIXELS {
        return Err(OcrError::Config(format!(
            "样式分析输入总像素数 {total_pixels} 超过上限 {MAX_STYLE_TOTAL_INPUT_PIXELS}"
        )));
    }

    // 在分配任何画布之前，先依据预检尺寸求出预算内的完整最终布局。
    let layout_inputs: Vec<StyleStitchInput<'_>> = inspected
        .iter()
        .map(|item| StyleStitchInput {
            label: item.label.as_str(),
            width: item.width,
            height: item.height,
        })
        .collect();
    let layout = compute_style_stitch_layout(&layout_inputs)?;
    check_style_cancel(cancel)?;

    let mut decoded: Vec<(String, bool, RgbImage)> = Vec::with_capacity(inspected.len());
    for (item, slot) in inspected.into_iter().zip(layout.items.iter()) {
        check_style_cancel(cancel)?;
        let mut reader = image::ImageReader::with_format(
            std::io::Cursor::new(item.bytes.as_slice()),
            item.format,
        );
        reader.limits(style_decode_limits());
        let decoded_image = reader.decode().map_err(|e| {
            OcrError::Media(format!(
                "{} 解码失败（{}x{}）：{e}",
                item.label, item.width, item.height
            ))
        })?;
        check_style_cancel(cancel)?;
        let (actual_width, actual_height) = (decoded_image.width(), decoded_image.height());
        if actual_width != item.width || actual_height != item.height {
            return Err(OcrError::Media(format!(
                "{} 解码尺寸 {actual_width}x{actual_height} 与预检尺寸 {}x{} 不一致",
                item.label, item.width, item.height
            )));
        }
        let image = decoded_image.to_rgb8();
        check_style_cancel(cancel)?;
        let scaled = if image.width() != slot.width || image.height() != slot.height {
            image::imageops::resize(
                &image,
                slot.width,
                slot.height,
                image::imageops::FilterType::Triangle,
            )
        } else {
            image
        };
        check_style_cancel(cancel)?;
        decoded.push((item.label, item.is_sample, scaled));
    }

    check_style_cancel(cancel)?;
    let canvas_w = layout.canvas_width;
    let canvas_h = layout.canvas_height;
    let mut canvas = RgbImage::from_pixel(canvas_w, canvas_h, Rgb([0, 0, 0]));
    for ((label, is_sample, img), slot) in decoded.iter().zip(layout.items.iter()) {
        check_style_cancel(cancel)?;
        let banner_color = if *is_sample {
            STYLE_LABEL_BG_SAMPLE
        } else {
            STYLE_LABEL_BG_CONTRAST
        };
        let banner_end = slot
            .banner_y
            .saturating_add(STYLE_LABEL_BANNER_HEIGHT)
            .min(canvas_h);
        for py in slot.banner_y..banner_end {
            for px in 0..canvas_w {
                canvas.put_pixel(px, py, banner_color);
            }
        }
        let _ = draw_style_label(
            &mut canvas,
            0,
            slot.banner_y,
            canvas_w,
            STYLE_LABEL_BANNER_HEIGHT,
            label,
            Rgb([255, 255, 255]),
        );
        image::imageops::replace(&mut canvas, img, slot.image_x as i64, slot.image_y as i64);
    }
    check_style_cancel(cancel)?;

    let mut jpeg = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90);
    encoder
        .encode_image(&canvas)
        .map_err(|e| OcrError::Media(format!("样式分析拼图 JPEG 编码失败：{e}")))?;
    check_style_cancel(cancel)?;
    Ok(jpeg)
}

fn style_label_glyph(ch: char) -> Option<[u8; 7]> {
    let g = match ch {
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        '-' => [0, 0, 0, 0b11111, 0, 0, 0],
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111,
        ],
        '3' => [
            0b11111, 0b00010, 0b00100, 0b00010, 0b00001, 0b10001, 0b01110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        _ => return None,
    };
    Some(g)
}

fn draw_style_label(
    canvas: &mut RgbImage,
    area_x: u32,
    area_y: u32,
    area_w: u32,
    area_h: u32,
    text: &str,
    color: Rgb<u8>,
) -> bool {
    const GLYPH_W: u32 = 5;
    const GLYPH_H: u32 = 7;
    const GLYPH_GAP: u32 = 1;
    let chars = text.chars().count() as u32;
    if chars == 0 || area_w < GLYPH_W || area_h < GLYPH_H {
        return false;
    }
    let units_w = chars * (GLYPH_W + GLYPH_GAP) - GLYPH_GAP;
    if area_w < units_w {
        return false;
    }
    let scale_w = area_w.saturating_sub(6) / units_w.max(1);
    let scale_h = area_h.saturating_sub(6) / GLYPH_H;
    let scale = scale_w.min(scale_h).clamp(1, 6);
    let text_w = units_w * scale;
    let text_h = GLYPH_H * scale;
    let mut x = area_x.saturating_add(area_w.saturating_sub(text_w) / 2);
    let y = area_y.saturating_add(area_h.saturating_sub(text_h) / 2);
    let area_end_x = area_x.saturating_add(area_w);
    let area_end_y = area_y.saturating_add(area_h);
    let mut drew = false;
    for ch in text.chars() {
        let Some(bits) = style_label_glyph(ch) else {
            x = x.saturating_add((GLYPH_W + GLYPH_GAP) * scale);
            continue;
        };
        drew = true;
        for (row, bits) in bits.iter().enumerate() {
            for col in 0..GLYPH_W {
                if bits & (1 << (GLYPH_W - 1 - col)) == 0 {
                    continue;
                }
                let px = x.saturating_add(col * scale);
                let py = y.saturating_add(row as u32 * scale);
                for dy in 0..scale {
                    for dx in 0..scale {
                        let (px, py) = (px.saturating_add(dx), py.saturating_add(dy));
                        if px >= area_x
                            && px < area_end_x
                            && py >= area_y
                            && py < area_end_y
                            && px < canvas.width()
                            && py < canvas.height()
                        {
                            canvas.put_pixel(px, py, color);
                        }
                    }
                }
            }
        }
        x = x.saturating_add((GLYPH_W + GLYPH_GAP) * scale);
    }
    drew
}

#[derive(Debug)]
struct StyleAnalyzePayload {
    usable: bool,
    visual_traits: String,
    contrast_traits: String,
    warning: String,
}

impl<'de> serde::Deserialize<'de> for StyleAnalyzePayload {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StyleAnalyzePayloadVisitor;

        impl<'de> serde::de::Visitor<'de> for StyleAnalyzePayloadVisitor {
            type Value = StyleAnalyzePayload;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("样式分析 JSON 对象")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen = std::collections::HashSet::new();
                let mut usable = None;
                let mut visual_traits = None;
                let mut contrast_traits = None;
                let mut warning = None;
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(<A::Error as serde::de::Error>::custom(format!(
                            "样式分析 JSON 存在重复字段：{key}"
                        )));
                    }
                    match key.as_str() {
                        "usable" => usable = Some(map.next_value::<bool>()?),
                        "visual_traits" => {
                            visual_traits = Some(map.next_value::<String>()?);
                        }
                        "contrast_traits" => {
                            contrast_traits = Some(map.next_value::<String>()?);
                        }
                        "warning" => warning = Some(map.next_value::<String>()?),
                        _ => {
                            return Err(<A::Error as serde::de::Error>::unknown_field(
                                key.as_str(),
                                &["usable", "visual_traits", "contrast_traits", "warning"],
                            ));
                        }
                    }
                }
                Ok(StyleAnalyzePayload {
                    usable: usable
                        .ok_or_else(|| <A::Error as serde::de::Error>::missing_field("usable"))?,
                    visual_traits: visual_traits.ok_or_else(|| {
                        <A::Error as serde::de::Error>::missing_field("visual_traits")
                    })?,
                    contrast_traits: contrast_traits.ok_or_else(|| {
                        <A::Error as serde::de::Error>::missing_field("contrast_traits")
                    })?,
                    warning: warning
                        .ok_or_else(|| <A::Error as serde::de::Error>::missing_field("warning"))?,
                })
            }
        }

        deserializer.deserialize_map(StyleAnalyzePayloadVisitor)
    }
}

fn extract_strict_style_json(raw: &str) -> std::result::Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("响应为空".to_string());
    }
    if trimmed.starts_with('{') {
        return Ok(trimmed);
    }
    if !trimmed.starts_with("```") {
        return Err("响应不是裸 JSON 对象或完整 Markdown 代码围栏".to_string());
    }
    let after_open = &trimmed[3..];
    let newline = after_open
        .find('\n')
        .ok_or_else(|| "Markdown 代码围栏不完整：缺少开头换行".to_string())?;
    let lang = after_open[..newline].trim_end_matches('\r').trim();
    if !lang.is_empty() && !lang.eq_ignore_ascii_case("json") {
        return Err(format!("不支持的 Markdown 代码围栏语言标记：{lang}"));
    }
    let rest = &after_open[newline + 1..];
    let before_close = rest
        .strip_suffix("```")
        .ok_or_else(|| "Markdown 代码围栏未闭合（尾部不得有多余文本）".to_string())?;
    let body = if let Some(stripped) = before_close.strip_suffix("\r\n") {
        stripped
    } else if let Some(stripped) = before_close.strip_suffix('\n') {
        stripped
    } else {
        return Err("Markdown 代码围栏闭合标记必须独占一行".to_string());
    };
    let body = body.trim();
    if body.is_empty() {
        return Err("Markdown 代码围栏内容为空".to_string());
    }
    Ok(body)
}

fn parse_style_analyze_payload(raw: &str) -> Result<StyleAnalyzePayload> {
    let body = extract_strict_style_json(raw)
        .map_err(|e| OcrError::Parse(format!("样式分析响应格式不合法：{e}")))?;
    serde_json::from_str::<StyleAnalyzePayload>(body)
        .map_err(|e| OcrError::Parse(format!("样式分析 JSON 解析失败：{e}")))
}

fn normalize_style_trait_field(field: &str, raw: &str) -> Result<Option<String>> {
    normalize_style_rule(Some(raw)).map_err(|e| OcrError::Parse(format!("{field} 字段不合法：{e}")))
}

fn finalize_style_analyze_result(
    intent: StyleRuleIntent,
    payload: StyleAnalyzePayload,
) -> Result<StyleRuleAnalyzeResult> {
    let visual_traits =
        normalize_style_trait_field("visual_traits", &payload.visual_traits)?.unwrap_or_default();
    let contrast_traits = normalize_style_trait_field("contrast_traits", &payload.contrast_traits)?
        .unwrap_or_default();
    let mut warning = payload.warning.trim().to_string();
    if !payload.usable || visual_traits.is_empty() {
        if warning.is_empty() {
            warning = if !payload.usable {
                "模型判定样本不可用，请重新裁剪更清晰、文字主体完整的样本图后再试".to_string()
            } else {
                "未能从样本中提炼出有效视觉特征，请重新裁剪更清晰、文字主体完整的样本图后再试"
                    .to_string()
            };
        }
        return Ok(StyleRuleAnalyzeResult {
            usable: false,
            visual_traits,
            contrast_traits,
            warning,
            style_rule: None,
            exclude_style_rule: None,
            keep_style_rule: None,
            auto_apply: false,
        });
    }

    let contrast_opt = if contrast_traits.is_empty() {
        None
    } else {
        Some(contrast_traits.as_str())
    };
    let main_rule = prompt::render_style_rule_from_traits(intent, &visual_traits, contrast_opt)
        .map_err(|e| OcrError::Parse(format!("生成 style_rule 失败：{e}")))?;
    let other_intent = match intent {
        StyleRuleIntent::KeepMatching => StyleRuleIntent::ExcludeMatching,
        StyleRuleIntent::ExcludeMatching => StyleRuleIntent::KeepMatching,
    };
    let other_rule =
        prompt::render_style_rule_from_traits(other_intent, &visual_traits, contrast_opt).ok();
    let (style_rule, exclude_style_rule, keep_style_rule) = match intent {
        StyleRuleIntent::ExcludeMatching => (Some(main_rule.clone()), Some(main_rule), other_rule),
        StyleRuleIntent::KeepMatching => (Some(main_rule.clone()), other_rule, Some(main_rule)),
    };
    let auto_apply = warning.is_empty();
    Ok(StyleRuleAnalyzeResult {
        usable: true,
        visual_traits,
        contrast_traits,
        warning,
        style_rule,
        exclude_style_rule,
        keep_style_rule,
        auto_apply,
    })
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

fn chunk_error_to_ocr_error(err: ChunkError) -> OcrError {
    match err {
        ChunkError::Cancelled => OcrError::Cancelled,
        ChunkError::RateLimited(reason) => OcrError::Api(format!("429 退避耗尽：{reason}")),
        ChunkError::Network(reason) => OcrError::Api(format!("网络重试耗尽：{reason}")),
        ChunkError::Http(reason) => OcrError::Api(reason),
        ChunkError::Parse(reason) => OcrError::Parse(reason),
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
/// 不可变 OCR 请求上下文：模式、目标语言与已归一化样式规则随重试/拆批/降级全程透传。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrRequestContext {
    pub mode: OcrMode,
    pub target_language: Option<String>,
    pub style_rule: Option<String>,
}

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
    /// 该客户端所有 OCR 请求统一使用的已归一化视觉样式规则。
    style_rule: Option<String>,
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
            style_rule: None,
        })
    }

    /// 设置 `en` 单语模式的目标语言（链式调用）；空串按未指定处理。
    pub fn with_target_language(mut self, target_language: Option<String>) -> Self {
        self.target_language = target_language
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self
    }

    /// 设置区域视觉样式规则（链式调用）；非法或超长规则显式返回错误。
    pub fn with_style_rule(
        mut self,
        style_rule: Option<String>,
    ) -> std::result::Result<Self, String> {
        self.style_rule = normalize_style_rule(style_rule.as_deref())?;
        Ok(self)
    }

    fn request_context(&self, mode: OcrMode) -> OcrRequestContext {
        OcrRequestContext {
            mode,
            target_language: self.target_language.clone(),
            style_rule: self.style_rule.clone(),
        }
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
        let context = self.request_context(mode);
        let batch = self.stitch_cfg.batch_size.max(1);
        let chunks: Vec<Vec<SpriteRow>> = rows.chunks(batch).map(<[SpriteRow]>::to_vec).collect();
        let mut outcome = BatchOutcome::default();

        for chunk in chunks {
            if is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            match self
                .process_chunk_tree(&chunk, &context, &mut outcome, &is_cancelled, true)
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
        context: &OcrRequestContext,
        outcome: &mut BatchOutcome,
        is_cancelled: &F,
        allow_shift_recheck: bool,
    ) -> std::result::Result<Vec<RecognizedSegment>, ChunkError> {
        if is_cancelled() {
            return Err(ChunkError::Cancelled);
        }
        let started = Instant::now();
        let result = self
            .try_chunk_once(chunk, context, outcome, is_cancelled)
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
                    Box::pin(self.process_chunk_tree(left, context, outcome, is_cancelled, false))
                        .await;
                let right_result =
                    Box::pin(self.process_chunk_tree(right, context, outcome, is_cancelled, false))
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
                    let mut left_segments = Box::pin(self.process_chunk_tree(
                        left,
                        context,
                        outcome,
                        is_cancelled,
                        false,
                    ))
                    .await?;
                    let mut right_segments = Box::pin(self.process_chunk_tree(
                        right,
                        context,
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
        context: &OcrRequestContext,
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
                .send_chat(&sprite.jpeg, active_n, context, is_cancelled, outcome)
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
    ///
    /// 始终基于调用方传入的不可变上下文，重试/拆批/降级均不会丢失 `style_rule`。
    fn make_body(
        &self,
        jpeg: &[u8],
        n: usize,
        context: &OcrRequestContext,
        json_object: bool,
        suppress_thinking: bool,
    ) -> std::result::Result<Value, String> {
        let mut api = self.api.clone();
        api.json_object = json_object;
        build_chat_request_with_options(
            &api,
            n,
            context.mode,
            jpeg,
            context.target_language.as_deref(),
            context.style_rule.as_deref(),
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
        context: &OcrRequestContext,
        is_cancelled: &F,
        outcome: &mut BatchOutcome,
    ) -> std::result::Result<(String, Usage), ChunkError> {
        use std::sync::atomic::Ordering;
        let mut use_json = self.api.json_object && self.json_object.load(Ordering::SeqCst);
        let mut suppress_thinking = self.suppress_thinking.load(Ordering::SeqCst);
        let mut body = self
            .make_body(jpeg, n, context, use_json, suppress_thinking)
            .map_err(ChunkError::Http)?;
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
                            body = self
                                .make_body(jpeg, n, context, use_json, suppress_thinking)
                                .map_err(ChunkError::Http)?;
                            continue;
                        }
                        // 不支持 json_object 的服务端常用 400/422：仅在明确与 response_format 相关时去掉重试。
                        if use_json && json_object_related_rejection(&raw) {
                            tracing::warn!(%status, "服务端拒绝 response_format，自动降级重试");
                            use_json = false;
                            self.json_object.store(false, Ordering::SeqCst);
                            body = self
                                .make_body(jpeg, n, context, false, suppress_thinking)
                                .map_err(ChunkError::Http)?;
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
        self.smoke_with_options(
            jpeg,
            n,
            mode,
            self.target_language.as_deref(),
            self.style_rule.as_deref(),
        )
        .await
    }

    /// 冒烟（按次选项）：使用调用方传入的模式/目标语言/样式规则构造一次专属不可变
    /// 上下文，同时复用 `self` 的 HTTP 客户端与共享 RPM 限速器；不修改客户端状态。
    pub async fn smoke_with_options(
        &self,
        jpeg: &[u8],
        n: usize,
        mode: OcrMode,
        target_language: Option<&str>,
        style_rule: Option<&str>,
    ) -> Result<SmokeResult> {
        let context = OcrRequestContext {
            mode,
            target_language: target_language
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            style_rule: normalize_style_rule(style_rule).map_err(OcrError::Config)?,
        };
        self.smoke_with_context(jpeg, n, &context).await
    }

    async fn smoke_with_context(
        &self,
        jpeg: &[u8],
        n: usize,
        context: &OcrRequestContext,
    ) -> Result<SmokeResult> {
        use std::sync::atomic::Ordering;
        // 测试连接可能传入内置样图或很小的预览图，统一补边到模型最小尺寸。
        let jpeg = stitch::ensure_min_bounds(jpeg)?;
        let mut use_json = self.api.json_object && self.json_object.load(Ordering::SeqCst);
        let mut suppress_thinking = self.suppress_thinking.load(Ordering::SeqCst);
        let mut body = self
            .make_body(&jpeg, n, context, use_json, suppress_thinking)
            .map_err(OcrError::Config)?;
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
                        body = self
                            .make_body(&jpeg, n, context, use_json, suppress_thinking)
                            .map_err(OcrError::Config)?;
                        continue;
                    }
                    if use_json && json_object_related_rejection(&raw) {
                        use_json = false;
                        self.json_object.store(false, Ordering::SeqCst);
                        body = self
                            .make_body(&jpeg, n, context, false, suppress_thinking)
                            .map_err(OcrError::Config)?;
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

    /// 一次性样本视觉样式分析：使用独立 JSON 请求/降级通道，不依赖 OCR Prompt。
    pub async fn analyze_region_style_rule(
        &self,
        request: StyleRuleAnalyzeRequest,
    ) -> Result<StyleRuleAnalyzeResult> {
        self.analyze_region_style_rule_with_cancel(request, || false)
            .await
    }

    /// 支持协作式取消的样式分析入口。
    pub async fn analyze_region_style_rule_with_cancel<F>(
        &self,
        request: StyleRuleAnalyzeRequest,
        is_cancelled: F,
    ) -> Result<StyleRuleAnalyzeResult>
    where
        F: Fn() -> bool + Send + Sync,
    {
        self.analyze_region_style_rule_with_cancel_inner::<F, fn()>(request, &is_cancelled, None)
            .await
    }

    #[cfg(test)]
    async fn analyze_region_style_rule_with_cancel_and_hook<F, H>(
        &self,
        request: StyleRuleAnalyzeRequest,
        is_cancelled: F,
        hook: H,
    ) -> Result<StyleRuleAnalyzeResult>
    where
        F: Fn() -> bool + Send + Sync,
        H: FnOnce() + Send + 'static,
    {
        self.analyze_region_style_rule_with_cancel_inner(request, &is_cancelled, Some(hook))
            .await
    }

    async fn analyze_region_style_rule_with_cancel_inner<F, H>(
        &self,
        request: StyleRuleAnalyzeRequest,
        is_cancelled: &F,
        preprocess_hook: Option<H>,
    ) -> Result<StyleRuleAnalyzeResult>
    where
        F: Fn() -> bool + Send + Sync,
        H: FnOnce() + Send + 'static,
    {
        use std::sync::atomic::Ordering;
        if is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        let intent = request.intent;
        let sample_count = request.sample_images.len();
        let contrast_count = request.contrast_images.len();
        let cancel_token = StyleCancelToken::default();
        let task_cancel = cancel_token.clone();
        let mut preprocess = tokio::task::spawn_blocking(move || {
            if let Some(hook) = preprocess_hook {
                hook();
            }
            check_style_cancel(&task_cancel)?;
            prepare_style_analysis_jpeg(&request, &task_cancel)
        });
        let joined = tokio::select! {
            res = &mut preprocess => res,
            _ = wait_style_cancelled(is_cancelled, &cancel_token) => {
                return Err(OcrError::Cancelled);
            }
        };
        if is_cancelled() {
            cancel_token.cancel();
            return Err(OcrError::Cancelled);
        }
        let jpeg = match joined {
            Ok(Ok(jpeg)) => jpeg,
            Ok(Err(err)) => {
                if is_cancelled() {
                    cancel_token.cancel();
                    return Err(OcrError::Cancelled);
                }
                return Err(err);
            }
            Err(join_err) => {
                if is_cancelled() {
                    cancel_token.cancel();
                    return Err(OcrError::Cancelled);
                }
                return Err(OcrError::Media(format!(
                    "样式分析图片预处理任务异常：{join_err}"
                )));
            }
        };
        if is_cancelled() {
            cancel_token.cancel();
            return Err(OcrError::Cancelled);
        }

        let url = self.endpoint();
        let mut use_json = self.api.json_object && self.json_object.load(Ordering::SeqCst);
        let mut suppress_thinking = self.suppress_thinking.load(Ordering::SeqCst);
        let mut body = build_style_analyze_request(
            &self.api,
            &jpeg,
            intent,
            sample_count,
            contrast_count,
            use_json,
            suppress_thinking,
        );
        let mut rate_attempt = 0u32;
        let mut net_attempt = 0u32;

        let content = loop {
            if is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            self.rate_limiter.acquire_or_cancel(is_cancelled).await?;
            if is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let response = run_or_cancel(
                self.http
                    .post(&url)
                    .bearer_auth(&self.api.api_key)
                    .json(&body)
                    .send(),
                is_cancelled,
            )
            .await
            .map_err(chunk_error_to_ocr_error)?;
            if is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            match response {
                Ok(resp) => {
                    let status = resp.status();
                    if status.as_u16() == 429 {
                        if rate_attempt >= self.retry.rate_limit_max_retries {
                            if is_cancelled() {
                                return Err(OcrError::Cancelled);
                            }
                            return Err(OcrError::Api(format!(
                                "429 退避耗尽：已重试 {rate_attempt} 次"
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
                        tracing::warn!(?delay, "样式分析收到 429，按 Retry-After/指数退避");
                        sleep_or_cancel(delay, is_cancelled)
                            .await
                            .map_err(chunk_error_to_ocr_error)?;
                        rate_attempt += 1;
                        continue;
                    }

                    if matches!(status.as_u16(), 400 | 422) {
                        let raw = match run_or_cancel(resp.text(), is_cancelled).await {
                            Ok(Ok(raw)) => raw,
                            Ok(Err(_)) => String::new(),
                            Err(e) => return Err(chunk_error_to_ocr_error(e)),
                        };
                        if is_cancelled() {
                            return Err(OcrError::Cancelled);
                        }
                        if self.api.disable_thinking
                            && !suppress_thinking
                            && thinking_related_rejection(&raw)
                        {
                            tracing::warn!(%status, "样式分析服务端拒绝思考关闭字段，自动降级重试");
                            suppress_thinking = true;
                            self.suppress_thinking.store(true, Ordering::SeqCst);
                            body = build_style_analyze_request(
                                &self.api,
                                &jpeg,
                                intent,
                                sample_count,
                                contrast_count,
                                use_json,
                                suppress_thinking,
                            );
                            continue;
                        }
                        if use_json && json_object_related_rejection(&raw) {
                            tracing::warn!(%status, "样式分析服务端拒绝 response_format，自动降级重试");
                            use_json = false;
                            self.json_object.store(false, Ordering::SeqCst);
                            body = build_style_analyze_request(
                                &self.api,
                                &jpeg,
                                intent,
                                sample_count,
                                contrast_count,
                                false,
                                suppress_thinking,
                            );
                            continue;
                        }
                        if is_cancelled() {
                            return Err(OcrError::Cancelled);
                        }
                        return Err(OcrError::Api(http_error_message(status.as_u16(), &raw)));
                    }

                    if status.is_server_error() {
                        if net_attempt >= self.retry.network_max_retries {
                            if is_cancelled() {
                                return Err(OcrError::Cancelled);
                            }
                            return Err(OcrError::Api(format!("HTTP {status}")));
                        }
                        let delay = jittered(
                            self.retry
                                .network_base
                                .mul_f64(2f64.powi(net_attempt as i32)),
                            self.retry.jitter_ratio,
                        );
                        tracing::warn!(?delay, %status, "样式分析 5xx，退避重试");
                        sleep_or_cancel(delay, is_cancelled)
                            .await
                            .map_err(chunk_error_to_ocr_error)?;
                        net_attempt += 1;
                        continue;
                    }

                    match run_or_cancel(resp.text(), is_cancelled).await {
                        Ok(Ok(raw)) => {
                            if is_cancelled() {
                                return Err(OcrError::Cancelled);
                            }
                            if !status.is_success() {
                                return Err(OcrError::Api(http_error_message(
                                    status.as_u16(),
                                    &raw,
                                )));
                            }
                            let value: Value = serde_json::from_str(&raw)
                                .map_err(|e| OcrError::Api(format!("响应不是 JSON：{e}")))?;
                            if response_has_error(&value) {
                                return Err(OcrError::Api(http_error_message(
                                    status.as_u16(),
                                    &raw,
                                )));
                            }
                            let content = extract_message_content(&value).ok_or_else(|| {
                                OcrError::Parse(format!(
                                    "响应缺少 choices[0].message.content：{}",
                                    truncate(&raw, 200)
                                ))
                            })?;
                            if is_cancelled() {
                                return Err(OcrError::Cancelled);
                            }
                            break content;
                        }
                        Ok(Err(e)) => {
                            if net_attempt >= self.retry.network_max_retries {
                                if is_cancelled() {
                                    return Err(OcrError::Cancelled);
                                }
                                return Err(OcrError::Api(format!("读取响应失败：{e}")));
                            }
                            let delay = jittered(
                                self.retry
                                    .network_base
                                    .mul_f64(2f64.powi(net_attempt as i32)),
                                self.retry.jitter_ratio,
                            );
                            tracing::warn!(?delay, error = %e, "样式分析读取响应失败，退避重试");
                            sleep_or_cancel(delay, is_cancelled)
                                .await
                                .map_err(chunk_error_to_ocr_error)?;
                            net_attempt += 1;
                        }
                        Err(e) => return Err(chunk_error_to_ocr_error(e)),
                    }
                }
                Err(e) => {
                    if net_attempt >= self.retry.network_max_retries {
                        if is_cancelled() {
                            return Err(OcrError::Cancelled);
                        }
                        return Err(OcrError::Api(format!("网络错误：{e}")));
                    }
                    let delay = jittered(
                        self.retry
                            .network_base
                            .mul_f64(2f64.powi(net_attempt as i32)),
                        self.retry.jitter_ratio,
                    );
                    tracing::warn!(?delay, error = %e, "样式分析网络错误，退避重试");
                    sleep_or_cancel(delay, is_cancelled)
                        .await
                        .map_err(chunk_error_to_ocr_error)?;
                    net_attempt += 1;
                }
            }
        };

        if is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        let payload_result = parse_style_analyze_payload(&content);
        if is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        let payload = payload_result?;
        let result = finalize_style_analyze_result(intent, payload);
        if is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        result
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

    fn sample_image_bytes(format: ImageFormat, width: u32, height: u32) -> Vec<u8> {
        let img = RgbImage::from_pixel(width, height, Rgb([88, 96, 104]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, format)
            .unwrap();
        buf.into_inner()
    }

    fn sample_png() -> Vec<u8> {
        sample_image_bytes(ImageFormat::Png, 64, 48)
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// 复用真实 PNG 结构但伪造 IHDR 宽高，用于验证解码前尺寸/像素预算拦截。
    fn forged_png_with_dims(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = sample_image_bytes(ImageFormat::Png, 4, 4);
        bytes[16..20].copy_from_slice(&width.to_be_bytes());
        bytes[20..24].copy_from_slice(&height.to_be_bytes());
        let crc = crc32(&bytes[12..29]);
        bytes[29..33].copy_from_slice(&crc.to_be_bytes());
        bytes
    }

    fn style_chat_response(content: &str) -> String {
        serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": content}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })
        .to_string()
    }

    fn style_payload_json(usable: bool, visual: &str, contrast: &str, warning: &str) -> String {
        serde_json::json!({
            "usable": usable,
            "visual_traits": visual,
            "contrast_traits": contrast,
            "warning": warning
        })
        .to_string()
    }

    fn style_request(
        intent: StyleRuleIntent,
        samples: Vec<Vec<u8>>,
        contrasts: Vec<Vec<u8>>,
    ) -> StyleRuleAnalyzeRequest {
        StyleRuleAnalyzeRequest {
            intent,
            sample_images: samples,
            contrast_images: contrasts,
        }
    }

    #[test]
    fn build_chat_request_with_options_passes_style_rule_and_rejects_invalid() {
        let api = ApiConfig {
            model: "m".into(),
            ..Default::default()
        };
        let jpeg = [0xFF, 0xD8, 0xFF];

        // None 与原有入口逐字节一致。
        let legacy = build_chat_request_with_language(
            &api,
            2,
            OcrMode::Bilingual,
            &jpeg,
            Some("韩语"),
            false,
        );
        let none = build_chat_request_with_options(
            &api,
            2,
            OcrMode::Bilingual,
            &jpeg,
            Some("韩语"),
            None,
            false,
        )
        .unwrap();
        assert_eq!(none, legacy);
        assert_eq!(
            none,
            build_chat_request_with(&api, 2, OcrMode::Bilingual, &jpeg, false)
        );

        // 白名单 / 黑名单规则与归一化结果进入 System 与 User Prompt。
        for rule in [
            "忽略符合以下视觉样式特征的文字：倾斜连笔花体",
            "仅保留视觉样式明显匹配以下特征的文字：倾斜连笔花体",
        ] {
            let raw = format!("  {rule} \r\n ");
            let body = build_chat_request_with_options(
                &api,
                2,
                OcrMode::Bilingual,
                &jpeg,
                Some("韩语"),
                Some(&raw),
                false,
            )
            .unwrap();
            let expected_system = prompt::system_prompt_with_style_rule(Some(rule)).unwrap();
            let expected_user =
                prompt::user_message_with_options(2, OcrMode::Bilingual, Some("韩语"), Some(rule))
                    .unwrap();
            assert_eq!(
                body["messages"][0]["content"].as_str().unwrap(),
                expected_system.as_ref()
            );
            assert_eq!(
                body["messages"][1]["content"][0]["text"].as_str().unwrap(),
                expected_user
            );
            assert!(body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains(rule));
            assert!(!body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("\r\n"));
        }

        // 非法规则显式报错，不静默降级为无筛选模板。
        let illegal = build_chat_request_with_options(
            &api,
            1,
            OcrMode::Auto,
            &jpeg,
            None,
            Some(" \t "),
            false,
        )
        .unwrap_err();
        assert!(illegal.contains("控制字符"), "{illegal}");
        let overlong = "字".repeat(crate::types::MAX_STYLE_RULE_CHARS + 1);
        let err = build_chat_request_with_options(
            &api,
            1,
            OcrMode::Auto,
            &jpeg,
            None,
            Some(&overlong),
            false,
        )
        .unwrap_err();
        assert!(err.contains("500"), "{err}");
    }

    #[test]
    fn vlm_client_with_style_rule_validates_and_normalizes() {
        let api = api_for("http://127.0.0.1:9");
        let err = match VlmClient::new(api.clone(), RetryConfig::fast(), StitchConfig::default())
            .unwrap()
            .with_style_rule(Some(" \t ".into()))
        {
            Ok(_) => panic!("非法 style_rule 应返回 Err"),
            Err(err) => err,
        };
        assert!(err.contains("控制字符"), "{err}");
        let client = VlmClient::new(api, RetryConfig::fast(), StitchConfig::default())
            .unwrap()
            .with_style_rule(Some("  忽略花体 \r\n ".into()))
            .unwrap();
        assert_eq!(client.style_rule.as_deref(), Some("忽略花体"));
        let client_none = client.clone().with_style_rule(None).unwrap();
        assert_eq!(client_none.style_rule, None);
    }

    #[tokio::test]
    async fn ocr_style_rule_survives_downgrade_and_smoke_retries() {
        let rule = "忽略倾斜连笔花体";
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured = bodies.clone();
        let server = start_mock(move |index, body| {
            captured.lock().unwrap().push(body.to_string());
            match index {
                1 => (
                    400,
                    vec![],
                    r#"{"error":{"message":"response_format json_object is unsupported"}}"#.into(),
                ),
                2 => (
                    400,
                    vec![],
                    r#"{"error":{"message":"reasoning_effort is not supported"}}"#.into(),
                ),
                _ => (
                    200,
                    vec![],
                    chat_response(r#"[{"id":1,"zh":"好","en":""}]"#, 5),
                ),
            }
        })
        .await;
        let dir = temp_dir();
        let rows = rows(1, &dir);
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig {
                width: 480,
                label_width: 60,
                ..Default::default()
            },
        )
        .unwrap()
        .with_style_rule(Some(format!(" {rule} ")))
        .unwrap();
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.segments.len(), 1);
        assert_eq!(outcome.requests, 3);
        {
            let bodies = bodies.lock().unwrap();
            assert_eq!(bodies.len(), 3);
            for (index, body) in bodies.iter().enumerate() {
                assert!(
                    body.contains(rule),
                    "第 {} 次请求丢失 style_rule",
                    index + 1
                );
                assert!(body.contains("STYLE_RULE_DATA"), "第 {} 次", index + 1);
            }
            assert!(bodies[0].contains("response_format"));
            assert!(bodies[0].contains("reasoning_effort"));
            assert!(!bodies[1].contains("response_format"));
            assert!(bodies[1].contains("reasoning_effort"));
            assert!(!bodies[2].contains("response_format"));
            assert!(!bodies[2].contains("reasoning_effort"));
        }

        // smoke 同样在响应格式/思考降级后保留规则。
        let smoke_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured_smoke = smoke_bodies.clone();
        let smoke_server = start_mock(move |index, body| {
            captured_smoke.lock().unwrap().push(body.to_string());
            match index {
                1 => (
                    400,
                    vec![],
                    r#"{"error":{"message":"reasoning_effort unsupported"}}"#.into(),
                ),
                2 => (
                    400,
                    vec![],
                    r#"{"error":{"message":"json_object response_format unsupported"}}"#.into(),
                ),
                _ => (
                    200,
                    vec![],
                    chat_response(r#"[{"id":1,"zh":"冒烟","en":""}]"#, 5),
                ),
            }
        })
        .await;
        let smoke_client = VlmClient::new(
            api_for(&smoke_server.base),
            RetryConfig::fast(),
            StitchConfig::default(),
        )
        .unwrap()
        .with_style_rule(Some(rule.into()))
        .unwrap();
        let smoke = smoke_client
            .smoke(&sample_jpeg(), 1, OcrMode::Zh)
            .await
            .unwrap();
        assert_eq!(smoke.requests, 3);
        assert_eq!(smoke.parsed.unwrap().items[0].zh, "冒烟");
        let smoke_bodies = smoke_bodies.lock().unwrap();
        assert_eq!(smoke_bodies.len(), 3);
        for body in smoke_bodies.iter() {
            assert!(body.contains(rule), "smoke 请求丢失 style_rule");
        }
        assert!(smoke_bodies[0].contains("reasoning_effort"));
        assert!(!smoke_bodies[1].contains("reasoning_effort"));
        assert!(smoke_bodies[1].contains("response_format"));
        assert!(!smoke_bodies[2].contains("response_format"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ocr_style_rule_survives_binary_split() {
        let rule = "仅保留倾斜花体";
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured = bodies.clone();
        let server = start_mock(move |index, body| {
            captured.lock().unwrap().push(body.to_string());
            if index == 1 {
                (200, vec![], chat_response("not-json", 5))
            } else {
                assert!(body.contains("本批共 1 行"), "{body}");
                (
                    200,
                    vec![],
                    chat_response(r#"[{"id":1,"zh":"单","en":""}]"#, 5),
                )
            }
        })
        .await;
        let dir = temp_dir();
        let rows = rows(2, &dir);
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
        .unwrap()
        .with_style_rule(Some(rule.into()))
        .unwrap();
        let outcome = client
            .recognize_batch(&rows, OcrMode::Bilingual)
            .await
            .unwrap();
        assert_eq!(outcome.requests, 3);
        assert_eq!(outcome.splits, 1);
        assert_eq!(outcome.segments.len(), 2);
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 3);
        for body in bodies.iter() {
            assert!(body.contains(rule), "拆批请求丢失 style_rule");
            assert!(body.contains("STYLE_RULE_DATA"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn style_analyzer_rejects_invalid_inputs_before_request() {
        let client = VlmClient::new(
            api_for("http://127.0.0.1:9"),
            RetryConfig::fast(),
            StitchConfig::default(),
        )
        .unwrap();
        let png = sample_png();
        let huge_dim = forged_png_with_dims(MAX_STYLE_SAMPLE_DIM + 1, 16);
        let huge_pixels = forged_png_with_dims(3000, 2000);
        let near_budget = forged_png_with_dims(2000, 2000);
        let mut oversized_bytes = png.clone();
        oversized_bytes.resize(MAX_STYLE_SAMPLE_BYTES + 1, 0);
        let cases = vec![
            (
                style_request(StyleRuleIntent::KeepMatching, vec![], vec![]),
                "主样本图数量必须为 1~3 张",
            ),
            (
                style_request(StyleRuleIntent::KeepMatching, vec![png.clone(); 4], vec![]),
                "主样本图数量必须为 1~3 张",
            ),
            (
                style_request(
                    StyleRuleIntent::KeepMatching,
                    vec![png.clone()],
                    vec![png.clone(); 3],
                ),
                "对比图数量必须为 0~2 张",
            ),
            (
                style_request(StyleRuleIntent::KeepMatching, vec![oversized_bytes], vec![]),
                "图片体积",
            ),
            (
                style_request(
                    StyleRuleIntent::KeepMatching,
                    vec![b"GIF89a-not-supported".to_vec()],
                    vec![],
                ),
                "格式不受支持",
            ),
            (
                style_request(StyleRuleIntent::KeepMatching, vec![vec![]], vec![]),
                "图片为空",
            ),
            (
                style_request(StyleRuleIntent::KeepMatching, vec![huge_dim], vec![]),
                "图片尺寸超过上限 4096x4096",
            ),
            (
                style_request(StyleRuleIntent::KeepMatching, vec![huge_pixels], vec![]),
                "像素数 6000000 超过单图上限 4000000",
            ),
            (
                style_request(
                    StyleRuleIntent::KeepMatching,
                    vec![near_budget.clone(); 3],
                    vec![png],
                ),
                "输入总像素数 12003072 超过上限 12000000",
            ),
        ];
        for (req, expected) in cases {
            let err = client.analyze_region_style_rule(req).await.unwrap_err();
            match err {
                OcrError::Config(msg) => assert!(
                    msg.contains(expected),
                    "期望错误信息包含 {expected:?}，实际：{msg}"
                ),
                other => panic!("应返回输入配置错误，实际：{other:?}"),
            }
        }
    }

    #[test]
    fn style_analyzer_stitch_layout_respects_budget_before_allocation() {
        let inputs = vec![
            StyleStitchInput {
                label: "SAMPLE-1",
                width: 1280,
                height: 1,
            },
            StyleStitchInput {
                label: "SAMPLE-2",
                width: 1,
                height: 4096,
            },
            StyleStitchInput {
                label: "SAMPLE-3",
                width: 1,
                height: 4096,
            },
            StyleStitchInput {
                label: "CONTRAST-1",
                width: 1,
                height: 4096,
            },
            StyleStitchInput {
                label: "CONTRAST-2",
                width: 1,
                height: 4096,
            },
        ];
        let layout = compute_style_stitch_layout(&inputs).unwrap();
        assert!(layout.canvas_width <= MAX_STYLE_STITCH_WIDTH);
        assert!(layout.canvas_height <= 3200, "{}", layout.canvas_height);
        assert!(
            layout.canvas_width as u64 * layout.canvas_height as u64 <= 4_000_000,
            "{}x{}",
            layout.canvas_width,
            layout.canvas_height
        );
        assert!(layout.validate(&inputs).is_ok());

        let small = sample_image_bytes(ImageFormat::Png, 1, 4096);
        let wide = sample_image_bytes(ImageFormat::Png, 1280, 1);
        let req = style_request(
            StyleRuleIntent::KeepMatching,
            vec![wide, small.clone(), small.clone()],
            vec![small.clone(), small],
        );
        let jpeg = prepare_style_analysis_jpeg(&req, &StyleCancelToken::default()).unwrap();
        let image = image::load_from_memory(&jpeg).unwrap();
        assert_eq!(image.width(), layout.canvas_width);
        assert_eq!(image.height(), layout.canvas_height);
        assert!(image.height() <= 3200);
        assert!(image.width() as u64 * image.height() as u64 <= 4_000_000);
    }

    #[test]
    fn style_analyzer_stitch_tiny_axis_blocks_stay_in_bounds() {
        for (width, height) in [(4096, 1), (1, 4096)] {
            let inputs = vec![StyleStitchInput {
                label: "SAMPLE-1",
                width,
                height,
            }];
            let layout = compute_style_stitch_layout(&inputs).unwrap();
            assert!(layout.canvas_width <= MAX_STYLE_STITCH_WIDTH);
            assert!(layout.canvas_height <= MAX_STYLE_STITCH_HEIGHT);
            assert!(
                layout.canvas_width as u64 * layout.canvas_height as u64 <= MAX_STYLE_SAMPLE_PIXELS
            );
            assert!(layout.validate(&inputs).is_ok());
            assert!(layout.label_min_width <= layout.canvas_width);
            let item = layout.items[0];
            assert!(item.width >= 1 && item.height >= 1);
            assert!(item.image_x.saturating_add(item.width) <= layout.canvas_width);
            assert!(item.image_y.saturating_add(item.height) <= layout.canvas_height);
            assert!(
                item.banner_y + STYLE_LABEL_BANNER_HEIGHT <= layout.canvas_height,
                "标签超出最终画布"
            );
            let mut canvas =
                RgbImage::from_pixel(layout.canvas_width, layout.canvas_height, Rgb([0, 0, 0]));
            assert!(draw_style_label(
                &mut canvas,
                0,
                item.banner_y,
                layout.canvas_width,
                STYLE_LABEL_BANNER_HEIGHT,
                "SAMPLE-1",
                Rgb([255, 255, 255]),
            ));
        }
    }

    #[tokio::test]
    async fn style_analyzer_cancel_returns_during_preprocessing_before_send() {
        let server = start_mock(|_, _| {
            (
                200,
                vec![],
                style_chat_response(&style_payload_json(true, "花体", "", "")),
            )
        })
        .await;
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig::default(),
        )
        .unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let hook = move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        };
        let future = client.analyze_region_style_rule_with_cancel_and_hook(
            style_request(StyleRuleIntent::KeepMatching, vec![sample_png()], vec![]),
            move || flag.load(Ordering::SeqCst),
            hook,
        );
        tokio::pin!(future);
        tokio::select! {
            entered = entered_rx => {
                entered.expect("应收到预处理进入信号");
            }
            result = future.as_mut() => panic!("预处理未卡住就返回：{result:?}"),
        }
        cancelled.store(true, Ordering::SeqCst);
        let outcome = tokio::time::timeout(Duration::from_secs(2), future.as_mut())
            .await
            .expect("取消后应立即返回，不应等待阻塞预处理结束");
        assert!(
            matches!(outcome, Err(OcrError::Cancelled)),
            "实际：{outcome:?}"
        );
        assert_eq!(server.hits.load(Ordering::SeqCst), 0);
        let _ = release_tx.send(());
    }

    #[tokio::test]
    async fn style_analyzer_cancel_preempts_preprocess_media_error() {
        let server = start_mock(|_, _| {
            (
                200,
                vec![],
                style_chat_response(&style_payload_json(true, "花体", "", "")),
            )
        })
        .await;
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig::default(),
        )
        .unwrap();
        let corrupt = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x11, 0x22, 0x33];
        let make_request =
            || style_request(StyleRuleIntent::KeepMatching, vec![corrupt.clone()], vec![]);
        let baseline =
            prepare_style_analysis_jpeg(&make_request(), &StyleCancelToken::default()).unwrap_err();
        assert!(
            matches!(baseline, OcrError::Media(_)),
            "损坏 JPEG 应返回 Media，实际：{baseline:?}"
        );

        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let hook = move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        };
        let future = client.analyze_region_style_rule_with_cancel_and_hook(
            make_request(),
            move || flag.load(Ordering::SeqCst),
            hook,
        );
        tokio::pin!(future);
        tokio::select! {
            entered = entered_rx => {
                entered.expect("应收到预处理进入信号");
            }
            result = future.as_mut() => panic!("预处理未卡住就返回：{result:?}"),
        }
        cancelled.store(true, Ordering::SeqCst);
        release_tx.send(()).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(2), future.as_mut())
            .await
            .expect("已取消时应立即返回而不是等待 Media 错误");
        assert!(
            matches!(outcome, Err(OcrError::Cancelled)),
            "已取消时 Media 错误不得抢先返回：{outcome:?}"
        );
        assert_eq!(server.hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn style_analyzer_supports_bare_and_fenced_json_and_symmetric_rules() {
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured = bodies.clone();
        let visual = "倾斜连笔的花写字体，白色字芯配柔和暗色外发光阴影";
        let contrast = "端正规整的无衬线黑体印刷字，白芯配紧贴硬黑描边";
        let bare = style_payload_json(true, visual, contrast, "");
        let fenced = format!("```json\n{bare}\n```");
        let server = start_mock(move |index, body| {
            captured.lock().unwrap().push(body.to_string());
            let content = if index == 1 {
                bare.clone()
            } else {
                fenced.clone()
            };
            (200, vec![], style_chat_response(&content))
        })
        .await;
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig::default(),
        )
        .unwrap();

        let keep = client
            .analyze_region_style_rule(style_request(
                StyleRuleIntent::KeepMatching,
                vec![sample_png(), sample_image_bytes(ImageFormat::WebP, 32, 32)],
                vec![sample_image_bytes(ImageFormat::Png, 80, 40)],
            ))
            .await
            .unwrap();
        assert!(keep.usable);
        assert_eq!(keep.visual_traits, visual);
        assert_eq!(keep.contrast_traits, contrast);
        assert!(keep.warning.is_empty());
        assert!(keep.auto_apply);
        let keep_rule = keep.keep_style_rule.clone().unwrap();
        assert_eq!(keep.style_rule.as_deref(), Some(keep_rule.as_str()));
        assert!(keep_rule.contains("仅保留视觉样式明显匹配"));
        assert!(keep_rule.contains(visual));
        let keep_exclude = keep.exclude_style_rule.clone().unwrap();
        assert!(keep_exclude.contains("忽略符合以下视觉样式特征"));
        assert!(keep_exclude.contains(visual));
        assert!(keep_exclude.contains(contrast));

        let exclude = client
            .analyze_region_style_rule(style_request(
                StyleRuleIntent::ExcludeMatching,
                vec![sample_png()],
                vec![],
            ))
            .await
            .unwrap();
        assert!(exclude.usable);
        assert!(exclude.auto_apply);
        let exclude_rule = exclude.exclude_style_rule.clone().unwrap();
        assert_eq!(exclude.style_rule.as_deref(), Some(exclude_rule.as_str()));
        assert!(exclude_rule.contains("忽略符合以下视觉样式特征"));
        assert!(exclude_rule.contains(visual));
        assert!(exclude_rule.contains(contrast));
        let exclude_keep = exclude.keep_style_rule.clone().unwrap();
        assert!(exclude_keep.contains("仅保留视觉样式明显匹配"));
        assert!(exclude_keep.contains(visual));

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        let first: Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(
            first["messages"][0]["content"].as_str().unwrap(),
            prompt::STYLE_ANALYZER_SYSTEM_PROMPT
        );
        let user_text = first["messages"][1]["content"][0]["text"].as_str().unwrap();
        assert!(user_text.contains("SAMPLE-1..SAMPLE-2"), "{user_text}");
        assert!(user_text.contains("CONTRAST-1..CONTRAST-1"), "{user_text}");
        assert!(user_text.contains("仅识别并保留"), "{user_text}");
        assert!(
            !bodies[0].contains("本批共 "),
            "分析器不得复用 OCR Prompt 模板"
        );

        let data_url = first["messages"][1]["content"][1]["image_url"]["url"]
            .as_str()
            .unwrap();
        let b64 = data_url
            .strip_prefix("data:image/jpeg;base64,")
            .expect("分析图应为 JPEG data URL");
        let jpeg = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        let image = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        assert!(image.width() <= MAX_STYLE_STITCH_WIDTH);
        assert!(image.height() <= MAX_STYLE_STITCH_HEIGHT);
        assert!(image.width() >= 80);
        let top = image.get_pixel(0, 0).0;
        assert!(
            top[2] > top[0].saturating_add(20),
            "SAMPLE 横幅应为独立蓝色纯色条：{top:?}"
        );
        let contrast_y = STYLE_LABEL_BANNER_HEIGHT + 48 + STYLE_LABEL_BANNER_HEIGHT + 32;
        let contrast_px = image.get_pixel(0, contrast_y).0;
        assert!(
            contrast_px[0] > contrast_px[2].saturating_add(20),
            "CONTRAST 横幅应为独立暖色纯色条：{contrast_px:?}"
        );
        let white_pixels = (0..STYLE_LABEL_BANNER_HEIGHT)
            .flat_map(|y| (0..image.width()).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let p = image.get_pixel(x, y).0;
                p[0] > 200 && p[1] > 200 && p[2] > 200
            })
            .count();
        assert!(white_pixels > 0, "分析横幅必须绘制清晰标签文字");
    }

    #[tokio::test]
    async fn style_analyzer_response_format_downgrade_removes_extra_body_conflict() {
        let mut extra = serde_json::Map::new();
        extra.insert(
            "response_format".into(),
            serde_json::json!({"type": "text"}),
        );
        extra.insert("custom_flag".into(), serde_json::json!(7));
        let api = ApiConfig {
            extra_body: Some(extra.clone()),
            ..api_for("http://127.0.0.1:9")
        };
        let without_json = build_style_analyze_request(
            &api,
            b"jpeg",
            StyleRuleIntent::ExcludeMatching,
            1,
            0,
            false,
            false,
        );
        assert!(without_json.get("response_format").is_none());
        assert_eq!(without_json["custom_flag"], serde_json::json!(7));
        let with_json = build_style_analyze_request(
            &api,
            b"jpeg",
            StyleRuleIntent::ExcludeMatching,
            1,
            0,
            true,
            false,
        );
        assert_eq!(with_json["response_format"]["type"], "json_object");

        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured = bodies.clone();
        let content = style_payload_json(true, "倾斜花体", "", "");
        let server = start_mock(move |index, body| {
            captured.lock().unwrap().push(body.to_string());
            if index == 1 {
                (
                    400,
                    vec![],
                    r#"{"error":{"message":"response_format json_object is unsupported"}}"#.into(),
                )
            } else {
                (200, vec![], style_chat_response(&content))
            }
        })
        .await;
        let client = VlmClient::new(
            ApiConfig {
                extra_body: Some(extra),
                ..api_for(&server.base)
            },
            RetryConfig::fast(),
            StitchConfig::default(),
        )
        .unwrap();
        let first = client
            .analyze_region_style_rule(style_request(
                StyleRuleIntent::ExcludeMatching,
                vec![sample_png()],
                vec![],
            ))
            .await
            .unwrap();
        assert!(first.usable);
        let second = client
            .analyze_region_style_rule(style_request(
                StyleRuleIntent::ExcludeMatching,
                vec![sample_png()],
                vec![],
            ))
            .await
            .unwrap();
        assert!(second.usable);
        assert_eq!(server.hits.load(Ordering::SeqCst), 3);
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 3);
        let first_body: Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(first_body["response_format"]["type"], "json_object");
        assert_eq!(first_body["custom_flag"], serde_json::json!(7));
        for body in bodies.iter() {
            assert!(
                body.contains("影视字幕视觉样式分析器"),
                "分析请求必须始终使用独立分析 Prompt"
            );
            assert!(!body.contains("本批共 "), "不得回退到 OCR Prompt");
            assert!(body.contains("custom_flag"));
        }
        for body in bodies.iter().skip(1) {
            let value: Value = serde_json::from_str(body).unwrap();
            assert!(value.get("response_format").is_none(), "{body}");
        }
    }

    #[tokio::test]
    async fn style_analyzer_strict_json_and_boundary_outcomes() {
        let visual = "倾斜连笔的花写字体";
        let cases: Vec<(String, std::result::Result<(), OcrError>)> = vec![
            (
                format!("分析结果：{}", style_payload_json(true, visual, "", "")),
                Err(OcrError::Parse("prose".into())),
            ),
            (
                format!(
                    "```json\n{}\n```\n补充说明",
                    style_payload_json(true, visual, "", "")
                ),
                Err(OcrError::Parse("trailing".into())),
            ),
            (
                format!("[{}]", style_payload_json(true, visual, "", "")),
                Err(OcrError::Parse("array".into())),
            ),
            (style_payload_json(false, visual, "", ""), Ok(())),
            (style_payload_json(true, "   ", "", ""), Ok(())),
            (
                style_payload_json(true, visual, "常规印刷体", "样本与对比图视觉接近，难以区分"),
                Ok(()),
            ),
            (
                style_payload_json(
                    true,
                    &"字".repeat(crate::types::MAX_STYLE_RULE_CHARS),
                    "",
                    "",
                ),
                Err(OcrError::Parse("overlong".into())),
            ),
            (
                style_payload_json(true, "花体\u{202E}", "", ""),
                Err(OcrError::Parse("control".into())),
            ),
        ];
        let queue: std::collections::VecDeque<String> =
            cases.iter().map(|(payload, _)| payload.clone()).collect();
        let queue = Arc::new(std::sync::Mutex::new(queue));
        let handler_queue = queue.clone();
        let server = start_mock(move |_, _| {
            let payload = handler_queue
                .lock()
                .unwrap()
                .pop_front()
                .expect("mock 响应队列耗尽");
            (200, vec![], style_chat_response(&payload))
        })
        .await;
        let client = VlmClient::new(
            api_for(&server.base),
            RetryConfig::fast(),
            StitchConfig::default(),
        )
        .unwrap();
        for (index, (_, expected)) in cases.iter().enumerate() {
            let req = style_request(StyleRuleIntent::KeepMatching, vec![sample_png()], vec![]);
            let result = client.analyze_region_style_rule(req).await;
            match (index, expected) {
                (0..=2, Err(OcrError::Parse(_))) => {
                    assert!(matches!(result, Err(OcrError::Parse(_))), "case {index}");
                }
                (3, Ok(())) => {
                    let r = result.unwrap();
                    assert!(!r.usable, "case 3");
                    assert!(!r.auto_apply);
                    assert!(r.style_rule.is_none());
                    assert!(r.exclude_style_rule.is_none());
                    assert!(r.keep_style_rule.is_none());
                    assert!(!r.warning.is_empty(), "usable=false 应补充中文说明");
                }
                (4, Ok(())) => {
                    let r = result.unwrap();
                    assert!(!r.usable, "空 visual_traits 必须降级为不可用");
                    assert!(!r.auto_apply);
                    assert!(r.style_rule.is_none());
                    assert!(!r.warning.is_empty());
                }
                (5, Ok(())) => {
                    let r = result.unwrap();
                    assert!(r.usable, "含 warning 仍可用但不自动套用");
                    assert!(!r.auto_apply, "warning 非空时绝不自动套用");
                    assert!(r.warning.contains("难以区分"));
                    assert!(r.style_rule.is_some());
                    assert!(r.exclude_style_rule.is_some());
                    assert!(r.keep_style_rule.is_some());
                }
                (6 | 7, Err(OcrError::Parse(_))) => {
                    assert!(matches!(result, Err(OcrError::Parse(_))), "case {index}");
                }
                _ => panic!("未覆盖 case {index}"),
            }
        }
        assert!(queue.lock().unwrap().is_empty());
    }

    fn parse_error_message(err: OcrError) -> String {
        match err {
            OcrError::Parse(msg) => msg,
            other => panic!("期望 OcrError::Parse，实际：{other:?}"),
        }
    }

    fn analyze_raw_style_content(raw_content: &str) -> Result<StyleRuleAnalyzeResult> {
        let payload = parse_style_analyze_payload(raw_content)?;
        finalize_style_analyze_result(StyleRuleIntent::KeepMatching, payload)
    }

    #[test]
    fn style_analyzer_validates_raw_traits_before_trim_and_unusable_short_circuit() {
        let visual_err = analyze_raw_style_content(&style_payload_json(true, "\t花体", "", ""))
            .expect_err("首尾 TAB 不得被 trim 掩盖");
        let msg = parse_error_message(visual_err);
        assert!(msg.contains("visual_traits"), "{msg}");
        assert!(msg.contains("U+0009"), "{msg}");

        let contrast_err =
            analyze_raw_style_content(&style_payload_json(false, "花体", "印刷体\u{0000}", ""))
                .expect_err("usable=false 也不得跳过 contrast_traits 校验");
        let msg = parse_error_message(contrast_err);
        assert!(msg.contains("contrast_traits"), "{msg}");
        assert!(msg.contains("U+0000"), "{msg}");

        let blank = analyze_raw_style_content(&style_payload_json(true, "   ", "", ""))
            .expect("合法纯空白 visual_traits 应返回不可用结果");
        assert!(!blank.usable);
        assert!(!blank.auto_apply);
        assert!(blank.style_rule.is_none());

        let normalized =
            analyze_raw_style_content(&style_payload_json(true, " 花体 ", " 印刷体 ", ""))
                .expect("规范化后的特征应可用");
        assert_eq!(normalized.visual_traits, "花体");
        assert_eq!(normalized.contrast_traits, "印刷体");
        assert!(normalized.usable);
        assert!(normalized.auto_apply);
    }

    #[test]
    fn style_analyzer_rejects_inline_fence_and_strict_contract_violations() {
        let valid = style_payload_json(true, "花体", "", "");

        let fenced = format!("```json\n{valid}\n```");
        let ok = analyze_raw_style_content(&fenced).expect("合法完整围栏应通过");
        assert!(ok.usable);
        assert!(ok.auto_apply);

        let inline_close = format!("```json\n{valid}```");
        let err = analyze_raw_style_content(&inline_close).expect_err("闭合围栏须独占一行");
        let msg = parse_error_message(err);
        assert!(msg.contains("闭合"), "{msg}");

        let null_warning =
            r#"{"usable":true,"visual_traits":"花体","contrast_traits":"","warning":null}"#;
        assert!(matches!(
            analyze_raw_style_content(null_warning),
            Err(OcrError::Parse(_))
        ));

        let missing_warning = r#"{"usable":true,"visual_traits":"花体","contrast_traits":""}"#;
        assert!(matches!(
            analyze_raw_style_content(missing_warning),
            Err(OcrError::Parse(_))
        ));

        let duplicate_warning = r#"{"usable":true,"visual_traits":"花体","contrast_traits":"","warning":"需注意","warning":""}"#;
        let err = analyze_raw_style_content(duplicate_warning).expect_err("重复键必须拒绝");
        let msg = parse_error_message(err);
        assert!(msg.contains("重复"), "{msg}");

        let missing_contrast = r#"{"usable":true,"visual_traits":"花体","warning":""}"#;
        assert!(matches!(
            analyze_raw_style_content(missing_contrast),
            Err(OcrError::Parse(_))
        ));

        let null_contrast =
            r#"{"usable":true,"visual_traits":"花体","contrast_traits":null,"warning":""}"#;
        assert!(matches!(
            analyze_raw_style_content(null_contrast),
            Err(OcrError::Parse(_))
        ));

        let unknown_field = r#"{"usable":true,"visual_traits":"花体","contrast_traits":"","warning":"","extra":null}"#;
        let err = analyze_raw_style_content(unknown_field).expect_err("未知顶层字段必须拒绝");
        let msg = parse_error_message(err);
        assert!(msg.contains("extra"), "{msg}");

        let without_extra =
            r#"{"usable":true,"visual_traits":"花体","contrast_traits":"","warning":""}"#;
        let ok = analyze_raw_style_content(without_extra).expect("去掉 extra 后应通过");
        assert!(ok.usable);
        assert!(ok.auto_apply);
    }
}
