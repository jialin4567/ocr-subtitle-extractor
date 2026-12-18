//! 基于 `tract-onnx` 的轻量行级语种分类器（PP-OCRv6_tiny_rec）。
//!
//! 仅用于对文本框（`TextBox`）进行行级语种归类（`Zh` / `En` / `Foreign` / `Neutral`）
//! 及多帧带级投票聚合，不替代高精度 VLM 字幕识别。
//!
//! 模型与词表通过 `include_bytes!` / `include_str!` 内嵌，运行时使用单个动态符号宽度
//! `TDim::Sym` 可运行计划复用所有宽度，通过 `OnceLock` 懒加载以保持零启动开销。

use std::io::Cursor;
use std::sync::{Arc, OnceLock};

use tract_onnx::prelude::*;

use crate::auto_roi::TextBox;
use crate::error::{OcrError, Result};
use crate::text_detector::validate_rgb;
use crate::types::{OcrMode, OCR_FAILED_MARKER};

/// 内嵌的轻量识别模型（`PaddlePaddle/PP-OCRv6_tiny_rec_onnx`，4,462,639 bytes）。
const DEFAULT_REC_MODEL_BYTES: &[u8] = include_bytes!("../assets/models/ppocrv6_tiny_rec.onnx");
/// 内嵌的 PaddleOCR 字符词表（6,904 行，每行 1 个字符）。
const DEFAULT_REC_DICT_STR: &str = include_str!("../assets/models/ppocrv6_tiny_rec_dict.txt");

#[cfg(test)]
const DEFAULT_REC_MODEL_SHA256: &str =
    "9ef676d6ed3c88256a2d92c640c44f25b0c40947e111b14b8be8f594091563e6";
#[cfg(test)]
const DEFAULT_REC_MODEL_BYTES_LEN: usize = 4_462_639;
#[cfg(test)]
const DEFAULT_REC_DICT_SHA256: &str =
    "c5cbe34ef40c29c4df07ed012bf96569cb69a2d2a01a07027e9f13cb832bd9cd";

/// 预期总类别数：`1 (blank) + 6904 (dict) + 1 (' ') == 6906`。
const EXPECTED_NUM_CLASSES: usize = 6906;

const REC_INPUT_HEIGHT: usize = 48;
const REC_MIN_WIDTH: usize = 32;
const REC_MAX_WIDTH: usize = 960;
const CROP_PAD_HEIGHT_RATIO: f32 = 0.08;
const CROP_MIN_PAD_PX: f32 = 2.0;

type SymbolicPlan = RunnableModel<TypedFact, Box<dyn TypedOp>>;

/// 单行文本语种归类标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineScript {
    /// 中文（或高置信中文为主）。
    Zh,
    /// 英文（ASCII 字母为主）。
    En,
    /// 其他外语（如韩文、日文假名等；在 PP-OCRv6 中文+英文词表下常产出低置信乱码或空解码）。
    Foreign,
    /// 纯数字/标点/空格（如时间戳、页码等中性行）。
    Neutral,
}

impl LineScript {
    /// 映射到 `DetectedBand.detected_language` 存储字符串。
    pub fn as_detected_language(self) -> Option<&'static str> {
        match self {
            Self::Zh => Some("zh"),
            Self::En => Some("en"),
            Self::Foreign => Some("foreign"),
            Self::Neutral => None,
        }
    }

    /// 判定该语种标签是否匹配用户指定的识别模式。
    pub fn matches_mode(self, mode: OcrMode) -> bool {
        match mode {
            OcrMode::Auto | OcrMode::Bilingual => true,
            OcrMode::Zh => matches!(self, Self::Zh),
            OcrMode::En => matches!(self, Self::En | Self::Foreign),
        }
    }
}

/// 单行语种分类结果明细。
#[derive(Debug, Clone, PartialEq)]
pub struct LineScriptResult {
    pub script: LineScript,
    pub confidence: f32,
    pub decoded_text: String,
    pub zh_count: usize,
    pub zh_mean_conf: f32,
    pub en_count: usize,
    pub en_mean_conf: f32,
    pub digit_punct_count: usize,
}

/// 行级语种分类器抽象（便于后续接入原生后端或单元测试 Mock）。
pub trait TextLineClassifier: Send + Sync {
    fn classify_line(
        &self,
        rgb: &[u8],
        width: u32,
        height: u32,
        box_norm: &TextBox,
    ) -> Result<LineScriptResult>;
}

/// CTC 解码后的字符统计信息（供纯函数分类规则与单测使用）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DecodedLineStats {
    pub total_count: usize,
    pub mean_conf: f32,
    pub zh_count: usize,
    pub zh_mean_conf: f32,
    pub zh_high_count: usize,
    pub en_count: usize,
    pub en_mean_conf: f32,
    pub digit_punct_count: usize,
}

/// 纯 Rust 行级语种分类器：内嵌 PP-OCRv6_tiny_rec ONNX + tract-onnx 动态宽度推理。
pub struct TractLineClassifier {
    plan: Arc<SymbolicPlan>,
    char_table: Vec<char>,
}

impl TractLineClassifier {
    /// 构建分类器实例：加载词表并编译单一动态符号宽度 `[1, 3, 48, W]` 运行计划。
    pub fn new() -> Result<Self> {
        let char_table = load_char_table(DEFAULT_REC_DICT_STR)?;
        let mut cursor = Cursor::new(DEFAULT_REC_MODEL_BYTES);
        let mut model = tract_onnx::onnx()
            .with_ignore_value_info(true)
            .model_for_read(&mut cursor)
            .map_err(|e| OcrError::Parse(format!("语种识别模型解析失败：{e}")))?;

        let w_sym = model.symbols.sym("W");
        model
            .set_input_fact(
                0,
                InferenceFact::dt_shape(
                    f32::datum_type(),
                    tvec![
                        1.into(),
                        3.into(),
                        (REC_INPUT_HEIGHT as i64).into(),
                        TDim::Sym(w_sym)
                    ],
                ),
            )
            .map_err(|e| OcrError::Parse(format!("语种识别模型输入形状设置失败：{e}")))?;

        let plan = model
            .into_optimized()
            .map_err(|e| OcrError::Parse(format!("语种识别模型优化失败：{e}")))?
            .into_runnable()
            .map_err(|e| OcrError::Parse(format!("语种识别模型编译失败：{e}")))?;

        Ok(Self { plan, char_table })
    }

    /// 进程级懒加载单例，首次调用时初始化并缓存编译后的符号计划。
    pub fn global() -> Result<&'static Self> {
        static GLOBAL: OnceLock<std::result::Result<TractLineClassifier, String>> = OnceLock::new();
        let entry = GLOBAL.get_or_init(|| Self::new().map_err(|e| e.to_string()));
        match entry {
            Ok(clf) => Ok(clf),
            Err(msg) => Err(OcrError::Parse(msg.clone())),
        }
    }
}

impl TextLineClassifier for TractLineClassifier {
    fn classify_line(
        &self,
        rgb: &[u8],
        width: u32,
        height: u32,
        box_norm: &TextBox,
    ) -> Result<LineScriptResult> {
        if width == 0 || height == 0 {
            return Err(OcrError::Config("图像宽高不能为 0".into()));
        }
        validate_rgb(rgb, width, height)?;

        let Some((input, target_w)) = preprocess_line_crop(rgb, width, height, box_norm) else {
            return Ok(result_from_decoded(&[]));
        };

        let array =
            tract_ndarray::Array4::<f32>::from_shape_vec((1, 3, REC_INPUT_HEIGHT, target_w), input)
                .map_err(|e| OcrError::Config(format!("语种识别输入张量形状错误：{e}")))?;

        let outputs = self
            .plan
            .run(tvec!(array.into_tensor().into()))
            .map_err(|e| OcrError::Parse(format!("语种识别推理失败：{e}")))?;
        let output = outputs
            .first()
            .ok_or_else(|| OcrError::Parse("语种识别模型未返回输出".into()))?;
        let view = output
            .to_plain_array_view::<f32>()
            .map_err(|e| OcrError::Parse(format!("语种识别输出类型错误：{e}")))?;
        let shape = view.shape();
        if shape.len() != 3 || shape[0] != 1 || shape[2] != self.char_table.len() {
            return Err(OcrError::Parse(format!(
                "语种识别输出形状异常：{shape:?}，期望 [1, T, {}]",
                self.char_table.len()
            )));
        }

        let t_steps = shape[1];
        let c_dim = shape[2];
        let probs: Vec<f32> = match view.as_slice() {
            Some(slice) => slice.to_vec(),
            None => view.iter().copied().collect(),
        };

        let decoded = ctc_greedy_decode(&probs, t_steps, c_dim, &self.char_table);
        Ok(result_from_decoded(&decoded))
    }
}

