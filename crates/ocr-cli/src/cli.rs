use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use ocr_core::types::{DedupMode, Encoding, ExportMode, OcrMode, Roi, SubtitleAlignment};

/// 跨平台长视频硬字幕 OCR 提取工具（阶段 1 CLI 原型）。
///
/// 示例：
///   ocr probe movie.mkv
///   ocr run movie.mkv --roi 0.08,0.86,0.84,0.10 --dry-run
///   ocr smoke --rows 18 --mode bilingual
#[derive(Debug, Parser)]
#[command(name = "ocr", version, about, propagate_version = true)]
pub struct Cli {
    /// 显式指定 ffmpeg 路径（默认自动探测 PATH / 常见目录）
    #[arg(long, global = true, value_name = "PATH")]
    pub ffmpeg: Option<std::path::PathBuf>,
    /// 显式指定 ffprobe 路径
    #[arg(long, global = true, value_name = "PATH")]
    pub ffprobe: Option<std::path::PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// 完整流水线：抽帧 → 去重 → 拼图 → 识别 → SRT 导出
    Run(Box<RunArgs>),
    /// 检测外部 FFmpeg/FFprobe 与视频元数据
    Probe(ProbeArgs),
    /// Prompt / 请求体冒烟测试（阶段 1 步骤②，不发起网络请求）
    Smoke(SmokeArgs),
}

#[derive(Args, Clone, Default)]
pub struct ApiArgs {
    /// OpenAI 兼容接口 Base URL（如 https://host/v1）
    #[arg(long, value_name = "URL")]
    pub api_base: Option<String>,
    /// API Key（建议改用环境变量 OCR_API_KEY）
    #[arg(long, value_name = "KEY")]
    pub api_key: Option<String>,
    /// 视觉模型名
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
    /// API 并发数（1~32）
    #[arg(long, value_name = "N")]
    pub concurrency: Option<u8>,
    /// 单请求超时秒数
    #[arg(long, value_name = "SECS")]
    pub timeout: Option<u64>,
    /// 关闭 response_format=json_object（中转站不支持时使用）
    #[arg(long)]
    pub no_json_object: bool,
    /// 允许模型保留思考/推理输出（默认关闭，避免额外 token 与延迟）
    #[arg(long)]
    pub allow_thinking: bool,
    /// 合并到请求体顶层的额外 JSON 对象（如 '{"top_k":1}'）
    #[arg(long, value_name = "JSON")]
    pub extra_body: Option<String>,
    /// 每分钟最大请求数（主动限速；0 或省略表示不限速）
    #[arg(long, value_name = "N")]
    pub rpm: Option<u32>,
}

impl std::fmt::Debug for ApiArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiArgs")
            .field("api_base", &self.api_base)
            .field("api_key", &mask_key(self.api_key.as_deref()))
            .field("model", &self.model)
            .field("concurrency", &self.concurrency)
            .field("timeout", &self.timeout)
            .field("no_json_object", &self.no_json_object)
            .field("allow_thinking", &self.allow_thinking)
            .field("extra_body", &self.extra_body)
            .field("rpm", &self.rpm)
            .finish()
    }
}

/// 命令行回显时脱敏 API Key（按字符截取，避免多字节切片 panic）。
fn mask_key(key: Option<&str>) -> String {
    let Some(k) = key.map(str::trim).filter(|k| !k.is_empty()) else {
        return "<未设置>".into();
    };
    let chars: Vec<char> = k.chars().collect();
    match chars.len() {
        1..=8 => "*".repeat(chars.len()),
        n => {
            let head: String = chars[..4].iter().collect();
            let tail: String = chars[n - 4..].iter().collect();
            format!("{head}***{tail}")
        }
    }
}

