//! CLI 可执行文件端到端实测：`ocr run` / `ocr run --resume` / `ocr smoke --send`。
//!
//! 未安装 ffmpeg 时跳过。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use ocr_core::ffmpeg::FfmpegTools;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const W: u32 = 320;
const H: u32 = 240;
const VIDEO_FPS: u32 = 10;
const SECONDS: u32 = 8;
/// 每 200ms 一个不同图案 → 40 个关键帧 → 3 批（18/18/4）。
const PHASES: u32 = SECONDS * 5;

fn tools() -> Option<FfmpegTools> {
    FfmpegTools::detect().ok()
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("ocr-cli-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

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
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for phase in 0..PHASES {
            let raw = phase_frame(phase);
            for _ in 0..2 {
                stdin.write_all(&raw).unwrap();
            }
        }
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    output
}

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
                    .and_then(|r| r.split_whitespace().next())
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
                    "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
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

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ocr"))
        .args(args)
        .output()
        .expect("启动 ocr 可执行文件")
}

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_run_resume_and_smoke_send() {
    let Some(tools) = tools() else {
        eprintln!("跳过：本机未安装 ffmpeg");
        return;
    };
    let dir = temp_dir("e2e");
    let video = generate_video(&tools, &dir);
    let mock = start_mock().await;
    let task = dir.join("task");
    let srt = dir.join("out.srt");
    let roi = format!("0,{:.6},1,{:.6}", 175.0 / H as f32, 60.0 / H as f32);

    let first = tokio::task::spawn_blocking({
        let ffmpeg = tools.ffmpeg.display().to_string();
        let ffprobe = tools.ffprobe.display().to_string();
        let video = video.display().to_string();
        let task = task.display().to_string();
        let srt = srt.display().to_string();
        let base = mock.base.clone();
        move || {
            run_cli(&[
                "--ffmpeg",
                &ffmpeg,
                "--ffprobe",
                &ffprobe,
                "run",
                &video,
                "--roi",
                &roi,
                "--fps",
                "5",
                "--no-text-det-dedup",
                "--batch-size",
                "18",
                "--stitch-width",
                "512",
                "--concurrency",
                "3",
                "--api-base",
                &base,
                "--api-key",
                "k",
                "--model",
                "m",
                "--task-dir",
                &task,
                "-o",
                &srt,
            ])
        }
    })
    .await
    .unwrap();
    assert!(first.status.success(), "stderr={}", stderr(&first));
    let first_err = stderr(&first);
    for expected in [
        "dedup 统计：总帧 ",
        "拼图：宽 ",
        "ocr 批次 1/",
        "ocr 完成：有字幕 ",
        "merge 完成：相邻相同字幕合并后 ",
    ] {
        assert!(
            first_err.contains(expected),
            "CLI stderr 缺少结构化日志 `{expected}`：\n{first_err}"
        );
    }
    assert!(srt.is_file());
    let text = std::fs::read_to_string(&srt).unwrap();
    let cues = text.matches(" --> ").count();
    assert!(cues >= 18, "cues={cues}");
    assert_eq!(
        mock.hits.load(Ordering::SeqCst),
        cues.div_ceil(18),
        "首次运行应按批请求"
    );

    // 全量已完成 → resume 只导出，不再请求。
    let hits_before = mock.hits.load(Ordering::SeqCst);
    let resume = tokio::task::spawn_blocking({
        let ffmpeg = tools.ffmpeg.display().to_string();
        let ffprobe = tools.ffprobe.display().to_string();
        let task = task.display().to_string();
        let out = dir.join("resume.srt").display().to_string();
        let base = mock.base.clone();
        move || {
            run_cli(&[
                "--ffmpeg",
                &ffmpeg,
                "--ffprobe",
                &ffprobe,
                "run",
                "--resume",
                &task,
                "--api-base",
                &base,
                "--api-key",
                "k",
                "--model",
                "m",
                "-o",
                &out,
            ])
        }
    })
    .await
    .unwrap();
    assert!(resume.status.success(), "stderr={}", stderr(&resume));
    assert_eq!(
        mock.hits.load(Ordering::SeqCst),
        hits_before,
        "resume 不得重复请求"
    );
    assert!(stderr(&resume).contains("新跑 0"), "{}", stderr(&resume));

    // smoke --send：直接发一张真实关键帧 JPEG。
    let frame = std::fs::read_dir(task.join("frames"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().map(|e| e == "jpg").unwrap_or(false))
        .expect("存在关键帧 JPEG");
    let smoke = tokio::task::spawn_blocking({
        let base = mock.base.clone();
        let frame = frame.display().to_string();
        move || {
            run_cli(&[
                "smoke",
                "--send",
                "--image",
                &frame,
                "--rows",
                "1",
                "--api-base",
                &base,
                "--api-key",
                "k",
                "--model",
                "m",
            ])
        }
    })
    .await
    .unwrap();
    assert!(smoke.status.success(), "stderr={}", stderr(&smoke));
    let out = stdout(&smoke);
    assert!(out.contains("校验   : 通过"), "{out}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_exit_codes_are_stable() {
    // 缺输入 → 2（配置错误）
    let out = run_cli(&["run"]);
    assert_eq!(out.status.code(), Some(2), "stderr={}", stderr(&out));

    // 续跑空目录（无 manifest）→ 7（存储/断点续跑）
    let dir = temp_dir("empty");
    let out = run_cli(&[
        "run",
        "--resume",
        &dir.display().to_string(),
        "--api-base",
        "http://127.0.0.1:9/v1",
        "--api-key",
        "k",
        "--model",
        "m",
    ]);
    assert_eq!(out.status.code(), Some(7), "stderr={}", stderr(&out));
    let _ = std::fs::remove_dir_all(&dir);
}
