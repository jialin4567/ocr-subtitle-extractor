use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use ocr_core::config::{BoxVisualGateProfile, EndTimeMode, PreOcrFilterMode};
use ocr_core::types::{DedupMode, Encoding, ExportMode, OcrMode, Roi, SubtitleAlignment};

/// CLI 侧关键帧结束时间判定模式（映射到 `ocr_core::config::EndTimeMode`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum EndTimeModeArg {
    /// 最后一帧的下一采样帧时间戳（末段按视频总时长截断）
    #[default]
    NextFrame,
    /// 最后一帧自身时间戳
    LastFrame,
}

impl From<EndTimeModeArg> for EndTimeMode {
    fn from(value: EndTimeModeArg) -> Self {
        match value {
            EndTimeModeArg::NextFrame => EndTimeMode::NextFrame,
            EndTimeModeArg::LastFrame => EndTimeMode::LastFrame,
        }
    }
}

/// CLI 侧 OCR 前置过滤模式（映射到 `ocr_core::config::PreOcrFilterMode`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum PreOcrFilterModeArg {
    /// 关闭前置过滤
    Off,
    /// 默认：仅观察并记录诊断，不跳过 OCR
    Observe,
    /// 对双负确证帧实际跳过 VLM OCR
    Enforce,
}

impl From<PreOcrFilterModeArg> for PreOcrFilterMode {
    fn from(value: PreOcrFilterModeArg) -> Self {
        match value {
            PreOcrFilterModeArg::Off => PreOcrFilterMode::Off,
            PreOcrFilterModeArg::Observe => PreOcrFilterMode::Observe,
            PreOcrFilterModeArg::Enforce => PreOcrFilterMode::Enforce,
        }
    }
}

/// CLI 侧非主字幕 Box 区域纯视觉门控档位（映射到 `ocr_core::config::BoxVisualGateProfile`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum BoxVisualGateProfileArg {
    /// 默认：沿用旧行为，Box 区域恒放行
    Off,
    /// 保守门控
    Conservative,
    /// 平衡门控
    Balanced,
    /// 严格门控
    Strict,
}

