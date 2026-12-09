use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use crate::config::RunConfig;
use crate::dedup::{DedupConfig, DedupStream, FrameVerdict, GrayFrame, KeyframeCollector};
use crate::error::{OcrError, Result};
use crate::ffmpeg::{self, FfmpegTools, FramePipeSpec, FrameReader};
use crate::srt;
use crate::stitch::{SpriteRow, StitchConfig};
use crate::store::TaskStore;
use crate::types::{
    aspect_deviation_percent, BatchRecord, DedupAction, DedupDecision, FrameEntry, Manifest,
    Segment, SubtitleItem, VideoMeta, ASPECT_WARN_PERCENT, OCR_FAILED_MARKER,
};
use crate::vlm::{FailedRow, RecognizedSegment, RetryConfig, Usage, VlmClient};

// ---------------------------------------------------------------------------
// 进度 / 取消 / 报告
// ---------------------------------------------------------------------------

/// 四段式流水线中的阶段（进度回调使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PipelineStage {
    #[default]
    Probe,
    Extract,
    Recognize,
    Export,
    Done,
}

impl PipelineStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            PipelineStage::Probe => "probe",
            PipelineStage::Extract => "extract",
            PipelineStage::Recognize => "recognize",
            PipelineStage::Export => "export",
            PipelineStage::Done => "done",
        }
    }
}

/// 结构化进度事件：阶段 2 的进度条/日志可直接消费。
#[derive(Debug, Clone, Default)]
pub struct ProgressEvent {
    pub stage: PipelineStage,
    pub frames_extracted: u64,
    pub frames_kept: usize,
    pub batches_done: usize,
    pub batches_total: usize,
    /// 本次运行累计 token（续跑跳过的批次不计入）。
    pub tokens: u64,
    pub message: Option<String>,
}

/// 进度回调；内部使用 `Arc`，可跨线程/clone 传给阶段 2。
pub type ProgressCallback = Arc<dyn Fn(&ProgressEvent) + Send + Sync>;

/// 阶段 1 向阶段 2 预留的钩子：进度回调 + 协作式取消。
#[derive(Clone, Default)]
pub struct PipelineHooks {
    pub progress: Option<ProgressCallback>,
    pub cancel: Option<Arc<AtomicBool>>,
}

impl PipelineHooks {
    pub fn with_progress<F>(mut self, f: F) -> Self
    where
        F: Fn(&ProgressEvent) + Send + Sync + 'static,
    {
        self.progress = Some(Arc::new(f));
        self
    }

