//! 使用本机外部 FFmpeg 动态生成测试视频，验证探针 / 单帧预览 / 抽帧管道 / 去重闭环，
//! 以及音频探测、PCM 读取与 VAD 视频流检测等真实 ffmpeg 集成行为。
//!
//! 若开发机未安装 ffmpeg，则跳过（不视为失败），但 CI 与本地开发环境应安装。

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use ocr_core::dedup::{DedupConfig, DedupStream, FrameVerdict, GrayFrame, KeyframeCollector};
use ocr_core::ffmpeg::{
    collect_frames, extract_preview_jpeg, probe_video, AudioPcmReader, FfmpegTools, FramePipeSpec,
    FrameReader, HwAccel,
};
use ocr_core::types::Roi;
use ocr_core::vad::{detect_speech_in_video, VadConfig};

const W: u32 = 320;
const H: u32 = 240;
const FPS: u32 = 10;
const SECONDS: u32 = 4;

fn tools() -> Option<FfmpegTools> {
    FfmpegTools::detect().ok()
}

/// 排他创建（`create_dir` 已存在即失败）+ `Drop` 自动清理的临时目录。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir();
        for attempt in 0..64u32 {
            let path = base.join(format!(
                "ocr-it-{tag}-{}-{nanos}-{attempt}",
                std::process::id()
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self { path },
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("创建临时目录失败（{}）：{e}", path.display()),
            }
        }
        panic!("无法为 {tag} 创建唯一临时目录");
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: impl AsRef<Path>) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn str_args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(|s| OsString::from(*s)).collect()
}

fn path_arg(path: &Path) -> OsString {
    path.as_os_str().to_os_string()
}