/// 解析词表文本并按 PaddleOCR `CTCLabelDecode` 约定补齐 blank(`0`) 与末尾空格(`dict.len() + 1`)。
fn load_char_table(dict_str: &str) -> Result<Vec<char>> {
    let mut table = Vec::with_capacity(EXPECTED_NUM_CLASSES);
    table.push('\0'); // index 0 = CTC blank
    for line in dict_str.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let mut chars = line.chars();
        let ch = chars
            .next()
            .ok_or_else(|| OcrError::Parse("语种识别词表存在空字符行".into()))?;
        if chars.next().is_some() {
            return Err(OcrError::Parse(format!(
                "语种识别词表行包含多个字符：{line:?}"
            )));
        }
        table.push(ch);
    }
    table.push(' '); // index dict.len() + 1 = trailing space
    if table.len() != EXPECTED_NUM_CLASSES {
        return Err(OcrError::Parse(format!(
            "语种识别词表类别数异常：实际 {}，期望 {}",
            table.len(),
            EXPECTED_NUM_CLASSES
        )));
    }
    Ok(table)
}

/// 裁剪单行文本框并按固定高 `48` 等比缩放、右补零到 8 的倍数（`[32, 960]`），
/// 按 BGR 顺序及 `(x / 255.0 - 0.5) / 0.5` 归一化输出 CHW float32。
fn preprocess_line_crop(
    rgb: &[u8],
    width: u32,
    height: u32,
    box_norm: &TextBox,
) -> Option<(Vec<f32>, usize)> {
    if !box_norm.x.is_finite()
        || !box_norm.y.is_finite()
        || !box_norm.w.is_finite()
        || !box_norm.h.is_finite()
    {
        return None;
    }

    let bx0 = box_norm.x.clamp(0.0, 1.0);
    let by0 = box_norm.y.clamp(0.0, 1.0);
    let bx1 = (box_norm.x + box_norm.w).clamp(0.0, 1.0);
    let by1 = (box_norm.y + box_norm.h).clamp(0.0, 1.0);
    if bx1 <= bx0 || by1 <= by0 {
        return None;
    }

    let img_w = width as i32;
    let img_h = height as i32;
    let raw_x0 = (bx0 * width as f32).round();
    let raw_y0 = (by0 * height as f32).round();
    let raw_x1 = (bx1 * width as f32).round();
    let raw_y1 = (by1 * height as f32).round();
    let box_h_px = (raw_y1 - raw_y0).max(1.0);
    let pad = (box_h_px * CROP_PAD_HEIGHT_RATIO)
        .round()
        .max(CROP_MIN_PAD_PX) as i32;

    let x0 = (raw_x0 as i32 - pad).clamp(0, img_w - 1) as usize;
    let y0 = (raw_y0 as i32 - pad).clamp(0, img_h - 1) as usize;
    let x1 = (raw_x1 as i32 + pad).clamp(x0 as i32 + 1, img_w) as usize;
    let y1 = (raw_y1 as i32 + pad).clamp(y0 as i32 + 1, img_h) as usize;

    let crop_w = x1 - x0;
    let crop_h = y1 - y0;
    let ratio = crop_w as f32 / crop_h as f32;
    let scaled_w = ((REC_INPUT_HEIGHT as f32 * ratio).ceil() as usize).clamp(1, REC_MAX_WIDTH);
    let target_w = scaled_w
        .div_ceil(8)
        .saturating_mul(8)
        .clamp(REC_MIN_WIDTH, REC_MAX_WIDTH);

    let plane = REC_INPUT_HEIGHT * target_w;
    // 归一化后右侧补 0（对应中性灰 127.5），与 PaddleOCR RecResizeImg 保持一致。
    let mut out = vec![0.0f32; 3 * plane];
    let src_stride = width as usize;

    let scale_x = crop_w as f32 / scaled_w as f32;
    let scale_y = crop_h as f32 / REC_INPUT_HEIGHT as f32;
    let max_cx = (crop_w - 1) as f32;
    let max_cy = (crop_h - 1) as f32;

    for dy in 0..REC_INPUT_HEIGHT {
        let fy = if crop_h == 1 {
            0.0
        } else {
            ((dy as f32 + 0.5) * scale_y - 0.5).clamp(0.0, max_cy)
        };
        let cy0 = fy.floor() as usize;
        let cy1 = (cy0 + 1).min(crop_h - 1);
        let wy = fy - cy0 as f32;
        let sy0 = y0 + cy0;
        let sy1 = y0 + cy1;

        for dx in 0..scaled_w {
            let fx = if crop_w == 1 {
                0.0
            } else {
                ((dx as f32 + 0.5) * scale_x - 0.5).clamp(0.0, max_cx)
            };
            let cx0 = fx.floor() as usize;
            let cx1 = (cx0 + 1).min(crop_w - 1);
            let wx = fx - cx0 as f32;
            let sx0 = x0 + cx0;
            let sx1 = x0 + cx1;

            let i00 = (sy0 * src_stride + sx0) * 3;
            let i10 = (sy0 * src_stride + sx1) * 3;
            let i01 = (sy1 * src_stride + sx0) * 3;
            let i11 = (sy1 * src_stride + sx1) * 3;

            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;

            let r = rgb[i00] as f32 * w00
                + rgb[i10] as f32 * w10
                + rgb[i01] as f32 * w01
                + rgb[i11] as f32 * w11;
            let g = rgb[i00 + 1] as f32 * w00
                + rgb[i10 + 1] as f32 * w10
                + rgb[i01 + 1] as f32 * w01
                + rgb[i11 + 1] as f32 * w11;
            let b = rgb[i00 + 2] as f32 * w00
                + rgb[i10 + 2] as f32 * w10
                + rgb[i01 + 2] as f32 * w01
                + rgb[i11 + 2] as f32 * w11;

            let idx = dy * target_w + dx;
            out[idx] = (b / 255.0 - 0.5) / 0.5;
            out[plane + idx] = (g / 255.0 - 0.5) / 0.5;
            out[2 * plane + idx] = (r / 255.0 - 0.5) / 0.5;
        }
    }

    Some((out, target_w))
}

/// CTC greedy 解码：去重连续相同 index 并跳过 blank(`0`)。
fn ctc_greedy_decode(
    probs: &[f32],
    t_steps: usize,
    c_dim: usize,
    char_table: &[char],
) -> Vec<(char, f32)> {
    let mut decoded = Vec::new();
    let mut prev_idx: Option<usize> = None;

    for t in 0..t_steps {
        let row = &probs[t * c_dim..(t + 1) * c_dim];
        let mut best_idx = 0usize;
        let mut best_prob = f32::NEG_INFINITY;
        for (i, &p) in row.iter().enumerate() {
            if p > best_prob {
                best_prob = p;
                best_idx = i;
            }
        }
        if best_idx != 0 && prev_idx != Some(best_idx) {
            let ch = char_table.get(best_idx).copied().unwrap_or('?');
            decoded.push((ch, best_prob));
        }
        prev_idx = Some(best_idx);
    }

    decoded
}

fn is_zh_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{F900}'..='\u{FAFF}'
    )
}

fn is_en_char(ch: char) -> bool {
    ch.is_ascii_alphabetic()
}

fn is_digit_punct_space(ch: char) -> bool {
    ch.is_ascii_digit()
        || ch.is_ascii_punctuation()
        || ch.is_whitespace()
        || matches!(
            ch,
            '０'..='９'
                | '￥'
                | '\u{2000}'..='\u{206F}'
                | '\u{3000}'..='\u{303F}'
                | '\u{FF01}'..='\u{FF0F}'
                | '\u{FF1A}'..='\u{FF20}'
                | '\u{FF3B}'..='\u{FF40}'
                | '\u{FF5B}'..='\u{FF65}'
        )
}