    pub fn with_cancel(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancel = Some(flag);
        self
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .map(|f| f.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    fn emit(&self, event: ProgressEvent) {
        if let Some(cb) = &self.progress {
            cb(&event);
        }
    }
}

/// 各阶段耗时。
#[derive(Debug, Clone, Copy, Default)]
pub struct StageTimings {
    pub probe: Duration,
    pub extract: Duration,
    pub recognize: Duration,
    pub export: Duration,
}

/// 一次完整流水线的统计摘要。
#[derive(Debug, Clone, Default)]
pub struct PipelineReport {
    pub total: Duration,
    pub stages: StageTimings,
    pub frames_extracted: u64,
    pub frames_kept: u64,
    pub batches_total: usize,
    pub batches_skipped: usize,
    pub batches_run: usize,
    pub requests: u32,
    pub usage: Usage,
    pub failed_rows: usize,
    /// 成功解析（非 `[OCR_FAILED]`）的字幕条数。
    pub items_parsed: usize,
    pub segments_exported: usize,
    pub output: Option<PathBuf>,
    pub task_dir: PathBuf,
    pub cancelled: bool,
    /// 整批失败（429/网络耗尽）的批次数；其对应条目不会导出。
    pub batch_errors: usize,
}

/// 并发识别期间的共享统计。
#[derive(Debug, Default)]
struct RecognitionState {
    done: usize,
    usage: Usage,
    requests: u32,
    batch_errors: usize,
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 无回调运行（CLI 默认）。
pub async fn run(cfg: &RunConfig) -> Result<PipelineReport> {
    run_with(cfg, PipelineHooks::default()).await
}

/// 完整流水线：抽帧 → 去重 → 拼图 → 并发识别 → 断点续跑 → 后处理 → 导出。
pub async fn run_with(cfg: &RunConfig, hooks: PipelineHooks) -> Result<PipelineReport> {
    cfg.validate()?;
    let started = Instant::now();
    let task_dir = resolve_task_dir(cfg);
    let store = TaskStore::open(&task_dir)?;
    let mut report = PipelineReport {
        task_dir: task_dir.clone(),
        ..Default::default()
    };
    let mut stages = StageTimings::default();

    let resuming = cfg.resume_dir.is_some();
    if resuming && !store.has_manifest() {
        return Err(OcrError::Store(format!(
            "续跑目录缺少 manifest.json（抽帧尚未完成）：{}",
            task_dir.display()
        )));
    }

    // ---- 阶段一/二：探针 + 抽帧去重（或续跑直接读磁盘） ----
    let (manifest, mode, batch_size) = if store.has_manifest() && resuming {
        let manifest = load_and_validate_manifest(&store, &task_dir)?;
        tracing::info!(
            frames = manifest.frames.len(),
            task = %task_dir.display(),
            "检测到完整 manifest，跳过探针与抽帧"
        );
        let mode = manifest.mode;
        let batch = manifest.batch_size.max(1) as usize;
        (manifest, mode, batch)
    } else {
        let started_probe = Instant::now();
        let tools = FfmpegTools::detect_with(cfg.ffmpeg_path.clone(), cfg.ffprobe_path.clone())?;
        let input = cfg
            .input
            .as_ref()
            .ok_or_else(|| OcrError::Config("缺少输入视频路径".into()))?;
        let probe_tools = tools.clone();
        let probe_input = input.clone();
        let meta =
            tokio::task::spawn_blocking(move || ffmpeg::probe_video(&probe_tools, &probe_input))
                .await
                .map_err(|e| OcrError::Media(format!("探针任务异常：{e}")))??;
        stages.probe = started_probe.elapsed();
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Probe,
            message: Some(format!(
                "{}x{} @{:.3}fps, {} ms",
                meta.width, meta.height, meta.fps, meta.duration_ms
            )),
            ..Default::default()
        });

        let roi = cfg
            .roi
            .ok_or_else(|| OcrError::Config("缺少字幕区域 --roi".into()))?;
        let started_extract = Instant::now();
        let extract_tools = tools.clone();
        let extract_meta = meta.clone();
        let extract_store = store.clone();
        let extract_dir = task_dir.clone();
        let extract_hooks = hooks.clone();
        let extract_fps = cfg.fps;
        let extract_dedup = DedupConfig {
            mode: cfg.dedup_mode,
            iou_threshold: cfg.dedup_iou_threshold.unwrap_or(0.80),
            mad_threshold: cfg.dedup_mad_threshold.unwrap_or(0.02),
            ..Default::default()
        };
        let extraction = tokio::task::spawn_blocking(move || {
            extract_keyframes(
                &extract_tools,
                &extract_meta,
                &roi,
                extract_fps,
                extract_dedup,
                &extract_dir,
                &extract_store,
                &extract_hooks,
            )
        })
        .await
        .map_err(|e| OcrError::Media(format!("抽帧任务异常：{e}")))??;
        stages.extract = started_extract.elapsed();

        if extraction.cancelled {
            report.cancelled = true;
            report.frames_extracted = extraction.frames_extracted;
            report.stages = stages;
            report.total = started.elapsed();
            return Ok(report);
        }

        if extraction.frames.is_empty() {
            tracing::warn!("未检测到任何字幕关键帧，将输出空 SRT");
        }

        // 新跑：清理同名任务目录里上一次的结果，避免误判已完成批次。
        store.reset_results()?;
        // 红线顺序：先确保关键帧全部落盘，再原子写 manifest（唯一完成标记）。
        let manifest = Manifest::new(
            meta,
            roi,
            cfg.mode,
            cfg.fps,
            cfg.dedup_mode,
            cfg.stitch_width,
            cfg.batch_size,
            extraction.frames,
        );
        store.save_manifest(&manifest)?;
        report.frames_extracted = extraction.frames_extracted;
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Extract,
            frames_extracted: extraction.frames_extracted,
            frames_kept: manifest.frames.len(),
            batches_total: plan_batch_count(&manifest.frames, cfg.batch_size),
            message: Some("关键帧已落盘，manifest 已原子写入".into()),
            ..Default::default()
        });
        (manifest, cfg.mode, cfg.batch_size as usize)
    };

    let frames = manifest.frames.clone();
    report.frames_kept = frames.len() as u64;
    let total_batches = plan_batch_count(&frames, batch_size as u32);
    report.batches_total = total_batches;

    // ---- 阶段三：断点续跑 + 并发识别 + 逐批落盘 ----
    let (loaded, dropped) = store.load_results()?;
    if dropped > 0 {
        tracing::warn!(dropped, "results.jsonl 存在损坏行，已丢弃并重跑对应批次");
    }
    let mut records: BTreeMap<u32, BatchRecord> = BTreeMap::new();
    let mut completed: HashSet<u32> = HashSet::new();
    for record in loaded {
        if record_in_manifest(&record, &frames, batch_size, mode) {
            completed.insert(record.batch_index);
            records.insert(record.batch_index, record);
        } else {
            tracing::warn!(
                batch = record.batch_index,
                "results.jsonl 记录与 manifest 不匹配，忽略"
            );
        }
    }
    report.batches_skipped = completed.len();
    // 续跑进度必须从已完成批次恢复，而不是归零。
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Recognize,
        frames_kept: frames.len(),
        batches_done: completed.len(),
        batches_total: total_batches,
        message: Some(format!(
            "识别阶段启动：已完成 {}/{} 批",
            completed.len(),
            total_batches
        )),
        ..Default::default()
    });

    let started_recognize = Instant::now();
    if !frames.is_empty() {
        let pending: Vec<(u32, &[FrameEntry])> = frames
            .chunks(batch_size)
            .enumerate()
            .filter(|(index, _)| !completed.contains(&(*index as u32)))
            .map(|(index, chunk)| (index as u32, chunk))
            .collect();
        report.batches_run = pending.len();

        if pending.is_empty() {
            // 全部批次已完成：不构造 HTTP 客户端，允许无 API 配置时仅重新导出。
            tracing::info!("全部批次均已完成，直接进入导出");
        }

        // 仅在确有未完成批次时才需要 API 配置。
        let client = if pending.is_empty() {
            None
        } else {
            let stitch_cfg = StitchConfig::for_width(manifest.stitch_width, batch_size);
            Some(Arc::new(VlmClient::new(
                cfg.api.clone(),
                RetryConfig::default(),
                stitch_cfg,
            )?))
        };

        let accumulated = Arc::new(Mutex::new(RecognitionState {
            done: completed.len(),
            usage: Usage::default(),
            requests: 0,
            batch_errors: 0,
        }));

        let semaphore = Arc::new(tokio::sync::Semaphore::new(
            cfg.api.concurrency.max(1) as usize
        ));
        let append_lock = Arc::new(Mutex::new(()));
        let progress = hooks.progress.clone();
        let cancel = hooks.cancel.clone();
        let mut join = tokio::task::JoinSet::new();

        for (batch_index, chunk) in pending {
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| OcrError::Store("并发信号量已关闭".into()))?;
            if hooks.cancelled() {
                drop(permit);
                break;
            }
            let client = client
                .clone()
                .ok_or_else(|| OcrError::Config("缺少 API 客户端".into()))?;
            let accumulated = accumulated.clone();
            let append_lock = append_lock.clone();
            let store = store.clone();
            let task_dir = task_dir.clone();
            let progress = progress.clone();
            let cancel = cancel.clone();
            let chunk: Vec<FrameEntry> = chunk.to_vec();
            let total = total_batches;
            join.spawn(async move {
                let _permit = permit;
                if cancel
                    .as_ref()
                    .map(|f| f.load(Ordering::Relaxed))
                    .unwrap_or(false)
                {
                    return Ok::<_, OcrError>((batch_index, None));
                }
                let rows: Vec<SpriteRow> = chunk
                    .iter()
                    .map(|entry| SpriteRow::from_entry(entry, &task_dir))
                    .collect();
                let first_id = chunk.first().map(|f| f.id).unwrap_or(1);
                let last_id = chunk.last().map(|f| f.id).unwrap_or(first_id);
                let outcome = client.recognize_batch(&rows, mode).await?;
                let record = batch_record_from_outcome(
                    batch_index,
                    first_id,
                    last_id,
                    mode,
                    &chunk,
                    &outcome.segments,
                    &outcome.failures,
                    outcome.requests,
                );
                {
                    let _guard = append_lock.lock().await;
                    let store = store.clone();
                    let rec = record.clone();
                    tokio::task::spawn_blocking(move || store.append_result(&rec))
                        .await
                        .map_err(|e| OcrError::Store(format!("写结果任务异常：{e}")))??;
                }
                let snapshot = {
                    let mut state = accumulated.lock().await;
                    state.done += 1;
                    state.usage.prompt_tokens += outcome.usage.prompt_tokens;
                    state.usage.completion_tokens += outcome.usage.completion_tokens;
                    state.usage.total_tokens += outcome.usage.total_tokens;
                    state.requests += outcome.requests;
                    (state.done, state.usage.total_tokens, state.requests)
                };
                if let Some(cb) = &progress {
                    cb(&ProgressEvent {
                        stage: PipelineStage::Recognize,
                        batches_done: snapshot.0,
                        batches_total: total,
                        tokens: snapshot.1,
                        message: Some(format!("批次 #{batch_index} 已落盘")),
                        ..Default::default()
                    });
                }
                Ok((batch_index, Some(record)))
            });
        }

        while let Some(joined) = join.join_next().await {
            match joined {
                Ok(Ok((batch_index, record))) => {
                    if let Some(record) = record {
                        records.insert(batch_index, record);
                    }
                }
                Ok(Err(e)) => {
                    // 单批整批失败（429/网络耗尽）不阻塞其余批次。
                    tracing::error!(error = %e, "批次失败，已跳过并继续后续批次");
                    accumulated.lock().await.batch_errors += 1;
                }
                Err(e) => {
                    return Err(OcrError::Store(format!("识别任务异常终止：{e}")));
                }
            }
        }

        let state = accumulated.lock().await;
        report.requests = state.requests;
        report.usage = state.usage;
        report.batch_errors = state.batch_errors;
        report.batches_skipped = completed.len();
        // 实际新完成的批次数（取消/整批失败时小于调度数）。
        report.batches_run = records.len().saturating_sub(completed.len());
        if hooks.cancelled() {
            report.cancelled = true;
        }
    }
    stages.recognize = started_recognize.elapsed();

    // 取消：保留已落盘批次，直接返回，等待 `--resume`。
    if report.cancelled || hooks.cancelled() {
        report.cancelled = true;
        report.stages = stages;
        report.total = started.elapsed();
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Recognize,
            batches_done: records.len(),
            batches_total: total_batches,
            message: Some("收到取消信号，已保留完成批次".into()),
            ..Default::default()
        });
        return Ok(report);
    }

    // ---- 阶段四：合并 → <300ms 归并 → SRT 导出 ----
    let started_export = Instant::now();
    let raw_segments = build_segments(&frames, &records, &mut report);
    // 先按导出模式投影/过滤空条目，再做 <300ms 合并，条数按实际导出计算。
    let mut segments = srt::project_for_export(&raw_segments, cfg.export);
    srt::merge_adjacent(&mut segments);
    let body = srt::render_srt(&segments, cfg.export);
    report.segments_exported = body.matches(" --> ").count();

    let output = cfg
        .output_path()
        .unwrap_or_else(|| manifest.video.path.with_extension("srt"));
    {
        let out = output.clone();
        let segs = segments.clone();
        let export = cfg.export;
        let encoding = cfg.encoding;
        tokio::task::spawn_blocking(move || srt::write_srt(&out, &segs, export, encoding))
            .await
            .map_err(|e| OcrError::Store(format!("导出任务异常：{e}")))??;
    }
    stages.export = started_export.elapsed();
    report.output = Some(output.clone());

    report.stages = stages;
    report.total = started.elapsed();
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Done,
        frames_extracted: report.frames_extracted,
        frames_kept: frames.len(),
        batches_done: records.len(),
        batches_total: total_batches,
        tokens: report.usage.total_tokens,
        message: Some(format!("已导出 {}", output.display())),
    });
    Ok(report)
}