fn run_ffmpeg_ok(tools: &FfmpegTools, args: &[OsString]) {
    let output = tools
        .command(&tools.ffmpeg)
        .args(args)
        .output()
        .expect("启动 ffmpeg 生成测试素材");
    assert!(
        output.status.success(),
        "ffmpeg 生成测试素材失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 运行 `ffprobe` 取首个非空 CSV 数值（用于校验 `format.start_time` / `stream.start_time`）。
fn ffprobe_first_number(tools: &FfmpegTools, input: &Path, extra_args: &[&str]) -> f64 {
    let mut cmd = tools.command(&tools.ffprobe);
    cmd.args(["-v", "error", "-of", "csv=p=0"])
        .args(extra_args)
        .arg("-i")
        .arg(input);
    let output = cmd.output().expect("启动 ffprobe 探测测试素材");
    assert!(
        output.status.success(),
        "ffprobe 探测失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .map(str::trim)
        .map(|line| line.trim_end_matches(','))
        .find(|line| !line.is_empty())
        .expect("ffprobe 未返回起始时间")
        .parse()
        .expect("ffprobe 起始时间不是数字")
}

/// 启动真实 `AudioPcmReader` 并读完整段 PCM。
fn read_all_audio_samples(
    tools: &FfmpegTools,
    input: &Path,
    sample_rate: u32,
    start_time_secs: f64,
) -> Vec<f32> {
    let mut reader = AudioPcmReader::spawn(tools, input, sample_rate, start_time_secs)
        .expect("启动音频 PCM 读取");
    let mut samples: Vec<f32> = Vec::new();
    let mut buf = [0.0f32; 512];
    loop {
        let n = reader.read_chunk_f32(&mut buf).expect("读取 PCM 分块");
        if n == 0 {
            break;
        }
        samples.extend_from_slice(&buf[..n]);
    }
    reader.finish().expect("音频管道应正常结束");
    samples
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
    let dir = TempDir::new("probe");
    let video = generate_video(&tools, dir.path());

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
}

#[test]
fn preview_returns_jpeg_bytes() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = TempDir::new("preview");
    let video = generate_video(&tools, dir.path());

    let jpeg = extract_preview_jpeg(&tools, &video, 1_500, Some(640)).expect("单帧预览");
    assert!(
        jpeg.starts_with(&[0xFF, 0xD8]),
        "不是 JPEG：{:x?}",
        &jpeg[..4.min(jpeg.len())]
    );
    assert!(jpeg.len() > 1_000, "JPEG 过小：{}", jpeg.len());
}

#[test]
fn frame_pipe_yields_exact_rgb_frames() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = TempDir::new("pipe");
    let video = generate_video(&tools, dir.path());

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
}

#[test]
fn frame_pipe_calibrates_timestamps_from_real_showinfo_pts_on_vfr_video() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = TempDir::new("vfr-pts");
    let video = dir.join("vfr_concat.mkv");

    // 两段 5fps 素材拼接并在第二段前插入 0.5s 空档（首段止于 0.8s，次段从 1.3s 起），
    // 形成真实 VFR 时间戳；帧间隔明显不均匀，用于验证抽帧管道按 showinfo 真实 PTS 输出。
    let mut args = str_args(&[
        "-y",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=160x120:r=5:d=1",
        "-f",
        "lavfi",
        "-i",
        "color=c=white:s=160x120:r=5:d=1",
        "-filter_complex",
        "[0:v]setpts=PTS-STARTPTS[a];[1:v]setpts=PTS-STARTPTS+1.3/TB[b];[a][b]concat=n=2:v=1:a=0[v]",
        "-map",
        "[v]",
        "-fps_mode",
        "vfr",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-bf",
        "0",
        "-pix_fmt",
        "yuv420p",
    ]);
    args.push(path_arg(&video));
    run_ffmpeg_ok(&tools, &args);

    let spec = FramePipeSpec {
        input: video,
        fps: 5.0,
        crop: (0, 0, 160, 120),
        hwaccel: HwAccel::None,
    };
    let started = Instant::now();
    let mut reader = FrameReader::open(&tools, &spec).expect("打开 VFR 抽帧管道");
    let mut frames = Vec::new();
    while let Some(frame) = reader.read_frame().expect("读取 VFR 帧") {
        assert_eq!(frame.data.len(), spec.frame_bytes());
        frames.push(frame);
    }
    reader.finish().expect("VFR 抽帧管道应正常结束");
    let elapsed = started.elapsed();

    assert!(!frames.is_empty(), "应读取到 VFR 抽帧结果");
    assert!(
        elapsed < Duration::from_secs(15),
        "抽帧与回收不应死锁或长时间阻塞：{elapsed:?}"
    );
    let timestamps: Vec<u64> = frames.iter().map(|f| f.timestamp_ms).collect();
    assert!(timestamps[0] <= 100, "时间戳起点应接近 0：{timestamps:?}");
    for pair in timestamps.windows(2) {
        assert!(
            pair[1] > pair[0],
            "5fps 抽帧时间戳应严格递增：{timestamps:?}"
        );
    }
    for (i, frame) in frames.iter().enumerate() {
        let expected = (i as f64 * 1000.0 / 5.0).round() as u64;
        assert!(
            frame.timestamp_ms.abs_diff(expected) <= 25,
            "第 {i} 帧应贴近真实 PTS（约 {expected}ms），实际 {}ms：{timestamps:?}",
            frame.timestamp_ms
        );
    }
    // 拼接素材真实末帧位于 3.0s，按 5fps 重采样应覆盖到该区间。
    let last_ts = *timestamps.last().unwrap();
    assert!(
        (2_800..=3_200).contains(&last_ts),
        "末帧时间戳应与真实末段 PTS 一致：{last_ts}ms（{timestamps:?}）"
    );
    assert!(
        (14..=17).contains(&frames.len()),
        "帧数应与真实 PTS 覆盖范围一致：{}",
        frames.len()
    );

    // 提前 drop 路径同样回收子进程与 stderr 线程，不留下泄漏进程。
    let mut early = FrameReader::open(&tools, &spec).expect("重开 VFR 抽帧管道");
    assert!(early.read_frame().expect("读取首帧").is_some());
    drop(early);

    // 构造真实 showinfo PTS 与 index*1000/fps 回退公式显著偏离的 MKV：
    // 音频从 0s 起、视频轨 -itsoffset 1.0 从 1.0s 起，ffmpeg 保留相对偏移，
    // fps=5 的 showinfo 首帧 pts_time≈1.0s，而回退公式首帧为 0ms。
    let offset_video = dir.join("offset_pts.mkv");
    let mut offset_args = str_args(&[
        "-y",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=16000:duration=2",
        "-itsoffset",
        "1.0",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=160x120:r=10:d=1",
        "-map",
        "1:v:0",
        "-map",
        "0:a:0",
        "-c:v",
        "mpeg4",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
    ]);
    offset_args.push(path_arg(&offset_video));
    run_ffmpeg_ok(&tools, &offset_args);

    let offset_spec = FramePipeSpec {
        input: offset_video,
        fps: 5.0,
        crop: (0, 0, 160, 120),
        hwaccel: HwAccel::None,
    };
    let offset_frames = collect_frames(&tools, &offset_spec).expect("读取偏移 PTS 抽帧结果");
    assert!(!offset_frames.is_empty(), "应读取到偏移 PTS 抽帧结果");
    let offset_timestamps: Vec<u64> = offset_frames.iter().map(|f| f.timestamp_ms).collect();
    let first_ts = offset_timestamps[0];
    assert!(
        (900..=1_100).contains(&first_ts),
        "真实 showinfo 首帧 PTS 应位于约 1.0s：{offset_timestamps:?}"
    );
    assert!(
        first_ts.abs_diff(offset_spec.timestamp_ms(0)) >= 500,
        "真实 PTS 必须显著偏离回退公式首帧 0ms：{offset_timestamps:?}"
    );
    for pair in offset_timestamps.windows(2) {
        assert!(
            pair[1] >= pair[0],
            "偏移素材抽帧时间戳应单调非递减：{offset_timestamps:?}"
        );
    }
    assert_eq!(
        offset_frames.len(),
        5,
        "偏移素材 1s@5fps 应恰好输出 5 帧：{offset_timestamps:?}"
    );
    let expected_timestamps = [1_000u64, 1_200, 1_400, 1_600, 1_800];
    for (i, (frame, expected)) in offset_frames.iter().zip(expected_timestamps).enumerate() {
        assert!(
            frame.timestamp_ms.abs_diff(expected) <= 25,
            "第 {i} 帧应贴近 showinfo 真实 PTS（约 {expected}ms），实际 {}ms：{offset_timestamps:?}",
            frame.timestamp_ms
        );
    }
}

