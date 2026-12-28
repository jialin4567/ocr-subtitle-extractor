use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{OcrError, Result};
use crate::types::{Roi, VideoMeta};

/// 外部 FFmpeg 工具位置（不内置；优先程序同目录，其次 PATH 与常见安装目录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegTools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

impl FfmpegTools {
    /// 默认探测：同目录 / 同目录 `bin/` / PATH / 常见目录（env 显式变量优先）。
    pub fn detect() -> Result<Self> {
        Self::detect_with(None, None)
    }

    /// 显式指定路径（阶段 2 设置页）：显式项必须可执行，绝不静默忽略；
    /// 仅 `None` 时才回退自动探测。
    ///
    /// 只指定了 `ffmpeg` 或 `ffprobe` 之一时，优先从同目录推导另一个
    /// （`ffmpeg` ↔ `ffprobe`），避免用户手动选择两次。
    pub fn detect_with(ffmpeg: Option<PathBuf>, ffprobe: Option<PathBuf>) -> Result<Self> {
        // 旧配置/未落盘的空字符串按“未设置”处理，避免空路径阻断自动探测。
        let mut ffmpeg = match normalize_path(ffmpeg) {
            Some(p) => Some(require_executable(&p, "ffmpeg")?),
            None => None,
        };
        let mut ffprobe = match normalize_path(ffprobe) {
            Some(p) => Some(require_executable(&p, "ffprobe")?),
            None => None,
        };

        // 显式项互为同目录推导依据：手动只选 ffmpeg.exe 时自动带出 ffprobe.exe。
        if ffprobe.is_none() {
            ffprobe = ffmpeg.as_deref().and_then(|p| sibling_bin(p, "ffprobe"));
        }
        if ffmpeg.is_none() {
            ffmpeg = ffprobe.as_deref().and_then(|p| sibling_bin(p, "ffmpeg"));
        }

        let ffmpeg = ffmpeg
            .or_else(|| resolve_bin("ffmpeg", "OCR_FFMPEG_PATH"))
            .ok_or_else(missing_ffmpeg)?;
        // 未显式配置 ffprobe 时：环境变量 → ffmpeg 同目录 → 其他自动探测。
        let ffprobe = ffprobe
            .or_else(|| env_executable("OCR_FFPROBE_PATH"))
            .or_else(|| sibling_bin(&ffmpeg, "ffprobe"))
            .or_else(|| resolve_bin("ffprobe", "OCR_FFPROBE_PATH"))
            .ok_or_else(missing_ffprobe)?;
        Ok(Self { ffmpeg, ffprobe })
    }

    pub fn version(&self) -> Option<String> {
        let out = self.command(&self.ffmpeg).arg("-version").output().ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(str::trim)
            .map(ToString::to_string)
    }

    /// 探测输入是否包含至少一条音频流（`-select_streams a:0`）。
    pub fn probe_has_audio(&self, input: &Path) -> Result<bool> {
        let output = self
            .command(&self.ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "csv=p=0",
                "-i",
            ])
            .arg(input)
            .output()
            .map_err(|e| OcrError::Media(format!("启动 ffprobe 探测音轨失败：{e}")))?;
        if !output.status.success() {
            return Err(OcrError::Media(format!(
                "ffprobe 探测音轨失败：{}",
                tail(&String::from_utf8_lossy(&output.stderr), 400)
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout
            .lines()
            .any(|l| l.trim().eq_ignore_ascii_case("audio")))
    }

    /// 探测首条视频流（`v:0`）的起始时间（秒）；缺失 / `N/A` / 非法值回退 `0.0`。
    ///
    /// 用于把音频 PCM 样本 0 对齐到视频首帧时间原点（`aresample` 的 `first_pts`）。
    pub fn probe_video_start_time_secs(&self, input: &Path) -> Result<f64> {
        let output = self
            .command(&self.ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=start_time",
                "-of",
                "csv=p=0",
                "-i",
            ])
            .arg(input)
            .output()
            .map_err(|e| OcrError::Media(format!("启动 ffprobe 探测视频起始时间失败：{e}")))?;
        if !output.status.success() {
            return Err(OcrError::Media(format!(
                "ffprobe 探测视频起始时间失败：{}",
                tail(&String::from_utf8_lossy(&output.stderr), 400)
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let Some(raw) = stdout
            .lines()
            .map(str::trim)
            .map(|line| line.trim_end_matches(','))
            .find(|line| !line.is_empty())
        else {
            return Ok(0.0);
        };
        let Ok(secs) = raw.parse::<f64>() else {
            return Ok(0.0);
        };
        if secs.is_finite() && secs >= 0.0 {
            Ok(secs)
        } else {
            Ok(0.0)
        }
    }

    /// 将指定文本软字幕轨无损导出为 SRT（`-c:s srt`）；拒绝指向输入视频或覆盖已存在文件。
    pub fn extract_text_subtitle_to_srt(
        &self,
        video: &Path,
        subtitle_index: usize,
        output_srt: &Path,
    ) -> Result<()> {
        self.validate_subtitle_output(video, output_srt)?;
        if let Some(parent) = output_srt.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output_srt)
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(OcrError::Config(format!(
                    "输出文件已存在，拒绝覆盖：{}",
                    output_srt.display()
                )));
            }
            Err(e) => return Err(OcrError::Io(e)),
        }
        if let Err(err) = self.extract_subtitle_stream(video, subtitle_index, output_srt, "srt") {
            let _ = std::fs::remove_file(output_srt);
            return Err(err);
        }
        Ok(())
    }

    /// 写入调用方已通过 `create_new(true)` 原子占位好的 SRT 输出路径。
    pub fn extract_text_subtitle_to_reserved_srt(
        &self,
        video: &Path,
        subtitle_index: usize,
        reserved_output_srt: &Path,
    ) -> Result<()> {
        self.extract_subtitle_stream(video, subtitle_index, reserved_output_srt, "srt")
    }

    /// 快速提取 PGS 图形字幕为 `.sup`（`-c:s copy`，不重新编码）。
    pub fn extract_pgs_sup(
        &self,
        video: &Path,
        subtitle_index: usize,
        output_sup: &Path,
    ) -> Result<()> {
        self.extract_subtitle_stream(video, subtitle_index, output_sup, "copy")
    }

    fn validate_subtitle_output(&self, video: &Path, output: &Path) -> Result<()> {
        if !video.is_file() {
            return Err(OcrError::Config(format!(
                "输入视频不存在：{}",
                video.display()
            )));
        }
        if output.as_os_str().is_empty() {
            return Err(OcrError::Config("输出路径为空".into()));
        }
        if same_file_path(video, output) {
            return Err(OcrError::Config(format!(
                "输出路径不能指向输入视频本身：{}",
                output.display()
            )));
        }
        if output.is_dir() {
            return Err(OcrError::Config(format!(
                "输出路径是目录而不是文件：{}",
                output.display()
            )));
        }
        Ok(())
    }

    fn extract_subtitle_stream(
        &self,
        video: &Path,
        subtitle_index: usize,
        output: &Path,
        codec: &str,
    ) -> Result<()> {
        self.validate_subtitle_output(video, output)?;
        if let Some(parent) = output.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let result = self
            .command(&self.ffmpeg)
            .args(["-y", "-v", "error", "-i"])
            .arg(video)
            .arg("-map")
            .arg(format!("0:s:{subtitle_index}"))
            .args(["-c:s", codec])
            .arg(output)
            .output()
            .map_err(|e| OcrError::Media(format!("启动 ffmpeg 导出字幕失败：{e}")))?;
        if !result.status.success() {
            return Err(OcrError::Media(format!(
                "字幕导出失败（stream 0:s:{subtitle_index}）：{}",
                tail(&String::from_utf8_lossy(&result.stderr), 400)
            )));
        }
        Ok(())
    }

    /// 统一的子进程构造：禁用 stdin，Windows 下附加 `CREATE_NO_WINDOW` 防黑框。
    pub fn command(&self, program: &Path) -> Command {
        tool_command(program)
    }
}

/// 构造外部工具子进程：禁用 stdin，Windows 下附加 `CREATE_NO_WINDOW` 防黑框。
fn tool_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn normalize_path(path: Option<PathBuf>) -> Option<PathBuf> {
    path.filter(|p| !p.as_os_str().to_string_lossy().trim().is_empty())
}

/// 判断两个路径是否指向同一文件（处理相对路径、`.`/`..` 与符号链接）。
pub fn same_file_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (a.canonicalize(), b.canonicalize()) {
        return ca == cb;
    }
    match (normalize_for_compare(a), normalize_for_compare(b)) {
        (Some(na), Some(nb)) => na == nb,
        _ => false,
    }
}

fn normalize_for_compare(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = path.canonicalize() {
        return Some(canon);
    }
    let file_name = path.file_name()?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.canonicalize().ok()?,
        _ => std::env::current_dir().ok()?.canonicalize().ok()?,
    };
    Some(parent.join(file_name))
}

fn missing_ffmpeg() -> OcrError {
    OcrError::MissingDependency(
        "未找到 ffmpeg：请将 ffmpeg 与程序放在同一目录，或安装并加入 PATH，或设置 OCR_FFMPEG_PATH"
            .into(),
    )
}

fn missing_ffprobe() -> OcrError {
    OcrError::MissingDependency(
        "未找到 ffprobe：通常与 ffmpeg 同目录，请一并放到程序目录或设置 OCR_FFPROBE_PATH".into(),
    )
}

fn env_executable(env_key: &str) -> Option<PathBuf> {
    std::env::var_os(env_key)
        .map(PathBuf::from)
        .filter(|p| is_executable(p))
}

/// 当前可执行文件所在目录（`ocr-desktop.exe` 同目录即用户放置 ffmpeg 的位置）。
fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

/// 自动探测顺序：env 显式变量 → 可执行文件同目录 → 同目录 `bin/` → PATH → 常见目录。
fn resolve_bin(bin: &str, env_key: &str) -> Option<PathBuf> {
    let exe_dir = exe_dir();
    resolve_bin_from(bin, env_key, exe_dir.as_deref())
}

fn resolve_bin_from(bin: &str, env_key: &str, exe_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = env_executable(env_key) {
        return Some(p);
    }
    // 便携发布：ffmpeg.exe 与 ocr-desktop.exe 同级，或放在其 bin/ 子目录。
    if let Some(dir) = exe_dir {
        if let Some(found) = candidate_in_dir(dir, bin) {
            return Some(found);
        }
        if let Some(found) = candidate_in_dir(&dir.join("bin"), bin) {
            return Some(found);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            if let Some(found) = candidate_in_dir(&dir, bin) {
                return Some(found);
            }
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut extras: Vec<PathBuf> = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
    ];
    if let Some(home) = home {
        extras.push(home.join(".local/bin"));
        extras.push(home.join(".local/ffmpeg"));
        extras.push(home.join(".local/gtool/usr/bin"));
    }
    extras
        .into_iter()
        .find_map(|dir| candidate_in_dir(&dir, bin))
}

/// 在参照可执行文件同目录查找同类工具（`ffmpeg` ↔ `ffprobe`）。
fn sibling_bin(reference: &Path, bin: &str) -> Option<PathBuf> {
    let dir = reference.parent()?;
    if dir.as_os_str().is_empty() {
        return None;
    }
    candidate_in_dir(dir, bin)
}

fn candidate_in_dir(dir: &Path, bin: &str) -> Option<PathBuf> {
    let direct = dir.join(bin);
    if is_executable(&direct) {
        return Some(direct);
    }
    #[cfg(windows)]
    {
        let exe = dir.join(format!("{bin}.exe"));
        if is_executable(&exe) {
            return Some(exe);
        }
    }
    None
}

fn require_executable(path: &Path, name: &str) -> Result<PathBuf> {
    if is_executable(path) {
        Ok(path.to_path_buf())
    } else {
        Err(OcrError::MissingDependency(format!(
            "{name} 不可执行或不存在：{}",
            path.display()
        )))
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn tail(text: &str, max: usize) -> String {
    let t = text.trim();
    let chars: Vec<char> = t.chars().collect();
    if chars.len() <= max {
        return t.to_string();
    }
    let start = chars.len() - max.min(chars.len());
    format!("…{}", chars[start..].iter().collect::<String>())
}

// ---------------------------------------------------------------------------
// ffprobe
// ---------------------------------------------------------------------------

/// 内封字幕流的底层类型：文本软字幕、PGS 图形字幕、其他图形字幕。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleStreamKind {
    /// subrip / srt / ass / ssa / webvtt / mov_text / text 等。
    Text,
    /// hdmv_pgs_subtitle（Blu-ray PGS）。
    BitmapPgs,
    /// dvd_subtitle / dvb_subtitle / xsub 等其他图形字幕。
    BitmapOther,
}

impl SubtitleStreamKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SubtitleStreamKind::Text => "text",
            SubtitleStreamKind::BitmapPgs => "bitmap_pgs",
            SubtitleStreamKind::BitmapOther => "bitmap_other",
        }
    }

    /// 依据 ffprobe 的 `codec_name` 归类；未知编码默认按文本字幕处理。
    pub fn from_codec_name(codec_name: &str) -> Self {
        let codec = codec_name.trim().to_ascii_lowercase();
        match codec.as_str() {
            "hdmv_pgs_subtitle" | "pgs" => SubtitleStreamKind::BitmapPgs,
            "dvd_subtitle" | "dvb_subtitle" | "xsub" | "dvb_teletext" => {
                SubtitleStreamKind::BitmapOther
            }
            _ if codec.contains("pgs") => SubtitleStreamKind::BitmapPgs,
            _ if codec.contains("dvd") || codec.contains("dvb") || codec.contains("xsub") => {
                SubtitleStreamKind::BitmapOther
            }
            _ => SubtitleStreamKind::Text,
        }
    }
}