// ---------------------------------------------------------------------------
// 抽帧去重
// ---------------------------------------------------------------------------

struct Extraction {
    frames: Vec<FrameEntry>,
    frames_extracted: u64,
    cancelled: bool,
}

/// 同步抽帧（在 `run_with` 的当前线程执行；调用方负责放进异步运行时）。
#[allow(clippy::too_many_arguments)]
fn extract_keyframes(
    tools: &FfmpegTools,
    meta: &VideoMeta,
    roi: &crate::types::Roi,
    fps: f32,
    dedup_cfg: DedupConfig,
    task_dir: &Path,
    store: &TaskStore,
    hooks: &PipelineHooks,
) -> Result<Extraction> {
    let spec = FramePipeSpec::from_roi(&meta.path, roi, meta.width, meta.height, fps)?;
    let mut reader = FrameReader::open(tools, &spec)?;
    let mut stream = DedupStream::new(dedup_cfg);
    let mut collector = KeyframeCollector::new(task_dir);
    let mut extracted = 0u64;
    let mut last_ts = 0u64;
    let mut cancelled = false;
    use std::io::Write as _;
    let mut decisions = std::io::BufWriter::new(std::fs::File::create(store.decisions_path())?);
    let threshold = dedup_cfg.similarity_threshold();

    loop {
        if hooks.cancelled() {
            cancelled = true;
            break;
        }
        let Some(frame) = reader.read_frame()? else {
            break;
        };
        let gray = GrayFrame::from_rgb24(&frame.data, frame.width, frame.height)?;
        let verdict = stream.push(gray, frame.timestamp_ms);
        let keep = matches!(verdict.verdict, FrameVerdict::NewSegment);
        if keep {
            // 仅去重使用灰度；关键帧保留原始 RGB 色彩供预览与 VLM 使用。
            collector.start_segment_rgb(
                frame.timestamp_ms,
                &frame.data,
                frame.width,
                frame.height,
            )?;
        } else if matches!(verdict.verdict, FrameVerdict::SegmentEnd) {
            collector.close_segment(verdict.timestamp_ms);
        }
        let decision = DedupDecision {
            frame_index: frame.index as u32,
            score: verdict.score,
            threshold,
            action: if keep {
                DedupAction::Keep
            } else {
                DedupAction::Drop
            },
        };
        serde_json::to_writer(&mut decisions, &decision)
            .map_err(|e| OcrError::Store(format!("写入去重决策失败：{e}")))?;
        decisions.write_all(b"\n")?;
        extracted += 1;
        last_ts = frame.timestamp_ms;
        if extracted % 50 == 0 {
            hooks.emit(ProgressEvent {
                stage: PipelineStage::Extract,
                frames_extracted: extracted,
                frames_kept: collector.buffer().len(),
                message: None,
                ..Default::default()
            });
        }
    }

    if cancelled {
        let _ = decisions.flush();
        return Ok(Extraction {
            frames: Vec::new(),
            frames_extracted: extracted,
            cancelled: true,
        });
    }

    // 非取消路径必须显式回收 FFmpeg 并校验退出码。
    reader.finish()?;
    decisions.flush()?;
    // 正常收尾：最后一段延伸到最后一帧之后一个采样周期。
    let tail_ms = (1000.0 / fps.max(0.001) as f64).round() as u64;
    collector.finish(last_ts + tail_ms)?;
    let buffer = collector.into_buffer();
    // 关键帧必须全部落盘后才能写 manifest。
    let mut buffer = buffer;
    buffer.flush()?;
    Ok(Extraction {
        frames: buffer.entries(),
        frames_extracted: extracted,
        cancelled: false,
    })
}