#[test]
fn dedup_and_keyframe_collection_end_to_end() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = TempDir::new("dedup");
    let video = generate_video(&tools, dir.path());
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
}

#[test]
fn probe_has_audio_and_audio_pcm_reader_match_real_ffmpeg_output() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = TempDir::new("audio-probe");
    let video_only = dir.join("video_only.mp4");
    let video_audio = dir.join("video_audio.mp4");

    let mut args = str_args(&[
        "-y",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:d=0.25:r=10",
        "-an",
        "-c:v",
        "mpeg4",
        "-pix_fmt",
        "yuv420p",
    ]);
    args.push(path_arg(&video_only));
    run_ffmpeg_ok(&tools, &args);

    let mut args = str_args(&[
        "-y",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:d=0.25:r=10",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=16000:cl=mono",
        "-t",
        "0.25",
        "-c:v",
        "mpeg4",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-shortest",
    ]);
    args.push(path_arg(&video_audio));
    run_ffmpeg_ok(&tools, &args);

    assert!(
        !tools.probe_has_audio(&video_only).unwrap(),
        "无音轨视频应探测为 false"
    );
    assert!(
        tools.probe_has_audio(&video_audio).unwrap(),
        "静音音轨视频应探测为 true"
    );

    let mut reader = AudioPcmReader::spawn(&tools, &video_audio, 16_000, 0.0).unwrap();
    let mut buf = [0.0f32; 512];
    let mut total = 0usize;
    loop {
        let n = reader.read_chunk_f32(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        assert!(buf[..n].iter().all(|s| s.is_finite()));
        total += n;
    }
    reader.finish().unwrap();
    assert!(total > 0, "应读取到静音音轨的 PCM 样本");
    assert!(
        (1_000..20_000).contains(&total),
        "0.25s@16kHz 应读取约 4000 样本，实际 {total}"
    );
}