/// 单条内封字幕流的探测信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitleStreamInfo {
    /// ffprobe 的全局 stream index。
    pub stream_index: usize,
    /// 0-based 字幕轨序号，对应 `ffmpeg -map 0:s:<subtitle_index>`。
    pub subtitle_index: usize,
    pub codec_name: String,
    pub kind: SubtitleStreamKind,
    /// `tags.language`。
    pub language: Option<String>,
    /// `tags.title`。
    pub title: Option<String>,
    /// `disposition.default == 1`。
    pub is_default: bool,
    /// `disposition.forced == 1`。
    pub is_forced: bool,
}

/// 从 ffprobe JSON 中提取所有 `codec_type == "subtitle"` 的流，按出现顺序编号。
pub(crate) fn subtitle_streams_from_json(json: &serde_json::Value) -> Vec<SubtitleStreamInfo> {
    let Some(streams) = json["streams"].as_array() else {
        return Vec::new();
    };

    let mut result = Vec::new();
    let mut subtitle_index = 0usize;
    for (position, stream) in streams.iter().enumerate() {
        if stream["codec_type"].as_str() != Some("subtitle") {
            continue;
        }
        let codec_name = stream["codec_name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let kind = SubtitleStreamKind::from_codec_name(&codec_name);
        let tags = &stream["tags"];
        let language = tags["language"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let title = tags["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let disposition = &stream["disposition"];
        let is_default = disposition["default"].as_i64().unwrap_or(0) == 1;
        let is_forced = disposition["forced"].as_i64().unwrap_or(0) == 1;
        let stream_index = stream["index"]
            .as_u64()
            .map(|v| v as usize)
            .unwrap_or(position);

        result.push(SubtitleStreamInfo {
            stream_index,
            subtitle_index,
            codec_name,
            kind,
            language,
            title,
            is_default,
            is_forced,
        });
        subtitle_index += 1;
    }
    result
}

/// 解析视频宽高、时长、帧率、像素格式/位深、编码器，以及内封字幕流列表。
pub fn probe_video(tools: &FfmpegTools, input: &Path) -> Result<VideoMeta> {
    if !input.is_file() {
        return Err(OcrError::Config(format!(
            "输入视频不存在：{}",
            input.display()
        )));
    }
    let output = tools
        .command(&tools.ffprobe)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg("-i")
        .arg(input)
        .output()
        .map_err(|e| OcrError::Media(format!("启动 ffprobe 失败：{e}")))?;

    if !output.status.success() {
        return Err(OcrError::Media(format!(
            "ffprobe 解析失败：{}",
            tail(&String::from_utf8_lossy(&output.stderr), 400)
        )));
    }

    let json: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| OcrError::Media(format!("ffprobe 输出不是合法 JSON：{e}")))?;
    parse_probe_json(input, &json)
}

fn is_attached_pic(stream: &serde_json::Value) -> bool {
    stream["disposition"]["attached_pic"].as_i64() == Some(1)
}

fn select_video_stream(json: &serde_json::Value) -> Option<&serde_json::Value> {
    let streams = json["streams"].as_array()?;
    streams
        .iter()
        .find(|s| s["codec_type"] == "video" && !is_attached_pic(s))
        .or_else(|| streams.iter().find(|s| s["codec_type"] == "video"))
}

fn parse_duration_secs(val: &serde_json::Value) -> Option<f64> {
    val.as_str()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs >= 0.0)
}

fn normalize_probe_token(val: &serde_json::Value) -> Option<String> {
    val.as_str()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

fn container_from_json(json: &serde_json::Value) -> Option<String> {
    normalize_probe_token(&json["format"]["format_name"])
}

/// 主音轨：优先 `disposition.default == 1` 的音频流，否则取第一条音频流。
fn audio_stream_from_json(json: &serde_json::Value) -> Option<&serde_json::Value> {
    let streams = json["streams"].as_array()?;
    let mut first_audio = None;
    for stream in streams {
        if stream["codec_type"] != "audio" {
            continue;
        }
        if stream["disposition"]["default"].as_i64() == Some(1) {
            return Some(stream);
        }
        if first_audio.is_none() {
            first_audio = Some(stream);
        }
    }
    first_audio
}

fn audio_codec_from_json(json: &serde_json::Value) -> Option<String> {
    audio_stream_from_json(json).and_then(|stream| normalize_probe_token(&stream["codec_name"]))
}

fn parse_probe_json(input: &Path, json: &serde_json::Value) -> Result<VideoMeta> {
    let stream =
        select_video_stream(json).ok_or_else(|| OcrError::Media("文件中未找到视频流".into()))?;

    let coded_width = stream["width"].as_u64().unwrap_or(0) as u32;
    let coded_height = stream["height"].as_u64().unwrap_or(0) as u32;
    if coded_width == 0 || coded_height == 0 {
        return Err(OcrError::Media("ffprobe 未返回有效分辨率".into()));
    }
    // ffprobe 的 width/height 是编码尺寸；FFmpeg 解码默认按显示矩阵自动旋转，
    // 90°/270° 旋转时输出宽高交换，因此这里统一返回显示方向尺寸。
    let (width, height) = if rotation_swaps_dimensions(stream_rotation_degrees(stream)) {
        (coded_height, coded_width)
    } else {
        (coded_width, coded_height)
    };

    let duration_ms = parse_duration_secs(&json["format"]["duration"])
        .or_else(|| parse_duration_secs(&stream["duration"]))
        .map(|secs| (secs * 1000.0).round() as u64)
        .unwrap_or(0);

    let fps = effective_fps(stream);
    let pix_fmt = stream["pix_fmt"].as_str().map(ToString::to_string);
    let bit_depth = pix_fmt.as_deref().and_then(bit_depth_from_pix_fmt);
    let subtitle_streams = subtitle_streams_from_json(json);
    let container = container_from_json(json);
    let audio_codec = audio_codec_from_json(json);

    Ok(VideoMeta {
        path: input.to_path_buf(),
        width,
        height,
        duration_ms,
        fps,
        bit_depth,
        codec: stream["codec_name"].as_str().map(ToString::to_string),
        pix_fmt,
        container,
        audio_codec,
        subtitle_streams,
    })
}

fn json_number_or_string(val: &serde_json::Value) -> Option<f64> {
    val.as_f64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|v| v.is_finite())
}

/// 读取视频流显示旋转角度（度）：优先 `side_data_list` 的 Display Matrix，
/// 兼容旧版 `tags.rotate`。
fn stream_rotation_degrees(stream: &serde_json::Value) -> f64 {
    let from_side_data = stream["side_data_list"].as_array().and_then(|list| {
        list.iter().find_map(|side_data| {
            let kind = side_data["side_data_type"].as_str().unwrap_or_default();
            if kind.eq_ignore_ascii_case("display matrix") || side_data.get("rotation").is_some() {
                json_number_or_string(&side_data["rotation"])
            } else {
                None
            }
        })
    });
    from_side_data
        .or_else(|| json_number_or_string(&stream["tags"]["rotate"]))
        .or_else(|| json_number_or_string(&stream["rotate"]))
        .unwrap_or(0.0)
}

fn rotation_swaps_dimensions(degrees: f64) -> bool {
    let normalized = ((degrees % 360.0) + 360.0) % 360.0;
    (normalized - 90.0).abs() < 1.0 || (normalized - 270.0).abs() < 1.0
}

fn effective_fps(stream: &serde_json::Value) -> f64 {
    ["avg_frame_rate", "r_frame_rate"]
        .iter()
        .filter_map(|key| stream[*key].as_str())
        .find_map(|raw| parse_ratio(raw).filter(|v| v.is_finite() && *v > 0.0 && *v <= 1000.0))
        .unwrap_or(0.0)
}

fn parse_ratio(text: &str) -> Option<f64> {
    let text = text.trim();
    if let Some((num, den)) = text.split_once('/') {
        let num: f64 = num.trim().parse().ok()?;
        let den: f64 = den.trim().parse().ok()?;
        (den != 0.0).then_some(num / den)
    } else {
        text.parse().ok()
    }
}

/// 由像素格式推断位深（10-bit HEVC 等，用于偏色排查与日志）。
pub fn bit_depth_from_pix_fmt(pix_fmt: &str) -> Option<u8> {
    let p = pix_fmt.to_ascii_lowercase();
    // 注意：nv12 / yuv410p 等格式名内含 "12"/"10"，但实际是 8-bit。
    let high = [
        ("16le", 16),
        ("16be", 16),
        ("p016", 16),
        ("12le", 12),
        ("12be", 12),
        ("p012", 12),
        ("p12", 12),
        ("x2rgb10", 10),
        ("10le", 10),
        ("10be", 10),
        ("p010", 10),
        ("p10", 10),
        ("p09", 9),
        ("9le", 9),
        ("9be", 9),
    ];
    high.iter()
        .find(|(needle, _)| p.contains(needle))
        .map(|(_, depth)| *depth)
        .or(Some(8))
}

// ---------------------------------------------------------------------------
// 单帧预览
// ---------------------------------------------------------------------------

/// 输入式 seek（`-ss` 置于 `-i` 之前）抽单帧，输出 MJPEG 字节。
///
/// 强制 `format=rgb24` 显式转换，规避 10-bit HDR 片源发灰/偏色。
pub fn extract_preview_jpeg(
    tools: &FfmpegTools,
    input: &Path,
    at_ms: u64,
    scale_width: Option<u32>,
) -> Result<Vec<u8>> {
    let vf = match scale_width {
        Some(w) if w > 0 => format!("scale={w}:-2,format=rgb24"),
        _ => "format=rgb24".to_string(),
    };
    let output = tools
        .command(&tools.ffmpeg)
        .args(["-nostdin", "-loglevel", "error"])
        .arg("-ss")
        .arg(format!("{:.3}", at_ms as f64 / 1000.0))
        .arg("-i")
        .arg(input)
        .args(["-frames:v", "1", "-vf"])
        .arg(vf)
        .args(["-f", "image2pipe", "-c:v", "mjpeg", "-q:v", "2", "pipe:1"])
        .output()
        .map_err(|e| OcrError::Media(format!("启动 ffmpeg 预览失败：{e}")))?;

    let bytes = output.stdout;
    if !output.status.success() || bytes.is_empty() {
        return Err(OcrError::Media(format!(
            "单帧预览失败：{}",
            tail(&String::from_utf8_lossy(&output.stderr), 400)
        )));
    }
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return Err(OcrError::Media("单帧预览输出不是 JPEG".into()));
    }
    Ok(bytes)
}