// ---------------------------------------------------------------------------
// 续跑校验 / 记录重建
// ---------------------------------------------------------------------------

/// 续跑前校验 manifest：版本、id 连续、关键帧文件均存在。
pub fn load_and_validate_manifest(store: &TaskStore, task_dir: &Path) -> Result<Manifest> {
    let manifest = store.load_manifest()?;
    if manifest.schema_version != Manifest::SCHEMA_VERSION {
        return Err(OcrError::Store(format!(
            "manifest schema 版本不兼容：{}（期望 {}）",
            manifest.schema_version,
            Manifest::SCHEMA_VERSION
        )));
    }
    for (index, frame) in manifest.frames.iter().enumerate() {
        if frame.id as usize != index + 1 {
            return Err(OcrError::Store(format!(
                "manifest 帧 id 不连续：第 {} 项为 {}",
                index + 1,
                frame.id
            )));
        }
        if frame.end_ms < frame.start_ms {
            return Err(OcrError::Store(format!(
                "manifest 帧 #{} 时间区间非法：{}..{}",
                frame.id, frame.start_ms, frame.end_ms
            )));
        }
        let image = task_dir.join(&frame.image);
        if !image.is_file() {
            return Err(OcrError::Store(format!(
                "关键帧缺失 {}；请删除任务目录后重新抽帧",
                image.display()
            )));
        }
    }
    Ok(manifest)
}