#[test]
fn detect_speech_in_video_returns_empty_for_no_audio_and_silence() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = TempDir::new("vad-video");
    let video_only = dir.join("no_audio.mp4");
    let video_silent = dir.join("silent_audio.mp4");

    let mut args = str_args(&[
        "-y",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:d=0.3:r=10",
        "-an",
        "-c:v",
        "mpeg4",
        "-pix_fmt",
        "yuv420p",
    ]);
    args.push(path_arg(&video_only));
    run_ffmpeg_ok(&tools, &args);

    let mut args = str_args(&[
        "-y",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:d=0.3:r=10",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=16000:cl=mono",
        "-t",
        "0.3",
        "-c:v",
        "mpeg4",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-shortest",
    ]);
    args.push(path_arg(&video_silent));
    run_ffmpeg_ok(&tools, &args);

    let cfg = VadConfig {
        enabled: true,
        ..VadConfig::default()
    };
    let none = detect_speech_in_video(&tools, &video_only, 300, &cfg).expect("无音轨视频不应报错");
    assert!(none.is_empty(), "无音轨视频不应产生人声段：{none:?}");
    let silence =
        detect_speech_in_video(&tools, &video_silent, 300, &cfg).expect("静音音轨视频不应报错");
    assert!(silence.is_empty(), "纯静音视频不应产生人声段：{silence:?}");

    let zero =
        detect_speech_in_video(&tools, &video_silent, 0, &cfg).expect("时长为 0 应直接返回空");
    assert!(zero.is_empty());

    let bad_cfg = VadConfig {
        threshold: 0.01,
        ..VadConfig::default()
    };
    assert!(detect_speech_in_video(&tools, &video_silent, 300, &bad_cfg).is_err());
}

#[test]
fn late_start_audio_is_aligned_to_video_time_zero() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = TempDir::new("late-audio");
    let video = dir.join("late_audio.mkv");

    let mut args = str_args(&[
        "-y",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:d=2.5:r=10",
        "-itsoffset",
        "1.0",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=16000:duration=1.0",
        "-map",
        "0:v:0",
        "-map",
        "1:a:0",
        "-c:v",
        "mpeg4",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "64k",
    ]);
    args.push(path_arg(&video));
    run_ffmpeg_ok(&tools, &args);

    let video_start = tools
        .probe_video_start_time_secs(&video)
        .expect("探测视频起始时间");
    assert!(
        video_start.abs() < 1e-3,
        "视频应从 0s 开始：start={video_start}"
    );
    let mut reader =
        AudioPcmReader::spawn(&tools, &video, 16_000, video_start).expect("启动音频 PCM 读取");
    let mut samples: Vec<f32> = Vec::new();
    let mut buf = [0.0f32; 512];
    loop {
        let n = reader.read_chunk_f32(&mut buf).expect("读取 PCM 分块");
        if n == 0 {
            break;
        }
        samples.extend_from_slice(&buf[..n]);
    }
    reader.finish().expect("音频管道应正常结束");

    let sr = 16_000usize;
    assert!(
        samples.len() >= sr * 2,
        "总样本数过少：{}（期望约 2s）",
        samples.len()
    );

    // 前 ~0.9 秒应为静音零值：aresample=async=1:first_pts=0 将晚起始音轨补齐到视频时间原点 0。
    let early_end = sr * 9 / 10;
    let early_peak = samples[..early_end]
        .iter()
        .map(|v| v.abs())
        .fold(0.0f32, f32::max);
    assert!(
        early_peak < 0.01,
        "1.0s 前的零填充区应接近静音：peak={early_peak}"
    );

    // 非零波形应精准对齐在 1.0 秒之后。
    let onset = samples
        .iter()
        .position(|v| v.abs() > 0.05)
        .expect("1.0s 后应出现非零波形");
    assert!(
        (sr * 95 / 100..=sr * 105 / 100).contains(&onset),
        "非零波形应精准对齐在 1.0s 后：onset={}ms",
        onset * 1000 / sr
    );
    let tone_region = &samples[sr * 110 / 100..sr * 180 / 100];
    let tone_peak = tone_region.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
    assert!(
        tone_peak > 0.05,
        "1.1~1.8s 应包含非零波形：peak={tone_peak}"
    );
}