/// 按时间点抽取一整帧并输出 `rgb24` 裸数据（宽高须与 `probe_video` 一致）。
///
/// 供自动框选抽样器使用：与预览一致采用输入式 seek + `format=rgb24`，
/// 规避 10-bit HDR 片源色彩异常；失败或数据不足时返回媒体错误。
pub fn extract_frame_rgb24(
    tools: &FfmpegTools,
    input: &Path,
    at_ms: u64,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(OcrError::Media("抽取整帧失败：视频分辨率非法".into()));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| OcrError::Media("抽取整帧失败：帧尺寸溢出".into()))?;
    let output = tools
        .command(&tools.ffmpeg)
        .args(["-nostdin", "-loglevel", "error"])
        .arg("-ss")
        .arg(format!("{:.3}", at_ms as f64 / 1000.0))
        .arg("-i")
        .arg(input)
        .args([
            "-an",
            "-sn",
            "-frames:v",
            "1",
            "-vf",
            "format=rgb24",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "pipe:1",
        ])
        .output()
        .map_err(|e| OcrError::Media(format!("启动 ffmpeg 抽帧失败：{e}")))?;

    let mut bytes = output.stdout;
    if !output.status.success() || bytes.len() < expected {
        return Err(OcrError::Media(format!(
            "按时间点 {at_ms}ms 抽取整帧失败：{}",
            tail(&String::from_utf8_lossy(&output.stderr), 400)
        )));
    }
    bytes.truncate(expected);
    Ok(bytes)
}

/// 输入式 seek 抽取单帧并按 `roi` 裁剪，返回解码后的 `(rgb24, width, height)`。
///
/// 裁剪直接由 FFmpeg `crop` 滤镜在自动旋转后的显示帧上执行（使用 `iw`/`ih`
/// 与输出宽高 `ow`/`oh` 做安全夹紧），因此不依赖 `probe_video` 的编码宽高，
/// 对 90°/270° 旋转视频也能得到正确的显示方向像素与步幅。
pub fn extract_frame_roi_rgb24(
    ffmpeg: &Path,
    input: &Path,
    timestamp_ms: u64,
    roi: Roi,
) -> Result<(Vec<u8>, u32, u32)> {
    if ![roi.x, roi.y, roi.w, roi.h].iter().all(|v| v.is_finite()) {
        return Err(OcrError::Config("抽取 ROI 含非有限值".into()));
    }
    let x = f64::from(roi.x).clamp(0.0, 1.0);
    let y = f64::from(roi.y).clamp(0.0, 1.0);
    let w = f64::from(roi.w).clamp(0.0, 1.0);
    let h = f64::from(roi.h).clamp(0.0, 1.0);
    let vf = format!(
        "crop=w='min(iw,max(1,floor(iw*{w:.9})))':h='min(ih,max(1,floor(ih*{h:.9})))':\
         x='min(iw-ow,max(0,floor(iw*{x:.9})))':y='min(ih-oh,max(0,floor(ih*{y:.9})))'"
    );
    let output = tool_command(ffmpeg)
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{:.3}", timestamp_ms as f64 / 1000.0),
            "-i",
        ])
        .arg(input)
        .args([
            "-an",
            "-sn",
            "-frames:v",
            "1",
            "-vf",
            &vf,
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "pipe:1",
        ])
        .output()
        .map_err(|e| OcrError::Media(format!("启动 ffmpeg 抽取 ROI 帧失败：{e}")))?;

    if !output.status.success() || output.stdout.is_empty() {
        return Err(OcrError::Media(format!(
            "按时间点 {timestamp_ms}ms 抽取 ROI 帧失败：{}",
            tail(&String::from_utf8_lossy(&output.stderr), 400)
        )));
    }
    let decoded = image::load_from_memory(&output.stdout)
        .map_err(|e| OcrError::Media(format!("解码 ROI 帧 PNG 失败：{e}")))?;
    let rgb = decoded.to_rgb8();
    let (width, height) = rgb.dimensions();
    Ok((rgb.into_raw(), width, height))
}

// ---------------------------------------------------------------------------
// 抽帧管道
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwAccel {
    Auto,
    VideoToolbox,
    D3d11va,
    Cuda,
    Qsv,
    None,
}

impl HwAccel {
    /// macOS 优先 videotoolbox；Windows 按 `cuda → d3d11va → qsv → cpu` 依次尝试；
    /// 其余平台直接 CPU 解码。
    pub fn preferred() -> Self {
        Self::candidates().first().copied().unwrap_or(HwAccel::None)
    }

    /// 当前平台允许的候选解码器（最后一个必为 CPU 兜底）。
    pub fn candidates() -> Vec<HwAccel> {
        if cfg!(target_os = "macos") {
            vec![HwAccel::VideoToolbox, HwAccel::None]
        } else if cfg!(windows) {
            vec![HwAccel::Cuda, HwAccel::D3d11va, HwAccel::Qsv, HwAccel::None]
        } else {
            vec![HwAccel::None]
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            HwAccel::VideoToolbox => "videotoolbox",
            HwAccel::D3d11va => "d3d11va",
            HwAccel::Cuda => "cuda",
            HwAccel::Qsv => "qsv",
            HwAccel::Auto | HwAccel::None => "cpu",
        }
    }

    fn flag(&self) -> Option<&'static str> {
        match self {
            HwAccel::VideoToolbox => Some("videotoolbox"),
            HwAccel::D3d11va => Some("d3d11va"),
            HwAccel::Cuda => Some("cuda"),
            HwAccel::Qsv => Some("qsv"),
            HwAccel::Auto | HwAccel::None => None,
        }
    }
}

/// 抽帧规格：fps 采样 + ROI 裁剪在 FFmpeg 侧完成，输出 rgb24 裸流。
#[derive(Debug, Clone, PartialEq)]
pub struct FramePipeSpec {
    pub input: PathBuf,
    /// 目标采样帧率（文档 1~5）。
    pub fps: f32,
    /// 已换算并偶数对齐的像素裁剪 `(x, y, w, h)`。
    pub crop: (u32, u32, u32, u32),
    /// 期望使用的硬解；`Auto` 表示按平台首选。
    pub hwaccel: HwAccel,
}

impl FramePipeSpec {
    pub fn from_roi(
        input: impl Into<PathBuf>,
        roi: &Roi,
        frame_w: u32,
        frame_h: u32,
        fps: f32,
    ) -> Result<Self> {
        roi.validate()?;
        let crop = roi.to_pixels(frame_w, frame_h);
        if crop.2 < 2 || crop.3 < 2 {
            return Err(OcrError::Config(format!(
                "裁剪区域过小（{}x{} px），请检查 --roi",
                crop.2, crop.3
            )));
        }
        Ok(Self {
            input: input.into(),
            fps,
            crop,
            hwaccel: HwAccel::preferred(),
        })
    }

    pub fn frame_bytes(&self) -> usize {
        (self.crop.2 as usize) * (self.crop.3 as usize) * 3
    }

    pub fn timestamp_ms(&self, index: u64) -> u64 {
        ((index as f64 * 1000.0) / self.fps.max(0.001) as f64).round() as u64
    }
}

/// 从 FFmpeg `showinfo` 滤镜日志行中解析 `(frame_index_n, pts_time_secs)`。
/// 示例行：`[Parsed_showinfo_2 @ ...] n:  12 pts:  12345 pts_time:1.2345 ...`
/// 忽略不含 `showinfo` 特征或 `pts_time` 为 `N/A`/非有限值/缺失 `n:` 的行。
pub(crate) fn parse_showinfo_pts_line(line: &str) -> Option<(u64, f64)> {
    for segment in line.split('\r') {
        let Some(rest) = segment.trim_start().strip_prefix('[') else {
            continue;
        };
        let Some(close) = rest.find(']') else {
            continue;
        };
        let source = &rest[..close];
        if !is_showinfo_log_source(source) {
            continue;
        }
        if let Some(parsed) = parse_showinfo_payload(&rest[close + 1..]) {
            return Some(parsed);
        }
    }
    None
}

/// 判断方括号内的日志源是否明确为 `showinfo` 滤镜。
fn is_showinfo_log_source(source: &str) -> bool {
    let source = source.trim_start();
    if let Some(rest) = source.strip_prefix("Parsed_showinfo_") {
        let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digit_len == 0 {
            return false;
        }
        let after = &rest[digit_len..];
        return after.is_empty()
            || after.starts_with(char::is_whitespace)
            || after.starts_with('@');
    }
    let Some(rest) = source.strip_prefix("showinfo") else {
        return false;
    };
    rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('@')
}

/// 仅在日志源 `[...]` 之后的载荷中解析 `n:` 与 `pts_time:`。
/// 已成功解析的值不会被后续无效的同名 token 覆盖。
fn parse_showinfo_payload(payload: &str) -> Option<(u64, f64)> {
    let mut tokens = payload.split_whitespace();
    let mut frame_index: Option<u64> = None;
    let mut pts_time: Option<f64> = None;
    while let Some(token) = tokens.next() {
        if frame_index.is_none() {
            if let Some(rest) = token.strip_prefix("n:") {
                let raw = if rest.is_empty() {
                    tokens.next().unwrap_or("")
                } else {
                    rest
                };
                if let Ok(value) = raw.parse::<u64>() {
                    frame_index = Some(value);
                }
            }
        }
        if pts_time.is_none() {
            if let Some(rest) = token.strip_prefix("pts_time:") {
                let raw = if rest.is_empty() {
                    tokens.next().unwrap_or("")
                } else {
                    rest
                };
                if let Ok(value) = raw.parse::<f64>() {
                    if value.is_finite() {
                        pts_time = Some(value);
                    }
                }
            }
        }
    }
    match (frame_index, pts_time) {
        (Some(n), Some(t)) => Some((n, t)),
        _ => None,
    }
}

/// 将 `showinfo` 的秒级 PTS 换算为非负毫秒时间戳（负值 clamp 到 0，超大值饱和到 `u64::MAX`）。
fn pts_secs_to_ms(secs: f64) -> u64 {
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    let max_secs = u64::MAX as f64 / 1000.0;
    if secs >= max_secs {
        return u64::MAX;
    }
    let ms = (secs * 1000.0).round();
    if !ms.is_finite() || ms >= u64::MAX as f64 {
        u64::MAX
    } else {
        ms as u64
    }
}

/// 生成 ffmpeg 参数（不含可执行文件）；使用 `OsString` 保留非 UTF-8 路径。
pub fn build_frame_pipe_args(spec: &FramePipeSpec) -> Vec<OsString> {
    let (x, y, w, h) = spec.crop;
    let mut args: Vec<OsString> = vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-nostats".into(),
        "-loglevel".into(),
        "info".into(),
    ];
    if let Some(hw) = spec.hwaccel.flag() {
        args.push("-hwaccel".into());
        args.push(hw.into());
    }
    args.push("-i".into());
    args.push(spec.input.clone().into_os_string());
    args.push("-an".into());
    args.push("-sn".into());
    args.push("-vf".into());
    args.push(
        format!(
            "fps={},crop={w}:{h}:{x}:{y},showinfo,format=rgb24",
            format_fps(spec.fps)
        )
        .into(),
    );
    // 禁止输出端按 CFR 补帧，保证 stdout 帧与 showinfo 日志逐帧一一对应。
    args.push("-fps_mode".into());
    args.push("passthrough".into());
    args.push("-f".into());
    args.push("rawvideo".into());
    args.push("-pix_fmt".into());
    args.push("rgb24".into());
    args.push("pipe:1".into());
    args
}

fn format_fps(fps: f32) -> String {
    let mut s = format!("{fps}");
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    s
}

