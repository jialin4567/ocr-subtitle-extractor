use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{OcrError, Result};
use crate::types::VideoMeta;

/// 外部 FFmpeg 工具位置（文档：不内置，优先 PATH，其次 macOS Homebrew 路径）。
#[derive(Debug, Clone, PartialEq)]
pub struct FfmpegTools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

impl FfmpegTools {
    /// 探测 ffmpeg / ffprobe；缺失时返回 `MissingDependency`（退出码 3）。
    pub fn detect() -> Result<Self> {
        let ffmpeg = find_in_path("ffmpeg").ok_or_else(|| {
            OcrError::MissingDependency(
                "未找到 ffmpeg：请安装并加入 PATH，或在阶段 2 设置页手动指定路径".into(),
            )
        })?;
        let ffprobe = find_in_path("ffprobe").ok_or_else(|| {
            OcrError::MissingDependency(
                "未找到 ffprobe：通常与 ffmpeg 同目录，请一并安装".into(),
            )
        })?;
        Ok(Self { ffmpeg, ffprobe })
    }

    pub fn version(&self) -> Option<String> {
        let out = Command::new(&self.ffmpeg).arg("-version").output().ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(str::trim)
            .map(ToString::to_string)
    }
}

/// 跨平台可执行文件查找；Windows 追加 `.exe`，macOS 兼容 Homebrew 前缀。
fn find_in_path(bin: &str) -> Option<PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(bin);
            if is_executable(&candidate) {
                return Some(candidate);
            }
            #[cfg(windows)]
            {
                let exe = dir.join(format!("{bin}.exe"));
                if is_executable(&exe) {
                    return Some(exe);
                }
            }
        }
    }

    if cfg!(target_os = "macos") {
        for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
            let candidate = Path::new(dir).join(bin);
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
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

/// 阶段一：ffprobe 探针（下一步实现，复用 `-show_streams -show_format -of json`）。
pub fn probe_video(tools: &FfmpegTools, input: &Path) -> Result<VideoMeta> {
    let _ = (tools, input);
    Err(OcrError::NotImplemented("ffmpeg::probe_video（ffprobe JSON 解析）"))
}

/// 阶段一：输入式 seek 抽单帧 JPEG（下一步实现，`-ss` 置于 `-i` 之前）。
pub fn extract_preview_jpeg(
    tools: &FfmpegTools,
    input: &Path,
    at_ms: u64,
    scale_width: u32,
) -> Result<Vec<u8>> {
    let _ = (tools, input, at_ms, scale_width);
    Err(OcrError::NotImplemented(
        "ffmpeg::extract_preview_jpeg（单帧预览）",
    ))
}

/// 阶段二：硬解 + 裁剪 + rgb24 原始像素管道的启动参数（下一步实现）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FramePipeSpec {
    pub input: PathBuf,
    pub fps: u32,
    pub crop: (u32, u32, u32, u32),
    pub hwaccel: HwAccel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwAccel {
    Auto,
    VideoToolbox,
    D3d11va,
    Cuda,
    None,
}

impl HwAccel {
    /// 文档 §3/§7：macOS 优先 videotoolbox，Windows 优先 d3d11va（可选 cuda），失败回退 CPU。
    pub fn preferred() -> Self {
        if cfg!(target_os = "macos") {
            HwAccel::VideoToolbox
        } else if cfg!(windows) {
            HwAccel::D3d11va
        } else {
            HwAccel::None
        }
    }
}

/// 依据 `FramePipeSpec` 生成 ffmpeg 参数（不含可执行文件本身）。
pub fn build_frame_pipe_args(spec: &FramePipeSpec) -> Vec<String> {
    let (x, y, w, h) = spec.crop;
    let mut args: Vec<String> = Vec::new();
    match spec.hwaccel {
        HwAccel::VideoToolbox => args.extend(["-hwaccel".into(), "videotoolbox".into()]),
        HwAccel::D3d11va => args.extend(["-hwaccel".into(), "d3d11va".into()]),
        HwAccel::Cuda => args.extend(["-hwaccel".into(), "cuda".into()]),
        HwAccel::Auto | HwAccel::None => {}
    }
    args.extend([
        "-i".into(),
        spec.input.display().to_string(),
        "-an".into(),
        "-sn".into(),
        "-vf".into(),
        format!("fps={},crop={w}:{h}:{x}:{y},format=rgb24", spec.fps),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgb24".into(),
        "pipe:1".into(),
    ]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_pipe_args_contain_crop_and_rgb24() {
        let spec = FramePipeSpec {
            input: PathBuf::from("movie.mkv"),
            fps: 2,
            crop: (10, 20, 1920, 200),
            hwaccel: HwAccel::None,
        };
        let args = build_frame_pipe_args(&spec).join(" ");
        assert!(args.contains("fps=2,crop=1920:200:10:20,format=rgb24"));
        assert!(args.contains("-an"));
    }
}