pub fn record_in_manifest(
    record: &BatchRecord,
    frames: &[FrameEntry],
    batch_size: usize,
    mode: crate::types::OcrMode,
) -> bool {
    if record.mode != mode || record.items.is_empty() || batch_size == 0 {
        return false;
    }
    let Some(chunk) = frames.chunks(batch_size).nth(record.batch_index as usize) else {
        return false;
    };
    if record.first_id != chunk.first().map(|f| f.id).unwrap_or(0)
        || record.last_id != chunk.last().map(|f| f.id).unwrap_or(0)
    {
        return false;
    }
    // 分片 id 集合必须与记录完全一致（数量与集合双重校验）。
    if record.items.len() != chunk.len() {
        return false;
    }
    let expected: HashSet<u32> = chunk.iter().map(|f| f.id).collect();
    let actual: HashSet<u32> = record.items.iter().map(|i| i.id).collect();
    expected == actual
}

/// 统计 `results.jsonl` 中与 manifest 完全匹配的有效批次数（去重）。
///
/// 桌面端续跑进度必须复用同一套校验，避免模式不符/空 items/错位记录虚高效率。
pub fn count_valid_batches(manifest: &Manifest, records: &[BatchRecord]) -> usize {
    let batch_size = manifest.batch_size.max(1) as usize;
    let mut done: HashSet<u32> = HashSet::new();
    for record in records {
        if record_in_manifest(record, &manifest.frames, batch_size, manifest.mode) {
            done.insert(record.batch_index);
        }
    }
    done.len()
}