fn result_from_decoded(decoded: &[(char, f32)]) -> LineScriptResult {
    let mut decoded_text = String::with_capacity(decoded.len() * 3);
    let mut total_conf_sum = 0.0f32;
    let mut zh_count = 0usize;
    let mut zh_conf_sum = 0.0f32;
    let mut zh_high_count = 0usize;
    let mut en_count = 0usize;
    let mut en_conf_sum = 0.0f32;
    let mut digit_punct_count = 0usize;

    for &(ch, conf) in decoded {
        decoded_text.push(ch);
        total_conf_sum += conf;
        if is_zh_char(ch) {
            zh_count += 1;
            zh_conf_sum += conf;
            if conf >= 0.85 {
                zh_high_count += 1;
            }
        } else if is_en_char(ch) {
            en_count += 1;
            en_conf_sum += conf;
        } else if is_digit_punct_space(ch) {
            digit_punct_count += 1;
        }
    }

    let total_count = decoded.len();
    let stats = DecodedLineStats {
        total_count,
        mean_conf: if total_count > 0 {
            total_conf_sum / total_count as f32
        } else {
            0.0
        },
        zh_count,
        zh_mean_conf: if zh_count > 0 {
            zh_conf_sum / zh_count as f32
        } else {
            0.0
        },
        zh_high_count,
        en_count,
        en_mean_conf: if en_count > 0 {
            en_conf_sum / en_count as f32
        } else {
            0.0
        },
        digit_punct_count,
    };

    let (script, confidence) = classify_from_stats(&stats);
    LineScriptResult {
        script,
        confidence,
        decoded_text,
        zh_count: stats.zh_count,
        zh_mean_conf: stats.zh_mean_conf,
        en_count: stats.en_count,
        en_mean_conf: stats.en_mean_conf,
        digit_punct_count: stats.digit_punct_count,
    }
}

/// 纯函数分类规则：根据字符分布与置信度判定行级语种与分类置信度。
pub fn classify_from_stats(stats: &DecodedLineStats) -> (LineScript, f32) {
    let is_zh = (stats.zh_count >= 2
        && stats.zh_mean_conf >= 0.84
        && (stats.mean_conf >= 0.78 || stats.zh_high_count >= 2))
        || (stats.zh_count == 1 && stats.zh_mean_conf >= 0.90 && stats.en_count == 0);
    if is_zh {
        return (LineScript::Zh, stats.zh_mean_conf.clamp(0.0, 1.0));
    }

    if stats.en_count >= 2 && stats.en_mean_conf >= 0.80 && stats.en_count >= stats.zh_count {
        return (LineScript::En, stats.en_mean_conf.clamp(0.0, 1.0));
    }

    if stats.zh_count == 0
        && stats.en_count == 0
        && stats.digit_punct_count >= 1
        && stats.mean_conf >= 0.80
    {
        return (LineScript::Neutral, stats.mean_conf.clamp(0.0, 1.0));
    }

    let foreign_conf = if stats.total_count == 0 {
        0.65
    } else {
        (1.0 - stats
            .zh_mean_conf
            .max(stats.en_mean_conf)
            .max(stats.mean_conf * 0.5))
        .clamp(0.50, 0.95)
    };
    (LineScript::Foreign, foreign_conf)
}

/// 多帧带级语种投票聚合纯函数。
///
/// 优先保留高置信有效语种：
/// - 若全部样本均为 `Neutral`（或空切片），返回 `Neutral`；
/// - 若非中性样本中 `Zh` 占比 ≥ 40% 或多帧（≥ 2 帧）命中高质量 `Zh`（`confidence >= 0.88`），判为 `Zh`；
/// - 否则按 `Zh` / `En` / `Foreign` 的置信度加权和胜出。
pub fn aggregate_band_script(samples: &[LineScriptResult]) -> (LineScript, f32) {
    if samples.is_empty() {
        return (LineScript::Neutral, 0.0);
    }

    let mut zh_frames = 0usize;
    let mut high_zh_frames = 0usize;
    let mut en_frames = 0usize;
    let mut foreign_frames = 0usize;
    let mut neutral_frames = 0usize;

    let mut zh_weight = 0.0f32;
    let mut en_weight = 0.0f32;
    let mut foreign_weight = 0.0f32;
    let mut neutral_weight = 0.0f32;

    for sample in samples {
        let conf = sample.confidence.clamp(0.0, 1.0);
        match sample.script {
            LineScript::Zh => {
                zh_frames += 1;
                zh_weight += conf;
                if conf >= 0.88 {
                    high_zh_frames += 1;
                }
            }
            LineScript::En => {
                en_frames += 1;
                en_weight += conf;
            }
            LineScript::Foreign => {
                foreign_frames += 1;
                foreign_weight += conf;
            }
            LineScript::Neutral => {
                neutral_frames += 1;
                neutral_weight += conf;
            }
        }
    }

    let non_neutral_frames = zh_frames + en_frames + foreign_frames;
    if non_neutral_frames == 0 {
        return (LineScript::Neutral, neutral_weight / neutral_frames as f32);
    }

    let zh_ratio = zh_frames as f32 / non_neutral_frames as f32;
    if zh_frames > 0 && (zh_ratio >= 0.40 || high_zh_frames >= 2) {
        return (LineScript::Zh, zh_weight / zh_frames as f32);
    }

    let mut best_script = LineScript::Zh;
    let mut best_weight = -1.0f32;
    let mut best_frames = 0usize;

    for (script, weight, frames) in [
        (LineScript::Zh, zh_weight, zh_frames),
        (LineScript::En, en_weight, en_frames),
        (LineScript::Foreign, foreign_weight, foreign_frames),
    ] {
        if frames > 0 && weight > best_weight {
            best_script = script;
            best_weight = weight;
            best_frames = frames;
        }
    }

    (best_script, best_weight / best_frames as f32)
}

/// 防线 3：当前字幕轨道绑定的目标语种（来自锚点语种 / 模式 / 目标语言）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundLanguage {
    Zh,
    En,
    Ko,
    Ja,
}

/// 校验 `-` / `_` 分隔的 BCP-47 风格标签后缀：只接受 4 位字母脚本或
/// 2 位字母 / 3 位数字区域，拒绝空段、非 ASCII 段与其它非法余串。
fn is_valid_bcp47_suffix(segment: &str) -> bool {
    match segment.len() {
        2 | 4 => segment.bytes().all(|b| b.is_ascii_alphabetic()),
        3 => segment.bytes().all(|b| b.is_ascii_digit()),
        _ => false,
    }
}

/// 将语种标签（trim + 对合法别名做 ASCII 大小写归一化，兼容 `zh-CN` / `en_US` 等合法区域/脚本后缀）归一化为
/// [`BoundLanguage`]；接受项目 ROI 语种归一化已支持的中英韩日常见别名，
/// 未知、空串与 `auto` 等未显式列举语种返回 `None`，避免误杀。
pub fn normalize_bound_language(raw: &str) -> Option<BoundLanguage> {
    let trimmed = raw.trim();
    let mut segments = trimmed.split(['-', '_']);
    let primary = segments.next()?;
    let bound = if primary.is_ascii() {
        match primary.to_ascii_lowercase().as_str() {
            "zh" | "cn" | "chs" | "cht" | "chi" | "zho" | "cmn" | "chinese" => BoundLanguage::Zh,
            "ko" | "kor" | "korean" => BoundLanguage::Ko,
            "ja" | "jp" | "jpn" | "japanese" => BoundLanguage::Ja,
            "en" | "eng" | "english" => BoundLanguage::En,
            _ => return None,
        }
    } else {
        match primary {
            "中文" | "简体中文" | "繁体中文" => BoundLanguage::Zh,
            "韩语" | "韩文" | "한국어" => BoundLanguage::Ko,
            "日语" | "日文" | "日本語" => BoundLanguage::Ja,
            "英语" | "英文" => BoundLanguage::En,
            _ => return None,
        }
    };
    if segments.all(is_valid_bcp47_suffix) {
        Some(bound)
    } else {
        None
    }
}

/// 防线 3 专用汉字判定：在旧 `is_zh_char` 基础上补齐补充平面扩展区，
/// 不改动旧 OCR 行分类逻辑。
fn is_scene_zh_char(ch: char) -> bool {
    is_zh_char(ch)
        || matches!(
            ch,
            '\u{20000}'..='\u{2A6DF}'
                | '\u{2A700}'..='\u{2EBEF}'
                | '\u{2EBF0}'..='\u{2EE5F}'
                | '\u{2F800}'..='\u{2FA1F}'
                | '\u{30000}'..='\u{323AF}'
        )
}

fn is_ko_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{AC00}'..='\u{D7AF}'
            | '\u{1100}'..='\u{11FF}'
            | '\u{3130}'..='\u{318F}'
            | '\u{A960}'..='\u{A97F}'
            | '\u{D7B0}'..='\u{D7FF}'
    )
}