impl From<BoxVisualGateProfileArg> for BoxVisualGateProfile {
    fn from(value: BoxVisualGateProfileArg) -> Self {
        match value {
            BoxVisualGateProfileArg::Off => BoxVisualGateProfile::Off,
            BoxVisualGateProfileArg::Conservative => BoxVisualGateProfile::Conservative,
            BoxVisualGateProfileArg::Balanced => BoxVisualGateProfile::Balanced,
            BoxVisualGateProfileArg::Strict => BoxVisualGateProfile::Strict,
        }
    }
}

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
    /// 抽帧率（1.0–10.0）
    #[arg(
        long,
        default_value_t = 2.0,
        value_name = "FPS",
        allow_negative_numbers = true
    )]
    pub fps: f32,
    /// 关闭本地小模型前置文字检测去重（默认开启）
    #[arg(long)]
    pub no_text_det_dedup: bool,
    /// 一级像素差预筛阈值（0 表示关闭一级像素预筛）
    #[arg(long, default_value_t = 25, value_name = "THRESH")]
    pub pixel_diff_thresh: u8,
    /// 最短字幕时长（毫秒；新跑默认 100，续跑未指定时沿用 manifest）
    #[arg(long, value_name = "MS")]
    pub min_duration_ms: Option<u64>,
    /// 关键帧结束时间判定模式
    #[arg(long, default_value = "next_frame", value_name = "MODE")]
    pub end_time_mode: EndTimeModeArg,
    /// 相邻字幕最小间隔（毫秒）
    #[arg(long, default_value_t = 1, value_name = "MS")]
    pub min_gap_ms: u64,
    /// 去重检测框横向拓展系数（仅适用于锚点模式）
    #[arg(long, value_name = "RATIO", allow_negative_numbers = true)]
    pub anchor_expand_x: Option<f32>,
    /// 去重检测框纵向拓展系数（仅适用于锚点模式）
    #[arg(long, value_name = "RATIO", allow_negative_numbers = true)]
    pub anchor_expand_y: Option<f32>,
    /// 去重算法
    #[arg(long, default_value = "iou", value_name = "MODE")]
    pub dedup_mode: DedupMode,
    /// 拼图宽度（px）
    #[arg(long, default_value_t = 1024, value_name = "PX")]
    pub stitch_width: u32,
    /// 每张拼图行数（4~30）
    #[arg(long, default_value_t = 8, value_name = "N")]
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
    /// Silero VAD 人声预筛（默认开启；保留显式开关以兼容既有脚本）
    #[arg(long, conflicts_with = "no_vad")]
    pub vad: bool,
    /// 关闭 Silero VAD 人声预筛
    #[arg(long, conflicts_with = "vad")]
    pub no_vad: bool,
    /// VAD 进入语音的概率阈值（[0.05, 1.0]，默认 0.35）
    #[arg(
        long,
        default_value_t = 0.35,
        value_name = "PROB",
        allow_negative_numbers = true
    )]
    pub vad_threshold: f32,
    /// VAD 迟滞宽度（[0, 1]，默认 0.12）
    #[arg(
        long,
        default_value_t = 0.12,
        value_name = "PROB",
        allow_negative_numbers = true
    )]
    pub vad_hysteresis: f32,
    /// VAD 最短语音时长（毫秒，默认 64）
    #[arg(long, default_value_t = 64, value_name = "MS")]
    pub vad_min_speech_ms: u64,
    /// VAD 最短静音时长（毫秒，默认 100）
    #[arg(long, default_value_t = 100, value_name = "MS")]
    pub vad_min_silence_ms: u64,
    /// VAD 语音段前后扩展留白（毫秒，默认 100）
    #[arg(long, default_value_t = 100, value_name = "MS")]
    pub vad_pad_ms: u64,
    /// OCR 前置过滤模式（省略时沿用默认 observe）
    #[arg(long, value_name = "MODE")]
    pub pre_ocr_mode: Option<PreOcrFilterModeArg>,
    /// 非主字幕 Box 区域纯视觉空帧门控档位（省略时沿用默认 off）
    #[arg(long, value_name = "PROFILE")]
    pub box_visual_gate: Option<BoxVisualGateProfileArg>,
    #[command(flatten)]
    pub api: ApiArgs,
}

impl RunArgs {
    /// 是否启用 Silero VAD：默认开启，仅显式传 `--no-vad` 时关闭。
    pub fn vad_enabled(&self) -> bool {
        !self.no_vad
    }