/// 由模型输出构造可续跑的一行记录；`items.id` 使用全局帧 id。
#[allow(clippy::too_many_arguments)]
fn batch_record_from_outcome(
    batch_index: u32,
    first_id: u32,
    last_id: u32,
    mode: crate::types::OcrMode,
    chunk: &[FrameEntry],
    segments: &[RecognizedSegment],
    failures: &[FailedRow],
    requests: u32,
) -> BatchRecord {
    let mut by_id: BTreeMap<u32, (String, String)> = BTreeMap::new();
    for seg in segments {
        by_id.insert(seg.global_id, (seg.zh.clone(), seg.en.clone()));
    }
    for failure in failures {
        by_id.insert(
            failure.global_id,
            (OCR_FAILED_MARKER.to_string(), String::new()),
        );
    }
    let items = chunk
        .iter()
        .map(|entry| {
            let (zh, en) = by_id.remove(&entry.id).unwrap_or_default();
            SubtitleItem {
                id: entry.id,
                zh,
                en,
            }
        })
        .collect();
    BatchRecord {
        batch_index,
        first_id,
        last_id,
        mode,
        attempts: requests.max(1),
        items,
    }
}

/// 按 manifest 顺序合并记录 → `Segment`，并统计失败条数。
fn build_segments(
    frames: &[FrameEntry],
    records: &BTreeMap<u32, BatchRecord>,
    report: &mut PipelineReport,
) -> Vec<Segment> {
    let mut texts: BTreeMap<u32, (String, String)> = BTreeMap::new();
    for record in records.values() {
        for item in &record.items {
            texts.insert(item.id, (item.zh.clone(), item.en.clone()));
        }
    }
    let mut segments = Vec::with_capacity(frames.len());
    for frame in frames {
        let Some((zh, en)) = texts.remove(&frame.id) else {
            continue;
        };
        if zh.trim() == OCR_FAILED_MARKER {
            report.failed_rows += 1;
            segments.push(Segment {
                start_ms: frame.start_ms,
                end_ms: frame.end_ms,
                zh: OCR_FAILED_MARKER.to_string(),
                en: String::new(),
            });
            continue;
        }
        if zh.trim().is_empty() && en.trim().is_empty() {
            continue;
        }
        report.items_parsed += 1;
        segments.push(Segment {
            start_ms: frame.start_ms,
            end_ms: frame.end_ms,
            zh,
            en,
        });
    }
    segments
}

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