fn is_kana_char(ch: char) -> bool {
    // 排除假名块内夹杂的标点与组合记号（如 U+30A0、U+30FB `・`），
    // 补充平面仅匹配已分配且可作假名证据的子区间，避免未分配码位成为脚本证据。
    ch.is_alphabetic()
        && matches!(
            ch,
            '\u{3041}'..='\u{3096}'
                | '\u{309D}'..='\u{309F}'
                | '\u{30A1}'..='\u{30FA}'
                | '\u{30FC}'..='\u{30FF}'
                | '\u{31F0}'..='\u{31FF}'
                | '\u{FF66}'..='\u{FF9F}'
                | '\u{1AFF0}'..='\u{1AFF3}'
                | '\u{1AFF5}'..='\u{1AFFB}'
                | '\u{1AFFD}'..='\u{1AFFE}'
                | '\u{1B000}'..='\u{1B122}'
                | '\u{1B132}'
                | '\u{1B150}'..='\u{1B152}'
                | '\u{1B155}'
                | '\u{1B164}'..='\u{1B167}'
        )
}

fn is_latin_letter(ch: char) -> bool {
    ch.is_ascii_alphabetic()
        || matches!(ch, '\u{FF21}'..='\u{FF3A}' | '\u{FF41}'..='\u{FF5A}')
        || (matches!(
            ch,
            '\u{00C0}'..='\u{024F}'
                | '\u{1E00}'..='\u{1EFF}'
                | '\u{2C60}'..='\u{2C7F}'
                | '\u{A720}'..='\u{A7FF}'
                | '\u{AB30}'..='\u{AB6F}'
                | '\u{FB00}'..='\u{FB06}'
        ) && ch.is_alphabetic())
}

fn is_target_script_char(ch: char, bound_lang: BoundLanguage) -> bool {
    match bound_lang {
        BoundLanguage::Zh => is_scene_zh_char(ch),
        BoundLanguage::En => is_latin_letter(ch),
        BoundLanguage::Ko => is_ko_char(ch),
        BoundLanguage::Ja => is_scene_zh_char(ch) || is_kana_char(ch),
    }
}

fn is_foreign_script_char(ch: char, bound_lang: BoundLanguage) -> bool {
    if is_target_script_char(ch, bound_lang) {
        return false;
    }
    is_scene_zh_char(ch)
        || is_ko_char(ch)
        || is_kana_char(ch)
        || is_latin_letter(ch)
        || ch.is_alphabetic()
}

/// Unicode 17.0 General Category `P`（Pc/Pd/Ps/Pe/Pi/Pf/Po）的完整有序闭区间表。
/// 依据 Unicode 17.0.0 UCD（`DerivedGeneralCategory-17.0.0.txt` 与 `UnicodeData.txt` 交叉校验，
/// 共 856 个码点、199 个闭区间），严格排除 `U+2044`、`$` 等 `S` 符号。
const UNICODE_PUNCTUATION_RANGES: &[(u32, u32)] = &[
    (0x0021, 0x0023),
    (0x0025, 0x002A),
    (0x002C, 0x002F),
    (0x003A, 0x003B),
    (0x003F, 0x0040),
    (0x005B, 0x005D),
    (0x005F, 0x005F),
    (0x007B, 0x007B),
    (0x007D, 0x007D),
    (0x00A1, 0x00A1),
    (0x00A7, 0x00A7),
    (0x00AB, 0x00AB),
    (0x00B6, 0x00B7),
    (0x00BB, 0x00BB),
    (0x00BF, 0x00BF),
    (0x037E, 0x037E),
    (0x0387, 0x0387),
    (0x055A, 0x055F),
    (0x0589, 0x058A),
    (0x05BE, 0x05BE),
    (0x05C0, 0x05C0),
    (0x05C3, 0x05C3),
    (0x05C6, 0x05C6),
    (0x05F3, 0x05F4),
    (0x0609, 0x060A),
    (0x060C, 0x060D),
    (0x061B, 0x061B),
    (0x061D, 0x061F),
    (0x066A, 0x066D),
    (0x06D4, 0x06D4),
    (0x0700, 0x070D),
    (0x07F7, 0x07F9),
    (0x0830, 0x083E),
    (0x085E, 0x085E),
    (0x0964, 0x0965),
    (0x0970, 0x0970),
    (0x09FD, 0x09FD),
    (0x0A76, 0x0A76),
    (0x0AF0, 0x0AF0),
    (0x0C77, 0x0C77),
    (0x0C84, 0x0C84),
    (0x0DF4, 0x0DF4),
    (0x0E4F, 0x0E4F),
    (0x0E5A, 0x0E5B),
    (0x0F04, 0x0F12),
    (0x0F14, 0x0F14),
    (0x0F3A, 0x0F3D),
    (0x0F85, 0x0F85),
    (0x0FD0, 0x0FD4),
    (0x0FD9, 0x0FDA),
    (0x104A, 0x104F),
    (0x10FB, 0x10FB),
    (0x1360, 0x1368),
    (0x1400, 0x1400),
    (0x166E, 0x166E),
    (0x169B, 0x169C),
    (0x16EB, 0x16ED),
    (0x1735, 0x1736),
    (0x17D4, 0x17D6),
    (0x17D8, 0x17DA),
    (0x1800, 0x180A),
    (0x1944, 0x1945),
    (0x1A1E, 0x1A1F),
    (0x1AA0, 0x1AA6),
    (0x1AA8, 0x1AAD),
    (0x1B4E, 0x1B4F),
    (0x1B5A, 0x1B60),
    (0x1B7D, 0x1B7F),
    (0x1BFC, 0x1BFF),
    (0x1C3B, 0x1C3F),
    (0x1C7E, 0x1C7F),
    (0x1CC0, 0x1CC7),
    (0x1CD3, 0x1CD3),
    (0x2010, 0x2027),
    (0x2030, 0x2043),
    (0x2045, 0x2051),
    (0x2053, 0x205E),
    (0x207D, 0x207E),
    (0x208D, 0x208E),
    (0x2308, 0x230B),
    (0x2329, 0x232A),
    (0x2768, 0x2775),
    (0x27C5, 0x27C6),
    (0x27E6, 0x27EF),
    (0x2983, 0x2998),
    (0x29D8, 0x29DB),
    (0x29FC, 0x29FD),
    (0x2CF9, 0x2CFC),
    (0x2CFE, 0x2CFF),
    (0x2D70, 0x2D70),
    (0x2E00, 0x2E2E),
    (0x2E30, 0x2E4F),
    (0x2E52, 0x2E5D),
    (0x3001, 0x3003),
    (0x3008, 0x3011),
    (0x3014, 0x301F),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x30A0, 0x30A0),
    (0x30FB, 0x30FB),
    (0xA4FE, 0xA4FF),
    (0xA60D, 0xA60F),
    (0xA673, 0xA673),
    (0xA67E, 0xA67E),
    (0xA6F2, 0xA6F7),
    (0xA874, 0xA877),
    (0xA8CE, 0xA8CF),
    (0xA8F8, 0xA8FA),
    (0xA8FC, 0xA8FC),
    (0xA92E, 0xA92F),
    (0xA95F, 0xA95F),
    (0xA9C1, 0xA9CD),
    (0xA9DE, 0xA9DF),
    (0xAA5C, 0xAA5F),
    (0xAADE, 0xAADF),
    (0xAAF0, 0xAAF1),
    (0xABEB, 0xABEB),
    (0xFD3E, 0xFD3F),
    (0xFE10, 0xFE19),
    (0xFE30, 0xFE52),
    (0xFE54, 0xFE61),
    (0xFE63, 0xFE63),
    (0xFE68, 0xFE68),
    (0xFE6A, 0xFE6B),
    (0xFF01, 0xFF03),
    (0xFF05, 0xFF0A),
    (0xFF0C, 0xFF0F),
    (0xFF1A, 0xFF1B),
    (0xFF1F, 0xFF20),
    (0xFF3B, 0xFF3D),
    (0xFF3F, 0xFF3F),
    (0xFF5B, 0xFF5B),
    (0xFF5D, 0xFF5D),
    (0xFF5F, 0xFF65),
    (0x10100, 0x10102),
    (0x1039F, 0x1039F),
    (0x103D0, 0x103D0),
    (0x1056F, 0x1056F),
    (0x10857, 0x10857),
    (0x1091F, 0x1091F),
    (0x1093F, 0x1093F),
    (0x10A50, 0x10A58),
    (0x10A7F, 0x10A7F),
    (0x10AF0, 0x10AF6),
    (0x10B39, 0x10B3F),
    (0x10B99, 0x10B9C),
    (0x10D6E, 0x10D6E),
    (0x10EAD, 0x10EAD),
    (0x10ED0, 0x10ED0),
    (0x10F55, 0x10F59),
    (0x10F86, 0x10F89),
    (0x11047, 0x1104D),
    (0x110BB, 0x110BC),
    (0x110BE, 0x110C1),
    (0x11140, 0x11143),
    (0x11174, 0x11175),
    (0x111C5, 0x111C8),
    (0x111CD, 0x111CD),
    (0x111DB, 0x111DB),
    (0x111DD, 0x111DF),
    (0x11238, 0x1123D),
    (0x112A9, 0x112A9),
    (0x113D4, 0x113D5),
    (0x113D7, 0x113D8),
    (0x1144B, 0x1144F),
    (0x1145A, 0x1145B),
    (0x1145D, 0x1145D),
    (0x114C6, 0x114C6),
    (0x115C1, 0x115D7),
    (0x11641, 0x11643),
    (0x11660, 0x1166C),
    (0x116B9, 0x116B9),
    (0x1173C, 0x1173E),
    (0x1183B, 0x1183B),
    (0x11944, 0x11946),
    (0x119E2, 0x119E2),
    (0x11A3F, 0x11A46),
    (0x11A9A, 0x11A9C),
    (0x11A9E, 0x11AA2),
    (0x11B00, 0x11B09),
    (0x11BE1, 0x11BE1),
    (0x11C41, 0x11C45),
    (0x11C70, 0x11C71),
    (0x11EF7, 0x11EF8),
    (0x11F43, 0x11F4F),
    (0x11FFF, 0x11FFF),
    (0x12470, 0x12474),
    (0x12FF1, 0x12FF2),
    (0x16A6E, 0x16A6F),
    (0x16AF5, 0x16AF5),
    (0x16B37, 0x16B3B),
    (0x16B44, 0x16B44),
    (0x16D6D, 0x16D6F),
    (0x16E97, 0x16E9A),
    (0x16FE2, 0x16FE2),
    (0x1BC9F, 0x1BC9F),
    (0x1DA87, 0x1DA8B),
    (0x1E5FF, 0x1E5FF),
    (0x1E95E, 0x1E95F),
];