/// 一帧原始 rgb24 数据 + 精确时间戳。
#[derive(Debug, Clone)]
pub struct TimedFrame {
    pub index: u64,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    /// `width * height * 3` 字节。
    pub data: Vec<u8>,
}

/// stderr 线程发布给主读帧线程的 `showinfo` PTS 状态。
#[derive(Default)]
struct PtsState {
    /// 尚未消费的 `showinfo` 帧时间戳：`frame_index -> pts_time_secs`。
    frames: BTreeMap<u64, f64>,
    /// stderr 已到 EOF，不会再有新的 PTS 行。
    eof: bool,
    /// 是否至少解析到过一条有效 `showinfo` 行。
    seen_showinfo: bool,
    /// 解析到过的最大 `showinfo` 帧序号。
    max_seen_index: Option<u64>,
    /// 主读帧线程已处理到的帧序号，用于丢弃延迟到达的过期 PTS。
    consumed_through: Option<u64>,
}

/// 读取 `showinfo` PTS 的等待上限（避免 fake ffmpeg 等无 `showinfo` 输出时卡顿）。
const PTS_WAIT_WINDOW: Duration = Duration::from_millis(50);

/// 抽帧管道读取器：按定长 `read_exact` 读帧，独立线程排空 stderr 防死锁。
pub struct FrameReader {
    child: Child,
    stdout: Option<ChildStdout>,
    stderr_thread: Option<JoinHandle<String>>,
    pts: Arc<(Mutex<PtsState>, Condvar)>,
    spec: FramePipeSpec,
    hwaccel: HwAccel,
    /// 调用方请求的解码器（可能是平台首选，最终可能已回退 CPU）。
    requested: HwAccel,
    /// 回退到当前解码器前最后一个失败原因（用于日志）。
    fallback_reason: Option<String>,
    next_index: u64,
    /// 最近一帧输出的时间戳，用于保证单调非递减。
    last_timestamp_ms: u64,
    /// 无 `showinfo` 输出时已连续等待超时的次数，用于快速切换到非阻塞回退。
    consecutive_no_showinfo_timeouts: u32,
    pending: Option<Vec<u8>>,
    /// 输入流已到 EOF（不一定正常退出）。
    eof: bool,
    /// 子进程已被 `wait()` 回收，避免重复等待。
    reaped: bool,
}

impl FrameReader {
    /// 依次尝试候选解码器，初始化/首帧失败时回退下一个（最终 CPU），
    /// 并记录回退原因供上层日志与任务状态展示。
    pub fn open(tools: &FfmpegTools, spec: &FramePipeSpec) -> Result<Self> {
        // 平台首选（Auto 或首选值）走完整候选链；显式指定其他解码器则只回退 CPU。
        let platform_preferred = HwAccel::preferred();
        let candidates = match spec.hwaccel {
            HwAccel::Auto => HwAccel::candidates(),
            hw if hw == platform_preferred => HwAccel::candidates(),
            hw => {
                let mut list = vec![hw];
                if hw != HwAccel::None {
                    list.push(HwAccel::None);
                }
                list
            }
        };
        let requested = spec.hwaccel;

        let mut last_err: Option<OcrError> = None;
        for (attempt, hw) in candidates.iter().enumerate() {
            let mut attempt_spec = spec.clone();
            attempt_spec.hwaccel = *hw;
            match Self::spawn(tools, &attempt_spec) {
                Ok(mut reader) => {
                    reader.requested = requested;
                    match reader.read_raw_frame() {
                        Ok(Some(first)) => {
                            reader.pending = Some(first);
                            if attempt > 0 {
                                let reason = last_err.take().map(|e| e.to_string());
                                tracing::warn!(
                                    requested = requested.label(),
                                    actual = hw.label(),
                                    reason = reason.as_deref().unwrap_or(""),
                                    "硬解不可用，已回退解码器"
                                );
                                reader.fallback_reason = reason;
                            }
                            return Ok(reader);
                        }
                        Ok(None) => {
                            let detail = reader.drain_stderr_after_exit();
                            last_err = Some(OcrError::Media(format!(
                                "解码器 {} 未产生任何帧{detail}",
                                hw.label()
                            )));
                        }
                        Err(e) => {
                            let detail = reader.drain_stderr_after_exit();
                            last_err = Some(match e {
                                OcrError::Media(m) => OcrError::Media(format!("{m}{detail}")),
                                other => other,
                            });
                        }
                    }
                }
                Err(e) => last_err = Some(e),
            }
            if *hw == HwAccel::None {
                break;
            }
            tracing::warn!(hwaccel = hw.label(), "硬解抽帧失败，尝试下一个候选解码器");
        }
        Err(last_err.unwrap_or_else(|| OcrError::Media("抽帧管道启动失败".into())))
    }

