use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{OcrError, Result};
use crate::ffmpeg::SubtitleStreamInfo;

// ---------------------------------------------------------------------------
// ROI
// ---------------------------------------------------------------------------

/// 字幕区域，统一保存为相对比例 `x,y,w,h`（0.0~1.0），与像素分辨率解耦。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Roi {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Roi {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    /// 校验：四项均在 0~1 且不越界、非零面积。
    pub fn validate(&self) -> Result<()> {
        let in_range = [self.x, self.y, self.w, self.h]
            .iter()
            .all(|v| v.is_finite() && (0.0..=1.0).contains(v));
        let positive = self.w > 0.0 && self.h > 0.0;
        let inside = self.x + self.w <= 1.0 + f32::EPSILON && self.y + self.h <= 1.0 + f32::EPSILON;
        if in_range && positive && inside {
            Ok(())
        } else {
            Err(OcrError::Config(format!(
                "ROI 非法：{}；要求 0~1 相对比例、面积非零且不越界",
                self
            )))
        }
    }

    /// 换算为像素裁剪参数 `(x, y, w, h)`，保证宽高至少 2px（ffmpeg crop 需偶数）。
    pub fn to_pixels(&self, frame_w: u32, frame_h: u32) -> (u32, u32, u32, u32) {
        let (x, w) = axis_to_pixels(self.x, self.w, frame_w);
        let (y, h) = axis_to_pixels(self.y, self.h, frame_h);
        (x, y, w, h)
    }
}

fn axis_to_pixels(pos: f32, span: f32, frame_len: u32) -> (u32, u32) {
    if frame_len < 2 {
        let len = (span * frame_len as f32)
            .round()
            .clamp(0.0, frame_len as f32) as u32;
        return (0, len & !1);
    }
    let max_pos = frame_len.saturating_sub(2);
    let p = ((pos * frame_len as f32).round().clamp(0.0, max_pos as f32) as u32).min(max_pos);
    let avail = frame_len - p;
    let len = ((span * frame_len as f32).round().clamp(2.0, avail as f32) as u32).min(avail);
    (p, len & !1)
}

impl FromStr for Roi {
    type Err = OcrError;

    /// 解析 `x,y,w,h`（相对比例），如 `0.08,0.86,0.84,0.10`。
    fn from_str(s: &str) -> Result<Self> {
        let parts: Vec<&str> = s.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return Err(OcrError::config(format!(
                "ROI 需要 4 个以逗号分隔的相对比例值，实际为 {s:?}"
            )));
        }
        let mut v = [0f32; 4];
        for (i, p) in parts.iter().enumerate() {
            v[i] = p
                .parse::<f32>()
                .map_err(|_| OcrError::config(format!("ROI 第 {} 项不是合法数字：{p:?}", i + 1)))?;
        }
        let roi = Roi::new(v[0], v[1], v[2], v[3]);
        roi.validate()?;
        Ok(roi)
    }
}

impl fmt::Display for Roi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.4},{:.4},{:.4},{:.4}", self.x, self.y, self.w, self.h)
    }
}

// ---------------------------------------------------------------------------
// 工字字幕锚点行（Phase 2 自动 ROI / 去重底座）
// ---------------------------------------------------------------------------

/// 默认去重横向拓展系数（相对字幕行高）。
pub const DEFAULT_ANCHOR_EXPAND_X: f64 = 0.10;
/// 默认去重纵向拓展系数（相对字幕行高）。
pub const DEFAULT_ANCHOR_EXPAND_Y: f64 = 0.0;
/// 去重拓展系数上限（相对字幕行高），防止异常配置吞并整帧。
pub const MAX_ANCHOR_EXPAND_RATIO: f64 = 5.0;

/// 工字锚点行：以字幕行中心 `(cx, cy)` 与归一化行高定位一条字幕行，
/// 并携带去重紧贴拓展参数与可选整行安全宽带。
///
/// 中心点/行高与像素分辨率解耦；`vlm_safe_roi` 保存全片多帧并集产出的
/// 整行安全宽带，供 VLM 拼图保宽防切字。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleAnchorLine {
    /// 1-based 锚点序号。
    pub id: u32,
    /// 归一化水平中心点 `[0.0, 1.0]`。
    pub cx: f64,
    /// 归一化行中心纵坐标 `[0.0, 1.0]`。
    pub cy: f64,
    /// 归一化字幕行高 `(0.0, 1.0]`。
    pub height: f64,
    /// 可选语种标签（如 `"zh"`, `"ko"`, `"en"`, `"ja"`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// 去重紧贴横向拓展系数（相对行高）。
    pub dedup_expand_x: f64,
    /// 去重纵向拓展系数（相对行高）。
    pub dedup_expand_y: f64,
    /// 可选整行安全宽带（全片多帧并集产出）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vlm_safe_roi: Option<Roi>,
}

impl Default for SubtitleAnchorLine {
    fn default() -> Self {
        Self {
            id: 1,
            cx: 0.5,
            cy: 0.90,
            height: 0.06,
            language: None,
            dedup_expand_x: DEFAULT_ANCHOR_EXPAND_X,
            dedup_expand_y: DEFAULT_ANCHOR_EXPAND_Y,
            vlm_safe_roi: None,
        }
    }
}

impl SubtitleAnchorLine {
    /// 校验锚点字段范围与可选安全宽带合法性。
    pub fn validate(&self) -> Result<()> {
        if self.id == 0 {
            return Err(OcrError::Config(format!(
                "工字字幕锚点非法：id 必须 >= 1，实际 {}",
                self.id
            )));
        }
        let norm_ok = |v: f64| v.is_finite() && (0.0..=1.0).contains(&v);
        if !norm_ok(self.cx) || !norm_ok(self.cy) {
            return Err(OcrError::Config(format!(
                "工字字幕锚点非法：cx/cy 需为 [0.0, 1.0] 内有限值，实际 cx={}, cy={}",
                self.cx, self.cy
            )));
        }
        if !self.height.is_finite() || self.height <= 0.0 || self.height > 1.0 {
            return Err(OcrError::Config(format!(
                "工字字幕锚点非法：height 需在 (0.0, 1.0] 内，实际 {}",
                self.height
            )));
        }
        let expand_ok = |v: f64| v.is_finite() && (0.0..=MAX_ANCHOR_EXPAND_RATIO).contains(&v);
        if !expand_ok(self.dedup_expand_x) || !expand_ok(self.dedup_expand_y) {
            return Err(OcrError::Config(format!(
                "工字字幕锚点非法：去重拓展系数需为 [0.0, {}] 内有限值，实际 x={}, y={}",
                MAX_ANCHOR_EXPAND_RATIO, self.dedup_expand_x, self.dedup_expand_y
            )));
        }
        if let Some(ref roi) = self.vlm_safe_roi {
            roi.validate()?;
        }
        Ok(())
    }

    /// 生成全宽窄水平条带 ROI（`x = 0.0, w = 1.0`）。
    ///
    /// 纵坐标以 `cy ± height * (0.5 + vertical_padding_ratio)` 计算并严格
    /// clamp 到 `[0.0, 1.0]`，保证贴顶/贴底安全且结果通过 [`Roi::validate`]。
    pub fn to_horizontal_band_roi(&self, vertical_padding_ratio: f64) -> Result<Roi> {
        self.validate()?;
        if !vertical_padding_ratio.is_finite() || vertical_padding_ratio < 0.0 {
            return Err(OcrError::Config(format!(
                "工字字幕锚点非法：vertical_padding_ratio 需为有限非负数，实际 {}",
                vertical_padding_ratio
            )));
        }
        let half_span = self.height * (0.5 + vertical_padding_ratio);
        let y0 = (self.cy - half_span).clamp(0.0, 1.0);
        let y1 = (self.cy + half_span).clamp(0.0, 1.0);

        // f64 -> f32 必须向外舍入：下界向下、上界向上，确保
        // `y_f32 <= cy <= y_end_f32` 且退化区间也保持正高度。
        let floor_f32 = |v: f64| -> f32 {
            let cast = v as f32;
            if cast.is_finite() && cast as f64 <= v {
                cast
            } else {
                f32::from_bits(cast.to_bits().saturating_sub(1))
            }
        };
        let ceil_f32 = |v: f64| -> f32 {
            let cast = v as f32;
            if cast.is_finite() && cast as f64 >= v {
                cast
            } else {
                f32::from_bits(cast.to_bits().saturating_add(1))
            }
        };
        let mut y = floor_f32(y0).clamp(0.0, 1.0);
        if f64::from(y) >= 1.0 {
            // 仅当 cy == 1.0 时才可能落到 1.0；需保留正高度并严格不越界。
            y = f32::from_bits(1.0f32.to_bits() - 1);
        }
        if f64::from(y) < 0.5 {
            // 将下界对齐到 2^-24 网格（仍 <= y0），使 `1.0 - y` 可被 f32
            // 精确表示，避免贴底时 f32 端点加法舍入越界或覆盖不足。
            const GRID: f64 = 1.0 / 16_777_216.0;
            y = ((f64::from(y) / GRID).floor() * GRID) as f32;
        }
        let mut guard = 0usize;
        while (f64::from(y) > self.cy || f64::from(y) > y0) && y > 0.0 && guard < 64 {
            y = f32::from_bits(y.to_bits().saturating_sub(1));
            guard += 1;
        }

        let target_top = y1.max(self.cy).min(1.0);
        let span = (target_top - f64::from(y)).max(0.0);
        let mut h = ceil_f32(span);
        if h <= 0.0 {
            h = f32::from_bits(1);
        }
        guard = 0;
        while f64::from(y) + f64::from(h) < self.cy && guard < 64 {
            let next = f32::from_bits(h.to_bits().saturating_add(1));
            if !next.is_finite() {
                break;
            }
            h = next;
            guard += 1;
        }
        guard = 0;
        while f64::from(y) + f64::from(h) > 1.0 && h > 0.0 && guard < 64 {
            h = f32::from_bits(h.to_bits().saturating_sub(1));
            guard += 1;
        }

        let y_f = f64::from(y);
        let h_f = f64::from(h);
        if !y.is_finite()
            || !h.is_finite()
            || !h.is_sign_positive()
            || h <= 0.0
            || !(0.0 <= y_f && y_f <= self.cy)
            || !(self.cy <= y_f + h_f && y_f + h_f <= 1.0)
        {
            return Err(OcrError::Config(format!(
                "工字字幕锚点生成水平条带非法：cy={}, height={}, vertical_padding_ratio={}",
                self.cy, self.height, vertical_padding_ratio
            )));
        }
        let roi = Roi::new(0.0, y, 1.0, h);
        roi.validate()?;
        Ok(roi)
    }