fn is_unicode_punctuation(ch: char) -> bool {
    let cp = ch as u32;
    let index = UNICODE_PUNCTUATION_RANGES.partition_point(|&(_, end)| end < cp);
    UNICODE_PUNCTUATION_RANGES
        .get(index)
        .is_some_and(|&(start, end)| start <= cp && cp <= end)
}

/// 白名单匹配前可清理的首尾 Unicode 标点/空白（精确按 General Category P，
/// 排除 `$`、`U+2044` 等不应当作标点的符号）。
fn is_scene_punct_or_space(ch: char) -> bool {
    ch.is_whitespace() || is_unicode_punctuation(ch)
}

fn is_interjection_separator(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '-' | '\u{2010}'
                ..='\u{2015}'
                    | ','
                    | '.'
                    | ';'
                    | ':'
                    | '!'
                    | '?'
                    | '\u{2026}'
                    | '\u{3001}'
                    | '\u{3002}'
                    | '\u{FF0C}'
                    | '\u{FF0E}'
                    | '\u{FF01}'
                    | '\u{FF1F}'
        )
}

/// 极短常见对话叹词白名单：绑定语种行中出现时按正常对白放行。
const DIALOGUE_INTERJECTIONS: &[&str] = &[
    "ok", "okay", "no", "yes", "hi", "hey", "bye", "omg", "wow", "ah", "oh", "ha", "haha", "hm",
    "hmm",
];

/// 仅当整个短表达式只由白名单叹词与允许的分隔符构成时放行，
/// 支持 `Ha-ha`、`Oh, wow!` 等常见复合叹词，禁止因局部子串命中而放行。
fn matches_dialogue_interjection_expression(normalized: &str) -> bool {
    let mut chars = normalized.chars().peekable();
    let mut matched_any = false;
    loop {
        let mut word = String::new();
        while let Some(&ch) = chars.peek() {
            if ch.is_ascii_alphabetic() {
                word.push(ch);
                chars.next();
            } else {
                break;
            }
        }
        if !word.is_empty() {
            if !DIALOGUE_INTERJECTIONS.contains(&word.as_str()) {
                return false;
            }
            matched_any = true;
        }
        match chars.next() {
            None => break,
            Some(ch) if is_interjection_separator(ch) => continue,
            Some(_) => return false,
        }
    }
    matched_any
}

/// 是否包含完整的 `[OCR_FAILED]` 失败标记（ASCII 大小写不敏感，允许标记前后有文字）。
pub fn contains_ocr_failed_marker(text: &str) -> bool {
    let marker = OCR_FAILED_MARKER.as_bytes();
    text.as_bytes()
        .windows(marker.len())
        .any(|window| window.eq_ignore_ascii_case(marker))
}

/// 去首尾空白后是否恰为完整的 `[OCR_FAILED]` 失败占位标记（ASCII 大小写不敏感）。
pub fn is_ocr_failed_marker(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case(OCR_FAILED_MARKER)
}