    fn spawn(tools: &FfmpegTools, spec: &FramePipeSpec) -> Result<Self> {
        let mut cmd = tools.command(&tools.ffmpeg);
        cmd.args(build_frame_pipe_args(spec));
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| OcrError::Media(format!("启动 ffmpeg 抽帧失败：{e}")))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| OcrError::Media("无法获取 ffmpeg stdout".into()))?;
        let pts: Arc<(Mutex<PtsState>, Condvar)> =
            Arc::new((Mutex::new(PtsState::default()), Condvar::new()));
        let stderr_thread = child.stderr.take().map(|stderr| {
            let pts_for_thread = Arc::clone(&pts);
            std::thread::spawn(move || drain_stderr_with_pts(stderr, pts_for_thread))
        });
        if stderr_thread.is_none() {
            let (lock, cv) = &*pts;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.eof = true;
            cv.notify_all();
        }

        Ok(Self {
            child,
            stdout: Some(stdout),
            stderr_thread,
            pts,
            spec: spec.clone(),
            hwaccel: spec.hwaccel,
            requested: spec.hwaccel,
            fallback_reason: None,
            next_index: 0,
            last_timestamp_ms: 0,
            consecutive_no_showinfo_timeouts: 0,
            pending: None,
            eof: false,
            reaped: false,
        })
    }

    pub fn hwaccel(&self) -> HwAccel {
        self.hwaccel
    }

    /// 调用方请求的解码器（未回退前），用于日志展示探测与回退关系。
    pub fn requested_hwaccel(&self) -> HwAccel {
        self.requested
    }

    /// 回退到当前解码器前的失败原因（未回退时为 `None`）。
    pub fn fallback_reason(&self) -> Option<&str> {
        self.fallback_reason.as_deref()
    }

    fn read_raw_frame(&mut self) -> Result<Option<Vec<u8>>> {
        let stdout = self
            .stdout
            .as_mut()
            .ok_or_else(|| OcrError::Media("抽帧管道已关闭".into()))?;
        let want = self.spec.frame_bytes();
        let mut buf = vec![0u8; want];
        let mut filled = 0usize;
        while filled < want {
            match stdout.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(OcrError::Media(format!("读取抽帧管道失败：{e}"))),
            }
        }
        if filled == 0 {
            return Ok(None);
        }
        if filled < want {
            return Err(OcrError::Media(format!(
                "抽帧管道半帧 EOF：仅收到 {filled}/{want} 字节（FFmpeg 可能中途退出）"
            )));
        }
        Ok(Some(buf))
    }

    /// 读取下一帧；`Ok(None)` 表示输入流结束（仍需 `finish()` 校验退出码）。
    pub fn read_frame(&mut self) -> Result<Option<TimedFrame>> {
        if let Some(first) = self.pending.take() {
            return Ok(Some(self.timed_frame(first)));
        }
        if self.eof {
            return Ok(None);
        }
        let data = match self.read_raw_frame()? {
            Some(d) => d,
            None => {
                self.eof = true;
                return Ok(None);
            }
        };
        Ok(Some(self.timed_frame(data)))
    }

    /// 等待并取出第 `index` 帧的 `showinfo` PTS（最多等 `PTS_WAIT_WINDOW` 直到到达或 stderr EOF）。
    ///
    /// 无 `showinfo` 输出且连续超时 2 次后，后续帧改为非阻塞查表直接回退公式；
    /// 任意时刻重新看到 `showinfo` 后自动恢复正常等待窗口。
    fn wait_showinfo_pts(&mut self, index: u64) -> Option<f64> {
        let (lock, cv) = &*self.pts;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        let fast_fallback = !state.seen_showinfo && self.consecutive_no_showinfo_timeouts >= 2;
        let mut timed_out = false;
        let result = if fast_fallback {
            state.frames.get(&index).copied()
        } else {
            let deadline = Instant::now() + PTS_WAIT_WINDOW;
            loop {
                if let Some(pts) = state.frames.get(&index).copied() {
                    break Some(pts);
                }
                if state.max_seen_index.is_some_and(|max| max > index) {
                    break None;
                }
                if state.eof {
                    break None;
                }
                let now = Instant::now();
                if now >= deadline {
                    timed_out = true;
                    break None;
                }
                let (next_state, wait_result) = cv
                    .wait_timeout(state, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                state = next_state;
                if wait_result.timed_out()
                    && !state.frames.contains_key(&index)
                    && !state.max_seen_index.is_some_and(|max| max > index)
                    && !state.eof
                {
                    timed_out = true;
                    break None;
                }
            }
        };
        state.consumed_through = Some(index);
        while state
            .frames
            .first_key_value()
            .is_some_and(|(key, _)| *key <= index)
        {
            state.frames.pop_first();
        }
        if state.seen_showinfo || result.is_some() {
            self.consecutive_no_showinfo_timeouts = 0;
        } else if timed_out {
            self.consecutive_no_showinfo_timeouts =
                self.consecutive_no_showinfo_timeouts.saturating_add(1);
        }
        result
    }

    fn timed_frame(&mut self, data: Vec<u8>) -> TimedFrame {
        let index = self.next_index;
        self.next_index += 1;
        let timestamp_ms = match self.wait_showinfo_pts(index) {
            Some(pts_secs) => pts_secs_to_ms(pts_secs),
            None => self.spec.timestamp_ms(index),
        };
        let timestamp_ms = timestamp_ms.max(self.last_timestamp_ms);
        self.last_timestamp_ms = timestamp_ms;
        TimedFrame {
            index,
            timestamp_ms,
            width: self.spec.crop.2,
            height: self.spec.crop.3,
            data,
        }
    }

    /// 提前终止并回收子进程，返回 stderr 尾部用于诊断。
    fn drain_stderr_after_exit(&mut self) -> String {
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
        self.stdout.take();
        let tail_text = self
            .stderr_thread
            .take()
            .and_then(|h| h.join().ok())
            .map(|s| tail(&s, 400))
            .unwrap_or_default();
        if tail_text.is_empty() {
            String::new()
        } else {
            format!("（stderr：{tail_text}）")
        }
    }

    /// 正常结束：显式 `wait()` 校验退出码；非零退出码视为媒体错误。
    pub fn finish(&mut self) -> Result<()> {
        if self.reaped {
            return Ok(());
        }
        self.stdout.take();
        self.eof = true;
        let status = self
            .child
            .wait()
            .map_err(|e| OcrError::Media(format!("等待 ffmpeg 退出失败：{e}")))?;
        self.reaped = true;
        let stderr_text = self
            .stderr_thread
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if !status.success() {
            return Err(OcrError::Media(format!(
                "ffmpeg 抽帧异常退出（{:?}）：{}",
                status.code(),
                tail(&stderr_text, 400)
            )));
        }
        Ok(())
    }
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        self.stdout.take();
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// 音频 PCM 管道（VAD 流式输入）
// ---------------------------------------------------------------------------

/// 生成 16kHz 单声道 `f32le` 音频 PCM 管道参数（不含可执行文件）。
///
/// `start_time_secs` 为视频首帧时间原点（秒）：先通过 `-copyts` 保留输入原始
/// 绝对时间戳（避免非零容器起点被归零后与绝对 `first_pts` 错位），再把音频
/// 重采样到目标采样率后以 `aresample=async=1:first_pts=<N>` 对齐到视频原点——
/// `first_pts` 按滤镜输入采样率解释，因此必须先重采样到 `sample_rate`，
/// 否则 48kHz 等非目标采样率输入会按 48kHz 换算而只裁掉一部分前置音频。
/// 音频晚于视频时补静音，早于视频时裁掉前置音频，保证输出样本 0 对应视频首帧时刻。
pub fn build_audio_pcm_args(input: &Path, sample_rate: u32, start_time_secs: f64) -> Vec<OsString> {
    let first_pts = if start_time_secs.is_finite() && start_time_secs > 0.0 {
        (start_time_secs * sample_rate as f64).round() as i64
    } else {
        0
    };
    vec![
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
        "-copyts".into(),
        "-i".into(),
        input.into(),
        "-map".into(),
        "0:a:0".into(),
        "-vn".into(),
        "-sn".into(),
        "-dn".into(),
        "-af".into(),
        format!("aresample={sample_rate},aresample={sample_rate}:async=1:first_pts={first_pts}")
            .into(),
        "-ac".into(),
        "1".into(),
        "-ar".into(),
        sample_rate.to_string().into(),
        "-acodec".into(),
        "pcm_f32le".into(),
        "-f".into(),
        "f32le".into(),
        "pipe:1".into(),
    ]
}

/// stderr 尾部诊断缓冲上限（字节）：持续排空全部输出，仅保留末尾部分。
const STDERR_TAIL_LIMIT: usize = 8192;

/// 将 `incoming` 追加到有界尾部缓冲，仅保留末尾最多 `STDERR_TAIL_LIMIT` 字节。
fn append_tail_limited(tail: &mut Vec<u8>, incoming: &[u8]) {
    if incoming.len() >= STDERR_TAIL_LIMIT {
        tail.clear();
        tail.extend_from_slice(&incoming[incoming.len() - STDERR_TAIL_LIMIT..]);
        return;
    }
    let overflow = (tail.len() + incoming.len()).saturating_sub(STDERR_TAIL_LIMIT);
    if overflow > 0 {
        tail.copy_within(overflow.., 0);
        tail.truncate(tail.len() - overflow);
    }
    tail.extend_from_slice(incoming);
}

/// 持续读取 `reader` 直到 EOF，仅在内存中保留末尾最多 `STDERR_TAIL_LIMIT` 字节。
fn read_stderr_tail<R: Read>(mut reader: R) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => append_tail_limited(&mut tail, &chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    tail
}

/// 按行持续排空抽帧子进程 stderr：
/// - 解析 `showinfo` 行并发布 `(frame_index, pts_time)` 给主读帧线程；
/// - 诊断缓冲仅保留末尾 `STDERR_TAIL_LIMIT` 字节，避免长视频撑爆内存；
/// - 到 EOF 时标记并唤醒等待中的读帧线程。
fn drain_stderr_with_pts<R: Read>(reader: R, pts: Arc<(Mutex<PtsState>, Condvar)>) -> String {
    let mut reader = BufReader::new(reader);
    let mut tail: Vec<u8> = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {
                append_tail_limited(&mut tail, &line);
                let text = String::from_utf8_lossy(&line);
                if let Some((frame_index, pts_time)) = parse_showinfo_pts_line(&text) {
                    let (lock, cv) = &*pts;
                    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                    state.seen_showinfo = true;
                    state.max_seen_index = Some(
                        state
                            .max_seen_index
                            .map_or(frame_index, |max| max.max(frame_index)),
                    );
                    let stale = state
                        .consumed_through
                        .is_some_and(|consumed| frame_index <= consumed);
                    if !stale {
                        state.frames.insert(frame_index, pts_time);
                    }
                    cv.notify_all();
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let (lock, cv) = &*pts;
    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
    state.eof = true;
    cv.notify_all();
    String::from_utf8_lossy(&tail).into_owned()
}

/// 从纯 `Read` 读取至多 `out.len()` 个 f32 小端样本；复用 `raw_buf` 避免逐块分配。
///
/// - `out` 为空返回 `OcrError::Config`；
/// - 遇到 `Interrupted` 自动重试；
/// - 流末尾残留 1..3 字节（非 4 字节对齐）返回 `OcrError::Media`。
fn read_pcm_f32_from_reader<R: Read>(
    reader: &mut R,
    raw_buf: &mut Vec<u8>,
    out: &mut [f32],
) -> Result<usize> {
    if out.is_empty() {
        return Err(OcrError::Config("音频 PCM 读取目标缓冲区为空".into()));
    }
    let want_bytes = out
        .len()
        .checked_mul(4)
        .ok_or_else(|| OcrError::Media("音频 PCM 分块过大".into()))?;
    raw_buf.clear();
    raw_buf.resize(want_bytes, 0);
    let mut filled = 0usize;
    while filled < want_bytes {
        match reader.read(&mut raw_buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(OcrError::Media(format!("读取音频 PCM 管道失败：{e}"))),
        }
    }
    if filled % 4 != 0 {
        return Err(OcrError::Media(format!(
            "音频 PCM 管道半样本 EOF：仅收到 {filled} 字节（非 4 字节对齐）"
        )));
    }
    let n = filled / 4;
    for (i, raw) in raw_buf[..filled].chunks_exact(4).enumerate() {
        out[i] = f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    }
    Ok(n)
}

/// 音频解码子进程的并发中止句柄：用于在阻塞读取 PCM 管道时立即 kill 子进程，
/// 唤醒读取方并交由读取器回收。
#[derive(Clone)]
pub struct AudioPcmAbortHandle {
    child: Arc<Mutex<Child>>,
}

impl AudioPcmAbortHandle {
    /// 立即终止子进程；重复调用或进程已退出时静默忽略错误。
    pub fn kill(&self) {
        match self.child.lock() {
            Ok(mut child) => {
                let _ = child.kill();
            }
            Err(poisoned) => {
                let mut child = poisoned.into_inner();
                let _ = child.kill();
            }
        }
    }
}

/// 流式音频 PCM 读取器：按定长小端 `f32` 读取，独立线程排空 stderr 防死锁。
pub struct AudioPcmReader {
    child: Arc<Mutex<Child>>,
    stdout: Option<ChildStdout>,
    stderr_thread: Option<JoinHandle<Vec<u8>>>,
    /// 复用的原始字节读缓冲。
    raw_buf: Vec<u8>,
    /// 子进程已被回收，避免重复等待。
    reaped: bool,
}

impl AudioPcmReader {
    pub fn spawn(
        tools: &FfmpegTools,
        input: &Path,
        sample_rate: u32,
        start_time_secs: f64,
    ) -> Result<Self> {
        let mut cmd = tools.command(&tools.ffmpeg);
        cmd.args(build_audio_pcm_args(input, sample_rate, start_time_secs));
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| OcrError::Media(format!("启动 ffmpeg 音频解码失败：{e}")))?;

        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(OcrError::Media("无法获取 ffmpeg 音频 stdout".into()));
            }
        };
        let stderr_thread = child
            .stderr
            .take()
            .map(|stderr| std::thread::spawn(move || read_stderr_tail(stderr)));

        Ok(Self {
            child: Arc::new(Mutex::new(child)),
            stdout: Some(stdout),
            stderr_thread,
            raw_buf: Vec::new(),
            reaped: false,
        })
    }

    /// 获取可在另一线程并发中止子进程的句柄（用于阻塞读取消）。
    pub fn abort_handle(&self) -> AudioPcmAbortHandle {
        AudioPcmAbortHandle {
            child: Arc::clone(&self.child),
        }
    }

    /// 读取至多 `out.len()` 个 `f32` 样本；返回 `0` 表示流已结束。
    pub fn read_chunk_f32(&mut self, out: &mut [f32]) -> Result<usize> {
        let stdout = self
            .stdout
            .as_mut()
            .ok_or_else(|| OcrError::Media("音频 PCM 管道已关闭".into()))?;
        read_pcm_f32_from_reader(stdout, &mut self.raw_buf, out)
    }

    /// 正常结束：先关闭 stdout 并等待子进程退出，再回收 stderr 诊断。
    pub fn finish(mut self) -> Result<()> {
        drop(self.stdout.take());
        let status = {
            let mut child = match self.child.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            child
                .wait()
                .map_err(|e| OcrError::Media(format!("等待 ffmpeg 音频进程退出失败：{e}")))?
        };
        self.reaped = true;
        let stderr_tail = self
            .stderr_thread
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if !status.success() {
            let stderr_text = String::from_utf8_lossy(&stderr_tail);
            return Err(OcrError::Media(format!(
                "ffmpeg 音频解码异常退出（{:?}）：{}",
                status.code(),
                tail(&stderr_text, 400)
            )));
        }
        Ok(())
    }
}