    /// 由已有字典型 ROI 反推锚点行，并保留 `vlm_safe_roi = Some(roi)`。
    pub fn from_roi(id: u32, roi: &Roi, language: Option<String>) -> Result<Self> {
        roi.validate()?;
        let anchor = Self {
            id,
            cx: (roi.x as f64 + roi.w as f64 * 0.5).clamp(0.0, 1.0),
            cy: (roi.y as f64 + roi.h as f64 * 0.5).clamp(0.0, 1.0),
            height: roi.h as f64,
            language,
            dedup_expand_x: DEFAULT_ANCHOR_EXPAND_X,
            dedup_expand_y: DEFAULT_ANCHOR_EXPAND_Y,
            vlm_safe_roi: Some(*roi),
        };
        anchor.validate()?;
        Ok(anchor)
    }
}

// ---------------------------------------------------------------------------
// 视频元数据
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoMeta {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    /// 平均帧率（`avg_frame_rate` 优先，退化到 `r_frame_rate`）。
    #[serde(default)]
    pub fps: f64,
    /// 位深，由 `pix_fmt` 推断；未知时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pix_fmt: Option<String>,
    /// 容器格式（ffprobe `format.format_name`，小写去空白）；未知时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// 主音轨编码（ffprobe 默认音轨优先，否则首条音频流的 `codec_name`，小写去空白）；无音轨时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    /// 内封字幕流列表；旧清单缺少该字段时按空列表处理。
    #[serde(default)]
    pub subtitle_streams: Vec<SubtitleStreamInfo>,
}

impl VideoMeta {
    pub fn aspect_ratio(&self) -> f64 {
        if self.height == 0 {
            0.0
        } else {
            self.width as f64 / self.height as f64
        }
    }
}

/// 批量处理时仅校验宽高比偏差（文档：偏差 > 5% 告警）。
pub fn aspect_deviation_percent(reference: &VideoMeta, other: &VideoMeta) -> f64 {
    let a = reference.aspect_ratio();
    if a <= 0.0 {
        return 0.0;
    }
    ((other.aspect_ratio() - a) / a).abs() * 100.0
}

pub const ASPECT_WARN_PERCENT: f64 = 5.0;

// ---------------------------------------------------------------------------
// 模式 / 枚举
// ---------------------------------------------------------------------------

macro_rules! string_enum {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? } $(#[$meta:meta])*) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(&self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            pub fn values_hint() -> String {
                [$($text),+].join(" / ")
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = OcrError;

            fn from_str(s: &str) -> Result<Self> {
                match s.trim().to_ascii_lowercase().as_str() {
                    $($text => Ok($name::$variant),)+
                    other => Err(OcrError::config(format!(
                        "不支持的 {} 取值 {:?}，可选：{}",
                        stringify!($name),
                        other,
                        $name::values_hint()
                    ))),
                }
            }
        }
    };
}

string_enum!(DedupMode {
    Iou => "iou",
    Mad => "mad",
} /// 去重算法；`iou` 为默认，`mad` 仅作阶段 1 对照。
);

/// 识别模式（对应 Prompt 的 `{MODE}`）。
///
/// - `auto`：模糊自动识别，画面出现什么语言就原样提取（单语/双语、任意语种）；
/// - `bilingual`：完整提取主语言（`zh`）与第二语言/外语（`en`）；
/// - `zh`：仅中文/主语言；
/// - `en`：仅外语/指定单语（配合 `target_language` 可限定韩语、日语等）。
///
/// `en` 额外接受旧值 `foreign`，保持 CLI/旧配置兼容。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OcrMode {
    #[default]
    Auto,
    Bilingual,
    Zh,
    #[serde(alias = "foreign")]
    En,
}

impl OcrMode {
    pub const ALL: &'static [OcrMode] =
        &[OcrMode::Auto, OcrMode::Bilingual, OcrMode::Zh, OcrMode::En];

    pub fn as_str(&self) -> &'static str {
        match self {
            OcrMode::Auto => "auto",
            OcrMode::Bilingual => "bilingual",
            OcrMode::Zh => "zh",
            OcrMode::En => "en",
        }
    }

    pub fn values_hint() -> String {
        Self::ALL
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
            .join(" / ")
    }
}

impl fmt::Display for OcrMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OcrMode {
    type Err = OcrError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(OcrMode::Auto),
            "bilingual" => Ok(OcrMode::Bilingual),
            "zh" => Ok(OcrMode::Zh),
            // `foreign` 为旧值/别名，语义等同“仅外语”。
            "en" | "foreign" => Ok(OcrMode::En),
            other => Err(OcrError::config(format!(
                "不支持的 OcrMode 取值 {:?}，可选：{}",
                other,
                OcrMode::values_hint()
            ))),
        }
    }
}

string_enum!(ExportMode {
    Zh => "zh",
    En => "en",
    Bilingual => "bilingual",
} /// SRT 导出模式。
);

// ---------------------------------------------------------------------------
// 字幕位置标签（ASS/SSA 九宫格 \anN）
// ---------------------------------------------------------------------------

/// 字幕位置标签，对应 ASS/SSA 的九宫格对齐 `{\an1}`～`{\an9}`。
///
/// 序号含义（以画面为参照）：
/// - `An1` 左下、`An2` 下中、`An3` 右下
/// - `An4` 左中、`An5` 正中、`An6` 右中
/// - `An7` 左上、`An8` 上中、`An9` 右上
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleAlignment {
    An1,
    /// SRT 默认位置；导出时保持干净格式，不追加任何标签。
    #[default]
    An2,
    An3,
    An4,
    An5,
    An6,
    An7,
    /// 双框区场景下副字幕区默认位于画面上方。
    An8,
    An9,
}

impl SubtitleAlignment {
    pub const ALL: &'static [SubtitleAlignment] = &[
        SubtitleAlignment::An1,
        SubtitleAlignment::An2,
        SubtitleAlignment::An3,
        SubtitleAlignment::An4,
        SubtitleAlignment::An5,
        SubtitleAlignment::An6,
        SubtitleAlignment::An7,
        SubtitleAlignment::An8,
        SubtitleAlignment::An9,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            SubtitleAlignment::An1 => "an1",
            SubtitleAlignment::An2 => "an2",
            SubtitleAlignment::An3 => "an3",
            SubtitleAlignment::An4 => "an4",
            SubtitleAlignment::An5 => "an5",
            SubtitleAlignment::An6 => "an6",
            SubtitleAlignment::An7 => "an7",
            SubtitleAlignment::An8 => "an8",
            SubtitleAlignment::An9 => "an9",
        }
    }

    pub fn values_hint() -> String {
        Self::ALL
            .iter()
            .map(|a| a.as_str())
            .collect::<Vec<_>>()
            .join(" / ")
    }

    /// 返回 SRT 文本前缀标签；`An2` 为 SRT 默认位置，返回 `None` 以保持干净格式。
    pub fn as_srt_tag(&self) -> Option<&'static str> {
        match self {
            SubtitleAlignment::An1 => Some("{\\an1}"),
            SubtitleAlignment::An2 => None,
            SubtitleAlignment::An3 => Some("{\\an3}"),
            SubtitleAlignment::An4 => Some("{\\an4}"),
            SubtitleAlignment::An5 => Some("{\\an5}"),
            SubtitleAlignment::An6 => Some("{\\an6}"),
            SubtitleAlignment::An7 => Some("{\\an7}"),
            SubtitleAlignment::An8 => Some("{\\an8}"),
            SubtitleAlignment::An9 => Some("{\\an9}"),
        }
    }
}