#[derive(Debug, Args, Clone)]
pub struct RunArgs {
    /// 输入视频文件（--resume 时可省略）
    #[arg(value_name = "INPUT")]
    pub input: Option<PathBuf>,
    /// 字幕区域相对比例 x,y,w,h（--resume 时可省略）
    #[arg(long, value_name = "x,y,w,h")]
    pub roi: Option<Roi>,
    /// 主框区字幕位置标签（an1~an9，默认 an2 不加标签）
    #[arg(long, default_value = "an2", value_name = "AN")]
    pub primary_alignment: SubtitleAlignment,
    /// 副框区相对比例 x,y,w,h；启用后主/副框区分别识别并按时间轴合并
    #[arg(long, value_name = "x,y,w,h")]
    pub secondary_roi: Option<Roi>,
    /// 副框区字幕位置标签（an1~an9，默认 an8 位于画面上方）
    #[arg(long, default_value = "an8", value_name = "AN")]
    pub secondary_alignment: SubtitleAlignment,
    /// 主框区字幕前缀（如 `(` / `（` / `【`；默认空）
    #[arg(long, default_value = "", value_name = "TEXT")]
    pub primary_prefix: String,
    /// 主框区字幕后缀（如 `)` / `）` / `】`；默认空）
    #[arg(long, default_value = "", value_name = "TEXT")]
    pub primary_suffix: String,
    /// 副框区字幕前缀；默认空
    #[arg(long, default_value = "", value_name = "TEXT")]
    pub secondary_prefix: String,
    /// 副框区字幕后缀；默认空
    #[arg(long, default_value = "", value_name = "TEXT")]
    pub secondary_suffix: String,
    /// 识别模式
    #[arg(long, default_value = "bilingual", value_name = "MODE")]
    pub mode: OcrMode,
    /// 仅 en 单语模式生效的目标语言（如 韩语/日语/英语）；省略表示仅外文（自动）
    #[arg(long, value_name = "LANG")]
    pub target_language: Option<String>,
    /// 抽帧率（1~5）
    #[arg(long, default_value_t = 2.0, value_name = "FPS")]
    pub fps: f32,
    /// 关闭本地小模型前置文字检测去重（默认开启）
    #[arg(long)]
    pub no_text_det_dedup: bool,
    /// 去重算法
    #[arg(long, default_value = "iou", value_name = "MODE")]
    pub dedup_mode: DedupMode,
    /// 拼图宽度（px）
    #[arg(long, default_value_t = 1024, value_name = "PX")]
    pub stitch_width: u32,
    /// 每张拼图行数（4~30）
    #[arg(long, default_value_t = 12, value_name = "N")]
    pub batch_size: u32,
    /// SRT 导出模式
    #[arg(long, default_value = "bilingual", value_name = "MODE")]
    pub export: ExportMode,
    /// SRT 编码
    #[arg(long, default_value = "utf8", value_name = "ENC")]
    pub encoding: Encoding,
    /// 输出 SRT 路径（默认同名 .srt）
    #[arg(short = 'o', long, value_name = "PATH")]
    pub output: Option<PathBuf>,
    /// 从指定任务目录断点续跑
    #[arg(long, value_name = "DIR")]
    pub resume: Option<PathBuf>,
    /// 显式任务目录（默认 ./tasks/<视频名>-<时间戳>）
    #[arg(long, value_name = "DIR")]
    pub task_dir: Option<PathBuf>,
    /// 使用内封 PGS 图形字幕轨直出 OCR（0-based 字幕轨序号，免视频抽帧）
    #[arg(long, value_name = "INDEX")]
    pub pgs_track: Option<usize>,
    /// 可选代理地址（支持 http/https/socks5/socks5h）
    #[arg(long, value_name = "URL")]
    pub proxy: Option<String>,
    /// 仅校验参数并打印执行计划，不触碰媒体与网络
    #[arg(long)]
    pub dry_run: bool,
    #[command(flatten)]
    pub api: ApiArgs,
}

#[derive(Debug, Args, Clone)]
pub struct ProbeArgs {
    /// 输入视频文件
    #[arg(value_name = "INPUT")]
    pub input: PathBuf,
    /// 以 JSON 输出
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args, Clone)]
pub struct SmokeArgs {
    /// 手工拼图（纵向 Sprite Sheet）路径，用于校验可读性与行数
    #[arg(long, value_name = "IMAGE")]
    pub image: Option<PathBuf>,
    /// 本批行数（4~30）
    #[arg(long, default_value_t = 18, value_name = "N")]
    pub rows: usize,
    /// 识别模式，用于渲染 User Message
    #[arg(long, default_value = "bilingual", value_name = "MODE")]
    pub mode: OcrMode,
    /// 仅 en 单语模式生效的目标语言（如 韩语/日语）；省略表示仅外文（自动）
    #[arg(long, value_name = "LANG")]
    pub target_language: Option<String>,
    /// 仅打印 Prompt，不打印请求体
    #[arg(long)]
    pub prompt_only: bool,
    /// 真实发起一次请求（需 --image 与 API 配置）
    #[arg(long)]
    pub send: bool,
    #[command(flatten)]
    pub api: ApiArgs,
}