/// 任务目录：`--resume`/`--task-dir` 优先，否则 `./tasks/<视频名>-<时间戳>`。
pub fn resolve_task_dir(cfg: &RunConfig) -> PathBuf {
    if let Some(dir) = &cfg.resume_dir {
        return dir.clone();
    }
    if let Some(dir) = &cfg.task_dir {
        return dir.clone();
    }
    let stem = cfg
        .input
        .as_ref()
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "task".into());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    PathBuf::from("tasks").join(format!("{stem}-{stamp}"))
}

pub fn plan_batch_count(frames: &[FrameEntry], batch_size: u32) -> usize {
    if batch_size == 0 {
        return 0;
    }
    frames.len().div_ceil(batch_size as usize)
}

/// 阶段 1 的「预估批次」：仅依据已知参数给出提示，不读取视频。
pub fn estimate_batches(duration_ms: u64, fps: f32, batch_size: u32) -> u64 {
    let frames = (duration_ms as f64 / 1000.0 * fps as f64).ceil() as u64;
    frames.div_ceil(batch_size.max(1) as u64)
}

/// 批量任务宽高比告警（文档 §1：偏差 > 5% 告警，不强制像素一致）。
#[derive(Debug, Clone, PartialEq)]
pub struct AspectWarning {
    pub path: PathBuf,
    pub deviation_percent: f64,
}