impl fmt::Display for SubtitleAlignment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SubtitleAlignment {
    type Err = OcrError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "an1" => Ok(SubtitleAlignment::An1),
            "an2" => Ok(SubtitleAlignment::An2),
            "an3" => Ok(SubtitleAlignment::An3),
            "an4" => Ok(SubtitleAlignment::An4),
            "an5" => Ok(SubtitleAlignment::An5),
            "an6" => Ok(SubtitleAlignment::An6),
            "an7" => Ok(SubtitleAlignment::An7),
            "an8" => Ok(SubtitleAlignment::An8),
            "an9" => Ok(SubtitleAlignment::An9),
            other => Err(OcrError::config(format!(
                "不支持的 SubtitleAlignment 取值 {other:?}，可选：{}",
                SubtitleAlignment::values_hint()
            ))),
        }
    }
}

/// 字幕正文的成对包装（首尾括号 / 前后缀）。
///
/// 按行应用：空行与 `[OCR_FAILED]` 占位原样保留；已经同时带有指定前后缀的行
/// 不会重复包装。包装必须在 `{\anN}` 位置标签注入之前完成。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitleWrap {
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub suffix: String,
}

impl SubtitleWrap {
    pub fn new(prefix: impl Into<String>, suffix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            suffix: suffix.into(),
        }
    }

    /// 前后缀均为空时不产生任何包装。
    pub fn is_empty(&self) -> bool {
        self.prefix.is_empty() && self.suffix.is_empty()
    }

    /// 按行包装正文；保留原有换行与空行。
    pub fn apply(&self, text: &str) -> String {
        if self.is_empty() {
            return text.to_string();
        }
        text.split('\n')
            .map(|line| self.apply_line(line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn apply_line(&self, line: &str) -> String {
        // 保留 CRLF：行尾 `\r` 不参与判断，但原样回写。
        let (content, cr) = match line.strip_suffix('\r') {
            Some(content) => (content, "\r"),
            None => (line, ""),
        };
        let trimmed = content.trim();
        if trimmed.is_empty() || trimmed == OCR_FAILED_MARKER {
            return line.to_string();
        }
        let starts = self.prefix.is_empty() || trimmed.starts_with(self.prefix.as_str());
        let ends = self.suffix.is_empty() || trimmed.ends_with(self.suffix.as_str());
        // 已同时带有前后缀（如原字幕自带 `(...)`）时不再套一层。
        if starts && ends {
            return line.to_string();
        }
        format!("{}{}{}{}", self.prefix, content, self.suffix, cr)
    }
}

// ---------------------------------------------------------------------------
// 多字幕区域（最多 6 个）
// ---------------------------------------------------------------------------

/// 多字幕框上限。旧单/双框完全兼容，多框仅在此基础上扩展。
pub const MAX_SUBTITLE_REGIONS: usize = 6;

/// 区域视觉样式筛选规则的长度上限（按 Unicode 标量值计数）。
pub const MAX_STYLE_RULE_CHARS: usize = 500;

/// 区域自定义显示名称长度上限（按 Unicode 标量值计数）。
pub const MAX_REGION_NAME_CHARS: usize = 32;

/// 区域语义角色：决定 VAD / 纯视觉门控策略及导出展示标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionRole {
    #[default]
    General,
    Dialogue,
    Note,
    Ost,
}

impl RegionRole {
    pub fn is_general(&self) -> bool {
        matches!(self, Self::General)
    }

    /// 注释/屏幕字/OST 区域跳过人声 VAD（对齐精修与空窗补抽）。
    pub fn skips_speech_vad(self) -> bool {
        matches!(self, Self::Note | Self::Ost)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Dialogue => "dialogue",
            Self::Note => "note",
            Self::Ost => "ost",
        }
    }

    /// 导出/展示用短标签；`General` 无额外标签。
    pub fn short_label(self) -> Option<&'static str> {
        match self {
            Self::Dialogue => Some("主对白"),
            Self::Note => Some("注释"),
            Self::Ost => Some("OST"),
            Self::General => None,
        }
    }
}

/// 区域名称归一化：去除首尾空白，空串视为 `None`。
pub fn normalize_region_name(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// 样式规则分析意图：决定由中性视觉特征渲染成白名单还是黑名单规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StyleRuleIntent {
    /// 仅识别/保留匹配样本视觉样式的文字（白名单，降低跨框重复优先）。
    KeepMatching,
    /// 排除匹配样本视觉样式的文字（黑名单，保召回优先）。
    ExcludeMatching,
}

fn is_forbidden_style_rule_char(ch: char) -> bool {
    (ch != '\n' && ch.is_control())
        || matches!(
            ch,
            '\u{061C}'
                | '\u{200B}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// 唯一规范化入口：统一换行、拒绝控制字符与双向控制符、清理行尾空白并校验长度。
///
/// 规则（严格按顺序）：
/// 1. `None` 直接返回 `Ok(None)`；
/// 2. 统一 `\r\n` 与 `\r` 为 `\n`；
/// 3. 在 trim 之前检查控制字符（仅允许 `\n` 与可见字符/空格）；
/// 4. 清理每行行尾空白后按 `\n` 拼接，再整体 `trim()`，保留内部空格与换行；
/// 5. 结果为空返回 `Ok(None)`；
/// 6. 按 Unicode 标量值校验不超过 [`MAX_STYLE_RULE_CHARS`]。
pub fn normalize_style_rule(raw: Option<&str>) -> std::result::Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let unified = raw.replace("\r\n", "\n").replace('\r', "\n");
    if let Some(ch) = unified.chars().find(|&ch| is_forbidden_style_rule_char(ch)) {
        return Err(format!(
            "style_rule 含有非法控制字符 U+{:04X}，仅允许换行与可见字符",
            ch as u32
        ));
    }
    let cleaned = unified
        .split('\n')
        .map(|line| line.trim_end_matches(|c: char| c.is_whitespace()))
        .collect::<Vec<_>>()
        .join("\n");
    let normalized = cleaned.trim();
    if normalized.is_empty() {
        return Ok(None);
    }
    let count = normalized.chars().count();
    if count > MAX_STYLE_RULE_CHARS {
        return Err(format!(
            "style_rule 过长：{count} 个 Unicode 字符，上限为 {MAX_STYLE_RULE_CHARS}"
        ));
    }
    Ok(Some(normalized.to_string()))
}

fn default_region_slot() -> u8 {
    1
}

/// 单个字幕区域配置：位置 + 可选识别模式 + 对齐标签 + 首尾包装。
///
/// 旧单框/双框字段（`roi` / `secondary_roi` 等）仍保留；当 `regions` 为空时，
/// 由 [`crate::types::Manifest::effective_regions`] /
/// [`crate::config::RunConfig::effective_regions`] 自动回退成 1~2 个区域，
/// 保证既有 CLI 参数、旧 `manifest.json` 与测试行为不变。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubtitleRegionConfig {
    /// 1-based 槽位序号；仅用于展示与稳定排序。
    #[serde(default = "default_region_slot")]
    pub slot: u8,
    pub roi: Roi,
    /// `None` 时继承任务级 `mode`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<OcrMode>,
    #[serde(default)]
    pub alignment: SubtitleAlignment,
    #[serde(default)]
    pub wrap: SubtitleWrap,
    /// 可选工字字幕锚点行（Phase 2/3）；旧配置缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<SubtitleAnchorLine>,
    /// 区域级视觉样式筛选规则；旧配置缺省为 `None`（不做样式筛选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_rule: Option<String>,
    /// 区域语义角色；旧配置缺省为 `General`。
    #[serde(default, skip_serializing_if = "RegionRole::is_general")]
    pub role: RegionRole,
    /// 区域自定义显示名称；旧配置缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl SubtitleRegionConfig {
    pub fn new(slot: u8, roi: Roi, alignment: SubtitleAlignment) -> Self {
        Self {
            slot,
            roi,
            mode: None,
            alignment,
            wrap: SubtitleWrap::default(),
            anchor: None,
            style_rule: None,
            role: RegionRole::General,
            name: None,
        }
    }

    /// 校验区域内的可选锚点配置、样式规则与自定义名称（ROI 本身仍由调用方独立校验）。
    pub fn validate(&self) -> Result<()> {
        if let Some(ref anchor) = self.anchor {
            anchor.validate()?;
        }
        normalize_style_rule(self.style_rule.as_deref()).map_err(OcrError::Config)?;
        if let Some(name) = normalize_region_name(self.name.as_deref()) {
            let count = name.chars().count();
            if count > MAX_REGION_NAME_CHARS {
                return Err(OcrError::Config(format!(
                    "区域名称过长：{count} 个 Unicode 字符，上限为 {MAX_REGION_NAME_CHARS}"
                )));
            }
        }
        Ok(())
    }

    /// 区域自己的模式优先，缺省回退到任务级模式。
    pub fn effective_mode(&self, fallback: OcrMode) -> OcrMode {
        self.mode.unwrap_or(fallback)
    }
}

