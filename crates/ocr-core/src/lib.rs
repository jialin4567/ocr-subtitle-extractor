//! 硬字幕 OCR 提取核心引擎。
//!
//! 模块划分与 `ocr_v3_0.md` 的四段式流水线一一对应：
//! - [`ffmpeg`] 阶段一/二：探针、单帧预览、抽帧管道、字幕轨导出
//! - [`pgs`]    阶段二：Blu-ray PGS（`.sup`）二进制解析与字幕图渲染
//! - [`dedup`]  阶段二：Otsu + 前景 IoU 去重（保留 MAD 对照）
//! - [`stitch`] 阶段三：纵向拼图（Sprite Sheet）
//! - [`vlm`]    阶段三：OpenAI 兼容接口调用与 JSON 稳定解析
//! - [`store`]  阶段四：任务目录 + JSONL 断点续跑
//! - [`srt`]    阶段四：后处理合并与 SRT 导出
//! - [`pipeline`] 串联上述模块的执行编排
//!
//! 本 crate 不依赖 clap / Tauri，供 CLI 与桌面端复用。

pub mod config;
pub mod dedup;
pub mod error;
pub mod ffmpeg;
pub mod frame_features;
pub mod pgs;
pub mod pipeline;
pub mod pre_ocr_filter;
pub mod prompt;
pub mod srt;
pub mod stitch;
pub mod store;
pub mod types;
pub mod vad_gap_rescue;
pub mod vlm;

pub mod auto_roi;
pub mod lang_classifier;
pub mod text_detector;
pub mod vad;

pub use types::SubtitleWrap;
pub use vlm::{
    OcrRequestContext, StyleRuleAnalyzeRequest, StyleRuleAnalyzeResult, MAX_STYLE_SAMPLE_BYTES,
    MAX_STYLE_SAMPLE_DIM, MAX_STYLE_SAMPLE_PIXELS, MAX_STYLE_STITCH_HEIGHT, MAX_STYLE_STITCH_WIDTH,
    MAX_STYLE_TOTAL_INPUT_PIXELS,
};

pub const APP_NAME: &str = "ocr-hardsub";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 任务目录清单文件固定名（原子写入的判定依据）。
pub const MANIFEST_FILE: &str = "manifest.json";
/// 逐批识别结果追加文件固定名。
pub const RESULTS_FILE: &str = "results.jsonl";
/// 去重决策日志固定名，便于阶段 1 调参。
pub const DECISIONS_FILE: &str = "dedup_decisions.jsonl";