/// 判断一段文本是否为与绑定语种不一致的孤立自然场景/道具文字。
///
/// 防误杀不变式：
/// - 空文本、纯空白/数字/标点、含完整 `[OCR_FAILED]` 失败标记（ASCII 大小写不敏感）
///   一律放行；
/// - 只要包含 ≥ 1 个目标语种脚本字符即放行（中英混排等）；
/// - 仅当目标脚本字符数为 0、存在异语种字母/脚本且不在常见对话叹词白名单中时拦截。
pub fn is_mismatched_isolated_scene_text(text: &str, bound_lang: BoundLanguage) -> bool {
    if contains_ocr_failed_marker(text) || text.trim().is_empty() {
        return false;
    }

    let mut has_foreign = false;
    for ch in text.chars() {
        if is_target_script_char(ch, bound_lang) {
            return false;
        }
        if is_foreign_script_char(ch, bound_lang) {
            has_foreign = true;
        }
    }
    if !has_foreign {
        return false;
    }

    let normalized = text.trim_matches(is_scene_punct_or_space).to_lowercase();
    !matches_dialogue_interjection_expression(&normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_detector::TractTextDetector;
    use sha2::{Digest, Sha256};
    use std::path::PathBuf;

    fn sha256_hex(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    fn make_sample(script: LineScript, confidence: f32) -> LineScriptResult {
        LineScriptResult {
            script,
            confidence,
            decoded_text: String::new(),
            zh_count: 0,
            zh_mean_conf: 0.0,
            en_count: 0,
            en_mean_conf: 0.0,
            digit_punct_count: 0,
        }
    }

    #[test]
    fn embedded_rec_assets_match_manifest_and_6906_classes() {
        assert_eq!(DEFAULT_REC_MODEL_BYTES.len(), DEFAULT_REC_MODEL_BYTES_LEN);
        assert_eq!(
            sha256_hex(DEFAULT_REC_MODEL_BYTES),
            DEFAULT_REC_MODEL_SHA256
        );
        assert_eq!(
            sha256_hex(DEFAULT_REC_DICT_STR.as_bytes()),
            DEFAULT_REC_DICT_SHA256
        );

        let dict_len = DEFAULT_REC_DICT_STR
            .lines()
            .filter(|l| !l.is_empty())
            .count();
        assert_eq!(dict_len, 6904);
        assert_eq!(1 + dict_len + 1, 6906);

        let table = load_char_table(DEFAULT_REC_DICT_STR).expect("词表应成功加载");
        assert_eq!(table.len(), 6906);
        assert_eq!(table[0], '\0');
        assert_eq!(table[1], '!');
        assert_eq!(table[6904], '￥');
        assert_eq!(table[6905], ' ');
    }

    #[test]
    fn line_script_detected_language_and_matches_mode_all_combinations() {
        assert_eq!(LineScript::Zh.as_detected_language(), Some("zh"));
        assert_eq!(LineScript::En.as_detected_language(), Some("en"));
        assert_eq!(LineScript::Foreign.as_detected_language(), Some("foreign"));
        assert_eq!(LineScript::Neutral.as_detected_language(), None);

        let cases = [
            // (LineScript, Auto, Bilingual, Zh, En)
            (LineScript::Zh, true, true, true, false),
            (LineScript::En, true, true, false, true),
            (LineScript::Foreign, true, true, false, true),
            (LineScript::Neutral, true, true, false, false),
        ];

        for (script, exp_auto, exp_bi, exp_zh, exp_en) in cases {
            assert_eq!(
                script.matches_mode(OcrMode::Auto),
                exp_auto,
                "{script:?} Auto"
            );
            assert_eq!(
                script.matches_mode(OcrMode::Bilingual),
                exp_bi,
                "{script:?} Bilingual"
            );
            assert_eq!(script.matches_mode(OcrMode::Zh), exp_zh, "{script:?} Zh");
            assert_eq!(script.matches_mode(OcrMode::En), exp_en, "{script:?} En");
        }
    }

    #[test]
    fn classify_from_stats_boundaries() {
        // 1. 多字中文命中
        let zh_ok = DecodedLineStats {
            total_count: 5,
            mean_conf: 0.78,
            zh_count: 2,
            zh_mean_conf: 0.84,
            zh_high_count: 1,
            en_count: 0,
            en_mean_conf: 0.0,
            digit_punct_count: 3,
        };
        assert_eq!(classify_from_stats(&zh_ok).0, LineScript::Zh);

        // mean_conf < 0.78 但 zh_high_count >= 2 仍命中 Zh
        let zh_high_fallback = DecodedLineStats {
            total_count: 5,
            mean_conf: 0.70,
            zh_count: 2,
            zh_mean_conf: 0.86,
            zh_high_count: 2,
            en_count: 0,
            en_mean_conf: 0.0,
            digit_punct_count: 3,
        };
        assert_eq!(classify_from_stats(&zh_high_fallback).0, LineScript::Zh);

        // zh_mean_conf 低于 0.84 不命中 Zh，退回 Foreign
        let zh_low_conf = DecodedLineStats {
            zh_mean_conf: 0.839,
            zh_high_count: 2,
            ..zh_high_fallback
        };
        assert_eq!(classify_from_stats(&zh_low_conf).0, LineScript::Foreign);

        // 2. 短单字中文
        let single_zh_ok = DecodedLineStats {
            total_count: 1,
            mean_conf: 0.90,
            zh_count: 1,
            zh_mean_conf: 0.90,
            zh_high_count: 1,
            en_count: 0,
            en_mean_conf: 0.0,
            digit_punct_count: 0,
        };
        assert_eq!(classify_from_stats(&single_zh_ok).0, LineScript::Zh);

        // 单字中文夹带英文不命中短单字 Zh（且 en_count==1 也不命中 En）
        let single_zh_with_en = DecodedLineStats {
            total_count: 2,
            en_count: 1,
            en_mean_conf: 0.90,
            ..single_zh_ok
        };
        assert_eq!(
            classify_from_stats(&single_zh_with_en).0,
            LineScript::Foreign
        );

        // 3. 英文命中与边界
        let en_ok = DecodedLineStats {
            total_count: 4,
            mean_conf: 0.80,
            zh_count: 2,
            zh_mean_conf: 0.70,
            zh_high_count: 0,
            en_count: 2,
            en_mean_conf: 0.80,
            digit_punct_count: 0,
        };
        assert_eq!(classify_from_stats(&en_ok).0, LineScript::En);

        // en_count < zh_count 时不命中 En
        let en_less_than_zh = DecodedLineStats {
            zh_count: 3,
            ..en_ok
        };
        assert_eq!(classify_from_stats(&en_less_than_zh).0, LineScript::Foreign);

        // en_mean_conf < 0.80 时不命中 En
        let en_low = DecodedLineStats {
            en_mean_conf: 0.799,
            ..en_ok
        };
        assert_eq!(classify_from_stats(&en_low).0, LineScript::Foreign);

        // 4. Neutral 命中与边界
        let neutral_ok = DecodedLineStats {
            total_count: 5,
            mean_conf: 0.80,
            zh_count: 0,
            zh_mean_conf: 0.0,
            zh_high_count: 0,
            en_count: 0,
            en_mean_conf: 0.0,
            digit_punct_count: 5,
        };
        assert_eq!(classify_from_stats(&neutral_ok).0, LineScript::Neutral);

        let neutral_low = DecodedLineStats {
            mean_conf: 0.799,
            ..neutral_ok
        };
        assert_eq!(classify_from_stats(&neutral_low).0, LineScript::Foreign);

        // 5. 空解码 -> Foreign
        assert_eq!(
            classify_from_stats(&DecodedLineStats::default()).0,
            LineScript::Foreign
        );
    }

    #[test]
    fn aggregate_band_script_voting_rules() {
        // 空输入 / 全 Neutral
        assert_eq!(aggregate_band_script(&[]), (LineScript::Neutral, 0.0));
        let all_neutral = [
            make_sample(LineScript::Neutral, 0.90),
            make_sample(LineScript::Neutral, 0.96),
        ];
        let (s, c) = aggregate_band_script(&all_neutral);
        assert_eq!(s, LineScript::Neutral);
        assert!((c - 0.93).abs() < 1e-5);

        // Zh 占比 >= 40%（含 1 帧 Neutral 干扰）判为 Zh
        let zh_40pct = [
            make_sample(LineScript::Zh, 0.85),
            make_sample(LineScript::Zh, 0.85),
            make_sample(LineScript::Foreign, 0.70),
            make_sample(LineScript::Foreign, 0.70),
            make_sample(LineScript::Foreign, 0.70),
            make_sample(LineScript::Neutral, 0.95),
        ];
        assert_eq!(aggregate_band_script(&zh_40pct).0, LineScript::Zh);

        // 多帧命中高质量 Zh（即使在大量 Foreign 中占比 < 40%）仍判为 Zh
        let high_zh_frames = [
            make_sample(LineScript::Zh, 0.92),
            make_sample(LineScript::Zh, 0.90),
            make_sample(LineScript::Foreign, 0.70),
            make_sample(LineScript::Foreign, 0.70),
            make_sample(LineScript::Foreign, 0.70),
            make_sample(LineScript::Foreign, 0.70),
            make_sample(LineScript::Foreign, 0.70),
            make_sample(LineScript::Foreign, 0.70),
        ];
        assert_eq!(aggregate_band_script(&high_zh_frames).0, LineScript::Zh);

        // 单帧低概率 Zh 误报不能击败多帧 Foreign
        let single_zh_noise_vs_foreign = [
            make_sample(LineScript::Zh, 0.85),
            make_sample(LineScript::Foreign, 0.75),
            make_sample(LineScript::Foreign, 0.75),
            make_sample(LineScript::Foreign, 0.75),
        ];
        assert_eq!(
            aggregate_band_script(&single_zh_noise_vs_foreign).0,
            LineScript::Foreign
        );

        // En vs Foreign 置信度加权胜出
        let en_dominant = [
            make_sample(LineScript::En, 0.92),
            make_sample(LineScript::En, 0.88),
            make_sample(LineScript::Foreign, 0.65),
            make_sample(LineScript::Neutral, 0.95),
        ];
        let (s, c) = aggregate_band_script(&en_dominant);
        assert_eq!(s, LineScript::En);
        assert!((c - 0.90).abs() < 1e-5);
    }

    #[test]
    fn normalize_bound_language_maps_aliases_and_rejects_unknown() {
        for raw in [
            "zh",
            " ZH-CN ",
            "zh-tw",
            "zh-hans",
            "zh-hant",
            "zh_CN",
            "ZH-Hans-CN",
            "cn",
            "chs",
            "cht",
            "chi",
            " ZHO ",
            "cmn",
            "Chinese",
            "中文",
            "简体中文",
            "繁体中文",
        ] {
            assert_eq!(
                normalize_bound_language(raw),
                Some(BoundLanguage::Zh),
                "{raw}"
            );
        }
        for raw in [
            "ko",
            "KOR",
            "Korean",
            "ko-KR",
            "kor-KR",
            "韩语",
            "韩文",
            "한국어",
        ] {
            assert_eq!(
                normalize_bound_language(raw),
                Some(BoundLanguage::Ko),
                "{raw}"
            );
        }
        for raw in [
            "ja",
            "JP",
            "jpn",
            "Japanese",
            "ja-JP",
            "jp-JP",
            "日语",
            "日文",
            "日本語",
        ] {
            assert_eq!(
                normalize_bound_language(raw),
                Some(BoundLanguage::Ja),
                "{raw}"
            );
        }
        for raw in ["en", "ENG", "English", " en_US ", "en-GB", "英语", "英文"] {
            assert_eq!(
                normalize_bound_language(raw),
                Some(BoundLanguage::En),
                "{raw}"
            );
        }
        for raw in [
            "",
            "   ",
            "auto",
            "AUTO",
            "thai",
            "泰语",
            "fr",
            "FR",
            "fr-FR",
            "ru",
            "foreign",
            "xx",
            "zh-",
            "zh--cn",
            "zh-中文",
            "en/garbage",
            "en.",
            "en-us-extra",
            "en-\u{212A}R",
            "\u{212A}O",
            "zh-\u{212A}R",
            "e\u{0130}",
        ] {
            assert_eq!(normalize_bound_language(raw), None, "{raw}");
        }
        assert_eq!(normalize_bound_language("zh-"), None);
        assert_eq!(normalize_bound_language("en/garbage"), None);
        assert_eq!(normalize_bound_language("en-\u{212A}R"), None);
    }

    #[test]
    fn mismatched_isolated_scene_text_respects_whitelist_and_mixed_text() {
        let all = [
            BoundLanguage::Zh,
            BoundLanguage::En,
            BoundLanguage::Ko,
            BoundLanguage::Ja,
        ];
        // 空/纯空白/纯数字标点/失败标记必放行。
        for text in [
            "",
            "   ",
            "123",
            "123!!!",
            "１２３",
            "！？",
            "...",
            "[OCR_FAILED]",
            "prefix [OCR_FAILED] suffix",
            "[ocr_failed]",
            "prefix[OcR_FaIlEd]suffix",
            "  [oCr_FaIlEd]  ",
        ] {
            for bound in all {
                assert!(
                    !is_mismatched_isolated_scene_text(text, bound),
                    "{text:?} {bound:?}"
                );
            }
        }
        // 仅完整带方括号标记享受豁免，裸词或残缺括号仍按异常文本处理。
        assert!(is_mismatched_isolated_scene_text(
            "OCR_FAILED",
            BoundLanguage::Zh
        ));
        assert!(is_mismatched_isolated_scene_text(
            "[OCR_FAILED",
            BoundLanguage::Zh
        ));

        // 含目标脚本字符必放行。
        assert!(!is_mismatched_isolated_scene_text(
            "我去了 KFC",
            BoundLanguage::Zh
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "好的 OK",
            BoundLanguage::Zh
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "了解",
            BoundLanguage::Zh
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "hello",
            BoundLanguage::En
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "Café",
            BoundLanguage::En
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "안녕하세요",
            BoundLanguage::Ko
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "コーヒー",
            BoundLanguage::Ja
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "了解",
            BoundLanguage::Ja
        ));

        // 极短常见对话叹词白名单放行。
        for text in [
            "OK",
            "ok",
            "  Okay!! ",
            "no",
            "Yes!",
            "hi",
            "hey",
            "bye",
            "omg",
            "wow",
            "ah",
            "oh",
            "ha",
            "haha",
            "hm",
            "hmm",
            "“OK”",
        ] {
            for bound in all {
                assert!(
                    !is_mismatched_isolated_scene_text(text, bound),
                    "{text:?} {bound:?}"
                );
            }
        }

        // 异语种孤立场景词/印花/招牌拦截。
        for text in ["THEY", "NIKE", "NEW YORK", "EXIT"] {
            for bound in [BoundLanguage::Zh, BoundLanguage::Ko, BoundLanguage::Ja] {
                assert!(
                    is_mismatched_isolated_scene_text(text, bound),
                    "{text:?} {bound:?}"
                );
            }
        }
        assert!(!is_mismatched_isolated_scene_text(
            "THEY",
            BoundLanguage::En
        ));
        assert!(is_mismatched_isolated_scene_text("你好", BoundLanguage::En));
        assert!(is_mismatched_isolated_scene_text("안녕", BoundLanguage::En));
        assert!(is_mismatched_isolated_scene_text("招牌", BoundLanguage::Ko));
        assert!(is_mismatched_isolated_scene_text("안녕", BoundLanguage::Zh));
        assert!(is_mismatched_isolated_scene_text("안녕", BoundLanguage::Ja));
    }

    #[test]
    fn mismatched_isolated_scene_text_script_ranges_and_dialogue_expressions() {
        let all = [
            BoundLanguage::Zh,
            BoundLanguage::En,
            BoundLanguage::Ko,
            BoundLanguage::Ja,
        ];

        // 有效字幕脚本扩展区不得落入异语种兜底。
        assert!(!is_mismatched_isolated_scene_text("𠮷", BoundLanguage::Zh));
        assert!(!is_mismatched_isolated_scene_text("𠮷", BoundLanguage::Ja));
        assert!(!is_mismatched_isolated_scene_text(
            "\u{A960}",
            BoundLanguage::Ko
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "\u{D7B0}",
            BoundLanguage::Ko
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "ＯＣＲ",
            BoundLanguage::En
        ));

        // 假名块内标点、数字与普通 emoji 不应成为脚本证据。
        for text in ["・", "123", "！？", "😀"] {
            for bound in all {
                assert!(
                    !is_mismatched_isolated_scene_text(text, bound),
                    "{text:?} {bound:?}"
                );
            }
        }
        assert!(is_mismatched_isolated_scene_text(
            "・EXIT",
            BoundLanguage::Ja
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "コーヒー・EXIT",
            BoundLanguage::Ja
        ));
        // 有效补充假名命中，未分配码位不得作为日文脚本证据。
        assert!(!is_mismatched_isolated_scene_text(
            "\u{1B001}",
            BoundLanguage::Ja
        ));
        assert!(is_mismatched_isolated_scene_text(
            "\u{1AFF4}EXIT",
            BoundLanguage::Ja
        ));

        // 常见复合叹词与 Unicode 标点包裹放行，但不得只因子串命中就放行。
        for text in ["OK!", "Oh...", "Ha-ha", "Oh, wow!", "«OK»"] {
            assert!(
                !is_mismatched_isolated_scene_text(text, BoundLanguage::Zh),
                "{text:?}"
            );
        }
        assert!(is_mismatched_isolated_scene_text(
            "OK, EXIT",
            BoundLanguage::Zh
        ));
        assert!(is_mismatched_isolated_scene_text("$OK", BoundLanguage::Zh));
        assert!(!is_mismatched_isolated_scene_text("$", BoundLanguage::Zh));
        // Unicode 符号（Sm）不得当作首尾标点剥离，Unicode 标点（Po）需正确清理。
        assert!(is_mismatched_isolated_scene_text(
            "\u{2044}OK",
            BoundLanguage::Zh
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "\u{055A}OK\u{055A}",
            BoundLanguage::Zh
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "\u{1B4E}OK",
            BoundLanguage::Zh
        ));
        assert!(!is_mismatched_isolated_scene_text(
            "OK\u{10ED0}",
            BoundLanguage::Zh
        ));
    }

    #[test]
    fn unicode_punctuation_ranges_are_sorted_disjoint_and_cover_unicode_17() {
        let mut total_codepoints = 0u32;
        let mut prev_end: Option<u32> = None;
        for &(start, end) in UNICODE_PUNCTUATION_RANGES {
            assert!(start <= end, "区间起止倒置: ({start:#X}, {end:#X})");
            if let Some(pe) = prev_end {
                assert!(
                    pe + 1 < start,
                    "区间未严格递增或未合并相邻区间: prev_end={pe:#X}, start={start:#X}"
                );
            }
            prev_end = Some(end);
            total_codepoints += end - start + 1;
        }
        assert_eq!(UNICODE_PUNCTUATION_RANGES.len(), 199);
        assert_eq!(total_codepoints, 856);

        // Unicode 16.0 / 17.0 新增的 14 个 General Category P 码点均须命中。
        for ch in [
            '\u{1B4E}',
            '\u{1B4F}',
            '\u{1B7F}',
            '\u{10D6E}',
            '\u{10ED0}',
            '\u{113D4}',
            '\u{113D5}',
            '\u{113D7}',
            '\u{113D8}',
            '\u{11BE1}',
            '\u{16D6D}',
            '\u{16D6E}',
            '\u{16D6F}',
            '\u{1E5FF}',
        ] {
            assert!(
                is_unicode_punctuation(ch),
                "Unicode 16.0/17.0 标点 U+{:04X} 应命中",
                ch as u32
            );
        }
        // S 类符号不得混入标点区间表。
        for ch in ['$', '\u{2044}'] {
            assert!(
                !is_unicode_punctuation(ch),
                "符号 U+{:04X} 不得判为标点",
                ch as u32
            );
        }
    }

    #[test]
    fn real_samples_classify_expected_scripts() {
        let samples_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/spikes/2026-12-14-auto-roi-spike0/samples");
        if !samples_dir.exists() {
            eprintln!("跳过真实样本分类测试：目录不存在 {}", samples_dir.display());
            return;
        }

        let detector = TractTextDetector::global();
        let classifier = TractLineClassifier::global().expect("语种分类器应成功加载");

        let find_matching_box = |boxes: &[TextBox],
                                 rgb: &[u8],
                                 w: u32,
                                 h: u32,
                                 region_y: (f32, f32),
                                 region_x: (f32, f32)| {
            let mut results = Vec::new();
            for b in boxes {
                let cx = b.x + b.w * 0.5;
                let cy = b.y + b.h * 0.5;
                if cy >= region_y.0 && cy <= region_y.1 && cx >= region_x.0 && cx <= region_x.1 {
                    let res = classifier
                        .classify_line(rgb, w, h, b)
                        .expect("单行语种分类推理应成功");
                    results.push((*b, res));
                }
            }
            results
        };

        // 1. video1_zh.png：主字幕（中下部）-> Zh
        let v1_path = samples_dir.join("video1_zh.png");
        let v1 = image::open(&v1_path).expect("video1_zh.png 解码").to_rgb8();
        let (v1_w, v1_h) = (v1.width(), v1.height());
        let v1_boxes = detector
            .detect_high_res(v1.as_raw(), v1_w, v1_h)
            .expect("video1_zh 检测");
        eprintln!("=== video1_zh ({v1_w}x{v1_h}) boxes={} ===", v1_boxes.len());
        for (i, b) in v1_boxes.iter().enumerate() {
            let r = classifier
                .classify_line(v1.as_raw(), v1_w, v1_h, b)
                .unwrap();
            eprintln!(
                "  [{i}] norm=({:.3},{:.3},{:.3},{:.3}) -> {:?} ({:.3}) zh=({},{:.3}) en=({},{:.3}) dp={} text={:?}",
                b.x, b.y, b.w, b.h, r.script, r.confidence, r.zh_count, r.zh_mean_conf, r.en_count, r.en_mean_conf, r.digit_punct_count, r.decoded_text
            );
        }
        let v1_main = find_matching_box(
            &v1_boxes,
            v1.as_raw(),
            v1_w,
            v1_h,
            (0.55, 0.90),
            (0.20, 0.80),
        );
        assert!(!v1_main.is_empty(), "video1_zh 应检出主字幕");
        assert!(
            v1_main.iter().any(|(_, r)| r.script == LineScript::Zh),
            "video1_zh 主字幕应判为 Zh: {v1_main:?}"
        );

        // 2. video2_ko.png：中文主字幕 -> Zh，下方韩文副字幕 -> Foreign，书脊 PHILOSOPHY -> En，右上时间戳 -> Neutral
        let v2_path = samples_dir.join("video2_ko.png");
        let v2 = image::open(&v2_path).expect("video2_ko.png 解码").to_rgb8();
        let (v2_w, v2_h) = (v2.width(), v2.height());
        let v2_boxes = detector
            .detect_high_res(v2.as_raw(), v2_w, v2_h)
            .expect("video2_ko 检测");
        eprintln!("=== video2_ko ({v2_w}x{v2_h}) boxes={} ===", v2_boxes.len());
        for (i, b) in v2_boxes.iter().enumerate() {
            let r = classifier
                .classify_line(v2.as_raw(), v2_w, v2_h, b)
                .unwrap();
            eprintln!(
                "  [{i}] norm=({:.3},{:.3},{:.3},{:.3}) -> {:?} ({:.3}) zh=({},{:.3}) en=({},{:.3}) dp={} text={:?}",
                b.x, b.y, b.w, b.h, r.script, r.confidence, r.zh_count, r.zh_mean_conf, r.en_count, r.en_mean_conf, r.digit_punct_count, r.decoded_text
            );
        }
        let v2_zh = find_matching_box(
            &v2_boxes,
            v2.as_raw(),
            v2_w,
            v2_h,
            (0.86, 0.93),
            (0.30, 0.85),
        );
        assert!(
            !v2_zh.is_empty() && v2_zh.iter().any(|(_, r)| r.script == LineScript::Zh),
            "video2_ko 中文主字幕应判为 Zh: {v2_zh:?}"
        );
        let v2_ko = find_matching_box(
            &v2_boxes,
            v2.as_raw(),
            v2_w,
            v2_h,
            (0.93, 0.98),
            (0.30, 0.70),
        );
        assert!(
            !v2_ko.is_empty() && v2_ko.iter().all(|(_, r)| r.script == LineScript::Foreign),
            "video2_ko 下方韩文副字幕应判为 Foreign: {v2_ko:?}"
        );
        let v2_en = find_matching_box(
            &v2_boxes,
            v2.as_raw(),
            v2_w,
            v2_h,
            (0.76, 0.83),
            (0.85, 0.99),
        );
        assert!(
            !v2_en.is_empty() && v2_en.iter().any(|(_, r)| r.script == LineScript::En),
            "video2_ko 书脊 PHILOSOPHY 应判为 En: {v2_en:?}"
        );
        let v2_ts = find_matching_box(
            &v2_boxes,
            v2.as_raw(),
            v2_w,
            v2_h,
            (0.0, 0.08),
            (0.75, 0.96),
        );
        assert!(
            !v2_ts.is_empty() && v2_ts.iter().any(|(_, r)| r.script == LineScript::Neutral),
            "video2_ko 右上时间戳应判为 Neutral: {v2_ts:?}"
        );

        // 3. video3_ko2.png：顶/底中文 -> Zh，底部韩文与手写韩文 -> Foreign
        let v3_path = samples_dir.join("video3_ko2.png");
        let v3 = image::open(&v3_path)
            .expect("video3_ko2.png 解码")
            .to_rgb8();
        let (v3_w, v3_h) = (v3.width(), v3.height());
        let v3_boxes = detector
            .detect_high_res(v3.as_raw(), v3_w, v3_h)
            .expect("video3_ko2 检测");
        eprintln!(
            "=== video3_ko2 ({v3_w}x{v3_h}) boxes={} ===",
            v3_boxes.len()
        );
        for (i, b) in v3_boxes.iter().enumerate() {
            let r = classifier
                .classify_line(v3.as_raw(), v3_w, v3_h, b)
                .unwrap();
            eprintln!(
                "  [{i}] norm=({:.3},{:.3},{:.3},{:.3}) -> {:?} ({:.3}) zh=({},{:.3}) en=({},{:.3}) dp={} text={:?}",
                b.x, b.y, b.w, b.h, r.script, r.confidence, r.zh_count, r.zh_mean_conf, r.en_count, r.en_mean_conf, r.digit_punct_count, r.decoded_text
            );
        }
        let v3_top_zh = find_matching_box(
            &v3_boxes,
            v3.as_raw(),
            v3_w,
            v3_h,
            (0.0, 0.12),
            (0.30, 0.70),
        );
        assert!(
            !v3_top_zh.is_empty() && v3_top_zh.iter().any(|(_, r)| r.script == LineScript::Zh),
            "video3_ko2 顶部中文应判为 Zh: {v3_top_zh:?}"
        );
        let v3_bot_zh = find_matching_box(
            &v3_boxes,
            v3.as_raw(),
            v3_w,
            v3_h,
            (0.87, 0.93),
            (0.35, 0.65),
        );
        assert!(
            !v3_bot_zh.is_empty() && v3_bot_zh.iter().any(|(_, r)| r.script == LineScript::Zh),
            "video3_ko2 底部中文应判为 Zh: {v3_bot_zh:?}"
        );
        let v3_bot_ko = find_matching_box(
            &v3_boxes,
            v3.as_raw(),
            v3_w,
            v3_h,
            (0.93, 0.99),
            (0.35, 0.65),
        );
        assert!(
            !v3_bot_ko.is_empty()
                && v3_bot_ko
                    .iter()
                    .all(|(_, r)| r.script == LineScript::Foreign),
            "video3_ko2 底部韩文应判为 Foreign: {v3_bot_ko:?}"
        );
        let v3_hand_ko = find_matching_box(
            &v3_boxes,
            v3.as_raw(),
            v3_w,
            v3_h,
            (0.25, 0.72),
            (0.35, 0.85),
        );
        assert!(
            !v3_hand_ko.is_empty()
                && v3_hand_ko
                    .iter()
                    .all(|(_, r)| r.script == LineScript::Foreign),
            "video3_ko2 手写韩文应判为 Foreign: {v3_hand_ko:?}"
        );
    }
}