/// 由旧单/双框字段构造区域列表（1~2 个）。
fn legacy_regions(
    primary: Option<Roi>,
    primary_alignment: SubtitleAlignment,
    primary_wrap: &SubtitleWrap,
    secondary: Option<Roi>,
    secondary_alignment: SubtitleAlignment,
    secondary_wrap: &SubtitleWrap,
    mode: OcrMode,
) -> Vec<SubtitleRegionConfig> {
    let mut out = Vec::with_capacity(2);
    if let Some(roi) = primary {
        out.push(SubtitleRegionConfig {
            slot: 1,
            roi,
            mode: Some(mode),
            alignment: primary_alignment,
            wrap: primary_wrap.clone(),
            anchor: None,
            style_rule: None,
            role: RegionRole::General,
            name: None,
        });
    }
    if let Some(roi) = secondary {
        out.push(SubtitleRegionConfig {
            slot: (out.len() + 1) as u8,
            roi,
            mode: Some(mode),
            alignment: secondary_alignment,
            wrap: secondary_wrap.clone(),
            anchor: None,
            style_rule: None,
            role: RegionRole::General,
            name: None,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// SRT 文件编码。
///
/// 序列化固定为 `utf8` / `utf8bom`，反序列化额外兼容 `utf8_bom` / `utf-8-bom`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Encoding {
    #[serde(rename = "utf8", alias = "utf-8")]
    Utf8,
    #[serde(rename = "utf8bom", alias = "utf8_bom", alias = "utf-8-bom")]
    Utf8Bom,
}

impl Encoding {
    pub const ALL: &'static [Encoding] = &[Encoding::Utf8, Encoding::Utf8Bom];

    pub fn as_str(&self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf8",
            Encoding::Utf8Bom => "utf8bom",
        }
    }

    pub fn values_hint() -> String {
        "utf8 / utf8bom".to_string()
    }
}

impl fmt::Display for Encoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Encoding {
    type Err = OcrError;

    fn from_str(s: &str) -> Result<Self> {
        let normalized = s.trim().to_ascii_lowercase().replace(['-', '_'], "");
        match normalized.as_str() {
            "utf8" => Ok(Encoding::Utf8),
            "utf8bom" => Ok(Encoding::Utf8Bom),
            other => Err(OcrError::config(format!(
                "不支持的 Encoding 取值 {other:?}，可选：{}",
                Encoding::values_hint()
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// 帧 / 任务清单
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameEntry {
    /// 全局唯一编号，从 1 开始。
    pub id: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    /// 相对任务目录的 JPEG 文件名（图片落盘后）。
    pub image: PathBuf,
    /// 帧来源标记；`None` 表示常规抽帧，旧清单缺省按 `None` 处理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub tool_version: String,
    pub video: VideoMeta,
    pub roi: Roi,
    /// 主框区字幕位置标签（默认 `An2`）；旧清单缺省按 `An2` 处理。
    #[serde(default)]
    pub primary_alignment: SubtitleAlignment,
    /// 副框区（双层字幕场景）；旧清单缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_roi: Option<Roi>,
    /// 副框区字幕位置标签（默认 `An8`）；旧清单缺省按 `An8` 处理。
    #[serde(default = "default_secondary_alignment")]
    pub secondary_alignment: SubtitleAlignment,
    /// 主框区字幕首尾包装；旧清单缺省为空包装。
    #[serde(default)]
    pub primary_wrap: SubtitleWrap,
    /// 副框区字幕首尾包装；旧清单缺省为空包装。
    #[serde(default)]
    pub secondary_wrap: SubtitleWrap,
    /// 多字幕框（最多 6 个）；旧清单缺省为空，回退到 `roi` + `secondary_roi`。
    #[serde(default)]
    pub regions: Vec<SubtitleRegionConfig>,
    /// 当前任务目录实际执行的归一化样式筛选规则（子任务目录真源）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_style_rule: Option<String>,
    pub mode: OcrMode,
    /// 仅 `en` 单语模式生效的目标语言；旧清单缺省为 `None`（仅外文自动）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_language: Option<String>,
    pub fps: f32,
    pub dedup_mode: DedupMode,
    pub stitch_width: u32,
    pub batch_size: u32,
    /// 若本任务来自内封 PGS 图形字幕轨直出，记录其 0-based 字幕轨序号，供续跑识别。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pgs_subtitle_index: Option<usize>,
    /// Phase 3 续跑安全预留：是否启用 VAD 预筛；旧清单缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vad_enabled: Option<bool>,
    /// Phase 3 续跑安全预留：像素差预筛阈值；旧清单缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pixel_diff_thresh: Option<u8>,
    /// Phase 3 续跑安全预留：最短字幕时长（ms）；旧清单缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_duration_ms: Option<u64>,
    /// Phase 3 续跑安全预留：结束时间判定模式；旧清单缺省为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time_mode: Option<String>,
    pub frames: Vec<FrameEntry>,
}

fn default_secondary_alignment() -> SubtitleAlignment {
    SubtitleAlignment::An8
}

impl Manifest {
    pub const SCHEMA_VERSION: u32 = 1;

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        video: VideoMeta,
        roi: Roi,
        mode: OcrMode,
        fps: f32,
        dedup_mode: DedupMode,
        stitch_width: u32,
        batch_size: u32,
        frames: Vec<FrameEntry>,
    ) -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            tool_version: crate::VERSION.to_string(),
            video,
            roi,
            primary_alignment: SubtitleAlignment::An2,
            secondary_roi: None,
            secondary_alignment: SubtitleAlignment::An8,
            primary_wrap: SubtitleWrap::default(),
            secondary_wrap: SubtitleWrap::default(),
            regions: Vec::new(),
            effective_style_rule: None,
            mode,
            target_language: None,
            fps,
            dedup_mode,
            stitch_width,
            batch_size,
            pgs_subtitle_index: None,
            vad_enabled: None,
            pixel_diff_thresh: None,
            min_duration_ms: None,
            end_time_mode: None,
            frames,
        }
    }

    /// 记录 `en` 单语模式的目标语言（构建器链式调用）。
    pub fn with_target_language(mut self, target_language: Option<String>) -> Self {
        self.target_language = target_language
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self
    }

    /// 标记该清单来自内封 PGS 字幕直出（构建器链式调用）。
    pub fn with_pgs_subtitle_index(mut self, index: Option<usize>) -> Self {
        self.pgs_subtitle_index = index;
        self
    }

    /// 写入主/副框区及位置标签配置（构建器链式调用）。
    pub fn with_dual_roi(
        mut self,
        primary_alignment: SubtitleAlignment,
        secondary_roi: Option<Roi>,
        secondary_alignment: SubtitleAlignment,
    ) -> Self {
        self.primary_alignment = primary_alignment;
        self.secondary_roi = secondary_roi;
        self.secondary_alignment = secondary_alignment;
        self
    }

    /// 写入主/副框区字幕首尾包装（构建器链式调用）。
    pub fn with_wrap(mut self, primary_wrap: SubtitleWrap, secondary_wrap: SubtitleWrap) -> Self {
        self.primary_wrap = primary_wrap;
        self.secondary_wrap = secondary_wrap;
        self
    }

    /// 写入多字幕框配置（构建器链式调用，最多 [`MAX_SUBTITLE_REGIONS`] 个）。
    pub fn with_regions(mut self, regions: Vec<SubtitleRegionConfig>) -> Self {
        self.regions = regions.into_iter().take(MAX_SUBTITLE_REGIONS).collect();
        self
    }

    /// 写入当前任务目录实际执行的归一化样式规则（构建器链式调用）。
    pub fn with_effective_style_rule(mut self, effective_style_rule: Option<String>) -> Self {
        self.effective_style_rule = effective_style_rule;
        self
    }

    /// 实际生效的区域列表：
    /// - `regions` 非空时直接使用（最多 6 个）；
    /// - 为空时由旧字段 `roi` + `secondary_roi` 构造 1~2 个，保证旧清单 100% 兼容。
    pub fn effective_regions(&self) -> Vec<SubtitleRegionConfig> {
        if !self.regions.is_empty() {
            return self
                .regions
                .iter()
                .take(MAX_SUBTITLE_REGIONS)
                .cloned()
                .collect();
        }
        legacy_regions(
            Some(self.roi),
            self.primary_alignment,
            &self.primary_wrap,
            self.secondary_roi,
            self.secondary_alignment,
            &self.secondary_wrap,
            self.mode,
        )
    }
}

// ---------------------------------------------------------------------------
// 去重决策日志
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DedupAction {
    Keep,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DedupDecision {
    pub frame_index: u32,
    pub score: f32,
    pub threshold: f32,
    pub action: DedupAction,
}

// ---------------------------------------------------------------------------
// 失败标记
// ---------------------------------------------------------------------------

/// 单条持续失败（拆到单帧仍失败）时的占位标记。
pub const OCR_FAILED_MARKER: &str = "[OCR_FAILED]";

// ---------------------------------------------------------------------------
// 模型输出 / 字幕条目
// ---------------------------------------------------------------------------

fn de_null_to_empty<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value.unwrap_or_default())
}

/// 单条识别结果，字段缺失 / `null` / 空串统一归一化为 `""`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SubtitleItem {
    pub id: u32,
    #[serde(default, deserialize_with = "de_null_to_empty")]
    pub zh: String,
    #[serde(default, deserialize_with = "de_null_to_empty")]
    pub en: String,
}

impl SubtitleItem {
    pub fn is_empty(&self) -> bool {
        self.zh.trim().is_empty() && self.en.trim().is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OcrResponse {
    #[serde(default)]
    pub items: Vec<SubtitleItem>,
}

impl OcrResponse {
    /// 严格校验 id 集合与输入 `1..=expected_n` 完全一致（防漏号/跳号/重复/合并）。
    pub fn validate_ids(&self, expected_n: usize) -> Result<()> {
        let mut ids: Vec<u32> = self.items.iter().map(|i| i.id).collect();
        ids.sort_unstable();
        let expected: Vec<u32> = (1..=expected_n as u32).collect();
        if ids != expected {
            return Err(OcrError::Parse(format!(
                "id 集合不匹配：期望 1..={expected_n}，实际 {} 项（重复或缺失），前若干为 {:?}",
                self.items.len(),
                ids.iter().take(8).collect::<Vec<_>>()
            )));
        }
        Ok(())
    }
}

/// `results.jsonl` 的单行记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchRecord {
    pub batch_index: u32,
    pub first_id: u32,
    pub last_id: u32,
    pub mode: OcrMode,
    pub attempts: u32,
    pub items: Vec<SubtitleItem>,
}

// ---------------------------------------------------------------------------
// 字幕段（导出前）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub zh: String,
    pub en: String,
}

impl Segment {
    pub fn is_empty(&self) -> bool {
        self.zh.trim().is_empty() && self.en.trim().is_empty()
    }

    /// 是否为 `[OCR_FAILED]` 占位段。
    pub fn is_failure(&self) -> bool {
        self.zh.trim() == OCR_FAILED_MARKER || self.en.trim() == OCR_FAILED_MARKER
    }

    pub fn text_for(&self, mode: ExportMode) -> &str {
        match mode {
            ExportMode::Zh => &self.zh,
            ExportMode::En => &self.en,
            ExportMode::Bilingual => {
                if self.zh.trim().is_empty() {
                    &self.en
                } else {
                    &self.zh
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roi_parses_and_rejects() {
        let roi: Roi = "0.08,0.86,0.84,0.1".parse().unwrap();
        assert!((roi.w - 0.84).abs() < 1e-6);
        assert!("0.1,0.1,0.95,0.1".parse::<Roi>().is_err());
        assert!("1,2,3".parse::<Roi>().is_err());
    }

    #[test]
    fn roi_to_pixels_handles_edges_and_tiny_frames_without_panic() {
        // 贴右/贴底合法 ROI 不得因 clamp(2.0, 1.0) panic。
        let edge = Roi::new(0.9995, 0.9995, 0.0005, 0.0005);
        edge.validate().unwrap();
        let (x, y, w, h) = edge.to_pixels(1920, 1080);
        assert_eq!((x, y, w, h), (1918, 1078, 2, 2));
        assert!(x + w <= 1920 && y + h <= 1080);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);

        // 极小分辨率 frame_w < 2 / frame_h < 2 安全兜底不 panic。
        let full = Roi::new(0.0, 0.0, 1.0, 1.0);
        assert_eq!(full.to_pixels(1, 1080), (0, 0, 0, 1080));
        assert_eq!(full.to_pixels(1920, 1), (0, 0, 1920, 0));
        assert_eq!(edge.to_pixels(1, 1), (0, 0, 0, 0));
        assert_eq!(edge.to_pixels(0, 0), (0, 0, 0, 0));
        assert_eq!(edge.to_pixels(2, 2), (0, 0, 2, 2));
    }

    #[test]
    fn subtitle_anchor_line_defaults_and_serde_defaults() {
        assert_eq!(DEFAULT_ANCHOR_EXPAND_X, 0.10);
        assert_eq!(DEFAULT_ANCHOR_EXPAND_Y, 0.0);
        assert_eq!(MAX_ANCHOR_EXPAND_RATIO, 5.0);

        let def = SubtitleAnchorLine::default();
        assert_eq!(def.id, 1);
        assert_eq!(def.cx, 0.5);
        assert_eq!(def.cy, 0.90);
        assert_eq!(def.height, 0.06);
        assert_eq!(def.language, None);
        assert_eq!(def.dedup_expand_x, DEFAULT_ANCHOR_EXPAND_X);
        assert_eq!(def.dedup_expand_y, DEFAULT_ANCHOR_EXPAND_Y);
        assert_eq!(def.vlm_safe_roi, None);
        def.validate().unwrap();

        let empty: SubtitleAnchorLine = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, def);

        let partial: SubtitleAnchorLine =
            serde_json::from_str(r#"{"id": 3, "cx": 0.25, "language": "ko"}"#).unwrap();
        assert_eq!(partial.id, 3);
        assert_eq!(partial.cx, 0.25);
        assert_eq!(partial.cy, 0.90);
        assert_eq!(partial.height, 0.06);
        assert_eq!(partial.language.as_deref(), Some("ko"));
        assert_eq!(partial.dedup_expand_x, DEFAULT_ANCHOR_EXPAND_X);
        assert_eq!(partial.dedup_expand_y, DEFAULT_ANCHOR_EXPAND_Y);
        assert_eq!(partial.vlm_safe_roi, None);
        partial.validate().unwrap();

        let full = SubtitleAnchorLine {
            id: 2,
            cx: 0.4,
            cy: 0.8,
            height: 0.08,
            language: Some("zh".into()),
            dedup_expand_x: 0.2,
            dedup_expand_y: 0.0,
            vlm_safe_roi: Some(Roi::new(0.05, 0.76, 0.9, 0.08)),
        };
        let roundtrip: SubtitleAnchorLine =
            serde_json::from_str(&serde_json::to_string(&full).unwrap()).unwrap();
        assert_eq!(roundtrip, full);
    }

    #[test]
    fn subtitle_anchor_line_validate_rejects_invalid_inputs() {
        let base = SubtitleAnchorLine::default();
        base.validate().unwrap();

        let mut bad = base.clone();
        bad.id = 0;
        assert!(bad.validate().is_err());

        for (cx, cy) in [
            (f64::NAN, 0.9),
            (f64::INFINITY, 0.9),
            (-0.01, 0.9),
            (1.01, 0.9),
            (0.5, -0.01),
            (0.5, 1.01),
            (0.5, f64::NEG_INFINITY),
        ] {
            let a = SubtitleAnchorLine {
                cx,
                cy,
                ..base.clone()
            };
            assert!(a.validate().is_err(), "cx={cx}, cy={cy} 应被拒绝");
        }

        for height in [0.0, -0.1, 1.01, f64::NAN, f64::INFINITY] {
            let a = SubtitleAnchorLine {
                height,
                ..base.clone()
            };
            assert!(a.validate().is_err(), "height={height} 应被拒绝");
        }

        for (x, y) in [
            (-0.01, 0.0),
            (MAX_ANCHOR_EXPAND_RATIO + 0.01, 0.0),
            (0.0, -0.01),
            (0.0, MAX_ANCHOR_EXPAND_RATIO + 0.01),
            (f64::NAN, 0.0),
            (0.0, f64::INFINITY),
        ] {
            let a = SubtitleAnchorLine {
                dedup_expand_x: x,
                dedup_expand_y: y,
                ..base.clone()
            };
            assert!(a.validate().is_err(), "expand=({x},{y}) 应被拒绝");
        }

        let bad_safe = SubtitleAnchorLine {
            vlm_safe_roi: Some(Roi::new(0.5, 0.5, 0.6, 0.2)),
            ..base.clone()
        };
        assert!(bad_safe.validate().is_err());

        let edge = SubtitleAnchorLine {
            id: 1,
            cx: 0.0,
            cy: 0.0,
            height: 1.0,
            dedup_expand_x: MAX_ANCHOR_EXPAND_RATIO,
            dedup_expand_y: 0.0,
            ..base
        };
        edge.validate().unwrap();
    }

    #[test]
    fn subtitle_anchor_line_horizontal_band_clamps_edges() {
        let anchor = SubtitleAnchorLine::default();
        let band = anchor.to_horizontal_band_roi(0.0).unwrap();
        assert_eq!((band.x, band.w), (0.0, 1.0));
        assert!((band.y - 0.87).abs() < 1e-5, "{band:?}");
        assert!((band.h - 0.06).abs() < 1e-5, "{band:?}");
        band.validate().unwrap();

        let padded = anchor.to_horizontal_band_roi(0.5).unwrap();
        assert!((padded.y - 0.84).abs() < 1e-5, "{padded:?}");
        assert!((padded.h - 0.12).abs() < 1e-5, "{padded:?}");
        padded.validate().unwrap();

        // 贴顶：y0 被 clamp 到 0，仍保持正高度。
        let top = SubtitleAnchorLine {
            cy: 0.01,
            height: 0.06,
            ..Default::default()
        }
        .to_horizontal_band_roi(1.0)
        .unwrap();
        assert_eq!(top.y, 0.0);
        assert!((top.h - 0.10).abs() < 1e-5, "{top:?}");
        assert!(top.y + top.h <= 1.0);
        top.validate().unwrap();

        // 贴底：y1 被 clamp 到 1.0，y + h 严格不越界。
        let bottom = SubtitleAnchorLine {
            cy: 0.99,
            height: 0.06,
            ..Default::default()
        }
        .to_horizontal_band_roi(1.0)
        .unwrap();
        assert!((bottom.y - 0.90).abs() < 1e-5, "{bottom:?}");
        assert!((bottom.h - 0.10).abs() < 1e-5, "{bottom:?}");
        assert!(bottom.y + bottom.h <= 1.0, "{bottom:?}");
        bottom.validate().unwrap();

        let at_baseline = SubtitleAnchorLine {
            cy: 1.0,
            height: 0.06,
            ..Default::default()
        }
        .to_horizontal_band_roi(0.0)
        .unwrap();
        assert!((at_baseline.h - 0.03).abs() < 1e-5, "{at_baseline:?}");
        assert!(at_baseline.y + at_baseline.h <= 1.0);
        at_baseline.validate().unwrap();

        for bad_pad in [-0.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                anchor.to_horizontal_band_roi(bad_pad).is_err(),
                "padding={bad_pad} 应被拒绝"
            );
        }
    }

    #[test]
    fn subtitle_anchor_line_from_roi_roundtrip_and_validation() {
        let roi = Roi::new(0.1, 0.8, 0.8, 0.1);
        let anchor = SubtitleAnchorLine::from_roi(2, &roi, Some("zh".into())).unwrap();
        assert_eq!(anchor.id, 2);
        assert!((anchor.cx - 0.5).abs() < 1e-6, "{anchor:?}");
        assert!((anchor.cy - 0.85).abs() < 1e-6, "{anchor:?}");
        assert!((anchor.height - 0.1).abs() < 1e-6, "{anchor:?}");
        assert_eq!(anchor.language.as_deref(), Some("zh"));
        assert_eq!(anchor.dedup_expand_x, DEFAULT_ANCHOR_EXPAND_X);
        assert_eq!(anchor.dedup_expand_y, DEFAULT_ANCHOR_EXPAND_Y);
        assert_eq!(anchor.vlm_safe_roi, Some(roi));
        anchor.validate().unwrap();

        let band = anchor.to_horizontal_band_roi(0.0).unwrap();
        assert!((band.y - roi.y).abs() < 1e-6, "{band:?}");
        assert!((band.h - roi.h).abs() < 1e-6, "{band:?}");
        assert_eq!((band.x, band.w), (0.0, 1.0));
        band.validate().unwrap();

        // 贴底 ROI 反推再生成条带也不越界。
        let bottom_roi = Roi::new(0.1, 0.9, 0.8, 0.1);
        let bottom = SubtitleAnchorLine::from_roi(3, &bottom_roi, None).unwrap();
        let bottom_band = bottom.to_horizontal_band_roi(0.0).unwrap();
        assert!(bottom_band.y + bottom_band.h <= 1.0);
        bottom_band.validate().unwrap();

        let invalid = Roi::new(0.5, 0.5, 0.6, 0.2);
        assert!(SubtitleAnchorLine::from_roi(1, &invalid, None).is_err());
    }

    #[test]
    fn subtitle_anchor_line_from_roi_rejects_id_zero_and_clamps_tolerant_roi() {
        assert!(
            SubtitleAnchorLine::from_roi(0, &Roi::new(0.1, 0.8, 0.8, 0.1), None).is_err(),
            "id == 0 必须被拒绝"
        );

        // Roi::validate 容忍 f32::EPSILON 越界；反推锚点后 cx 需 clamp 回 [0, 1] 且自身合法。
        let edge_roi = Roi::new(1.0, 0.2, f32::EPSILON, 0.1);
        edge_roi.validate().unwrap();
        let anchor = SubtitleAnchorLine::from_roi(1, &edge_roi, None).unwrap();
        anchor.validate().unwrap();
        assert_eq!(anchor.cx, 1.0);
        assert!((anchor.cy - 0.25).abs() < 1e-6, "{anchor:?}");
    }

    #[test]
    fn subtitle_anchor_line_horizontal_band_handles_tiny_height_and_huge_padding() {
        for (cy, height, pad) in [
            (0.0, 1e-10, 0.0),
            (0.0, 1e-300, 0.0),
            (1.0, 1e-10, 0.0),
            (1.0, 1e-300, 0.0),
            (0.0, 1e-10, f64::MAX),
            (1.0, 1e-10, f64::MAX),
            (0.5, 0.06, f64::MAX),
        ] {
            let anchor = SubtitleAnchorLine {
                cy,
                height,
                ..Default::default()
            };
            let band = anchor.to_horizontal_band_roi(pad).unwrap_or_else(|e| {
                panic!("cy={cy}, height={height}, pad={pad} 应返回合法条带：{e}")
            });
            band.validate().unwrap_or_else(|e| {
                panic!("cy={cy}, height={height}, pad={pad} 条带应合法：{band:?} / {e}")
            });
            assert!(
                band.h > 0.0 && band.y >= 0.0 && band.y + band.h <= 1.0,
                "cy={cy}, height={height}, pad={pad}: {band:?}"
            );
        }
    }

    #[test]
    fn subtitle_anchor_line_horizontal_band_outward_rounds_tiny_height() {
        let anchor = SubtitleAnchorLine {
            cy: 0.6,
            height: 1e-300,
            ..Default::default()
        };
        let roi = anchor.to_horizontal_band_roi(0.0).unwrap();
        roi.validate().unwrap();
        assert!((roi.y as f64) <= 0.6, "{roi:?}");
        assert!(0.6 <= ((roi.y + roi.h) as f64), "{roi:?}");
        assert!(roi.y >= 0.0 && roi.y + roi.h <= 1.0, "{roi:?}");
    }

    #[test]
    fn subtitle_anchor_line_horizontal_band_strict_f64_endpoints() {
        // f32 舍入后端点不得越过 1.0 或漏盖 cy（含 2^-26 ULP 级别的贴底反例）。
        for raw_height in [1.0 - (2.0_f64).powi(-26), 1.0 - 3.0 * (2.0_f64).powi(-26)] {
            let anchor = SubtitleAnchorLine {
                cy: 1.0,
                height: raw_height,
                ..Default::default()
            };
            let roi = anchor
                .to_horizontal_band_roi(0.5)
                .unwrap_or_else(|e| panic!("height={raw_height} 应生成合法条带：{e}"));
            let y = f64::from(roi.y);
            let end = y + f64::from(roi.h);
            assert!((0.0..=1.0).contains(&y), "height={raw_height}: {roi:?}");
            assert!(
                y <= anchor.cy && anchor.cy <= end,
                "height={raw_height} 未严格覆盖 cy：y={y}, end={end}, cy={}",
                anchor.cy
            );
            assert!(end <= 1.0, "height={raw_height} 越界：end={end}");
            assert!(roi.h > 0.0, "height={raw_height}: {roi:?}");
            roi.validate().unwrap();
        }
    }

    #[test]
    fn id_set_must_be_exact() {
        let resp = OcrResponse {
            items: vec![
                SubtitleItem {
                    id: 1,
                    ..Default::default()
                },
                SubtitleItem {
                    id: 3,
                    ..Default::default()
                },
            ],
        };
        assert!(resp.validate_ids(2).is_err());
    }

    #[test]
    fn null_fields_become_empty() {
        let raw = r#"{"items":[{"id":1,"zh":null,"en":"hi"}]}"#;
        let resp: OcrResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(resp.items[0].zh, "");
        assert_eq!(resp.items[0].en, "hi");
    }

    #[test]
    fn subtitle_alignment_tags_and_serde() {
        assert_eq!(SubtitleAlignment::default(), SubtitleAlignment::An2);
        assert_eq!(SubtitleAlignment::An2.as_srt_tag(), None);
        assert_eq!(SubtitleAlignment::An8.as_srt_tag(), Some("{\\an8}"));
        assert_eq!(SubtitleAlignment::An1.as_srt_tag(), Some("{\\an1}"));
        assert_eq!(
            serde_json::to_string(&SubtitleAlignment::An9).unwrap(),
            "\"an9\""
        );
        assert_eq!(
            serde_json::from_str::<SubtitleAlignment>("\"an8\"").unwrap(),
            SubtitleAlignment::An8
        );
        assert_eq!(
            "AN8".parse::<SubtitleAlignment>().unwrap(),
            SubtitleAlignment::An8
        );
        assert!("middle".parse::<SubtitleAlignment>().is_err());
    }

    #[test]
    fn aspect_deviation_is_relative() {
        let a = VideoMeta {
            path: "a".into(),
            width: 1920,
            height: 800,
            duration_ms: 0,
            fps: 24.0,
            bit_depth: Some(8),
            codec: None,
            pix_fmt: None,
            subtitle_streams: Vec::new(),
            container: None,
            audio_codec: None,
        };
        let b = VideoMeta {
            width: 1920,
            height: 818,
            ..a.clone()
        };
        assert!(aspect_deviation_percent(&a, &b) > 2.0);
    }

    #[test]
    fn ocr_mode_serde_defaults_and_legacy_alias() {
        assert_eq!(OcrMode::default(), OcrMode::Auto);
        assert_eq!(serde_json::to_string(&OcrMode::Auto).unwrap(), "\"auto\"");
        assert_eq!(
            serde_json::from_str::<OcrMode>("\"auto\"").unwrap(),
            OcrMode::Auto
        );
        assert_eq!(
            serde_json::from_str::<OcrMode>("\"bilingual\"").unwrap(),
            OcrMode::Bilingual
        );
        // 旧值 `foreign` 必须继续解析为“仅外语”。
        assert_eq!(
            serde_json::from_str::<OcrMode>("\"foreign\"").unwrap(),
            OcrMode::En
        );
        assert_eq!("foreign".parse::<OcrMode>().unwrap(), OcrMode::En);
        assert_eq!("AUTO".parse::<OcrMode>().unwrap(), OcrMode::Auto);
        assert_eq!(OcrMode::values_hint(), "auto / bilingual / zh / en");
        assert!("klingon".parse::<OcrMode>().is_err());
    }

    #[test]
    fn subtitle_wrap_applies_per_line_and_skips_failures() {
        let wrap = SubtitleWrap::new("(", ")");
        assert_eq!(wrap.apply("普通单行"), "(普通单行)");
        assert_eq!(wrap.apply("第一行\n第二行"), "(第一行)\n(第二行)");
        // 空行与失败占位原样保留。
        assert_eq!(
            wrap.apply("第一行\n\n[OCR_FAILED]"),
            "(第一行)\n\n[OCR_FAILED]"
        );
        // 已同时带前后缀不重复套壳。
        assert_eq!(wrap.apply("(已有括号)"), "(已有括号)");
        assert_eq!(wrap.apply("(已有括号)\n新行"), "(已有括号)\n(新行)");
        // CRLF 行尾保持不变。
        assert_eq!(wrap.apply("第一行\r\n第二行"), "(第一行)\r\n(第二行)");

        for (prefix, suffix) in [("(", ")"), ("（", "）"), ("【", "】")] {
            let w = SubtitleWrap::new(prefix, suffix);
            assert_eq!(w.apply("文本"), format!("{prefix}文本{suffix}"));
        }
        // 空包装完全不动正文。
        let empty = SubtitleWrap::default();
        assert!(empty.is_empty());
        assert_eq!(empty.apply("原样\n保留"), "原样\n保留");
    }

    #[test]
    fn subtitle_wrap_serde_defaults_and_roundtrip() {
        let legacy: SubtitleWrap = serde_json::from_str("{}").unwrap();
        assert!(legacy.is_empty());
        let wrap = SubtitleWrap::new("（", "）");
        let roundtrip: SubtitleWrap =
            serde_json::from_str(&serde_json::to_string(&wrap).unwrap()).unwrap();
        assert_eq!(roundtrip, wrap);
    }

    #[test]
    fn manifest_dual_roi_defaults_are_backward_compatible() {
        let legacy_json = r#"{
            "schema_version": 1,
            "tool_version": "0.1.0",
            "video": {
                "path": "a.mp4",
                "width": 1920,
                "height": 1080,
                "duration_ms": 1000,
                "fps": 24.0
            },
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "mode": "bilingual",
            "fps": 2.0,
            "dedup_mode": "iou",
            "stitch_width": 1280,
            "batch_size": 18,
            "frames": []
        }"#;
        let legacy: Manifest = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.primary_alignment, SubtitleAlignment::An2);
        assert!(legacy.secondary_roi.is_none());
        assert_eq!(legacy.secondary_alignment, SubtitleAlignment::An8);
        assert!(legacy.target_language.is_none());
        assert!(legacy.primary_wrap.is_empty());
        assert!(legacy.secondary_wrap.is_empty());

        let dual = legacy
            .with_dual_roi(
                SubtitleAlignment::An1,
                Some(Roi::new(0.1, 0.05, 0.8, 0.1)),
                SubtitleAlignment::An9,
            )
            .with_wrap(SubtitleWrap::new("【", "】"), SubtitleWrap::new("(", ")"))
            .with_target_language(Some(" 韩语 ".into()));
        let roundtrip: Manifest =
            serde_json::from_str(&serde_json::to_string(&dual).unwrap()).unwrap();
        assert_eq!(roundtrip.primary_alignment, SubtitleAlignment::An1);
        assert_eq!(roundtrip.secondary_roi, Some(Roi::new(0.1, 0.05, 0.8, 0.1)));
        assert_eq!(roundtrip.secondary_alignment, SubtitleAlignment::An9);
        assert_eq!(roundtrip.primary_wrap, SubtitleWrap::new("【", "】"));
        assert_eq!(roundtrip.secondary_wrap, SubtitleWrap::new("(", ")"));
        assert_eq!(roundtrip.target_language.as_deref(), Some("韩语"));
    }

    #[test]
    fn region_anchor_defaults_and_validation_are_backward_compatible() {
        let legacy: SubtitleRegionConfig =
            serde_json::from_str(r#"{"slot":1,"roi":{"x":0.1,"y":0.8,"w":0.8,"h":0.1}}"#).unwrap();
        assert!(legacy.anchor.is_none());
        legacy.validate().unwrap();

        let mut region = SubtitleRegionConfig::new(1, legacy.roi, SubtitleAlignment::An2);
        assert!(region.anchor.is_none());
        region.anchor = Some(SubtitleAnchorLine::default());
        region.validate().unwrap();
        let json = serde_json::to_string(&region).unwrap();
        let roundtrip: SubtitleRegionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip.anchor, region.anchor);

        let bad = SubtitleAnchorLine {
            id: 0,
            ..Default::default()
        };
        region.anchor = Some(bad);
        assert!(region.validate().is_err());
    }

    #[test]
    fn region_role_and_name_serde_are_backward_compatible() {
        let legacy: SubtitleRegionConfig =
            serde_json::from_str(r#"{"slot":1,"roi":{"x":0.1,"y":0.8,"w":0.8,"h":0.1}}"#).unwrap();
        assert_eq!(legacy.role, RegionRole::General);
        assert_eq!(legacy.name, None);
        assert!(legacy.role.is_general());
        assert!(legacy.role.short_label().is_none());
        assert!(!legacy.role.skips_speech_vad());

        let json = serde_json::to_string(&legacy).unwrap();
        assert!(!json.contains("\"role\""), "{json}");
        assert!(!json.contains("\"name\""), "{json}");

        for (role, serde_name, label, skips) in [
            (RegionRole::Dialogue, "dialogue", Some("主对白"), false),
            (RegionRole::Note, "note", Some("注释"), true),
            (RegionRole::Ost, "ost", Some("OST"), true),
            (RegionRole::General, "general", None, false),
        ] {
            assert_eq!(role.as_str(), serde_name);
            assert_eq!(role.short_label(), label);
            assert_eq!(role.skips_speech_vad(), skips);
            let roundtrip: RegionRole = serde_json::from_str(&format!("\"{serde_name}\"")).unwrap();
            assert_eq!(roundtrip, role);
        }

        let role_region: SubtitleRegionConfig = serde_json::from_str(
            r#"{"slot":1,"roi":{"x":0.1,"y":0.8,"w":0.8,"h":0.1},"role":"note","name":"注释区"}"#,
        )
        .unwrap();
        assert_eq!(role_region.role, RegionRole::Note);
        assert_eq!(role_region.name.as_deref(), Some("注释区"));
        assert_eq!(
            normalize_region_name(Some("  注释区  ")).as_deref(),
            Some("注释区")
        );
        assert_eq!(normalize_region_name(Some("   ")), None);
        assert_eq!(normalize_region_name(None), None);

        let mut region =
            SubtitleRegionConfig::new(1, Roi::new(0.1, 0.8, 0.8, 0.1), SubtitleAlignment::An2);
        region.name = Some(" ".repeat(4) + &"字".repeat(MAX_REGION_NAME_CHARS));
        region.validate().unwrap();
        region.name = Some("字".repeat(MAX_REGION_NAME_CHARS + 1));
        let err = region.validate().expect_err("超长区域名应被拒绝");
        assert!(err.to_string().contains("区域名称过长"), "{err}");
    }

    #[test]
    fn manifest_phase3_compat_fields_default_and_roundtrip() {
        let legacy_json = r#"{
            "schema_version": 1,
            "tool_version": "0.1.0",
            "video": {"path":"a.mp4","width":1920,"height":1080,"duration_ms":1000,"fps":24.0},
            "roi": {"x":0.1,"y":0.8,"w":0.8,"h":0.1},
            "mode": "bilingual",
            "fps": 2.0,
            "dedup_mode": "iou",
            "stitch_width": 1280,
            "batch_size": 18,
            "frames": []
        }"#;
        let mut manifest: Manifest = serde_json::from_str(legacy_json).unwrap();
        assert!(manifest.vad_enabled.is_none());
        assert!(manifest.pixel_diff_thresh.is_none());
        assert!(manifest.min_duration_ms.is_none());
        assert!(manifest.end_time_mode.is_none());

        manifest.vad_enabled = Some(true);
        manifest.pixel_diff_thresh = Some(25);
        manifest.min_duration_ms = Some(100);
        manifest.end_time_mode = Some("next_frame".into());
        let roundtrip: Manifest =
            serde_json::from_str(&serde_json::to_string(&manifest).unwrap()).unwrap();
        assert_eq!(roundtrip.vad_enabled, Some(true));
        assert_eq!(roundtrip.pixel_diff_thresh, Some(25));
        assert_eq!(roundtrip.min_duration_ms, Some(100));
        assert_eq!(roundtrip.end_time_mode.as_deref(), Some("next_frame"));
    }

    #[test]
    fn normalize_style_rule_handles_none_blank_and_whitespace_cleanup() {
        assert_eq!(normalize_style_rule(None).unwrap(), None);
        assert_eq!(normalize_style_rule(Some("")).unwrap(), None);
        assert_eq!(normalize_style_rule(Some("   \r\n  ")).unwrap(), None);

        // 统一 CRLF / CR，清理每行行尾空白并整体 trim，保留内部空格与空行。
        let raw = "  第一行  \r\n第二  行   \r第三行\n\n";
        let normalized = normalize_style_rule(Some(raw)).unwrap();
        assert_eq!(normalized.as_deref(), Some("第一行\n第二  行\n第三行"));

        // 内部引号与换行保留给后续 Prompt 转义。
        let quoted = normalize_style_rule(Some(" 花体 \"连笔\" \n 阴影 ")).unwrap();
        assert_eq!(quoted.as_deref(), Some("花体 \"连笔\"\n 阴影"));
    }

    #[test]
    fn normalize_style_rule_rejects_control_and_bidi_chars_before_trim() {
        for bad in [
            "\0abc",
            "abc\0",
            " \0 ",
            " \t ",
            "a\tb",
            "a\u{0007}b",
            "a\u{007F}b",
            "前缀'\u{202E}反转",
            "a\u{2066}b",
            "\u{061C}abc",
            "abc\u{200E}",
            "abc\u{200F}",
            "\u{2069}abc",
            "\u{2060}abc",
            "行一\r\n第\u{202A}二行",
        ] {
            let err = normalize_style_rule(Some(bad)).expect_err("应拒绝非法控制字符");
            assert!(err.contains("控制字符"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn normalize_style_rule_rejects_invisible_format_chars_with_codepoint() {
        // U+200B 零宽空格不会进入 trim，必须显式拒绝，防止视觉空规则变成有效规则。
        let err = normalize_style_rule(Some(" \u{200B}\r\n ")).expect_err("应拒绝 U+200B");
        assert!(err.contains("U+200B"), "{err}");
        assert_eq!(normalize_style_rule(Some(" \r\n ")).unwrap(), None);

        // U+FEFF BOM 同样必须显式拒绝。
        let err =
            normalize_style_rule(Some("白色字芯\u{FEFF}、黑色描边")).expect_err("应拒绝 U+FEFF");
        assert!(err.contains("U+FEFF"), "{err}");
        assert_eq!(
            normalize_style_rule(Some("白色字芯、黑色描边"))
                .unwrap()
                .as_deref(),
            Some("白色字芯、黑色描边")
        );

        // U+200C/U+200D 可能参与正常字形组合，不得误拦。
        let joined = "白色字芯\u{200C}\u{200D}描边";
        assert_eq!(
            normalize_style_rule(Some(joined)).unwrap().as_deref(),
            Some(joined)
        );

        let mut region =
            SubtitleRegionConfig::new(1, Roi::new(0.1, 0.8, 0.8, 0.1), SubtitleAlignment::An2);
        region.style_rule = Some(" \u{200B}\r\n ".into());
        let err = region.validate().expect_err("validate 应拒绝 U+200B");
        assert!(err.to_string().contains("U+200B"), "{err}");
        region.style_rule = Some(" \r\n ".into());
        region.validate().unwrap();
    }

    #[test]
    fn normalize_style_rule_enforces_500_unicode_scalar_limit() {
        let ok_500 = "字".repeat(MAX_STYLE_RULE_CHARS);
        let normalized = normalize_style_rule(Some(&ok_500)).unwrap();
        assert_eq!(normalized.as_deref(), Some(ok_500.as_str()));

        // 中文 3 字节/字，按 Unicode 标量值计数而非字节数。
        let too_long = "字".repeat(MAX_STYLE_RULE_CHARS + 1);
        let err = normalize_style_rule(Some(&too_long)).expect_err("超限应报错");
        assert!(err.contains("500"), "{err}");
        assert!(err.contains("501"), "{err}");
    }

    #[test]
    fn style_rule_fields_are_backward_compatible_and_roundtrip() {
        let legacy_region: SubtitleRegionConfig =
            serde_json::from_str(r#"{"slot":1,"roi":{"x":0.1,"y":0.8,"w":0.8,"h":0.1}}"#).unwrap();
        assert!(legacy_region.style_rule.is_none());
        legacy_region.validate().unwrap();
        let json = serde_json::to_string(&legacy_region).unwrap();
        assert!(!json.contains("style_rule"), "None 不应序列化：{json}");

        let legacy_manifest_json = r#"{
            "schema_version": 1,
            "tool_version": "0.1.0",
            "video": {"path":"a.mp4","width":1920,"height":1080,"duration_ms":1000,"fps":24.0},
            "roi": {"x":0.1,"y":0.8,"w":0.8,"h":0.1},
            "mode": "bilingual",
            "fps": 2.0,
            "dedup_mode": "iou",
            "stitch_width": 1280,
            "batch_size": 18,
            "frames": []
        }"#;
        let legacy_manifest: Manifest = serde_json::from_str(legacy_manifest_json).unwrap();
        assert!(legacy_manifest.effective_style_rule.is_none());
        let manifest_json = serde_json::to_string(&legacy_manifest).unwrap();
        assert!(!manifest_json.contains("effective_style_rule"));

        let mut region = SubtitleRegionConfig::new(1, legacy_region.roi, SubtitleAlignment::An2);
        region.style_rule = Some("倾斜连笔手写花体".into());
        let roundtrip_region: SubtitleRegionConfig =
            serde_json::from_str(&serde_json::to_string(&region).unwrap()).unwrap();
        assert_eq!(
            roundtrip_region.style_rule.as_deref(),
            Some("倾斜连笔手写花体")
        );

        let manifest = legacy_manifest
            .with_regions(vec![region])
            .with_effective_style_rule(Some("仅保留手写花体".into()));
        let roundtrip_manifest: Manifest =
            serde_json::from_str(&serde_json::to_string(&manifest).unwrap()).unwrap();
        assert_eq!(
            roundtrip_manifest.effective_style_rule.as_deref(),
            Some("仅保留手写花体")
        );
        assert_eq!(
            roundtrip_manifest.regions[0].style_rule.as_deref(),
            Some("倾斜连笔手写花体")
        );
    }

    #[test]
    fn region_validate_rejects_illegal_style_rule() {
        let mut region =
            SubtitleRegionConfig::new(1, Roi::new(0.1, 0.8, 0.8, 0.1), SubtitleAlignment::An2);
        region.style_rule = Some("正常规则".into());
        region.validate().unwrap();

        region.style_rule = Some("含\u{202E}双向控制符".into());
        let err = region.validate().expect_err("非法控制符应报错");
        assert!(err.to_string().contains("控制字符"), "{err}");

        region.style_rule = Some("x".repeat(MAX_STYLE_RULE_CHARS + 1));
        let err = region.validate().expect_err("超限应报错");
        assert!(err.to_string().contains("500"), "{err}");
    }
}
