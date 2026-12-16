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
}

impl SubtitleRegionConfig {
    pub fn new(slot: u8, roi: Roi, alignment: SubtitleAlignment) -> Self {
        Self {
            slot,
            roi,
            mode: None,
            alignment,
            wrap: SubtitleWrap::default(),
        }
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
        });
    }
    if let Some(roi) = secondary {
        out.push(SubtitleRegionConfig {
            slot: (out.len() + 1) as u8,
            roi,
            mode: Some(mode),
            alignment: secondary_alignment,
            wrap: secondary_wrap.clone(),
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
            mode,
            target_language: None,
            fps,
            dedup_mode,
            stitch_width,
            batch_size,
            pgs_subtitle_index: None,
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
}