#[test]
fn early_audio_is_trimmed_to_late_video_start_time() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = TempDir::new("early-audio");
    let video = dir.join("early_audio.mkv");

    // 音频从 0.0s 起：0..1s 静音、1..2s 强正弦波；视频用 -itsoffset 1.0 从 1.0s 起。
    // 对齐到视频首帧时间原点 1.0s 后，输出样本 0 应直接对应 1.0s 处的正弦波起点，
    // 0..1s 的静音段必须被裁掉（而非保留为输出前置静音）。
    let mut args = str_args(&[
        "-y",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc='if(gte(t,1),0.8*sin(2*PI*1000*t),0)':s=16000:d=2",
        "-itsoffset",
        "1.0",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:d=2:r=10",
        "-map",
        "1:v:0",
        "-map",
        "0:a:0",
        "-c:v",
        "mpeg4",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
    ]);
    args.push(path_arg(&video));
    run_ffmpeg_ok(&tools, &args);

    let video_start = tools
        .probe_video_start_time_secs(&video)
        .expect("探测视频起始时间");
    assert!(
        (video_start - 1.0).abs() < 1e-2,
        "视频首帧应位于 1.0s：start={video_start}"
    );

    let mut reader =
        AudioPcmReader::spawn(&tools, &video, 16_000, video_start).expect("启动音频 PCM 读取");
    let mut samples: Vec<f32> = Vec::new();
    let mut buf = [0.0f32; 512];
    loop {
        let n = reader.read_chunk_f32(&mut buf).expect("读取 PCM 分块");
        if n == 0 {
            break;
        }
        samples.extend_from_slice(&buf[..n]);
    }
    reader.finish().expect("音频管道应正常结束");

    let sr = 16_000usize;
    let tone_end = sr * 90 / 100;
    assert!(
        samples.len() >= tone_end,
        "1..2s 有效音频不应被整体裁空，且应覆盖到断言切片终点 0.9s：{}",
        samples.len()
    );
    // 0..1s 静音被裁掉后总长应约 1s（远小于未裁剪时的 2s+）。
    assert!(
        samples.len() < sr * 12 / 10,
        "总样本数应约 1s（0..1s 前置段已裁掉）：{}",
        samples.len()
    );

    // 样本 0 应已对齐到 1.0s 正弦波起点；允许 AAC 一帧（1024 样本 = 64ms）左右容差。
    let onset = samples
        .iter()
        .position(|v| v.abs() > 0.05)
        .expect("1.0s 后应出现强正弦波");
    assert!(
        onset <= sr * 100 / 1000,
        "强正弦波应紧邻样本 0（允许 AAC 帧容差 ≤100ms）：onset={}ms",
        onset * 1000 / sr
    );
    let tone_region = &samples[sr * 20 / 100..tone_end];
    let tone_peak = tone_region.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
    assert!(
        tone_peak > 0.05,
        "0.2~0.9s 应保留强正弦波：peak={tone_peak}"
    );
}