impl Drop for AudioPcmReader {
    fn drop(&mut self) {
        drop(self.stdout.take());
        if !self.reaped {
            let mut child = match self.child.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let _ = child.kill();
            let _ = child.wait();
            self.reaped = true;
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

/// 便捷封装：一次性读完整个视频的所有帧（阶段 1 小片段测试用）。
pub fn collect_frames(tools: &FfmpegTools, spec: &FramePipeSpec) -> Result<Vec<TimedFrame>> {
    let mut reader = FrameReader::open(tools, spec)?;
    let mut frames = Vec::new();
    while let Some(frame) = reader.read_frame()? {
        frames.push(frame);
    }
    reader.finish()?;
    Ok(frames)
}

/// 测试/调试：把原始帧写成 PPM，便于人工比对裁剪结果。
pub fn write_ppm(path: &Path, frame: &TimedFrame) -> Result<()> {
    let mut f = std::fs::File::create(path)?;
    write!(f, "P6\n{} {}\n255\n", frame.width, frame.height)?;
    f.write_all(&frame.data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Roi;

    #[test]
    fn frame_pipe_args_contain_crop_and_rgb24() {
        let spec = FramePipeSpec {
            input: PathBuf::from("movie.mkv"),
            fps: 2.0,
            crop: (10, 20, 1920, 200),
            hwaccel: HwAccel::None,
        };
        let args: Vec<String> = build_frame_pipe_args(&spec)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let args = args.join(" ");
        assert!(
            args.contains("fps=2,crop=1920:200:10:20,showinfo,format=rgb24"),
            "{args}"
        );
        assert!(args.contains("-hide_banner"), "{args}");
        assert!(args.contains("-nostats"), "{args}");
        assert!(args.contains("-loglevel info"), "{args}");
        assert!(args.contains("-an"));
        assert!(args.contains("-fps_mode passthrough"), "{args}");
        assert!(args.contains("rawvideo"));
    }

    #[test]
    fn parse_showinfo_pts_line_handles_spacing_negative_scientific_and_invalid() {
        // 常规行
        let line = "[Parsed_showinfo_2 @ 0x55d] n:  12 pts:  12345 pts_time:1.2345 duration:0.04";
        let (n, t) = parse_showinfo_pts_line(line).expect("应解析常规 showinfo 行");
        assert_eq!(n, 12);
        assert!((t - 1.2345).abs() < 1e-12);
        assert_eq!(pts_secs_to_ms(t), 1235);

        // n:0 紧凑写法 + pts_time 冒号后空格
        let (n, t) = parse_showinfo_pts_line(
            "[Parsed_showinfo_1 @ 0x1] n:0 pts:0 pts_time:  0.5 checksum:0",
        )
        .expect("应兼容 n:0 与冒号后空格");
        assert_eq!(n, 0);
        assert!((t - 0.5).abs() < 1e-12);
        assert_eq!(pts_secs_to_ms(t), 500);

        // 负 pts_time：解析保留负值，换算毫秒时 clamp 到 0
        let (_, t) = parse_showinfo_pts_line(
            "[Parsed_showinfo_0 @ 0x1] n: 3 pts: -10 pts_time:-0.25 checksum:0",
        )
        .expect("应解析负 pts_time");
        assert!((t + 0.25).abs() < 1e-12);
        assert_eq!(pts_secs_to_ms(t), 0);

        // 科学计数法
        let (n, t) = parse_showinfo_pts_line(
            "[Parsed_showinfo_2 @ 0x1] n: 7 pts: 1234 pts_time:1.25e-1 checksum:0",
        )
        .expect("应解析科学计数法");
        assert_eq!(n, 7);
        assert!((t - 0.125).abs() < 1e-12);

        // 非法行：N/A、缺 n:、缺 pts_time、非 showinfo 杂行、非有限值
        for bad in [
            "[Parsed_showinfo_2 @ 0x1] n: 1 pts: 0 pts_time:N/A checksum:0",
            "[Parsed_showinfo_2 @ 0x1] pts: 0 pts_time:1.0 checksum:0",
            "[Parsed_showinfo_2 @ 0x1] n: 1 pts: 0 checksum:0",
            "some unrelated stderr line n: 1 pts_time:1.0",
            "[Parsed_showinfo_2 @ 0x1] n: 1 pts: 0 pts_time:inf checksum:0",
            "[Parsed_showinfo_2 @ 0x1] n: 1 pts: 0 pts_time:NaN checksum:0",
        ] {
            assert!(
                parse_showinfo_pts_line(bad).is_none(),
                "不应解析非法行：{bad}"
            );
        }
    }

    #[test]
    fn parse_showinfo_rejects_non_source_and_saturates_large_pts() {
        assert_eq!(
            parse_showinfo_pts_line("    title           : showinfo demo n:0 pts_time:999.5"),
            None
        );
        assert_eq!(
            parse_showinfo_pts_line(
                "[matroska,webm @ 0x55d] showinfo tag n: 0 pts: 0 pts_time: 99.0"
            ),
            None
        );
        assert_eq!(
            parse_showinfo_pts_line("[showinfox @ 0x1] n: 0 pts: 0 pts_time:1.0 checksum:0"),
            None
        );
        assert_eq!(
            parse_showinfo_pts_line("[Parsed_showinfox @ 0x1] n:0 pts_time:999.5"),
            None
        );
        assert_eq!(
            parse_showinfo_pts_line("[Parsed_showinfo_ @ 0x1] n:0 pts_time:999.5"),
            None
        );
        let (n, t) = parse_showinfo_pts_line("[Parsed_showinfo_2 @ 0x1] n:0 pts_time:0.25")
            .expect("应解析带数字后缀的 Parsed_showinfo_<n> 来源");
        assert_eq!(n, 0);
        assert!((t - 0.25).abs() < 1e-12);
        let cr_line = "frame=   1 fps=0.0 speed=1.0x\r[Parsed_showinfo_2 @ 0x55d] n:  1 pts: 100 pts_time:0.25 checksum:0";
        let (n, t) = parse_showinfo_pts_line(cr_line).expect("应解析 \\r 后的 showinfo 行");
        assert_eq!(n, 1);
        assert!((t - 0.25).abs() < 1e-12);

        // 已解析成功的值不被后续无效同名 token 覆写。
        let (n, t) = parse_showinfo_pts_line(
            "[showinfo @ 0x1] n: 5 pts_time:1.0 n:bad pts_time:N/A checksum:0",
        )
        .expect("已解析成功的字段应保留");
        assert_eq!(n, 5);
        assert!((t - 1.0).abs() < 1e-12);

        assert_eq!(pts_secs_to_ms(f64::MAX), u64::MAX);
        assert_eq!(pts_secs_to_ms(1e308), u64::MAX);
        assert_eq!(pts_secs_to_ms(1e20), u64::MAX);
        assert_eq!(pts_secs_to_ms(f64::NAN), 0);
        assert_eq!(pts_secs_to_ms(f64::NEG_INFINITY), 0);
        assert_eq!(pts_secs_to_ms(f64::INFINITY), 0);
        assert_eq!(pts_secs_to_ms(-0.25), 0);
    }

    #[cfg(unix)]
    #[test]
    fn frame_reader_uses_showinfo_pts_end_to_end() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("showinfo-e2e");
        let script = dir.join("fake-showinfo.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\ncat >&2 <<'EOF'\n\
[Parsed_showinfo_2 @ 0x1] n:   0 pts:  750 pts_time:0.75    checksum:0\n\
[Parsed_showinfo_2 @ 0x1] n:   1 pts: -200 pts_time:-0.2    checksum:0\n\
[Parsed_showinfo_2 @ 0x1] n:   2 pts: 1900 pts_time:1.9     checksum:0\n\
[Parsed_showinfo_2 @ 0x1] n:   3 pts: 1400 pts_time:1.4     checksum:0\n\
EOF\n\
head -c 144 /dev/zero\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = FfmpegTools {
            ffmpeg: script,
            ffprobe: PathBuf::from("/bin/true"),
        };
        let spec = FramePipeSpec {
            input: PathBuf::from("in.mkv"),
            fps: 2.0,
            crop: (0, 0, 3, 4),
            hwaccel: HwAccel::None,
        };
        let mut reader = FrameReader::open(&tools, &spec).unwrap();
        let mut timestamps = Vec::new();
        while let Some(frame) = reader.read_frame().unwrap() {
            timestamps.push(frame.timestamp_ms);
        }
        reader.finish().unwrap();
        assert_eq!(timestamps, vec![750, 750, 1900, 1900]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn frame_reader_no_showinfo_long_stream_does_not_block_per_frame() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("no-showinfo-long");
        let script = dir.join("fake-no-showinfo-long.sh");
        // 3x4 RGB24 = 36 字节每帧，输出 40 帧且 stderr 保持打开不退出。
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'plain log line\\n' >&2\nhead -c 1440 /dev/zero\nexec sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = FfmpegTools {
            ffmpeg: script,
            ffprobe: PathBuf::from("/bin/true"),
        };
        let spec = FramePipeSpec {
            input: PathBuf::from("in.mkv"),
            fps: 2.0,
            crop: (0, 0, 3, 4),
            hwaccel: HwAccel::None,
        };
        let started = Instant::now();
        let mut reader = FrameReader::open(&tools, &spec).unwrap();
        for index in 0..40u64 {
            let frame = reader.read_frame().unwrap().expect("应读取到第 40 帧之前");
            assert_eq!(frame.timestamp_ms, index * 500);
        }
        let elapsed = started.elapsed();
        drop(reader);
        assert!(
            elapsed < Duration::from_millis(500),
            "无 showinfo 长流不应每帧阻塞 50ms：{elapsed:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drain_stderr_drops_showinfo_lines_older_than_consumed_through() {
        let pts: Arc<(Mutex<PtsState>, Condvar)> =
            Arc::new((Mutex::new(PtsState::default()), Condvar::new()));
        {
            let (lock, _) = &*pts;
            let mut state = lock.lock().unwrap();
            for index in 0..=100u64 {
                state.consumed_through = Some(index);
            }
        }
        let mut input = String::new();
        for index in 0..=100u64 {
            input.push_str(&format!(
                "[Parsed_showinfo_0 @ 0x1] n: {index} pts: {index} pts_time:{} checksum:0\n",
                index as f64 * 0.1
            ));
        }
        let tail =
            drain_stderr_with_pts(std::io::Cursor::new(input.into_bytes()), Arc::clone(&pts));
        assert!(tail.contains("Parsed_showinfo"));
        let state = pts.0.lock().unwrap();
        assert!(state.eof);
        assert!(state.seen_showinfo);
        assert_eq!(state.max_seen_index, Some(100));
        assert_eq!(state.consumed_through, Some(100));
        assert!(
            state.frames.is_empty(),
            "早于 consumed_through 的延迟行不得入表：{:?}",
            state.frames
        );
    }

    #[cfg(unix)]
    #[test]
    fn frame_reader_without_showinfo_falls_back_to_formula_quickly() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("no-showinfo");
        let script = dir.join("fake-no-showinfo.sh");
        // 3x4 RGB24 = 36 字节每帧，输出 3 帧；stderr 不输出任何 showinfo 行。
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'plain stderr noise\\n' >&2\nhead -c 108 /dev/zero\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = FfmpegTools {
            ffmpeg: script,
            ffprobe: PathBuf::from("/bin/true"),
        };
        let spec = FramePipeSpec {
            input: PathBuf::from("in.mkv"),
            fps: 2.0,
            crop: (0, 0, 3, 4),
            hwaccel: HwAccel::None,
        };
        let started = Instant::now();
        let mut reader = FrameReader::open(&tools, &spec).unwrap();
        let f0 = reader.read_frame().unwrap().unwrap();
        let f1 = reader.read_frame().unwrap().unwrap();
        let f2 = reader.read_frame().unwrap().unwrap();
        assert!(reader.read_frame().unwrap().is_none());
        reader.finish().unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "无 showinfo 时不应长时间等待：{elapsed:?}"
        );
        assert_eq!(
            [f0.timestamp_ms, f1.timestamp_ms, f2.timestamp_ms],
            [0, 500, 1000]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_and_monotonic_clamp_for_showinfo_pts() {
        let parsed = [
            "[Parsed_showinfo_0 @ 0x1] n: 0 pts: 0 pts_time:1.5 checksum:0",
            "[Parsed_showinfo_0 @ 0x1] n: 1 pts: 0 pts_time:-0.2 checksum:0",
            "[Parsed_showinfo_0 @ 0x1] n: 2 pts: 0 pts_time:1.0 checksum:0",
        ]
        .map(|line| parse_showinfo_pts_line(line).expect("应解析"));
        assert_eq!(parsed.map(|(n, _)| n), [0, 1, 2]);

        let mut last = 0u64;
        let mut timestamps = Vec::new();
        for (_, secs) in parsed {
            let ts = pts_secs_to_ms(secs).max(last);
            last = ts;
            timestamps.push(ts);
        }
        assert_eq!(
            timestamps,
            vec![1500, 1500, 1500],
            "应单调非递减且负值 clamp 0"
        );
    }

    #[test]
    fn frame_bytes_and_timestamps_are_exact() {
        let spec = FramePipeSpec {
            input: PathBuf::from("m.mkv"),
            fps: 2.5,
            crop: (0, 0, 160, 40),
            hwaccel: HwAccel::None,
        };
        assert_eq!(spec.frame_bytes(), 160 * 40 * 3);
        assert_eq!(spec.timestamp_ms(0), 0);
        assert_eq!(spec.timestamp_ms(1), 400);
        assert_eq!(spec.timestamp_ms(3), 1200);
    }

    #[test]
    fn roi_crop_is_even_aligned() {
        let roi = Roi::new(0.1, 0.8, 0.33, 0.11);
        let spec = FramePipeSpec::from_roi("x.mkv", &roi, 1919, 1079, 2.0).unwrap();
        assert_eq!(spec.crop.2 % 2, 0);
        assert_eq!(spec.crop.3 % 2, 0);
    }

    #[test]
    fn bit_depth_is_inferred() {
        assert_eq!(bit_depth_from_pix_fmt("yuv420p10le"), Some(10));
        assert_eq!(bit_depth_from_pix_fmt("yuv420p"), Some(8));
        assert_eq!(bit_depth_from_pix_fmt("p010le"), Some(10));
        assert_eq!(bit_depth_from_pix_fmt("yuv420p12le"), Some(12));
        // 名字里含 12/10 但实际是 8-bit 的格式不能被误判。
        assert_eq!(bit_depth_from_pix_fmt("nv12"), Some(8));
        assert_eq!(bit_depth_from_pix_fmt("yuv410p"), Some(8));
        assert_eq!(bit_depth_from_pix_fmt("nv21"), Some(8));
    }

    #[test]
    fn tail_truncates_on_char_boundaries() {
        let text = "中文字幕尾部".repeat(10);
        let cut = tail(&text, 5);
        assert_eq!(cut.chars().count(), 6, "5 个字 + 省略号");
        assert!(cut.starts_with('…'));
        // 不应 panic
        let _ = tail("短", 10);
    }

    #[test]
    fn detect_with_rejects_invalid_explicit_paths() {
        let good = PathBuf::from("/bin/sh");
        let tools = FfmpegTools::detect_with(Some(good.clone()), Some(good.clone())).unwrap();
        assert_eq!(tools.ffmpeg, good);
        assert_eq!(tools.ffprobe, good);

        let err =
            FfmpegTools::detect_with(Some(PathBuf::from("/no/such/ffmpeg")), None).unwrap_err();
        assert!(matches!(err, OcrError::MissingDependency(_)), "实际：{err}");
        let err =
            FfmpegTools::detect_with(None, Some(PathBuf::from("/no/such/ffprobe"))).unwrap_err();
        assert!(matches!(err, OcrError::MissingDependency(_)), "实际：{err}");
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("ocr-ffmpeg-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn exe_name(bin: &str) -> String {
        if cfg!(windows) {
            format!("{bin}.exe")
        } else {
            bin.to_string()
        }
    }

    fn write_tool(dir: &Path, bin: &str) -> PathBuf {
        let path = dir.join(exe_name(bin));
        std::fs::write(&path, b"fake executable").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[test]
    fn resolve_bin_prefers_app_dir_then_bin_subdir() {
        // 1) ffmpeg 与程序同目录：最高优先级（env 未设置时）。
        let app_dir = temp_dir("app-dir");
        let sibling = write_tool(&app_dir, "ffmpeg");
        let found = resolve_bin_from("ffmpeg", "OCR_FFMPEG_PATH_TEST_UNSET", Some(&app_dir));
        assert_eq!(found.as_deref(), Some(sibling.as_path()));

        // 2) 同目录没有时，回退到 <exe_dir>/bin/。
        let portable = temp_dir("portable-bin");
        let bin_dir = portable.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bundled = write_tool(&bin_dir, "ffmpeg");
        let found = resolve_bin_from("ffmpeg", "OCR_FFMPEG_PATH_TEST_UNSET", Some(&portable));
        assert_eq!(found.as_deref(), Some(bundled.as_path()));

        let _ = std::fs::remove_dir_all(&app_dir);
        let _ = std::fs::remove_dir_all(&portable);
    }

    #[test]
    fn detect_with_derives_sibling_from_either_tool() {
        let dir = temp_dir("siblings");
        let ffmpeg = write_tool(&dir, "ffmpeg");
        let ffprobe = write_tool(&dir, "ffprobe");

        // 只手动指定 ffmpeg：应自动带出同目录 ffprobe。
        let tools = FfmpegTools::detect_with(Some(ffmpeg.clone()), None).unwrap();
        assert_eq!(tools.ffmpeg, ffmpeg);
        assert_eq!(tools.ffprobe, ffprobe);

        // 只手动指定 ffprobe：反向推导同目录 ffmpeg。
        let tools = FfmpegTools::detect_with(None, Some(ffprobe.clone())).unwrap();
        assert_eq!(tools.ffmpeg, ffmpeg);
        assert_eq!(tools.ffprobe, ffprobe);

        // 旧配置里的空/空白路径按未设置处理，不能阻断同目录推导。
        let tools =
            FfmpegTools::detect_with(Some(PathBuf::from("  ")), Some(ffprobe.clone())).unwrap();
        assert_eq!(tools.ffmpeg, ffmpeg);
        assert_eq!(tools.ffprobe, ffprobe);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn frame_reader_reports_midstream_nonzero_exit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ocr-ffmpeg-fake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-ffmpeg.sh");
        // 3x4 RGB24 = 36 字节；输出一帧后以非零码退出。
        std::fs::write(&script, "#!/bin/sh\nhead -c 36 /dev/zero\nexit 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = FfmpegTools {
            ffmpeg: script,
            ffprobe: PathBuf::from("/bin/true"),
        };
        let spec = FramePipeSpec {
            input: PathBuf::from("in.mkv"),
            fps: 1.0,
            crop: (0, 0, 3, 4),
            hwaccel: HwAccel::None,
        };
        let mut reader = FrameReader::open(&tools, &spec).unwrap();
        assert!(reader.read_frame().unwrap().is_some());
        assert!(reader.read_frame().unwrap().is_none());
        let err = reader.finish().unwrap_err();
        assert!(matches!(err, OcrError::Media(_)), "实际：{err}");

        // 半帧 EOF：只有 10 字节（不足 36）必须报媒体错误。
        let partial = dir.join("partial.sh");
        std::fs::write(&partial, "#!/bin/sh\nhead -c 10 /dev/zero\nexit 1\n").unwrap();
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = FfmpegTools {
            ffmpeg: partial,
            ffprobe: PathBuf::from("/bin/true"),
        };
        // open() 会预读首帧，因此半帧在初始化阶段即报媒体错误。
        let err = FrameReader::open(&tools, &spec).err().expect("半帧应失败");
        assert!(matches!(err, OcrError::Media(_)), "实际：{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_pcm_args_contain_single_channel_f32le() {
        let args: Vec<String> = build_audio_pcm_args(Path::new("movie.mkv"), 16_000, 0.0)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let joined = args.join(" ");
        assert!(joined.contains("-vn -sn -dn"), "{joined}");
        assert!(joined.contains("-map 0:a:0"), "{joined}");
        assert!(joined.contains("-copyts -i movie.mkv"), "{joined}");
        assert!(
            joined.contains("-af aresample=16000,aresample=16000:async=1:first_pts=0"),
            "{joined}"
        );
        assert!(joined.contains("-ac 1"), "{joined}");
        assert!(joined.contains("-ar 16000"), "{joined}");
        assert!(joined.contains("-acodec pcm_f32le"), "{joined}");
        assert!(joined.contains("-f f32le pipe:1"), "{joined}");

        // 视频起始时间 1.0s → 16kHz 下 first_pts=16000，用于裁剪早于视频首帧的音频。
        let shifted: Vec<String> = build_audio_pcm_args(Path::new("movie.mkv"), 16_000, 1.0)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            shifted
                .join(" ")
                .contains("-af aresample=16000,aresample=16000:async=1:first_pts=16000"),
            "{shifted:?}"
        );
        // 负数 / 非有限值回退到 0，而非生成非法滤镜参数。
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            let fallback: Vec<String> = build_audio_pcm_args(Path::new("movie.mkv"), 16_000, bad)
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert!(
                fallback
                    .join(" ")
                    .contains("-af aresample=16000,aresample=16000:async=1:first_pts=0"),
                "{bad} → {fallback:?}"
            );
        }
    }

    struct ChunkedRead {
        data: Vec<u8>,
        pos: usize,
        max_step: usize,
        interrupt_every: usize,
        calls: usize,
    }

    impl Read for ChunkedRead {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.calls += 1;
            if self.interrupt_every != 0 && self.calls % self.interrupt_every == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "interrupted",
                ));
            }
            if self.pos >= self.data.len() || buf.is_empty() {
                return Ok(0);
            }
            let n = self
                .max_step
                .max(1)
                .min(buf.len())
                .min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn read_pcm_f32_rejects_empty_output_slice() {
        let mut reader = std::io::Cursor::new(Vec::<u8>::new());
        let mut raw_buf = Vec::new();
        let mut out: [f32; 0] = [];
        let err = read_pcm_f32_from_reader(&mut reader, &mut raw_buf, &mut out).unwrap_err();
        assert!(matches!(err, OcrError::Config(_)), "实际：{err}");
    }

    #[test]
    fn read_pcm_f32_reassembles_short_reads_across_byte_boundaries_and_retries_interrupted() {
        let expected = [1.5f32, -2.25, 0.125, f32::MAX, 42.0, -7.75];
        let mut bytes = Vec::new();
        for v in expected {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let mut reader = ChunkedRead {
            data: bytes,
            pos: 0,
            max_step: 1,
            interrupt_every: 2,
            calls: 0,
        };
        let mut raw_buf = Vec::new();
        let mut out = [0.0f32; 6];
        let n = read_pcm_f32_from_reader(&mut reader, &mut raw_buf, &mut out).unwrap();
        assert_eq!(n, 6);
        assert_eq!(out, expected);
        assert_eq!(raw_buf.len(), 24);
        assert!(
            reader.calls > 24,
            "跨字节边界短读且间隔 Interrupted 应全部重试成功"
        );
    }

    #[test]
    fn read_pcm_f32_rejects_trailing_partial_sample_bytes() {
        for tail in 1..=3usize {
            let mut bytes = 7.5f32.to_le_bytes().to_vec();
            bytes.extend(std::iter::repeat(0xAB).take(tail));
            let mut reader = ChunkedRead {
                data: bytes,
                pos: 0,
                max_step: 2,
                interrupt_every: 3,
                calls: 0,
            };
            let mut raw_buf = Vec::new();
            let mut out = [0.0f32; 2];
            let err = read_pcm_f32_from_reader(&mut reader, &mut raw_buf, &mut out).unwrap_err();
            assert!(matches!(err, OcrError::Media(_)), "tail={tail} 实际：{err}");
        }
    }

    #[test]
    fn stderr_tail_drains_all_bytes_and_keeps_last_8192() {
        let mut bytes = vec![b'a'; 10_000];
        bytes.extend_from_slice(&[b'Z'; 100]);
        bytes.extend_from_slice(b"tail");
        let mut reader = ChunkedRead {
            data: bytes.clone(),
            pos: 0,
            max_step: 777,
            interrupt_every: 5,
            calls: 0,
        };
        let tail = read_stderr_tail(&mut reader);
        assert_eq!(tail.len(), STDERR_TAIL_LIMIT);
        assert_eq!(tail, &bytes[bytes.len() - STDERR_TAIL_LIMIT..]);
        assert_eq!(reader.pos, bytes.len(), "必须排空全部 stderr 字节");
    }

    #[test]
    fn fps_formatting_trims_noise() {
        assert_eq!(format_fps(2.0), "2");
        assert_eq!(format_fps(2.5), "2.5");
        assert_eq!(format_fps(29.97), "29.97");
    }

    #[test]
    fn subtitle_streams_are_parsed_and_classified() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{
                "streams": [
                    {"index": 0, "codec_type": "video", "codec_name": "h264"},
                    {
                        "index": 1,
                        "codec_type": "subtitle",
                        "codec_name": "ass",
                        "tags": {"language": "chi", "title": "简体中文"},
                        "disposition": {"default": 1, "forced": 1}
                    },
                    {
                        "index": 2,
                        "codec_type": "subtitle",
                        "codec_name": "subrip",
                        "tags": {"language": "eng"},
                        "disposition": {"default": 0, "forced": 0}
                    },
                    {
                        "index": 3,
                        "codec_type": "subtitle",
                        "codec_name": "hdmv_pgs_subtitle",
                        "disposition": {"default": 0, "forced": 0}
                    },
                    {
                        "index": 4,
                        "codec_type": "subtitle",
                        "codec_name": "dvd_subtitle",
                        "disposition": {"default": 0, "forced": 0}
                    }
                ]
            }"#,
        )
        .unwrap();

        let streams = subtitle_streams_from_json(&json);
        assert_eq!(streams.len(), 4);

        assert_eq!(streams[0].stream_index, 1);
        assert_eq!(streams[0].subtitle_index, 0);
        assert_eq!(streams[0].codec_name, "ass");
        assert_eq!(streams[0].kind, SubtitleStreamKind::Text);
        assert_eq!(streams[0].language.as_deref(), Some("chi"));
        assert_eq!(streams[0].title.as_deref(), Some("简体中文"));
        assert!(streams[0].is_default);
        assert!(streams[0].is_forced);

        assert_eq!(streams[1].subtitle_index, 1);
        assert_eq!(streams[1].kind, SubtitleStreamKind::Text);
        assert_eq!(streams[1].language.as_deref(), Some("eng"));
        assert_eq!(streams[1].title, None);
        assert!(!streams[1].is_default);

        assert_eq!(streams[2].subtitle_index, 2);
        assert_eq!(streams[2].codec_name, "hdmv_pgs_subtitle");
        assert_eq!(streams[2].kind, SubtitleStreamKind::BitmapPgs);

        assert_eq!(streams[3].subtitle_index, 3);
        assert_eq!(streams[3].codec_name, "dvd_subtitle");
        assert_eq!(streams[3].kind, SubtitleStreamKind::BitmapOther);

        // serde 往返：kind 使用 snake_case。
        let text = serde_json::to_string(&streams[2]).unwrap();
        assert!(text.contains("\"kind\":\"bitmap_pgs\""), "{text}");
        let back: SubtitleStreamInfo = serde_json::from_str(&text).unwrap();
        assert_eq!(back, streams[2]);
    }

    #[test]
    fn extract_text_subtitle_rejects_input_conflict_and_existing_output() {
        let dir = temp_dir("sub-guard");
        let video = dir.join("movie.mkv");
        std::fs::write(&video, b"video-bytes").unwrap();
        let tools = FfmpegTools {
            ffmpeg: PathBuf::from("/bin/true"),
            ffprobe: PathBuf::from("/bin/true"),
        };

        // 1) 输出路径指向输入视频本身（含相对路径等价）必须拒绝。
        let same_via_dot = dir.join(".").join("movie.mkv");
        assert!(same_file_path(&video, &same_via_dot));
        let err = tools
            .extract_text_subtitle_to_srt(&video, 0, &same_via_dot)
            .unwrap_err();
        assert!(matches!(err, OcrError::Config(_)), "{err}");
        assert_eq!(std::fs::read(&video).unwrap(), b"video-bytes");

        // 2) 输出路径已存在时必须拒绝，不得覆盖已有文件。
        let existing = dir.join("existing.srt");
        std::fs::write(&existing, b"keep-me").unwrap();
        let err = tools
            .extract_text_subtitle_to_srt(&video, 0, &existing)
            .unwrap_err();
        assert!(matches!(err, OcrError::Config(_)), "{err}");
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");

        // 3) ffmpeg 失败时必须清理 create_new 占位的空文件。
        let tools_fail = FfmpegTools {
            ffmpeg: PathBuf::from("/bin/false"),
            ffprobe: PathBuf::from("/bin/true"),
        };
        let fresh = dir.join("fresh.srt");
        let err = tools_fail
            .extract_text_subtitle_to_srt(&video, 0, &fresh)
            .unwrap_err();
        assert!(matches!(err, OcrError::Media(_)), "{err}");
        assert!(!fresh.exists(), "失败后应清理空占位文件");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_prefers_non_attached_pic_video_stream_and_falls_back() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{
                "format": {"duration": "12.5"},
                "streams": [
                    {
                        "index": 0,
                        "codec_type": "video",
                        "codec_name": "mjpeg",
                        "width": 600,
                        "height": 600,
                        "pix_fmt": "yuvj444p",
                        "avg_frame_rate": "90000/1",
                        "r_frame_rate": "90000/1",
                        "disposition": {"attached_pic": 1}
                    },
                    {
                        "index": 1,
                        "codec_type": "video",
                        "codec_name": "hevc",
                        "width": 1920,
                        "height": 1080,
                        "pix_fmt": "yuv420p10le",
                        "avg_frame_rate": "24000/1001",
                        "r_frame_rate": "90000/1",
                        "disposition": {"attached_pic": 0}
                    }
                ]
            }"#,
        )
        .unwrap();

        let meta = parse_probe_json(Path::new("movie.mkv"), &json).unwrap();
        assert_eq!((meta.width, meta.height), (1920, 1080));
        assert_eq!(meta.codec.as_deref(), Some("hevc"));
        assert_eq!(meta.bit_depth, Some(10));
        assert_eq!(meta.duration_ms, 12_500);
        assert!((meta.fps - 24000.0 / 1001.0).abs() < 1e-6);

        // 仅存在封面流时回退到首个 video 流。
        let only_cover: serde_json::Value = serde_json::from_str(
            r#"{
                "format": {"duration": "1.0"},
                "streams": [
                    {
                        "index": 0,
                        "codec_type": "video",
                        "codec_name": "png",
                        "width": 800,
                        "height": 800,
                        "avg_frame_rate": "0/0",
                        "r_frame_rate": "25/1",
                        "disposition": {"attached_pic": 1}
                    }
                ]
            }"#,
        )
        .unwrap();
        let fallback_meta = parse_probe_json(Path::new("cover.mp4"), &only_cover).unwrap();
        assert_eq!((fallback_meta.width, fallback_meta.height), (800, 800));
        assert_eq!(fallback_meta.codec.as_deref(), Some("png"));
        assert!((fallback_meta.fps - 25.0).abs() < 1e-6);
    }

    #[test]
    fn probe_filters_abnormal_fps_and_invalid_duration() {
        // 1) avg_frame_rate=90000/1 异常，应跳过并退化到合法 r_frame_rate。
        let s1 = serde_json::json!({
            "avg_frame_rate": "90000/1",
            "r_frame_rate": "30000/1001"
        });
        assert!((effective_fps(&s1) - 30000.0 / 1001.0).abs() < 1e-6);

        // 2) avg_frame_rate=NaN / Infinity / 0/1，应跳过并退化；全部异常返回 0.0。
        let s2 = serde_json::json!({
            "avg_frame_rate": "NaN",
            "r_frame_rate": "Infinity"
        });
        assert_eq!(effective_fps(&s2), 0.0);

        let s3 = serde_json::json!({
            "avg_frame_rate": "0/1",
            "r_frame_rate": "90000/1"
        });
        assert_eq!(effective_fps(&s3), 0.0);

        let s4 = serde_json::json!({
            "avg_frame_rate": "-24/1",
            "r_frame_rate": "24/1"
        });
        assert!((effective_fps(&s4) - 24.0).abs() < 1e-6);

        // 3) 非法 duration（NaN / inf / 负数）不得污染结果，能回退到 stream.duration 或 0。
        let json_fallback_dur: serde_json::Value = serde_json::from_str(
            r#"{
                "format": {"duration": "NaN"},
                "streams": [{
                    "codec_type": "video",
                    "width": 1280,
                    "height": 720,
                    "duration": "4.25",
                    "avg_frame_rate": "90000/1",
                    "r_frame_rate": "90000/1"
                }]
            }"#,
        )
        .unwrap();
        let meta = parse_probe_json(Path::new("v.mkv"), &json_fallback_dur).unwrap();
        assert_eq!(meta.duration_ms, 4250);
        assert_eq!(meta.fps, 0.0);

        let json_all_bad_dur: serde_json::Value = serde_json::from_str(
            r#"{
                "format": {"duration": "-10.5"},
                "streams": [{
                    "codec_type": "video",
                    "width": 1280,
                    "height": 720,
                    "duration": "inf",
                    "avg_frame_rate": "24/1"
                }]
            }"#,
        )
        .unwrap();
        let meta2 = parse_probe_json(Path::new("v2.mkv"), &json_all_bad_dur).unwrap();
        assert_eq!(meta2.duration_ms, 0);
        assert!((meta2.fps - 24.0).abs() < 1e-6);
    }

    #[test]
    fn probe_parses_mp4_container_and_aac_audio_codec() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{
                "format": {
                    "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
                    "duration": "60.0"
                },
                "streams": [
                    {
                        "index": 0,
                        "codec_type": "video",
                        "codec_name": "h264",
                        "width": 1920,
                        "height": 1080,
                        "pix_fmt": "yuv420p",
                        "avg_frame_rate": "30/1"
                    },
                    {
                        "index": 1,
                        "codec_type": "audio",
                        "codec_name": "aac",
                        "disposition": {"default": 0}
                    }
                ]
            }"#,
        )
        .unwrap();

        let meta = parse_probe_json(Path::new("movie.mp4"), &json).unwrap();
        assert_eq!(meta.container.as_deref(), Some("mov,mp4,m4a,3gp,3g2,mj2"));
        assert_eq!(meta.codec.as_deref(), Some("h264"));
        assert_eq!(meta.audio_codec.as_deref(), Some("aac"));
        assert_eq!((meta.width, meta.height), (1920, 1080));
    }

    #[test]
    fn probe_prefers_default_audio_track_in_mkv() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{
                "format": {
                    "format_name": "matroska,webm",
                    "duration": "42.0"
                },
                "streams": [
                    {
                        "index": 0,
                        "codec_type": "video",
                        "codec_name": "hevc",
                        "width": 3840,
                        "height": 2160,
                        "pix_fmt": "yuv420p10le",
                        "avg_frame_rate": "24000/1001"
                    },
                    {
                        "index": 1,
                        "codec_type": "audio",
                        "codec_name": "dts",
                        "disposition": {"default": 0}
                    },
                    {
                        "index": 2,
                        "codec_type": "audio",
                        "codec_name": "ac3",
                        "disposition": {"default": 1}
                    }
                ]
            }"#,
        )
        .unwrap();

        let meta = parse_probe_json(Path::new("movie.mkv"), &json).unwrap();
        assert_eq!(meta.container.as_deref(), Some("matroska,webm"));
        assert_eq!(meta.codec.as_deref(), Some("hevc"));
        assert_eq!(meta.audio_codec.as_deref(), Some("ac3"));
        assert_eq!((meta.width, meta.height), (3840, 2160));
    }

    #[test]
    fn probe_applies_display_rotation_to_dimensions() {
        for (rotation, expected) in [
            (90.0, (240, 320)),
            (-90.0, (240, 320)),
            (270.0, (240, 320)),
            (180.0, (320, 240)),
            (0.0, (320, 240)),
        ] {
            let json = serde_json::json!({
                "streams": [{
                    "codec_type": "video",
                    "width": 320,
                    "height": 240,
                    "side_data_list": [{
                        "side_data_type": "Display Matrix",
                        "rotation": rotation
                    }]
                }]
            });
            let meta = parse_probe_json(Path::new("rotated.mp4"), &json).unwrap();
            assert_eq!((meta.width, meta.height), expected, "rotation={rotation}");
        }

        // 旧版 ffprobe 通过 tags.rotate 表达旋转。
        let legacy = serde_json::json!({
            "streams": [{
                "codec_type": "video",
                "width": 320,
                "height": 240,
                "tags": {"rotate": "90"}
            }]
        });
        let meta = parse_probe_json(Path::new("legacy.mp4"), &legacy).unwrap();
        assert_eq!((meta.width, meta.height), (240, 320));
    }

    #[test]
    fn probe_video_without_audio_has_no_audio_codec() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{
                "format": {
                    "format_name": "mpegts",
                    "duration": "10.0"
                },
                "streams": [
                    {
                        "index": 0,
                        "codec_type": "video",
                        "codec_name": "h264",
                        "width": 1280,
                        "height": 720,
                        "avg_frame_rate": "25/1"
                    }
                ]
            }"#,
        )
        .unwrap();

        let meta = parse_probe_json(Path::new("clip.ts"), &json).unwrap();
        assert_eq!(meta.container.as_deref(), Some("mpegts"));
        assert_eq!(meta.codec.as_deref(), Some("h264"));
        assert_eq!(meta.audio_codec, None);
    }

    #[test]
    fn video_meta_deserializes_legacy_json_without_new_fields() {
        let legacy = r#"{
            "path": "legacy.mp4",
            "width": 1920,
            "height": 1080,
            "duration_ms": 12345,
            "fps": 24.0,
            "bit_depth": 8,
            "codec": "h264",
            "pix_fmt": "yuv420p"
        }"#;

        let meta: VideoMeta = serde_json::from_str(legacy).unwrap();
        assert_eq!(meta.path, PathBuf::from("legacy.mp4"));
        assert_eq!((meta.width, meta.height), (1920, 1080));
        assert_eq!(meta.duration_ms, 12345);
        assert_eq!(meta.fps, 24.0);
        assert_eq!(meta.bit_depth, Some(8));
        assert_eq!(meta.codec.as_deref(), Some("h264"));
        assert_eq!(meta.pix_fmt.as_deref(), Some("yuv420p"));
        assert_eq!(meta.container, None);
        assert_eq!(meta.audio_codec, None);
        assert!(meta.subtitle_streams.is_empty());
    }
}
