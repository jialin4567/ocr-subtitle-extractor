//! 使用本机外部 FFmpeg 动态生成测试视频，验证探针 / 单帧预览 / 抽帧管道 / 去重闭环。
//!
//! 若开发机未安装 ffmpeg，则跳过（不视为失败），但 CI 与本地开发环境应安装。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use ocr_core::dedup::{DedupConfig, DedupStream, FrameVerdict, GrayFrame, KeyframeCollector};
use ocr_core::ffmpeg::{
    collect_frames, extract_preview_jpeg, probe_video, FfmpegTools, FramePipeSpec, FrameReader,
    HwAccel,
};
use ocr_core::types::Roi;

const W: u32 = 320;
const H: u32 = 240;
const FPS: u32 = 10;
const SECONDS: u32 = 4;

fn tools() -> Option<FfmpegTools> {
    FfmpegTools::detect().ok()
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("ocr-it-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("创建临时目录");
    dir
}

/// 黑底 + ROI 区域白色「字幕条」：1~2s 为 A 位置，3~4s 为 B 位置，其余空白。
fn synthetic_frame(index: u32) -> Vec<u8> {
    let mut frame = vec![0u8; (W * H * 3) as usize];
    let bar = match index {
        10..=19 => Some((100u32, 60u32)),
        30..=39 => Some((180u32, 60u32)),
        _ => None,
    };
    if let Some((x0, w)) = bar {
        for y in 180..220 {
            for x in x0..(x0 + w) {
                let off = ((y * W + x) * 3) as usize;
                frame[off..off + 3].copy_from_slice(&[255, 255, 255]);
            }
        }
    }
    frame
}

fn generate_video(tools: &FfmpegTools, dir: &Path) -> PathBuf {
    let output = dir.join("sample.mp4");
    let mut cmd = tools.command(&tools.ffmpeg);
    cmd.args([
        "-y",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        &format!("{W}x{H}"),
        "-r",
        &FPS.to_string(),
        "-i",
        "-",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-crf",
        "16",
        "-movflags",
        "+faststart",
    ])
    .arg(&output);

    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 ffmpeg 生成视频");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        for i in 0..(FPS * SECONDS) {
            stdin.write_all(&synthetic_frame(i)).expect("写入原始帧");
        }
    }
    let out = child.wait_with_output().expect("等待 ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg 生成视频失败：{}",
        String::from_utf8_lossy(&out.stderr)
    );
    output
}

fn subtitle_roi() -> Roi {
    Roi::new(
        80.0 / W as f32,
        180.0 / H as f32,
        160.0 / W as f32,
        40.0 / H as f32,
    )
}

#[test]
fn probe_reports_metadata() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = temp_dir("probe");
    let video = generate_video(&tools, &dir);

    let meta = probe_video(&tools, &video).expect("ffprobe 探针");
    assert_eq!((meta.width, meta.height), (W, H));
    assert!(
        (3_800..=4_200).contains(&meta.duration_ms),
        "duration={}",
        meta.duration_ms
    );
    assert!((meta.fps - FPS as f64).abs() < 0.2, "fps={}", meta.fps);
    assert_eq!(meta.bit_depth, Some(8));
    assert_eq!(meta.pix_fmt.as_deref(), Some("yuv420p"));
    assert_eq!(meta.codec.as_deref(), Some("h264"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn preview_returns_jpeg_bytes() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = temp_dir("preview");
    let video = generate_video(&tools, &dir);

    let jpeg = extract_preview_jpeg(&tools, &video, 1_500, Some(640)).expect("单帧预览");
    assert!(
        jpeg.starts_with(&[0xFF, 0xD8]),
        "不是 JPEG：{:x?}",
        &jpeg[..4.min(jpeg.len())]
    );
    assert!(jpeg.len() > 1_000, "JPEG 过小：{}", jpeg.len());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn frame_pipe_yields_exact_rgb_frames() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = temp_dir("pipe");
    let video = generate_video(&tools, &dir);

    let spec = FramePipeSpec::from_roi(&video, &subtitle_roi(), W, H, 2.0).expect("构造抽帧规格");
    assert_eq!(spec.crop, (80, 180, 160, 40));
    assert_eq!(spec.frame_bytes(), 160 * 40 * 3);
    assert_eq!(spec.hwaccel, HwAccel::None, "Linux 应走 CPU 解码");

    let frames = collect_frames(&tools, &spec).expect("读取抽帧管道");
    assert!((7..=9).contains(&frames.len()), "frames={}", frames.len());
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f.data.len(), spec.frame_bytes());
        assert_eq!((f.width, f.height), (160, 40));
        assert_eq!(f.timestamp_ms, (i as u64) * 500);
    }

    let mut reader = FrameReader::open(&tools, &spec).expect("重开管道");
    assert_eq!(reader.hwaccel(), HwAccel::None);
    assert!(reader.read_frame().unwrap().is_some());
    drop(reader);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dedup_and_keyframe_collection_end_to_end() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = temp_dir("dedup");
    let video = generate_video(&tools, &dir);
    let spec = FramePipeSpec::from_roi(&video, &subtitle_roi(), W, H, 2.0).expect("抽帧规格");
    let frames = collect_frames(&tools, &spec).expect("抽帧");

    let mut stream = DedupStream::new(DedupConfig::default());
    let mut collector = KeyframeCollector::new(dir.join("task"));
    let mut last_ts = 0;

    for frame in &frames {
        let gray = GrayFrame::from_rgb24(&frame.data, frame.width, frame.height).expect("转灰度");
        let verdict = stream.push(gray.clone(), frame.timestamp_ms);
        last_ts = frame.timestamp_ms;
        match verdict.verdict {
            FrameVerdict::NewSegment => {
                collector.start_segment(frame.timestamp_ms, &gray).unwrap();
            }
            FrameVerdict::SegmentEnd => collector.close_segment(verdict.timestamp_ms),
            FrameVerdict::Blank | FrameVerdict::Duplicate => {}
        }
    }
    collector.finish(last_ts + 500).unwrap();

    let entries = collector.entries();
    assert_eq!(entries.len(), 2, "entries={entries:?}");
    assert!(
        (800..=1_300).contains(&entries[0].start_ms),
        "start={}",
        entries[0].start_ms
    );
    assert!(
        (2_800..=3_300).contains(&entries[1].start_ms),
        "start={}",
        entries[1].start_ms
    );
    // 字幕 A 在进入空白段的时刻收口，而不是拉伸到下一句开头
    assert!(
        (1_800..=2_200).contains(&entries[0].end_ms),
        "end={}",
        entries[0].end_ms
    );
    assert!(entries[0].end_ms < entries[1].start_ms);
    assert!(entries[0].end_ms > entries[0].start_ms);
    // 图片可解码（内存或磁盘）
    for e in &entries {
        let bytes = collector.buffer().image_bytes(e.id).expect("读取关键帧");
        assert!(bytes.starts_with(&[0xFF, 0xD8]));
    }

    let _ = std::fs::remove_dir_all(&dir);
}