#[test]
fn early_audio_at_48khz_is_trimmed_to_late_video_start_time() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = TempDir::new("early-audio-48k");
    let video = dir.join("early_audio_48k.mkv");

    // 48kHz 音频从 0.0s 起：0..1s 静音、1..2s 强正弦波；视频用 -itsoffset 1.0 从 1.0s 起。
    // 修复前 first_pts 按输入 48kHz 解释，仅裁掉 333ms 并残留 667ms 静音。
    let mut args = str_args(&[
        "-y",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc='if(gte(t,1),0.8*sin(2*PI*1000*t),0)':s=48000:d=2",
        "-itsoffset",
        "1.0",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:d=2:r=10",
        "-map",
        "1:v:0",
        "-map",
        "0:a:0",
        "-c:v",
        "mpeg4",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
    ]);
    args.push(path_arg(&video));
    run_ffmpeg_ok(&tools, &args);

    let video_start = tools
        .probe_video_start_time_secs(&video)
        .expect("探测视频起始时间");
    assert!(
        (video_start - 1.0).abs() < 1e-2,
        "视频首帧应位于 1.0s：start={video_start}"
    );

    let sr = 16_000usize;
    let samples = read_all_audio_samples(&tools, &video, 16_000, video_start);
    assert!(
        (sr * 8 / 10..=sr * 12 / 10).contains(&samples.len()),
        "0..1s 静音应完整裁掉，总长应约 1s：{}",
        samples.len()
    );
    let onset = samples
        .iter()
        .position(|v| v.abs() > 0.05)
        .expect("样本 0 附近应出现强正弦波");
    assert!(
        onset <= sr * 100 / 1000,
        "48kHz 输入不得残留 667ms 前置静音，强正弦应紧邻样本 0：onset={}ms",
        onset * 1000 / sr
    );
    let tone_region = &samples[sr * 10 / 100..sr * 80 / 100];
    let tone_peak = tone_region.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
    assert!(
        tone_peak > 0.05,
        "0.1~0.8s 应保留强正弦波：peak={tone_peak}"
    );
}

#[test]
fn non_zero_container_start_preserves_audio_after_video_alignment() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = TempDir::new("offset-container");
    let video = dir.join("offset_container.mkv");

    // 音轨从 5.0s 起（5..6s 静音、6..7s 强正弦波），视频流从 6.0s 起。
    // 非零容器起点下应裁掉 1s 静音并保留约 1s 强正弦波，而不是输出 0 样本。
    let mut args = str_args(&[
        "-y",
        "-loglevel",
        "error",
        "-itsoffset",
        "5.0",
        "-f",
        "lavfi",
        "-i",
        "aevalsrc='if(gte(t,1),0.8*sin(2*PI*1000*t),0)':s=16000:d=2",
        "-itsoffset",
        "6.0",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=64x64:d=2:r=10",
        "-map",
        "1:v:0",
        "-map",
        "0:a:0",
        "-c:v",
        "mpeg4",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
    ]);
    args.push(path_arg(&video));
    run_ffmpeg_ok(&tools, &args);

    let format_start =
        ffprobe_first_number(&tools, &video, &["-show_entries", "format=start_time"]);
    assert!(
        format_start >= 4.5,
        "测试素材应具有非零容器起点：format.start_time={format_start}"
    );
    let video_stream_start = ffprobe_first_number(
        &tools,
        &video,
        &[
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=start_time",
        ],
    );
    assert!(
        video_stream_start >= 5.5,
        "测试素材视频流应从 6.0s 附近开始：v:0 start_time={video_stream_start}"
    );

    let video_start = tools
        .probe_video_start_time_secs(&video)
        .expect("探测视频起始时间");
    assert!(
        video_start >= 5.5,
        "probe 应返回视频绝对起始时间：start={video_start}"
    );

    let sr = 16_000usize;
    let samples = read_all_audio_samples(&tools, &video, 16_000, video_start);
    assert!(
        (sr * 8 / 10..=sr * 12 / 10).contains(&samples.len()),
        "非零容器起点下应保留约 1s 音频而非 0 样本：{}",
        samples.len()
    );
    let onset = samples
        .iter()
        .position(|v| v.abs() > 0.05)
        .expect("样本 0 附近应出现强正弦波");
    assert!(
        onset <= sr * 100 / 1000,
        "强正弦波应紧邻样本 0（1s 前置静音已裁掉）：onset={}ms",
        onset * 1000 / sr
    );
    let tone_region = &samples[sr * 10 / 100..sr * 80 / 100];
    let tone_peak = tone_region.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
    assert!(
        tone_peak > 0.05,
        "0.1~0.8s 应保留强正弦波：peak={tone_peak}"
    );
}