/// 对比一组视频与基准视频的宽高比，返回超过 5% 的告警项。
pub fn check_aspect_ratios(reference: &VideoMeta, batch: &[VideoMeta]) -> Vec<AspectWarning> {
    batch
        .iter()
        .filter_map(|meta| {
            let deviation = aspect_deviation_percent(reference, meta);
            (deviation > ASPECT_WARN_PERCENT).then(|| AspectWarning {
                path: meta.path.clone(),
                deviation_percent: deviation,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DedupMode, Encoding, ExportMode, OcrMode, Roi};

    fn frame(id: u32) -> FrameEntry {
        FrameEntry {
            id,
            start_ms: id as u64 * 1000,
            end_ms: id as u64 * 1000 + 900,
            image: format!("frames/{id:06}.jpg").into(),
        }
    }

    fn record(batch: u32, first: u32, last: u32, zh: &str) -> BatchRecord {
        BatchRecord {
            batch_index: batch,
            first_id: first,
            last_id: last,
            mode: OcrMode::Bilingual,
            attempts: 1,
            items: (first..=last)
                .map(|id| SubtitleItem {
                    id,
                    zh: format!("{zh}{id}"),
                    en: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn batch_count_matches_chunks() {
        let frames: Vec<FrameEntry> = (1..=40).map(frame).collect();
        assert_eq!(plan_batch_count(&frames, 18), 3);
        assert_eq!(plan_batch_count(&[], 18), 0);
        assert_eq!(estimate_batches(60_000, 2.0, 18), 7);
    }

    #[test]
    fn records_merge_in_manifest_order() {
        let frames: Vec<FrameEntry> = (1..=4).map(frame).collect();
        let mut records = BTreeMap::new();
        records.insert(1, record(1, 3, 4, "b"));
        records.insert(0, record(0, 1, 2, "a"));
        let mut report = PipelineReport::default();
        let segments = build_segments(&frames, &records, &mut report);
        assert_eq!(segments.len(), 4);
        assert_eq!(segments[0].zh, "a1");
        assert_eq!(segments[3].zh, "b4");
        assert_eq!(report.items_parsed, 4);
    }

    #[test]
    fn failed_marker_counted_and_kept() {
        let frames: Vec<FrameEntry> = (1..=2).map(frame).collect();
        let mut records = BTreeMap::new();
        records.insert(
            0,
            BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 2,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "正常".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: OCR_FAILED_MARKER.into(),
                        en: String::new(),
                    },
                ],
            },
        );
        let mut report = PipelineReport::default();
        let segments = build_segments(&frames, &records, &mut report);
        assert_eq!(segments.len(), 2);
        assert_eq!(report.failed_rows, 1);
        assert_eq!(report.items_parsed, 1);
        assert_eq!(segments[1].zh, OCR_FAILED_MARKER);
    }

    #[test]
    fn record_validation_rejects_misaligned_batches() {
        let frames: Vec<FrameEntry> = (1..=40).map(frame).collect();
        let good = record(0, 1, 18, "a");
        assert!(record_in_manifest(&good, &frames, 18, OcrMode::Bilingual));

        // 越界批次
        let mut out_of_range = record(3, 37, 40, "d");
        out_of_range.batch_index = 9;
        assert!(!record_in_manifest(
            &out_of_range,
            &frames,
            18,
            OcrMode::Bilingual
        ));

        // first/last 与分片不符
        let mut wrong_edges = good.clone();
        wrong_edges.first_id = 2;
        assert!(!record_in_manifest(
            &wrong_edges,
            &frames,
            18,
            OcrMode::Bilingual
        ));

        // items id 集合不完整
        let mut missing = good.clone();
        missing.items.pop();
        assert!(!record_in_manifest(
            &missing,
            &frames,
            18,
            OcrMode::Bilingual
        ));

        // 错位 id（数量相同但集合不同）
        let mut shifted = good.clone();
        for (i, item) in shifted.items.iter_mut().enumerate() {
            item.id = 2 + i as u32;
        }
        assert!(!record_in_manifest(
            &shifted,
            &frames,
            18,
            OcrMode::Bilingual
        ));

        // 模式不符
        assert!(!record_in_manifest(&good, &frames, 18, OcrMode::Zh));

        // 合法最后一批
        let tail = record(2, 37, 40, "c");
        assert!(record_in_manifest(&tail, &frames, 18, OcrMode::Bilingual));
    }

    #[test]
    fn aspect_warning_threshold_is_five_percent() {
        let base = VideoMeta {
            path: "a.mkv".into(),
            width: 1920,
            height: 800,
            duration_ms: 0,
            fps: 24.0,
            bit_depth: None,
            codec: None,
            pix_fmt: None,
        };
        let same = VideoMeta {
            path: "b.mkv".into(),
            ..base.clone()
        };
        let off = VideoMeta {
            path: "c.mkv".into(),
            height: 900,
            ..base.clone()
        };
        let warnings = check_aspect_ratios(&base, &[same, off]);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].path, PathBuf::from("c.mkv"));
        assert!(warnings[0].deviation_percent > 5.0);
    }

    #[test]
    fn resolve_task_dir_prefers_resume_then_explicit() {
        let mut cfg = RunConfig {
            input: Some("/tmp/movie.mkv".into()),
            task_dir: Some("/tmp/task-x".into()),
            ..Default::default()
        };
        assert_eq!(resolve_task_dir(&cfg), PathBuf::from("/tmp/task-x"));
        cfg.resume_dir = Some("/tmp/task-resume".into());
        assert_eq!(resolve_task_dir(&cfg), PathBuf::from("/tmp/task-resume"));
    }

    #[test]
    fn stitch_and_export_config_are_carried() {
        let cfg = RunConfig {
            roi: Some(Roi::new(0.1, 0.85, 0.8, 0.1)),
            export: ExportMode::Zh,
            encoding: Encoding::Utf8Bom,
            ..Default::default()
        };
        assert_eq!(cfg.export, ExportMode::Zh);
        assert_eq!(cfg.encoding, Encoding::Utf8Bom);
        assert_eq!(cfg.dedup_mode, DedupMode::Iou);
    }
}