    /// 显式 VAD 开关覆盖：`--vad` → `Some(true)`，`--no-vad` → `Some(false)`，均未传 → `None`。
    pub fn explicit_vad_override(&self) -> Option<bool> {
        if self.no_vad {
            Some(false)
        } else if self.vad {
            Some(true)
        } else {
            None
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use ocr_core::vad::VadConfig;

    fn parse_run(extra: &[&str]) -> RunArgs {
        let mut argv = vec!["ocr", "run"];
        argv.extend_from_slice(extra);
        let cli = Cli::try_parse_from(argv).expect("CLI 参数应合法");
        match cli.command {
            Command::Run(args) => *args,
            other => panic!("期望 Run 子命令，实际 {other:?}"),
        }
    }

    #[test]
    fn run_args_phase3_and_vad_defaults_match_core() {
        let args = parse_run(&[]);
        let cfg = ocr_core::config::RunConfig::default();
        let vad = VadConfig::default();

        assert_eq!(args.fps, cfg.fps);
        assert_eq!(args.fps, 2.0);
        assert_eq!(args.pixel_diff_thresh, cfg.pixel_diff_thresh);
        assert_eq!(args.pixel_diff_thresh, 25);
        assert_eq!(
            args.min_duration_ms, None,
            "缺省时不应固化 CLI 值，续跑需沿用 manifest"
        );
        assert_eq!(cfg.min_duration_ms, 100);
        assert_eq!(EndTimeMode::from(args.end_time_mode), cfg.end_time_mode);
        assert_eq!(
            EndTimeMode::from(args.end_time_mode),
            EndTimeMode::NextFrame
        );
        assert_eq!(args.min_gap_ms, cfg.min_gap_ms);
        assert_eq!(args.min_gap_ms, 1);
        assert_eq!(args.anchor_expand_x, None);
        assert_eq!(args.anchor_expand_y, None);
        assert_eq!(cfg.anchor_expand_x, 0.10_f32);
        assert_eq!(cfg.anchor_expand_y, 0.0_f32);

        assert!(!args.vad);
        assert!(!args.no_vad);
        assert!(args.vad_enabled(), "默认应开启 Silero VAD");
        assert_eq!(args.vad_threshold, vad.threshold);
        assert_eq!(args.vad_threshold, 0.35_f32);
        assert_eq!(args.vad_hysteresis, vad.hysteresis);
        assert_eq!(args.vad_hysteresis, 0.12_f32);
        assert_eq!(args.vad_min_speech_ms, vad.min_speech_ms);
        assert_eq!(args.vad_min_speech_ms, 64);
        assert_eq!(args.vad_min_silence_ms, vad.min_silence_ms);
        assert_eq!(args.vad_min_silence_ms, 100);
        assert_eq!(args.vad_pad_ms, vad.pad_ms);
        assert_eq!(args.vad_pad_ms, 100);
    }

    #[test]
    fn run_args_vad_flag_default_and_conflict_semantics() {
        // 未传参数：默认开启。
        let args = parse_run(&[]);
        assert!(args.vad_enabled());
        assert!(!args.vad);
        assert!(!args.no_vad);
        assert_eq!(args.explicit_vad_override(), None);

        // 显式 --vad：保持向后兼容，开启。
        let args = parse_run(&["--vad"]);
        assert!(args.vad);
        assert!(!args.no_vad);
        assert!(args.vad_enabled());
        assert_eq!(args.explicit_vad_override(), Some(true));

        // 显式 --no-vad：关闭。
        let args = parse_run(&["--no-vad"]);
        assert!(!args.vad);
        assert!(args.no_vad);
        assert!(!args.vad_enabled());
        assert_eq!(args.explicit_vad_override(), Some(false));

        // --vad 与 --no-vad 互斥。
        let err = Cli::try_parse_from(["ocr", "run", "--vad", "--no-vad"]).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("--vad") || text.contains("--no-vad"),
            "互斥错误应指向 VAD 开关：{text}"
        );
        assert!(
            Cli::try_parse_from(["ocr", "run", "--no-vad", "--vad"]).is_err(),
            "--no-vad 与 --vad 无论顺序都应互斥"
        );
    }

    #[test]
    fn run_args_parses_explicit_phase3_and_vad_values() {
        let args = parse_run(&[
            "--fps",
            "10",
            "--pixel-diff-thresh",
            "0",
            "--min-duration-ms",
            "333",
            "--end-time-mode",
            "last_frame",
            "--min-gap-ms",
            "42",
            "--anchor-expand-x",
            "0.25",
            "--anchor-expand-y",
            "0.5",
            "--vad",
            "--vad-threshold",
            "0.70",
            "--vad-hysteresis",
            "0.20",
            "--vad-min-speech-ms",
            "400",
            "--vad-min-silence-ms",
            "150",
            "--vad-pad-ms",
            "60",
        ]);

        assert_eq!(args.fps, 10.0);
        assert_eq!(args.pixel_diff_thresh, 0);
        assert_eq!(args.min_duration_ms, Some(333));
        assert_eq!(
            EndTimeMode::from(args.end_time_mode),
            EndTimeMode::LastFrame
        );
        assert_eq!(args.min_gap_ms, 42);
        assert_eq!(args.anchor_expand_x, Some(0.25));
        assert_eq!(args.anchor_expand_y, Some(0.5));
        assert!(args.vad);
        assert!(args.vad_enabled());
        assert_eq!(args.vad_threshold, 0.70);
        assert_eq!(args.vad_hysteresis, 0.20);
        assert_eq!(args.vad_min_speech_ms, 400);
        assert_eq!(args.vad_min_silence_ms, 150);
        assert_eq!(args.vad_pad_ms, 60);
    }

    #[test]
    fn run_args_accepts_next_frame_end_time_mode() {
        let args = parse_run(&["--end-time-mode", "next_frame"]);
        assert_eq!(
            EndTimeMode::from(args.end_time_mode),
            EndTimeMode::NextFrame
        );
    }

    #[test]
    fn run_args_parses_negative_and_signed_zero_floats() {
        let args = parse_run(&[
            "--fps",
            "-1",
            "--vad-threshold",
            "-0.1",
            "--vad-hysteresis",
            "-0",
            "--anchor-expand-x",
            "-0",
            "--anchor-expand-y=-0",
        ]);
        assert_eq!(args.fps, -1.0);
        assert_eq!(args.vad_threshold, -0.1);
        assert_eq!(args.vad_hysteresis, 0.0);
        assert!(args.vad_hysteresis.is_sign_negative());
        assert_eq!(args.anchor_expand_x, Some(0.0));
        assert!(args
            .anchor_expand_x
            .is_some_and(|v| v == 0.0 && v.is_sign_negative()));
        assert_eq!(args.anchor_expand_y, Some(0.0));
        assert!(args
            .anchor_expand_y
            .is_some_and(|v| v == 0.0 && v.is_sign_negative()));

        let args = parse_run(&["--anchor-expand-x", "-1"]);
        assert_eq!(args.anchor_expand_x, Some(-1.0));
    }

    #[test]
    fn run_args_rejects_unknown_end_time_mode() {
        let err = Cli::try_parse_from(["ocr", "run", "--end-time-mode", "bogus"]).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("bogus") || text.contains("invalid value"),
            "错误信息应说明非法取值：{text}"
        );
    }

