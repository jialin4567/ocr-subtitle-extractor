//! 端到端流水线测试：本机 FFmpeg 生成视频 + 本地 mock OpenAI 兼容服务。
//!
//! 未安装 ffmpeg 时跳过（不视为失败）。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use ocr_core::config::{ApiConfig, RunConfig};
use ocr_core::error::OcrError;
use ocr_core::ffmpeg::FfmpegTools;
use ocr_core::pipeline::{self, PipelineHooks};
use ocr_core::store::TaskStore;
use ocr_core::types::{DedupMode, Encoding, ExportMode, OcrMode, Roi};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const W: u32 = 320;
const H: u32 = 240;
const VIDEO_FPS: u32 = 10;
const SECONDS: u32 = 12;
const SAMPLE_FPS: f32 = 5.0;
/// 每 200ms 换一次字幕图案 → 每 200ms 抽到 1 个关键帧。
const PHASES: u32 = SECONDS * 5;
const BATCH: u32 = 18;

// ---------------------------------------------------------------------------
// 环境 / 视频
// ---------------------------------------------------------------------------

fn tools() -> Option<FfmpegTools> {
    FfmpegTools::detect().ok()
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("ocr-e2e-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("创建临时目录");
    dir
}

/// 黑底 + 白色竖条；每个 phase 平移 37px，保证相邻帧 IoU 低于阈值（新字幕段）。
fn phase_frame(phase: u32) -> Vec<u8> {
    let mut frame = vec![0u8; (W * H * 3) as usize];
    let x0 = (phase * 37) % (W - 60);
    for y in 180..220 {
        for x in x0..(x0 + 60) {
            let off = ((y * W + x) * 3) as usize;
            frame[off..off + 3].copy_from_slice(&[255, 255, 255]);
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
        &VIDEO_FPS.to_string(),
        "-i",
        "-",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-crf",
        "20",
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
        let frames_per_phase = VIDEO_FPS / 5;
        for phase in 0..PHASES {
            let raw = phase_frame(phase);
            for _ in 0..frames_per_phase {
                stdin.write_all(&raw).expect("写入原始帧");
            }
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
    Roi::new(0.0, 175.0 / H as f32, 1.0, 60.0 / H as f32)
}

fn api_for(base: &str) -> ApiConfig {
    ApiConfig {
        base_url: base.to_string(),
        api_key: "test-key".into(),
        model: "mock-vl".into(),
        concurrency: 3,
        timeout_secs: 15,
        json_object: true,
        ..Default::default()
    }
}

fn run_cfg(api: ApiConfig, video: Option<PathBuf>, task_dir: PathBuf) -> RunConfig {
    RunConfig {
        input: video.clone(),
        roi: video.as_ref().map(|_| subtitle_roi()),
        primary_alignment: ocr_core::types::SubtitleAlignment::An2,
        secondary_roi: None,
        secondary_alignment: ocr_core::types::SubtitleAlignment::An8,
        primary_wrap: ocr_core::types::SubtitleWrap::default(),
        secondary_wrap: ocr_core::types::SubtitleWrap::default(),
        regions: Vec::new(),
        mode: OcrMode::Bilingual,
        target_language: None,
        fps: SAMPLE_FPS,
        // 本夹具合成的是黑底白色竖条几何图案而非真实字幕文字，文本检测器会全部判空，
        // 无法覆盖像素去重链路；此处显式关闭，专测原像素去重与关键帧语义。
        text_det_dedup: false,
        dedup_mode: DedupMode::Iou,
        dedup_iou_threshold: None,
        dedup_mad_threshold: None,
        stitch_width: 512,
        batch_size: BATCH,
        export: ExportMode::Bilingual,
        encoding: Encoding::Utf8,
        output: Some(task_dir.join("out.srt")),
        resume_dir: None,
        task_dir: Some(task_dir),
        api,
        proxy_url: None,
        ffmpeg_path: None,
        ffprobe_path: None,
        pgs_subtitle_index: None,
        dry_run: false,
    }
}

// ---------------------------------------------------------------------------
// Mock OpenAI 兼容服务
// ---------------------------------------------------------------------------

struct Mock {
    base: String,
    hits: Arc<AtomicUsize>,
    join: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.join.abort();
    }
}

impl Mock {
    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

async fn start_mock() -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let join = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let counter = counter.clone();
            tokio::spawn(async move {
                let Some(body) = read_http_body(&mut stream).await else {
                    return;
                };
                let n = body
                    .split("本批共 ")
                    .nth(1)
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1);
                let seq = counter.fetch_add(1, Ordering::SeqCst) + 1;
                let items: Vec<serde_json::Value> = (1..=n)
                    .map(|i| {
                        serde_json::json!({
                            "id": i,
                            "zh": format!("中{seq}-{i}"),
                            "en": format!("EN{seq}-{i}")
                        })
                    })
                    .collect();
                let content = serde_json::json!({ "items": items }).to_string();
                let payload = serde_json::json!({
                    "choices": [{ "message": { "role": "assistant", "content": content } }],
                    "usage": { "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120 }
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });
    Mock {
        base: format!("http://{addr}"),
        hits,
        join,
    }
}

async fn read_http_body(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let headers_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..headers_end]).to_string();
    let len = head
        .lines()
        .find_map(|l| {
            let l = l.to_ascii_lowercase();
            l.strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
        })
        .unwrap_or(0);
    while buf.len() < headers_end + len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Some(String::from_utf8_lossy(&buf[headers_end..]).to_string())
}

fn read_srt(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("读取 {} 失败：{e}", path.display()))
}

fn count_cues(text: &str) -> usize {
    text.matches(" --> ").count()
}

// ---------------------------------------------------------------------------
// 测试 1：完整 run + 三种导出 + BOM（复用已完成任务目录）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_run_exports_all_modes_and_bom() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = temp_dir("full");
    let video = generate_video(&tools, &dir);
    let mock = start_mock().await;
    let task_dir = dir.join("task");

    let cfg = run_cfg(api_for(&mock.base), Some(video), task_dir.clone());
    let report = pipeline::run(&cfg).await.expect("完整流水线");

    let manifest = TaskStore::open(&task_dir).unwrap().load_manifest().unwrap();
    let n = manifest.frames.len();
    assert!(n >= 40, "关键帧过少：{n}");
    assert_eq!(report.frames_kept, n as u64);
    assert_eq!(report.batches_total, n.div_ceil(BATCH as usize));
    assert_eq!(report.batches_run, report.batches_total);
    assert_eq!(report.batches_skipped, 0);
    assert_eq!(report.failed_rows, 0);
    assert_eq!(report.segments_exported, n, "每句唯一，不应被合并");
    assert_eq!(mock.hit_count(), report.batches_total);
    assert!(report.usage.total_tokens >= 120);
    assert_eq!(report.usage.total_tokens, report.batches_total as u64 * 120);
    assert_eq!(
        report.usage.prompt_tokens,
        report.batches_total as u64 * 100
    );
    assert_eq!(
        report.usage.completion_tokens,
        report.batches_total as u64 * 20
    );

    // 去重决策日志必须完整写出（每帧一行）。
    let decisions = std::fs::read_to_string(task_dir.join("dedup_decisions.jsonl"))
        .expect("存在 dedup_decisions.jsonl");
    assert_eq!(decisions.lines().count() as u64, report.frames_extracted);
    for (i, line) in decisions.lines().enumerate() {
        let v: serde_json::Value = serde_json::from_str(line).expect("合法 JSON 行");
        assert_eq!(v["frame_index"].as_u64().unwrap(), i as u64);
        assert!(v["action"] == "keep" || v["action"] == "drop");
    }
    let records = TaskStore::open(&task_dir)
        .unwrap()
        .load_results()
        .unwrap()
        .0;
    assert!(
        records.iter().all(|r| r.attempts == 1),
        "attempts 应为实际请求数"
    );

    let output = report.output.clone().expect("已生成 SRT");
    let text = read_srt(&output);
    assert_eq!(count_cues(&text), n);
    assert!(text.contains("中1-1\nEN1-1"), "双语应中上英下：{text}");

    // 复用已完成目录，仅切换导出模式 → 不再抽帧、不再请求。
    let hits_before = mock.hit_count();
    for (mode, encoding, name, check) in [
        (ExportMode::Zh, Encoding::Utf8, "zh.srt", "zh"),
        (ExportMode::En, Encoding::Utf8, "en.srt", "en"),
        (ExportMode::Bilingual, Encoding::Utf8Bom, "bom.srt", "bom"),
    ] {
        let mut resumed = cfg.clone();
        resumed.resume_dir = Some(task_dir.clone());
        resumed.task_dir = None;
        resumed.input = None;
        resumed.roi = None;
        resumed.export = mode;
        resumed.encoding = encoding;
        resumed.output = Some(dir.join(name));
        if check == "zh" {
            // 全部批次已完成时，仅重新导出不应强制要求 API 配置。
            resumed.api = ApiConfig::default();
        }
        let r = pipeline::run(&resumed).await.expect("续跑仅导出");
        assert_eq!(r.frames_extracted, 0, "续跑必须跳过抽帧");
        assert_eq!(r.batches_run, 0, "已完成批次不得重跑");
        assert_eq!(r.batches_skipped, r.batches_total);
        assert_eq!(r.segments_exported, n);
        let bytes = std::fs::read(dir.join(name)).unwrap();
        if encoding == Encoding::Utf8Bom {
            assert_eq!(&bytes[..3], &[0xEF, 0xBB, 0xBF]);
        }
        let body = String::from_utf8_lossy(&bytes);
        match check {
            "zh" => {
                assert!(body.contains("中1-1"));
                assert!(!body.contains("EN1-1"));
            }
            "en" => {
                assert!(body.contains("EN1-1"));
                assert!(!body.contains("中1-1"));
            }
            _ => {
                assert!(body.contains("中1-1\nEN1-1"));
                assert!(!body.contains("\n\nEN1-1"), "双语不得留空行");
            }
        }
    }
    assert_eq!(mock.hit_count(), hits_before, "续跑不得再发请求");

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 测试 2：取消 → 续跑（含半截损坏末行）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_after_cancel_and_half_written_line() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = temp_dir("resume");
    let video = generate_video(&tools, &dir);
    let mock = start_mock().await;
    let task_dir = dir.join("task");
    let cfg = run_cfg(api_for(&mock.base), Some(video), task_dir.clone());

    // 首批完成后立即取消，保留已落盘批次。
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let hooks = PipelineHooks::default()
        .with_cancel(cancel)
        .with_progress(move |event| {
            if event.stage == pipeline::PipelineStage::Recognize && event.batches_done >= 1 {
                flag.store(true, Ordering::SeqCst);
            }
        });
    let first = pipeline::run_with(&cfg, hooks).await.expect("取消前流水线");
    assert!(first.cancelled);
    assert!(first.output.is_none(), "取消时不应导出");

    let store = TaskStore::open(&task_dir).unwrap();
    let (records, dropped) = store.load_results().unwrap();
    assert_eq!(dropped, 0);
    let done: std::collections::HashSet<u32> = records.iter().map(|r| r.batch_index).collect();
    assert!(!done.is_empty(), "至少完成一批");
    assert!(
        done.len() < first.batches_total,
        "应仍有未完成批次：{}/{}",
        done.len(),
        first.batches_total
    );
    let hits_before = mock.hit_count();

    // 人为制造崩溃遗留的半截末行。
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(store.results_path())
        .unwrap();
    f.write_all(b"{\"batch_index\":99,\"first_id\":1,\"ite")
        .unwrap();
    f.sync_all().unwrap();
    drop(f);

    // --resume：不提供 input/roi，必须直接读磁盘帧。
    let mut resumed = cfg.clone();
    resumed.resume_dir = Some(task_dir.clone());
    resumed.task_dir = None;
    resumed.input = None;
    resumed.roi = None;
    let report = pipeline::run(&resumed).await.expect("断点续跑");

    assert_eq!(report.frames_extracted, 0, "续跑必须跳过抽帧");
    assert_eq!(report.frames_kept, first.frames_kept);
    assert_eq!(report.batches_skipped, done.len());
    assert_eq!(
        report.batches_run,
        report.batches_total - done.len(),
        "只调度未完成批次"
    );
    assert_eq!(
        mock.hit_count() - hits_before,
        report.batches_run,
        "已完成批次不得重复请求"
    );
    assert_eq!(report.segments_exported, report.frames_kept as usize);
    assert_eq!(report.failed_rows, 0);

    let (records, dropped) = store.load_results().unwrap();
    assert_eq!(dropped, 1, "半截末行应被丢弃且不污染新记录");
    let indices: std::collections::HashSet<u32> = records.iter().map(|r| r.batch_index).collect();
    assert_eq!(records.len(), indices.len(), "批次记录不得重复");
    assert_eq!(indices.len(), report.batches_total);

    let text = read_srt(report.output.as_ref().unwrap());
    assert_eq!(count_cues(&text), report.frames_kept as usize);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 测试 3：取消后直接续跑完成（无损坏行）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_then_resume_finishes_without_duplicates() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = temp_dir("cancel");
    let video = generate_video(&tools, &dir);
    let mock = start_mock().await;
    let task_dir = dir.join("task");
    let cfg = run_cfg(api_for(&mock.base), Some(video), task_dir.clone());

    let cancel = Arc::new(AtomicBool::new(true));
    // 在抽帧阶段之前不取消；进入识别后由回调清空标志不可行，故用“首个识别进度后取消”。
    cancel.store(false, Ordering::SeqCst);
    let flag = cancel.clone();
    let hooks = PipelineHooks::default()
        .with_cancel(cancel)
        .with_progress(move |event| {
            if event.stage == pipeline::PipelineStage::Recognize && event.batches_done >= 1 {
                flag.store(true, Ordering::SeqCst);
            }
        });
    let first = pipeline::run_with(&cfg, hooks).await.expect("首次运行");
    assert!(first.cancelled);
    let store = TaskStore::open(&task_dir).unwrap();
    let before = store.load_results().unwrap().0.len();
    assert!(before > 0 && before < first.batches_total);

    let mut resumed = cfg.clone();
    resumed.resume_dir = Some(task_dir.clone());
    resumed.task_dir = None;
    resumed.input = None;
    resumed.roi = None;
    let report = pipeline::run(&resumed).await.expect("续跑完成");
    assert_eq!(report.batches_skipped, before);
    assert_eq!(report.batches_total, before + report.batches_run);
    assert_eq!(report.segments_exported, report.frames_kept as usize);

    let (records, _) = store.load_results().unwrap();
    let unique: std::collections::HashSet<u32> = records.iter().map(|r| r.batch_index).collect();
    assert_eq!(records.len(), unique.len());
    assert_eq!(unique.len(), report.batches_total);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 测试 4：续跑目录缺少 manifest 必须报存储错误
// ---------------------------------------------------------------------------

#[tokio::test]
async fn resume_without_manifest_is_store_error() {
    let dir = temp_dir("no-manifest");
    let mut cfg = run_cfg(api_for("http://127.0.0.1:1"), None, dir.clone());
    cfg.resume_dir = Some(dir.clone());
    cfg.task_dir = None;
    let err = pipeline::run(&cfg).await.unwrap_err();
    assert!(matches!(err, OcrError::Store(_)), "实际：{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 测试 5：双框在副框抽帧前取消 → 无 secondary/manifest.json 续跑自动恢复并重抽副框
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dual_roi_cancel_before_secondary_then_resume_extracts_secondary() {
    use ocr_core::types::SubtitleAlignment;

    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = temp_dir("dual-resume");
    let video = generate_video(&tools, &dir);
    let mock = start_mock().await;
    let task_dir = dir.join("task");
    let sec_roi = Roi::new(0.0, 170.0 / H as f32, 1.0, 65.0 / H as f32);

    let mut cfg = run_cfg(api_for(&mock.base), Some(video), task_dir.clone());
    cfg.primary_alignment = SubtitleAlignment::An1;
    cfg.secondary_roi = Some(sec_roi);
    cfg.secondary_alignment = SubtitleAlignment::An9;
    cfg.primary_wrap = ocr_core::types::SubtitleWrap::new("(", ")");
    cfg.secondary_wrap = ocr_core::types::SubtitleWrap::new("【", "】");

    // 主框首批完成后即取消：此时主框 manifest 已写盘，副框尚未开始抽帧（无 secondary/manifest.json）。
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let hooks = PipelineHooks::default()
        .with_cancel(cancel)
        .with_progress(move |ev| {
            if ev.stage == pipeline::PipelineStage::Recognize && ev.batches_done >= 1 {
                flag.store(true, Ordering::SeqCst);
            }
        });
    let first = pipeline::run_with(&cfg, hooks).await.expect("首次运行取消");
    assert!(first.cancelled);
    assert!(!task_dir.join("secondary/manifest.json").exists());

    let primary_manifest = TaskStore::open(&task_dir).unwrap().load_manifest().unwrap();
    assert_eq!(primary_manifest.primary_alignment, SubtitleAlignment::An1);
    assert_eq!(primary_manifest.secondary_roi, Some(sec_roi));
    assert_eq!(primary_manifest.secondary_alignment, SubtitleAlignment::An9);
    assert_eq!(
        primary_manifest.primary_wrap,
        ocr_core::types::SubtitleWrap::new("(", ")")
    );
    assert_eq!(
        primary_manifest.secondary_wrap,
        ocr_core::types::SubtitleWrap::new("【", "】")
    );

    // 仅传 resume_dir 续跑，不传 input/roi/secondary_roi/alignment。
    let mut resumed = run_cfg(api_for(&mock.base), None, task_dir.clone());
    resumed.resume_dir = Some(task_dir.clone());
    resumed.task_dir = None;
    let report = pipeline::run(&resumed)
        .await
        .expect("缺失 secondary/manifest.json 时应自动使用主框视频路径重抽副框");

    assert!(!report.cancelled);
    assert!(task_dir.join("secondary/manifest.json").is_file());
    assert_eq!(report.batch_errors, 0);
    assert!(report.segments_exported > primary_manifest.frames.len());
    let srt = read_srt(report.output.as_ref().unwrap());
    assert!(srt.contains("{\\an1}"), "应包含主框对齐标签：{srt}");
    assert!(srt.contains("{\\an9}"), "应包含副框对齐标签：{srt}");
    // 位置标签必须在包装之外，且续跑时包装配置从 manifest 恢复。
    assert!(srt.contains("{\\an1}("), "主框包装顺序错误：{srt}");
    assert!(srt.contains("{\\an9}【"), "副框包装顺序错误：{srt}");
    assert!(!srt.contains("({\\an"), "位置标签被包装吞入：{srt}");

    let _ = std::fs::remove_dir_all(&dir);
}