    #[test]
    fn run_args_pre_ocr_filter_flags_default_to_none() {
        let args = parse_run(&[]);
        assert_eq!(args.pre_ocr_mode, None);
        assert_eq!(args.box_visual_gate, None);
    }

    #[test]
    fn run_args_parses_explicit_pre_ocr_mode_and_box_visual_gate() {
        for (raw, expected) in [
            ("off", PreOcrFilterMode::Off),
            ("observe", PreOcrFilterMode::Observe),
            ("enforce", PreOcrFilterMode::Enforce),
        ] {
            let args = parse_run(&["--pre-ocr-mode", raw]);
            assert_eq!(
                args.pre_ocr_mode.map(PreOcrFilterMode::from),
                Some(expected)
            );
        }
        for (raw, expected) in [
            ("off", BoxVisualGateProfile::Off),
            ("conservative", BoxVisualGateProfile::Conservative),
            ("balanced", BoxVisualGateProfile::Balanced),
            ("strict", BoxVisualGateProfile::Strict),
        ] {
            let args = parse_run(&["--box-visual-gate", raw]);
            assert_eq!(
                args.box_visual_gate.map(BoxVisualGateProfile::from),
                Some(expected)
            );
        }
    }

    #[test]
    fn run_args_rejects_unknown_pre_ocr_mode_and_box_visual_gate() {
        let err = Cli::try_parse_from(["ocr", "run", "--pre-ocr-mode", "bogus"]).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("bogus") || text.contains("invalid value"),
            "错误信息应说明非法 pre-ocr-mode：{text}"
        );

        let err = Cli::try_parse_from(["ocr", "run", "--box-visual-gate", "bogus"]).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("bogus") || text.contains("invalid value"),
            "错误信息应说明非法 box-visual-gate：{text}"
        );
    }
}
