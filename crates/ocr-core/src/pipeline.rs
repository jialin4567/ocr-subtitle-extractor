use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::config::RunConfig;
use crate::dedup::{
    DedupConfig, DedupStats, DedupStream, FrameVerdict, GrayFrame, KeyframeCollector,
};
use crate::error::{OcrError, Result};
use crate::ffmpeg::{self, FfmpegTools, FramePipeSpec, FrameReader};
use crate::srt;
use crate::srt::AlignedSegment;
use crate::stitch::{SpriteRow, StitchConfig};
use crate::store::TaskStore;
use crate::types::{
    aspect_deviation_percent, BatchRecord, DedupAction, DedupDecision, FrameEntry, Manifest,
    Segment, SubtitleAlignment, SubtitleItem, VideoMeta, ASPECT_WARN_PERCENT, OCR_FAILED_MARKER,
};
use crate::vlm::{FailedRow, RecognizedSegment, RetryConfig, Usage, VlmClient};

// ---------------------------------------------------------------------------
// 进度 / 取消 / 报告
// ---------------------------------------------------------------------------

/// 四段式流水线中的阶段（进度回调使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub stage: PipelineStage,
    pub frames_extracted: u64,
    pub frames_kept: usize,
    pub batches_done: usize,
    pub batches_total: usize,
    /// 本次运行累计 token（续跑跳过的批次不计入）。
    pub tokens: u64,
    /// 本次运行累计输入 token，供上层按输入/输出分离单价精确计费。
    #[serde(default)]
    pub prompt_tokens: u64,
    /// 本次运行累计输出 token。
    #[serde(default)]
    pub completion_tokens: u64,
    pub message: Option<String>,
    /// 单批事件：批号（0-based）与耗时/token/请求数，供实时日志使用。
    pub batch_index: Option<u32>,
    pub batch_requests: Option<u32>,
    /// 单批事件：因解析 / ID 集合等结构性错误触发的二分拆批次数。
    #[serde(default)]
    pub batch_splits: Option<u32>,
    /// 单批事件：网络错误 / 429 / 5xx 重试次数。
    #[serde(default)]
    pub batch_retries: Option<u32>,
    pub batch_tokens: Option<u64>,
    pub batch_elapsed_ms: Option<u64>,
    pub batch_failed: bool,
    /// 累计整批失败数与失败批次索引。
    pub failed_batches: usize,
    pub failed_batch_indices: Vec<usize>,
    /// 实际生效的解码器（`cuda` / `d3d11va` / `qsv` / `cpu` 等）。
    pub decoder: Option<String>,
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

    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .map(|f| f.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    fn cancelled(&self) -> bool {
        self.is_cancelled()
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
    /// 全片累计二分拆批次数（解析 / ID 集合等结构性错误）。
    pub splits: u32,
    /// 全片累计网络错误 / 429 / 5xx 重试次数。
    pub retries: u32,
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
    /// 整批失败批次的 0-based 索引（供前端进度条标橙）。
    pub failed_batch_indices: Vec<usize>,
    /// 出现过模型返回格式错误（解析失败后拆图/标记失败）的批次数。
    pub parse_failed_batches: usize,
    /// 本次抽帧去重统计（续跑或 PGS 直出时为 `None`）。
    pub dedup: Option<DedupStats>,
}

impl PipelineReport {
    /// 累计输入 token（等价 `self.usage.prompt_tokens`）。
    pub fn prompt_tokens(&self) -> u64 {
        self.usage.prompt_tokens
    }

    /// 累计输出 token（等价 `self.usage.completion_tokens`）。
    pub fn completion_tokens(&self) -> u64 {
        self.usage.completion_tokens
    }
}

/// 并发识别期间的共享统计。
#[derive(Debug, Default)]
struct RecognitionState {
    done: usize,
    usage: Usage,
    requests: u32,
    splits: u32,
    retries: u32,
    batch_errors: usize,
    failed_batch_indices: Vec<usize>,
    /// 本批次曾出现解析失败（拆图或单帧失败）的批次数。
    parse_failed_batches: usize,
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 无回调运行（CLI 默认）。
pub async fn run(cfg: &RunConfig) -> Result<PipelineReport> {
    run_with(cfg, PipelineHooks::default()).await
}

/// 完整流水线：抽帧 → 去重 → 拼图 → 并发识别 → 断点续跑 → 后处理 → 导出。
///
/// 当配置了 `secondary_roi`（且非 PGS 模式）时，主/副框区分别在 `task_dir` 与
/// `task_dir/secondary` 各跑一套完整流程，最后按时间轴合并导出。
pub async fn run_with(cfg: &RunConfig, hooks: PipelineHooks) -> Result<PipelineReport> {
    cfg.validate()?;
    let task_dir = resolve_task_dir(cfg);
    let resuming = cfg.resume_dir.is_some();
    let primary_manifest = if resuming {
        let store = TaskStore::open(&task_dir)?;
        if store.has_manifest() {
            Some(store.load_manifest()?)
        } else {
            None
        }
    } else {
        None
    };
    let pgs_mode = cfg.pgs_subtitle_index.is_some()
        || primary_manifest
            .as_ref()
            .is_some_and(|m| m.pgs_subtitle_index.is_some());
    let regions = resolve_effective_regions(cfg, primary_manifest.as_ref(), &task_dir, resuming);

    // 单框区（含 PGS 直出）保持原有流程与导出行为完全不变。
    if pgs_mode || regions.len() <= 1 {
        let mut single_cfg = cfg.clone();
        let alignment = regions
            .first()
            .map(|r| r.alignment)
            .unwrap_or(cfg.primary_alignment);
        if let Some(region) = regions.first() {
            single_cfg.roi = Some(region.roi);
            single_cfg.primary_alignment = region.alignment;
            single_cfg.primary_wrap = region.wrap.clone();
            single_cfg.mode = region.effective_mode(cfg.mode);
            single_cfg.regions = if pgs_mode {
                Vec::new()
            } else {
                regions.clone()
            };
        }
        let (report, _) = run_single(&single_cfg, hooks, alignment, true).await?;
        return Ok(report);
    }

    // ---- 多框区（2~6 个）：逐区域独立识别，最后按时间轴合并导出同一份 SRT ----
    let started = Instant::now();
    let mut report: Option<PipelineReport> = None;
    let mut entries: Vec<AlignedSegment> = Vec::new();
    let mut base = ProgressBase::default();

    for (index, region) in regions.iter().enumerate() {
        let region_dir = region_task_dir(&task_dir, index);
        let mut region_cfg = cfg.clone();
        region_cfg.roi = Some(region.roi);
        region_cfg.primary_alignment = region.alignment;
        region_cfg.secondary_roi = None;
        region_cfg.secondary_alignment = region.alignment;
        region_cfg.primary_wrap = region.wrap.clone();
        region_cfg.secondary_wrap = region.wrap.clone();
        region_cfg.mode = region.effective_mode(cfg.mode);
        region_cfg.output = None;
        region_cfg.regions = if index == 0 {
            regions.clone()
        } else {
            Vec::new()
        };

        if index == 0 {
            // 主框 manifest 继续持久化旧双框字段，保证旧版本/旧断点续跑可读。
            if let Some(second) = regions.get(1) {
                region_cfg.secondary_roi = Some(second.roi);
                region_cfg.secondary_alignment = second.alignment;
                region_cfg.secondary_wrap = second.wrap.clone();
            }
            region_cfg.task_dir = Some(task_dir.clone());
            region_cfg.resume_dir = cfg.resume_dir.clone();
        } else {
            let has_region_manifest = region_dir.join(crate::MANIFEST_FILE).is_file();
            if resuming && has_region_manifest {
                region_cfg.resume_dir = Some(region_dir.clone());
                region_cfg.task_dir = None;
            } else {
                region_cfg.resume_dir = None;
                region_cfg.task_dir = Some(region_dir.clone());
                if resuming {
                    if let Some(pm) = &primary_manifest {
                        region_cfg.input =
                            cfg.input.clone().or_else(|| Some(pm.video.path.clone()));
                        region_cfg.target_language = pm.target_language.clone();
                        region_cfg.fps = pm.fps;
                        region_cfg.dedup_mode = pm.dedup_mode;
                        region_cfg.stitch_width = pm.stitch_width;
                        region_cfg.batch_size = pm.batch_size;
                    }
                }
            }
        }

        let region_hooks = offset_progress_hooks(&hooks, &base);
        let (mut region_report, region_entries) =
            run_single(&region_cfg, region_hooks, region.alignment, false).await?;
        entries.extend(region_entries);

        let region_batches_done = region_report.batches_skipped + region_report.batches_run;
        let region_batches_total = region_report.batches_total;
        let region_frames_extracted = region_report.frames_extracted;
        let region_frames_kept = region_report.frames_kept;
        let region_usage = region_report.usage;
        let region_failed_batches = region_report.batch_errors;
        let region_failed_indices = region_report.failed_batch_indices.clone();
        let cancelled = region_report.cancelled;
        let offset_batches = base.batches_total;

        match &mut report {
            None => {
                region_report.task_dir = task_dir.clone();
                report = Some(region_report);
            }
            Some(total) => {
                let mut incoming = region_report;
                for index in &mut incoming.failed_batch_indices {
                    *index += offset_batches;
                }
                total.frames_extracted += incoming.frames_extracted;
                total.frames_kept += incoming.frames_kept;
                total.batches_total += incoming.batches_total;
                total.batches_skipped += incoming.batches_skipped;
                total.batches_run += incoming.batches_run;
                total.requests += incoming.requests;
                total.splits += incoming.splits;
                total.retries += incoming.retries;
                total.usage.prompt_tokens += incoming.usage.prompt_tokens;
                total.usage.completion_tokens += incoming.usage.completion_tokens;
                total.usage.total_tokens += incoming.usage.total_tokens;
                total.failed_rows += incoming.failed_rows;
                total.items_parsed += incoming.items_parsed;
                total.batch_errors += incoming.batch_errors;
                total.parse_failed_batches += incoming.parse_failed_batches;
                if total.dedup.is_none() {
                    total.dedup = incoming.dedup;
                }
                total
                    .failed_batch_indices
                    .extend(incoming.failed_batch_indices);
                total.failed_batch_indices.sort_unstable();
                total.stages.probe += incoming.stages.probe;
                total.stages.extract += incoming.stages.extract;
                total.stages.recognize += incoming.stages.recognize;
                total.stages.export += incoming.stages.export;
                total.cancelled = incoming.cancelled;
            }
        }

        base.frames_extracted += region_frames_extracted;
        base.frames_kept += region_frames_kept as usize;
        base.batches_done += region_batches_done;
        base.batches_total += region_batches_total;
        base.tokens += region_usage.total_tokens;
        base.prompt_tokens += region_usage.prompt_tokens;
        base.completion_tokens += region_usage.completion_tokens;
        base.failed_batches += region_failed_batches;
        base.failed_batch_indices.extend(
            region_failed_indices
                .iter()
                .map(|index| index + offset_batches),
        );
        base.failed_batch_indices.sort_unstable();
        if cancelled {
            break;
        }
    }

    let mut report = report.unwrap_or_default();
    report.task_dir = task_dir.clone();
    if report.cancelled {
        report.total = started.elapsed();
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Recognize,
            frames_extracted: report.frames_extracted,
            frames_kept: report.frames_kept as usize,
            batches_done: report.batches_skipped + report.batches_run,
            batches_total: report.batches_total,
            tokens: report.usage.total_tokens,
            prompt_tokens: report.usage.prompt_tokens,
            completion_tokens: report.usage.completion_tokens,
            message: Some("收到取消信号，已保留各框区完成批次".into()),
            failed_batches: report.batch_errors,
            failed_batch_indices: report.failed_batch_indices.clone(),
            ..Default::default()
        });
        return Ok(report);
    }

    // ---- 合并所有框区条目：按 (start_ms, end_ms) 排序后导出同一份 SRT ----
    let started_export = Instant::now();
    srt::sort_aligned(&mut entries);
    let output = resolve_output_path(cfg, &task_dir);
    let exported_count = srt::count_exported_segments(&entries, cfg.export);
    {
        let out = output.clone();
        let entries = entries.clone();
        let export = cfg.export;
        let encoding = cfg.encoding;
        tokio::task::spawn_blocking(move || {
            srt::write_srt_aligned(&out, &entries, export, encoding)
        })
        .await
        .map_err(|e| OcrError::Store(format!("导出任务异常：{e}")))??;
    }
    report.stages.export += started_export.elapsed();
    report.segments_exported = exported_count;
    report.output = Some(output.clone());
    report.task_dir = task_dir.clone();
    report.total = started.elapsed();
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Export,
        frames_extracted: report.frames_extracted,
        frames_kept: report.frames_kept as usize,
        batches_done: report.batches_skipped + report.batches_run,
        batches_total: report.batches_total,
        tokens: report.usage.total_tokens,
        prompt_tokens: report.usage.prompt_tokens,
        completion_tokens: report.usage.completion_tokens,
        failed_batches: report.batch_errors,
        failed_batch_indices: report.failed_batch_indices.clone(),
        message: Some(merge_summary_line(entries.len())),
        ..Default::default()
    });
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Done,
        frames_extracted: report.frames_extracted,
        frames_kept: report.frames_kept as usize,
        batches_done: report.batches_skipped + report.batches_run,
        batches_total: report.batches_total,
        tokens: report.usage.total_tokens,
        prompt_tokens: report.usage.prompt_tokens,
        completion_tokens: report.usage.completion_tokens,
        failed_batches: report.batch_errors,
        failed_batch_indices: report.failed_batch_indices.clone(),
        message: Some(format!("已导出（多框区）{}", output.display())),
        ..Default::default()
    });
    Ok(report)
}

/// 多框区进度累加基数（后一个框区在主框已完成基数上继续累加）。
#[derive(Debug, Clone, Default)]
struct ProgressBase {
    frames_extracted: u64,
    frames_kept: usize,
    batches_done: usize,
    batches_total: usize,
    tokens: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    failed_batches: usize,
    failed_batch_indices: Vec<usize>,
}

/// 把区域内部进度事件映射到全局累计进度，避免进度条与 Token 归零。
fn offset_progress_hooks(hooks: &PipelineHooks, base: &ProgressBase) -> PipelineHooks {
    let progress = hooks.progress.as_ref().map(|cb| {
        let cb = cb.clone();
        let base = base.clone();
        Arc::new(move |ev: &ProgressEvent| {
            let mut merged = ev.clone();
            merged.frames_extracted += base.frames_extracted;
            merged.frames_kept += base.frames_kept;
            merged.batches_done += base.batches_done;
            merged.batches_total += base.batches_total;
            merged.tokens += base.tokens;
            merged.prompt_tokens += base.prompt_tokens;
            merged.completion_tokens += base.completion_tokens;
            merged.failed_batches += base.failed_batches;
            if !base.failed_batch_indices.is_empty() || !ev.failed_batch_indices.is_empty() {
                let mut indices = base.failed_batch_indices.clone();
                indices.extend(
                    ev.failed_batch_indices
                        .iter()
                        .map(|i| i + base.batches_total),
                );
                indices.sort_unstable();
                merged.failed_batch_indices = indices;
            }
            if let Some(idx) = ev.batch_index {
                merged.batch_index = Some(idx + base.batches_total as u32);
            }
            cb(&merged);
        }) as ProgressCallback
    });
    PipelineHooks {
        cancel: hooks.cancel.clone(),
        progress,
    }
}

/// 区域子目录：第 1 个用主任务目录，第 2 个保持 `secondary/`，第 3~6 个用 `region_N/`。
fn region_task_dir(task_dir: &Path, index: usize) -> PathBuf {
    match index {
        0 => task_dir.to_path_buf(),
        1 => task_dir.join("secondary"),
        n => task_dir.join(format!("region_{}", n + 1)),
    }
}

/// 解析本次实际要跑的区域列表，兼容旧 manifest 与显式 `regions` 配置。
fn resolve_effective_regions(
    cfg: &RunConfig,
    manifest: Option<&Manifest>,
    task_dir: &Path,
    resuming: bool,
) -> Vec<crate::types::SubtitleRegionConfig> {
    if !cfg.regions.is_empty() {
        return cfg
            .regions
            .iter()
            .take(crate::types::MAX_SUBTITLE_REGIONS)
            .cloned()
            .collect();
    }
    if !resuming {
        return cfg.effective_regions();
    }
    let Some(manifest) = manifest else {
        return cfg.effective_regions();
    };
    if !manifest.regions.is_empty() {
        let mut regions: Vec<_> = manifest
            .regions
            .iter()
            .take(crate::types::MAX_SUBTITLE_REGIONS)
            .cloned()
            .collect();
        if let Some(first) = regions.first_mut() {
            if cfg.primary_alignment != SubtitleAlignment::An2 {
                first.alignment = cfg.primary_alignment;
            }
            if !cfg.primary_wrap.is_empty() {
                first.wrap = cfg.primary_wrap.clone();
            }
        }
        if let Some(second) = regions.get_mut(1) {
            if cfg.secondary_alignment != SubtitleAlignment::An8 {
                second.alignment = cfg.secondary_alignment;
            }
            if !cfg.secondary_wrap.is_empty() {
                second.wrap = cfg.secondary_wrap.clone();
            }
        }
        return regions;
    }

    let primary_roi = cfg.roi.unwrap_or(manifest.roi);
    let primary_alignment = if cfg.primary_alignment != SubtitleAlignment::An2 {
        cfg.primary_alignment
    } else {
        manifest.primary_alignment
    };
    let primary_wrap = if !cfg.primary_wrap.is_empty() {
        cfg.primary_wrap.clone()
    } else {
        manifest.primary_wrap.clone()
    };
    let mut regions = vec![crate::types::SubtitleRegionConfig {
        slot: 1,
        roi: primary_roi,
        mode: Some(manifest.mode),
        alignment: primary_alignment,
        wrap: primary_wrap,
        anchor: None,
    }];

    let secondary_dir = task_dir.join("secondary");
    let has_secondary_manifest = secondary_dir.join(crate::MANIFEST_FILE).is_file();
    let secondary_roi = cfg.secondary_roi.or(manifest.secondary_roi);
    if secondary_roi.is_some() || has_secondary_manifest {
        let roi = secondary_roi.unwrap_or_else(|| {
            TaskStore::open(&secondary_dir)
                .ok()
                .and_then(|store| store.load_manifest().ok())
                .map(|m| m.roi)
                .unwrap_or(primary_roi)
        });
        let alignment = if cfg.secondary_alignment != SubtitleAlignment::An8 {
            cfg.secondary_alignment
        } else {
            manifest.secondary_alignment
        };
        let wrap = if !cfg.secondary_wrap.is_empty() {
            cfg.secondary_wrap.clone()
        } else {
            manifest.secondary_wrap.clone()
        };
        regions.push(crate::types::SubtitleRegionConfig {
            slot: (regions.len() + 1) as u8,
            roi,
            mode: Some(manifest.mode),
            alignment,
            wrap,
            anchor: None,
        });
    }
    regions
}

/// 单框区完整流程；`final_export` 为 false 时只返回条目，由双框区调度统一导出。
async fn run_single(
    cfg: &RunConfig,
    hooks: PipelineHooks,
    alignment: SubtitleAlignment,
    final_export: bool,
) -> Result<(PipelineReport, Vec<AlignedSegment>)> {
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
    // 实际生效的解码器：新跑时由抽帧探测得出，续跑时未知。
    let mut resolved_decoder: Option<String> = None;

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

        let roi = match cfg.roi {
            Some(roi) => roi,
            // PGS 直出不使用 ROI，manifest 需要一个合法占位（全画面）。
            None if cfg.pgs_subtitle_index.is_some() => crate::types::Roi::new(0.0, 0.0, 1.0, 1.0),
            None => return Err(OcrError::Config("缺少字幕区域 --roi".into())),
        };
        let started_extract = Instant::now();
        let extraction = if let Some(pgs_index) = cfg.pgs_subtitle_index {
            let pgs_tools = tools.clone();
            let pgs_input = input.clone();
            let pgs_dir = task_dir.clone();
            let pgs_hooks = hooks.clone();
            tokio::task::spawn_blocking(move || {
                extract_pgs_frames(&pgs_tools, &pgs_input, pgs_index, &pgs_dir, &pgs_hooks)
            })
            .await
            .map_err(|e| OcrError::Media(format!("PGS 提取任务异常：{e}")))??
        } else {
            let extract_tools = tools.clone();
            let extract_meta = meta.clone();
            let extract_store = store.clone();
            let extract_dir = task_dir.clone();
            let extract_hooks = hooks.clone();
            let extract_fps = cfg.fps;
            let extract_text_det_dedup = cfg.text_det_dedup;
            let extract_dedup = DedupConfig {
                mode: cfg.dedup_mode,
                iou_threshold: cfg.dedup_iou_threshold.unwrap_or(0.80),
                mad_threshold: cfg.dedup_mad_threshold.unwrap_or(0.02),
                ..Default::default()
            };
            tokio::task::spawn_blocking(move || {
                extract_keyframes(
                    &extract_tools,
                    &extract_meta,
                    &roi,
                    extract_fps,
                    extract_text_det_dedup,
                    extract_dedup,
                    &extract_dir,
                    &extract_store,
                    &extract_hooks,
                )
            })
            .await
            .map_err(|e| OcrError::Media(format!("抽帧任务异常：{e}")))??
        };
        stages.extract = started_extract.elapsed();
        resolved_decoder = Some(extraction.decoder.clone());
        let dedup_stats = extraction.dedup_stats;

        if extraction.cancelled {
            report.cancelled = true;
            report.frames_extracted = extraction.frames_extracted;
            report.stages = stages;
            report.total = started.elapsed();
            return Ok((report, Vec::new()));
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
        )
        .with_pgs_subtitle_index(cfg.pgs_subtitle_index)
        .with_dual_roi(
            cfg.primary_alignment,
            if cfg.pgs_subtitle_index.is_some() {
                None
            } else {
                cfg.secondary_roi
            },
            cfg.secondary_alignment,
        )
        .with_wrap(cfg.primary_wrap.clone(), cfg.secondary_wrap.clone())
        .with_regions(cfg.regions.clone())
        .with_target_language(cfg.target_language.clone());
        store.save_manifest(&manifest)?;
        report.frames_extracted = extraction.frames_extracted;
        let extract_message = if let Some(index) = cfg.pgs_subtitle_index {
            format!(
                "PGS 字幕轨 #{index} 直出完成：{} 条字幕画面，耗时 {} ms，解码器 pgs",
                manifest.frames.len(),
                stages.extract.as_millis()
            )
        } else {
            format!(
                "抽帧完成：采样 {} 帧，去重后 {} 关键帧，耗时 {} ms，解码器 {}",
                extraction.frames_extracted,
                manifest.frames.len(),
                stages.extract.as_millis(),
                resolved_decoder.as_deref().unwrap_or("unknown")
            )
        };
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Extract,
            frames_extracted: extraction.frames_extracted,
            frames_kept: manifest.frames.len(),
            batches_total: plan_batch_count(&manifest.frames, cfg.batch_size),
            message: Some(extract_message),
            decoder: resolved_decoder.clone(),
            ..Default::default()
        });
        // 去重诊断：PGS 直出未经过去重，不输出该行。
        if cfg.pgs_subtitle_index.is_none() {
            report.dedup = Some(dedup_stats);
            hooks.emit(ProgressEvent {
                stage: PipelineStage::Extract,
                frames_extracted: extraction.frames_extracted,
                frames_kept: manifest.frames.len(),
                message: Some(dedup_stats.summary()),
                decoder: resolved_decoder.clone(),
                ..Default::default()
            });
        }
        (manifest, cfg.mode, cfg.batch_size as usize)
    };

    // PGS 直接采用每条字幕自带的精准 start_ms/end_ms；续跑时以 manifest 为准。
    let pgs_mode = manifest.pgs_subtitle_index.is_some() || cfg.pgs_subtitle_index.is_some();

    let frames = manifest.frames.clone();
    report.frames_kept = frames.len() as u64;
    let total_batches = plan_batch_count(&frames, batch_size as u32);
    report.batches_total = total_batches;

    // 拼图汇总：进入识别前给出 sprite 尺寸/批数，便于排查图片切分问题。
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Recognize,
        frames_extracted: report.frames_extracted,
        frames_kept: frames.len(),
        batches_total: total_batches,
        message: Some(picture_summary_line(
            manifest.stitch_width,
            batch_size,
            total_batches,
        )),
        decoder: resolved_decoder.clone(),
        ..Default::default()
    });

    // ---- 阶段三：断点续跑 + 并发识别 + 逐批落盘 ----
    let (loaded, dropped) = store.load_results()?;
    if dropped > 0 {
        tracing::warn!(dropped, "results.jsonl 存在损坏行，已丢弃并重跑对应批次");
    }
    let mut records: BTreeMap<u32, BatchRecord> = BTreeMap::new();
    for record in loaded {
        if record_in_manifest(&record, &frames, batch_size, mode) {
            // 同一 batch_index 后写入的记录覆盖先前记录，确保导出与续跑按最新记录为准。
            records.insert(record.batch_index, record);
        } else {
            tracing::warn!(
                batch = record.batch_index,
                "results.jsonl 记录与 manifest 不匹配，忽略"
            );
        }
    }
    let completed: HashSet<u32> = records
        .iter()
        .filter(|(_, record)| !record_has_ocr_failed(record))
        .map(|(batch_index, _)| *batch_index)
        .collect();
    report.batches_skipped = completed.len();
    // 含 `[OCR_FAILED]` 的批次不进入 `completed`，续跑时将重新识别，因此已跳过批次的失败数为 0。
    let initial_parse_failed = 0usize;
    report.parse_failed_batches = initial_parse_failed;
    // 续跑进度必须从已完成批次恢复，而不是归零。
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Recognize,
        frames_extracted: report.frames_extracted,
        frames_kept: frames.len(),
        batches_done: completed.len(),
        batches_total: total_batches,
        message: Some(format!(
            "识别阶段启动：已完成 {}/{} 批，每批 {} 行",
            completed.len(),
            total_batches,
            batch_size
        )),
        decoder: resolved_decoder.clone(),
        ..Default::default()
    });

    let started_recognize = Instant::now();
    let mut newly_completed = 0usize;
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
            let mut api = cfg.api.clone();
            if api
                .proxy_url
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                api.proxy_url = cfg.proxy_url.clone();
            }
            Some(Arc::new(
                VlmClient::new(api, RetryConfig::default(), stitch_cfg)?
                    .with_target_language(manifest.target_language.clone()),
            ))
        };

        let accumulated = Arc::new(Mutex::new(RecognitionState {
            done: completed.len(),
            usage: Usage::default(),
            requests: 0,
            splits: 0,
            retries: 0,
            batch_errors: 0,
            failed_batch_indices: Vec::new(),
            parse_failed_batches: initial_parse_failed,
        }));

        let semaphore = Arc::new(tokio::sync::Semaphore::new(
            cfg.api.concurrency.max(1) as usize
        ));
        let append_lock = Arc::new(Mutex::new(()));
        let progress = hooks.progress.clone();
        let cancel = hooks.cancel.clone();
        let frames_extracted = report.frames_extracted;
        let frames_kept = frames.len();
        let decoder = resolved_decoder.clone();
        let mut join = tokio::task::JoinSet::new();

        for (batch_index, chunk) in pending {
            let permit = loop {
                if hooks.cancelled() {
                    break None;
                }
                tokio::select! {
                    res = semaphore.clone().acquire_owned() => {
                        break Some(res.map_err(|_| OcrError::Store("并发信号量已关闭".into()))?);
                    }
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            };
            let Some(permit) = permit else {
                break;
            };
            let client = client
                .clone()
                .ok_or_else(|| OcrError::Config("缺少 API 客户端".into()))?;
            let accumulated = accumulated.clone();
            let append_lock = append_lock.clone();
            let store = store.clone();
            let task_dir = task_dir.clone();
            let progress = progress.clone();
            let cancel = cancel.clone();
            let decoder = decoder.clone();
            let chunk: Vec<FrameEntry> = chunk.to_vec();
            let total = total_batches;
            join.spawn(async move {
                let _permit = permit;
                let batch_started = Instant::now();
                if cancel
                    .as_ref()
                    .map(|f| f.load(Ordering::Relaxed))
                    .unwrap_or(false)
                {
                    return (batch_index, Ok::<_, String>(None));
                }
                let cancel_for_vlm = cancel.clone();
                let result: std::result::Result<Option<BatchRecord>, OcrError> = async {
                    let rows: Vec<SpriteRow> = chunk
                        .iter()
                        .map(|entry| SpriteRow::from_entry(entry, &task_dir))
                        .collect();
                    let first_id = chunk.first().map(|f| f.id).unwrap_or(1);
                    let last_id = chunk.last().map(|f| f.id).unwrap_or(first_id);
                    let outcome = match client
                        .recognize_batch_with_cancel(&rows, mode, move || {
                            cancel_for_vlm
                                .as_ref()
                                .is_some_and(|f| f.load(Ordering::Relaxed))
                        })
                        .await
                    {
                        Ok(outcome) => outcome,
                        Err(OcrError::Cancelled) => return Ok(None),
                        Err(err) => return Err(err),
                    };
                    let non_empty_rows = outcome
                        .segments
                        .iter()
                        .filter(|seg| !seg.zh.trim().is_empty() || !seg.en.trim().is_empty())
                        .count();
                    let batch_parse_failed = outcome.parse_failures > 0;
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
                    let (
                        done,
                        total_tokens,
                        prompt_tokens,
                        completion_tokens,
                        failed_batches,
                        failed_indices,
                    ) = {
                        let mut state = accumulated.lock().await;
                        state.done += 1;
                        state.usage.prompt_tokens += outcome.usage.prompt_tokens;
                        state.usage.completion_tokens += outcome.usage.completion_tokens;
                        state.usage.total_tokens += outcome.usage.total_tokens;
                        state.requests += outcome.requests;
                        state.splits += outcome.splits;
                        state.retries += outcome.retries;
                        if batch_parse_failed {
                            state.parse_failed_batches += 1;
                        }
                        (
                            state.done,
                            state.usage.total_tokens,
                            state.usage.prompt_tokens,
                            state.usage.completion_tokens,
                            state.batch_errors,
                            state.failed_batch_indices.clone(),
                        )
                    };
                    if let Some(cb) = &progress {
                        cb(&ProgressEvent {
                            stage: PipelineStage::Recognize,
                            frames_extracted,
                            frames_kept,
                            batches_done: done,
                            batches_total: total,
                            tokens: total_tokens,
                            prompt_tokens,
                            completion_tokens,
                            message: Some(batch_completed_line(
                                batch_index as usize + 1,
                                total,
                                batch_started.elapsed().as_millis() as u64,
                                non_empty_rows,
                                outcome.usage.total_tokens,
                            )),
                            batch_index: Some(batch_index),
                            batch_requests: Some(outcome.requests),
                            batch_splits: Some(outcome.splits),
                            batch_retries: Some(outcome.retries),
                            batch_tokens: Some(outcome.usage.total_tokens),
                            batch_elapsed_ms: Some(batch_started.elapsed().as_millis() as u64),
                            batch_failed: false,
                            failed_batches,
                            failed_batch_indices: failed_indices,
                            decoder: decoder.clone(),
                        });
                    }
                    Ok(Some(record))
                }
                .await;
                if let Err(ref err) = result {
                    // 单批整批失败（429/网络耗尽）立即上报并携带当前累计 token，不阻塞其余批次。
                    tracing::error!(
                        batch = batch_index + 1,
                        error = %err,
                        "批次失败，已跳过并继续后续批次"
                    );
                    let (
                        done,
                        total_tokens,
                        prompt_tokens,
                        completion_tokens,
                        failed_batches,
                        failed_indices,
                    ) = {
                        let mut state = accumulated.lock().await;
                        state.batch_errors += 1;
                        state.failed_batch_indices.push(batch_index as usize);
                        state.failed_batch_indices.sort_unstable();
                        (
                            state.done,
                            state.usage.total_tokens,
                            state.usage.prompt_tokens,
                            state.usage.completion_tokens,
                            state.batch_errors,
                            state.failed_batch_indices.clone(),
                        )
                    };
                    if let Some(cb) = &progress {
                        cb(&ProgressEvent {
                            stage: PipelineStage::Recognize,
                            frames_extracted,
                            frames_kept,
                            batches_done: done,
                            batches_total: total,
                            tokens: total_tokens,
                            prompt_tokens,
                            completion_tokens,
                            message: Some(format!("批次 #{} 失败：{err}", batch_index + 1)),
                            batch_index: Some(batch_index),
                            batch_requests: None,
                            batch_splits: None,
                            batch_retries: None,
                            batch_tokens: None,
                            batch_elapsed_ms: Some(batch_started.elapsed().as_millis() as u64),
                            batch_failed: true,
                            failed_batches,
                            failed_batch_indices: failed_indices,
                            decoder: decoder.clone(),
                        });
                    }
                }
                (batch_index, result.map_err(|e| e.to_string()))
            });
        }

        while let Some(joined) = join.join_next().await {
            match joined {
                Ok((batch_index, Ok(record))) => {
                    if let Some(record) = record {
                        records.insert(batch_index, record);
                        newly_completed += 1;
                    }
                }
                Ok((_, Err(_))) => {
                    // 已在任务完成时立即累计统计并上报失败进度事件。
                }
                Err(e) => {
                    return Err(OcrError::Store(format!("识别任务异常终止：{e}")));
                }
            }
        }

        let state = accumulated.lock().await;
        report.requests = state.requests;
        report.splits = state.splits;
        report.retries = state.retries;
        report.usage = state.usage;
        report.batch_errors = state.batch_errors;
        report.failed_batch_indices = state.failed_batch_indices.clone();
        report.parse_failed_batches = state.parse_failed_batches;
        report.batches_skipped = completed.len();
        // 实际新完成的批次数（取消/整批失败时小于调度数；且不把旧失败占位记录误算作新完成）。
        report.batches_run = newly_completed;
        if hooks.cancelled() {
            report.cancelled = true;
        }
    }
    stages.recognize = started_recognize.elapsed();

    let batches_done = completed.len() + newly_completed;

    // 取消：保留已落盘批次，直接返回，等待 `--resume`。
    if report.cancelled || hooks.cancelled() {
        report.cancelled = true;
        report.stages = stages;
        report.total = started.elapsed();
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Recognize,
            frames_extracted: report.frames_extracted,
            frames_kept: frames.len(),
            batches_done,
            batches_total: total_batches,
            tokens: report.usage.total_tokens,
            prompt_tokens: report.usage.prompt_tokens,
            completion_tokens: report.usage.completion_tokens,
            message: Some("收到取消信号，已保留完成批次".into()),
            failed_batches: report.batch_errors,
            failed_batch_indices: report.failed_batch_indices.clone(),
            decoder: resolved_decoder.clone(),
            ..Default::default()
        });
        return Ok((report, Vec::new()));
    }

    // 识别总计：所有批次完成后输出真实字幕/空白/失败批次统计。
    // `failed_batches` 字段保持「整批失败」语义；统计行另计入模型返回格式错误批次。
    let (non_empty_frames, blank_frames) = count_recognized_frames(&frames, &records);
    let total_failed_batches = report.batch_errors + report.parse_failed_batches;
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Recognize,
        frames_extracted: report.frames_extracted,
        frames_kept: frames.len(),
        batches_done,
        batches_total: total_batches,
        tokens: report.usage.total_tokens,
        prompt_tokens: report.usage.prompt_tokens,
        completion_tokens: report.usage.completion_tokens,
        failed_batches: report.batch_errors,
        failed_batch_indices: report.failed_batch_indices.clone(),
        decoder: resolved_decoder.clone(),
        message: Some(recognition_summary_line(
            non_empty_frames,
            blank_frames,
            total_failed_batches,
            stages.recognize.as_millis() as u64,
        )),
        ..Default::default()
    });

    // ---- 阶段四：合并 → <300ms 归并 → 位置标签 → SRT 导出 ----
    let started_export = Instant::now();
    let raw_segments = build_segments(&frames, &records, &mut report);
    // 先按导出模式投影/过滤空条目，再做 <300ms 合并，条数按实际导出计算。
    let mut segments = srt::project_for_export(&raw_segments, cfg.export);
    // PGS 仅合并 <= 50ms 且文本完全相同的相邻帧，保留真实间隔重复台词。
    if pgs_mode {
        srt::merge_adjacent_pgs(&mut segments);
    } else {
        srt::merge_adjacent(&mut segments);
    }
    let merged_count = segments.len();
    // 先按行套壳，再注入 `{\anN}`，保证最终形如 `{\an8}(文本)`。
    let segments = srt::apply_wrap(segments, &cfg.primary_wrap);
    let entries = srt::with_alignment(segments, alignment);
    report.segments_exported = srt::count_exported_segments(&entries, cfg.export);

    if final_export {
        let output = cfg
            .output_path()
            .unwrap_or_else(|| manifest.video.path.with_extension("srt"));
        {
            let out = output.clone();
            let entries = entries.clone();
            let export = cfg.export;
            let encoding = cfg.encoding;
            tokio::task::spawn_blocking(move || {
                srt::write_srt_aligned(&out, &entries, export, encoding)
            })
            .await
            .map_err(|e| OcrError::Store(format!("导出任务异常：{e}")))??;
        }
        report.output = Some(output.clone());
        // 合并汇总：单框区最终 SRT 导出完成后输出。
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Export,
            frames_extracted: report.frames_extracted,
            frames_kept: frames.len(),
            batches_done,
            batches_total: total_batches,
            tokens: report.usage.total_tokens,
            prompt_tokens: report.usage.prompt_tokens,
            completion_tokens: report.usage.completion_tokens,
            failed_batches: report.batch_errors,
            failed_batch_indices: report.failed_batch_indices.clone(),
            decoder: resolved_decoder.clone(),
            message: Some(merge_summary_line(merged_count)),
            ..Default::default()
        });
        report.stages = stages;
        report.total = started.elapsed();
        hooks.emit(ProgressEvent {
            stage: PipelineStage::Done,
            frames_extracted: report.frames_extracted,
            frames_kept: frames.len(),
            batches_done,
            batches_total: total_batches,
            tokens: report.usage.total_tokens,
            prompt_tokens: report.usage.prompt_tokens,
            completion_tokens: report.usage.completion_tokens,
            failed_batches: report.batch_errors,
            failed_batch_indices: report.failed_batch_indices.clone(),
            decoder: resolved_decoder.clone(),
            message: Some(format!("已导出 {}", output.display())),
            ..Default::default()
        });
    } else {
        report.output = None;
    }
    stages.export = started_export.elapsed();
    report.stages = stages;
    report.total = started.elapsed();
    Ok((report, entries))
}

// ---------------------------------------------------------------------------
// 抽帧去重
// ---------------------------------------------------------------------------

struct Extraction {
    frames: Vec<FrameEntry>,
    frames_extracted: u64,
    cancelled: bool,
    /// 实际生效的解码器标签（如 `cuda` / `d3d11va` / `qsv` / `cpu` / `pgs`）。
    decoder: String,
    /// 本次去重统计（PGS 直出为默认零值）。
    dedup_stats: DedupStats,
}

/// PGS 图形字幕直出：抽取 `.sup` → 渲染每条字幕画面 → 生成带原生时间戳的关键帧清单。
fn extract_pgs_frames(
    tools: &FfmpegTools,
    input: &Path,
    subtitle_index: usize,
    task_dir: &Path,
    hooks: &PipelineHooks,
) -> Result<Extraction> {
    if hooks.is_cancelled() {
        return Ok(Extraction {
            frames: Vec::new(),
            frames_extracted: 0,
            cancelled: true,
            decoder: "pgs".into(),
            dedup_stats: DedupStats::default(),
        });
    }
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Extract,
        message: Some(format!(
            "使用内封 PGS 字幕轨 #{subtitle_index} 直出 OCR（免视频抽帧）"
        )),
        decoder: Some("pgs".into()),
        ..Default::default()
    });
    let sup_path = task_dir.join("track.sup");
    tools.extract_pgs_sup(input, subtitle_index, &sup_path)?;
    if hooks.is_cancelled() {
        return Ok(Extraction {
            frames: Vec::new(),
            frames_extracted: 0,
            cancelled: true,
            decoder: "pgs".into(),
            dedup_stats: DedupStats::default(),
        });
    }
    let frames_dir = task_dir.join("frames");
    let outcome =
        crate::pgs::render_pgs_sup_to_frames_with_cancel(&sup_path, &frames_dir, 92, || {
            hooks.is_cancelled()
        })?;
    if outcome.cancelled {
        return Ok(Extraction {
            frames: Vec::new(),
            frames_extracted: outcome.frames.len() as u64,
            cancelled: true,
            decoder: "pgs".into(),
            dedup_stats: DedupStats::default(),
        });
    }
    let frames = pgs_rendered_to_entries(&outcome.frames)?;
    let count = frames.len() as u64;
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Extract,
        frames_extracted: count,
        frames_kept: frames.len(),
        message: Some(format!(
            "PGS 字幕轨 #{subtitle_index} 解析完成：{count} 条字幕画面"
        )),
        decoder: Some("pgs".into()),
        ..Default::default()
    });
    Ok(Extraction {
        frames,
        frames_extracted: count,
        cancelled: false,
        decoder: "pgs".into(),
        dedup_stats: DedupStats::default(),
    })
}

/// PGS 渲染结果转关键帧条目；保留每条事件自带的原生 `start_ms` / `end_ms`。
fn pgs_rendered_to_entries(rendered: &[crate::pgs::PgsRenderedFrame]) -> Result<Vec<FrameEntry>> {
    if rendered.is_empty() {
        return Err(OcrError::Media("该 PGS 轨道未解析到有效字幕画面".into()));
    }
    Ok(rendered
        .iter()
        .map(|frame| FrameEntry {
            id: frame.id,
            start_ms: frame.start_ms,
            end_ms: frame.end_ms,
            image: PathBuf::from(format!("frames/{:06}.jpg", frame.id)),
        })
        .collect())
}

/// 同步抽帧（在 `run_with` 的当前线程执行；调用方负责放进异步运行时）。
#[allow(clippy::too_many_arguments)]
fn extract_keyframes(
    tools: &FfmpegTools,
    meta: &VideoMeta,
    roi: &crate::types::Roi,
    fps: f32,
    text_det_dedup: bool,
    dedup_cfg: DedupConfig,
    task_dir: &Path,
    store: &TaskStore,
    hooks: &PipelineHooks,
) -> Result<Extraction> {
    let started = Instant::now();
    let spec = FramePipeSpec::from_roi(&meta.path, roi, meta.width, meta.height, fps)?;
    let mut reader = FrameReader::open(tools, &spec)?;
    let decoder = reader.hwaccel().label().to_string();
    let requested = reader.requested_hwaccel().label().to_string();
    let fallback_reason = reader.fallback_reason().map(str::to_string);
    hooks.emit(ProgressEvent {
        stage: PipelineStage::Extract,
        message: Some(if requested == decoder {
            if decoder == "cpu" {
                "解码器：cpu（CPU 软解）".to_string()
            } else {
                format!("解码器：{decoder}（硬解探测命中）")
            }
        } else {
            let reason = fallback_reason
                .as_deref()
                .map(|r| format!("，原因：{r}"))
                .unwrap_or_default();
            format!("解码器：{requested} 不可用，已回退 {decoder}{reason}")
        }),
        decoder: Some(decoder.clone()),
        ..Default::default()
    });
    let mut stream = DedupStream::new(dedup_cfg);
    let mut collector = KeyframeCollector::new(task_dir);
    let mut extracted = 0u64;
    let mut last_ts = 0u64;
    let mut cancelled = false;
    let mut det_warned = false;
    let mut det_active = text_det_dedup;
    let mut det_consecutive_failures: usize = 0;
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
        let verdict = if det_active {
            let detector = crate::text_detector::TractTextDetector::global();
            let detection = detector.detect_roi_detail(&frame.data, frame.width, frame.height);
            if hooks.is_cancelled() {
                cancelled = true;
                break;
            }
            match detection {
                Ok(detail) => {
                    det_consecutive_failures = 0;
                    stream.push_with_text_boxes(gray, frame.timestamp_ms, &detail.boxes)
                }
                Err(err) => {
                    det_consecutive_failures += 1;
                    let tripped = det_consecutive_failures >= 3;
                    if !det_warned || tripped {
                        if tripped {
                            det_active = false;
                            tracing::warn!(
                                error = %err,
                                consecutive_failures = det_consecutive_failures,
                                "文本检测器连续推理失败，本轮彻底降级回像素去重"
                            );
                        } else {
                            tracing::warn!(
                                error = %err,
                                consecutive_failures = det_consecutive_failures,
                                "文本检测器推理失败，暂回退到像素去重（后续同类错误不再重复告警）"
                            );
                        }
                        det_warned = true;
                    }
                    stream.push(gray, frame.timestamp_ms)
                }
            }
        } else {
            stream.push(gray, frame.timestamp_ms)
        };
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
                decoder: Some(decoder.clone()),
                ..Default::default()
            });
        }
    }

    if cancelled {
        let _ = decisions.flush();
        let dedup_stats = stream.finish();
        tracing::info!(
            text_det_dedup,
            sampled_frames = extracted,
            kept_frames = 0usize,
            det_blank_filtered = dedup_stats.det_blank_filtered,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "抽帧去重结束（已取消）"
        );
        return Ok(Extraction {
            frames: Vec::new(),
            frames_extracted: extracted,
            cancelled: true,
            decoder,
            dedup_stats,
        });
    }

    // 非取消路径必须显式回收 FFmpeg 并校验退出码。
    reader.finish()?;
    decisions.flush()?;
    // 正常收尾：最后一段延伸到最后一帧之后一个采样周期。
    let tail_ms = (1000.0 / fps.max(0.001) as f64).round() as u64;
    collector.finish(last_ts + tail_ms)?;
    // 流结束结算最后一段（单帧段计入统计）并冻结去重耗时。
    let dedup_stats = stream.finish();
    tracing::info!(
        text_det_dedup,
        sampled_frames = extracted,
        kept_frames = collector.buffer().len(),
        det_blank_filtered = dedup_stats.det_blank_filtered,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "抽帧去重结束"
    );
    let buffer = collector.into_buffer();
    // 关键帧必须全部落盘后才能写 manifest。
    let mut buffer = buffer;
    buffer.flush()?;
    Ok(Extraction {
        frames: buffer.entries(),
        frames_extracted: extracted,
        cancelled: false,
        decoder,
        dedup_stats,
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

/// 判断批次记录中是否包含 `[OCR_FAILED]` 失败占位（续跑时需重新识别该批次）。
pub fn record_has_ocr_failed(record: &BatchRecord) -> bool {
    record
        .items
        .iter()
        .any(|item| item.zh.contains(OCR_FAILED_MARKER) || item.en.contains(OCR_FAILED_MARKER))
}

/// 统计 `results.jsonl` 中与 manifest 完全匹配且不含失败占位的有效批次数（按最新记录去重）。
///
/// 桌面端续跑进度必须复用同一套校验，避免模式不符/空 items/错位或 `[OCR_FAILED]` 失败记录虚高进度。
pub fn count_valid_batches(manifest: &Manifest, records: &[BatchRecord]) -> usize {
    let batch_size = manifest.batch_size.max(1) as usize;
    let mut latest: BTreeMap<u32, &BatchRecord> = BTreeMap::new();
    for record in records {
        if record_in_manifest(record, &manifest.frames, batch_size, manifest.mode) {
            latest.insert(record.batch_index, record);
        }
    }
    latest
        .into_values()
        .filter(|record| !record_has_ocr_failed(record))
        .count()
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
        if zh.trim() == OCR_FAILED_MARKER || en.trim() == OCR_FAILED_MARKER {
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

/// 解析最终 SRT 输出路径：显式 `--output` 优先，其次视频同名 `.srt`，
/// 续跑且未提供输入时回退到任务目录内的 `output.srt`。
fn resolve_output_path(cfg: &RunConfig, task_dir: &Path) -> PathBuf {
    if let Some(path) = cfg.output.clone() {
        return path;
    }
    if let Some(input) = &cfg.input {
        return input.with_extension("srt");
    }
    TaskStore::open(task_dir)
        .ok()
        .and_then(|store| store.load_manifest().ok())
        .map(|manifest| manifest.video.path.with_extension("srt"))
        .unwrap_or_else(|| task_dir.join("output.srt"))
}

pub fn plan_batch_count(frames: &[FrameEntry], batch_size: u32) -> usize {
    if batch_size == 0 {
        return 0;
    }
    frames.len().div_ceil(batch_size as usize)
}

/// 拼图汇总日志行（进入识别前输出）。
fn picture_summary_line(width: u32, rows_per_img: usize, total_batches: usize) -> String {
    format!(
        "拼图：宽 {width}，每张 {rows_per_img} 帧，共 {total_batches} 张，每批 {rows_per_img} 行，共 {total_batches} 批"
    )
}

/// 单批识别完成日志行（`idx` 为 1-based 批号）。
fn batch_completed_line(
    idx: usize,
    total: usize,
    elapsed_ms: u64,
    non_empty_rows: usize,
    tokens: u64,
) -> String {
    format!(
        "ocr 批次 {idx}/{total} 完成，耗时 {elapsed_ms} ms，识别出字幕 {non_empty_rows} 条（{tokens} token）"
    )
}

/// 识别总计日志行。
fn recognition_summary_line(
    non_empty_frames: usize,
    blank_frames: usize,
    failed_batches: usize,
    elapsed_ms: u64,
) -> String {
    format!(
        "ocr 完成：有字幕 {non_empty_frames} 帧，空白 {blank_frames}，解析失败 {failed_batches} 批，总耗时 {elapsed_ms} ms"
    )
}

/// SRT 合并汇总日志行。
fn merge_summary_line(merged_count: usize) -> String {
    format!("merge 完成：相邻相同字幕合并后 {merged_count} 条")
}

/// 统计 manifest 帧中有字幕 / 空白的帧数（失败占位不计入任一侧）。
fn count_recognized_frames(
    frames: &[FrameEntry],
    records: &BTreeMap<u32, BatchRecord>,
) -> (usize, usize) {
    let mut items: BTreeMap<u32, &SubtitleItem> = BTreeMap::new();
    for record in records.values() {
        for item in &record.items {
            items.insert(item.id, item);
        }
    }
    let mut non_empty = 0usize;
    let mut blank = 0usize;
    for frame in frames {
        let Some(item) = items.get(&frame.id) else {
            continue;
        };
        if item.zh.trim() == OCR_FAILED_MARKER || item.en.trim() == OCR_FAILED_MARKER {
            continue;
        }
        if item.is_empty() {
            blank += 1;
        } else {
            non_empty += 1;
        }
    }
    (non_empty, blank)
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
    fn structured_statistics_log_lines_match_required_format() {
        assert_eq!(
            picture_summary_line(1024, 18, 3),
            "拼图：宽 1024，每张 18 帧，共 3 张，每批 18 行，共 3 批"
        );
        assert_eq!(
            batch_completed_line(1, 3, 1234, 5, 678),
            "ocr 批次 1/3 完成，耗时 1234 ms，识别出字幕 5 条（678 token）"
        );
        assert_eq!(
            recognition_summary_line(40, 2, 1, 5000),
            "ocr 完成：有字幕 40 帧，空白 2，解析失败 1 批，总耗时 5000 ms"
        );
        assert_eq!(
            merge_summary_line(12),
            "merge 完成：相邻相同字幕合并后 12 条"
        );
    }

    fn test_api() -> crate::config::ApiConfig {
        crate::config::ApiConfig {
            base_url: "https://example.com/v1".into(),
            api_key: "test-key".into(),
            model: "mock-vl".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn export_only_run_emits_picture_recognition_and_merge_logs() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-logs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("frames")).unwrap();

        let frames: Vec<FrameEntry> = (1..=2u32)
            .map(|id| {
                std::fs::write(dir.join(format!("frames/{id:06}.jpg")), b"img").unwrap();
                FrameEntry {
                    id,
                    start_ms: id as u64 * 1000,
                    end_ms: id as u64 * 1000 + 500,
                    image: PathBuf::from(format!("frames/{id:06}.jpg")),
                }
            })
            .collect();
        let store = TaskStore::open(&dir).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 3000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            2,
            frames,
        );
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 2,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "第一句".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "第二句".into(),
                        en: String::new(),
                    },
                ],
            })
            .unwrap();

        let messages = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = messages.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            if let Some(message) = &ev.message {
                sink.lock().unwrap().push(message.clone());
            }
        });
        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ..Default::default()
        };
        let report = run_with(&cfg, hooks).await.expect("仅导出应成功");
        let logs = messages.lock().unwrap().clone();

        assert!(
            logs.iter()
                .any(|m| m == "拼图：宽 512，每张 2 帧，共 1 张，每批 2 行，共 1 批"),
            "缺少拼图汇总：{logs:?}"
        );
        assert!(
            logs.iter()
                .any(|m| m.starts_with("ocr 完成：有字幕 2 帧，空白 0，解析失败 0 批，总耗时 ")),
            "缺少识别总计：{logs:?}"
        );
        assert!(
            logs.iter()
                .any(|m| m == "merge 完成：相邻相同字幕合并后 2 条"),
            "缺少合并汇总：{logs:?}"
        );
        assert_eq!(report.segments_exported, 2);

        let _ = std::fs::remove_dir_all(&dir);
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
    fn count_valid_batches_excludes_ocr_failed_and_uses_latest_record() {
        let frames: Vec<FrameEntry> = (1..=4).map(frame).collect();
        let manifest = Manifest::new(
            VideoMeta {
                path: PathBuf::from("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 4000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            2,
            frames,
        );
        let failed_rec = BatchRecord {
            batch_index: 0,
            first_id: 1,
            last_id: 2,
            mode: OcrMode::Bilingual,
            attempts: 1,
            items: vec![
                SubtitleItem {
                    id: 1,
                    zh: "第一句".into(),
                    en: String::new(),
                },
                SubtitleItem {
                    id: 2,
                    zh: OCR_FAILED_MARKER.into(),
                    en: String::new(),
                },
            ],
        };
        let ok_rec_0 = record(0, 1, 2, "重试");
        let ok_rec_1 = record(1, 3, 4, "第二批");

        assert!(record_has_ocr_failed(&failed_rec));
        assert!(!record_has_ocr_failed(&ok_rec_0));
        // 仅有失败记录时不计入已完成批次数。
        assert_eq!(
            count_valid_batches(&manifest, std::slice::from_ref(&failed_rec)),
            0
        );
        // 失败后被成功记录覆盖则计入。
        assert_eq!(
            count_valid_batches(
                &manifest,
                &[failed_rec.clone(), ok_rec_0.clone(), ok_rec_1.clone()]
            ),
            2
        );
        // 若同批次最新记录再次失败，按最新记录为准不得计为完成。
        assert_eq!(
            count_valid_batches(&manifest, &[ok_rec_0, failed_rec, ok_rec_1]),
            1
        );
    }

    #[tokio::test]
    async fn ocr_failed_batch_is_retried_on_resume_and_replaces_old_record() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir =
            std::env::temp_dir().join(format!("ocr-pipeline-retry-failed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("frames")).unwrap();

        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=2u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            img.save(dir.join(&rel)).unwrap();
            frames.push(FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: id as u64 * 1000 + 500,
                image: rel,
            });
        }
        let store = TaskStore::open(&dir).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 3000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            frames,
        );
        store.save_manifest(&manifest).unwrap();
        // 批次 0 含 `[OCR_FAILED]`，批次 1 已成功；续跑应仅重跑批次 0。
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: OCR_FAILED_MARKER.into(),
                    en: String::new(),
                }],
            })
            .unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 1,
                first_id: 2,
                last_id: 2,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 2,
                    zh: "第二句".into(),
                    en: "second".into(),
                }],
            })
            .unwrap();

        let (before_records, _) = store.load_results().unwrap();
        assert_eq!(count_valid_batches(&manifest, &before_records), 1);

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hits_srv = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let headers_end = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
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
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    while buf.len() < headers_end + len {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let content = serde_json::json!({
                        "items": [{ "id": 1, "zh": "重试成功", "en": "retried" }]
                    })
                    .to_string();
                    let payload = serde_json::json!({
                        "choices": [{ "message": { "role": "assistant", "content": content } }],
                        "usage": { "prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60 }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        let output = dir.join("out.srt");
        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(output.clone()),
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 2,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("续跑重跑失败批次应成功");
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 1, "仅应重跑失败的批次 0");
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(report.batches_run, 1);
        assert_eq!(report.parse_failed_batches, 0);
        assert_eq!(report.failed_rows, 0);
        assert_eq!(report.items_parsed, 2);
        assert_eq!(report.segments_exported, 2);

        let srt = std::fs::read_to_string(&output).unwrap();
        assert!(
            !srt.contains(OCR_FAILED_MARKER),
            "旧失败占位不应残留在 SRT：{srt}"
        );
        assert!(srt.contains("重试成功"), "{srt}");
        assert!(srt.contains("第二句"), "{srt}");
        assert_eq!(srt.matches(" --> ").count(), 2, "不应重复输出：{srt}");

        let (after_records, _) = store.load_results().unwrap();
        assert_eq!(count_valid_batches(&manifest, &after_records), 2);

        // 再次续跑：此时全部批次均已成功，不再发 HTTP 请求（无需连通服务器）。
        let report2 = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("二次续跑应直接跳过全部批次");
        assert_eq!(report2.batches_skipped, 2);
        assert_eq!(report2.batches_run, 0);
        assert_eq!(report2.segments_exported, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn segments_exported_ignores_arrow_text_in_subtitle_body() {
        let dir = std::env::temp_dir().join(format!("ocr-pipeline-arrow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("frames")).unwrap();
        std::fs::write(dir.join("frames/000001.jpg"), b"img").unwrap();
        let frames = vec![FrameEntry {
            id: 1,
            start_ms: 1000,
            end_ms: 2000,
            image: PathBuf::from("frames/000001.jpg"),
        }];
        let store = TaskStore::open(&dir).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 3000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            frames,
        );
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "A --> B".into(),
                    en: "C --> D".into(),
                }],
            })
            .unwrap();

        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ..Default::default()
        };
        let report = run_with(&cfg, PipelineHooks::default())
            .await
            .expect("导出应成功");
        assert_eq!(
            report.segments_exported, 1,
            "正文中的 ' --> ' 不得计为字幕段数"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- PGS 直出：合成 .sup + 原生时间戳导出 ----

    fn pgs_packet(pts: u32, segment_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(13 + payload.len());
        bytes.extend_from_slice(b"PG");
        bytes.extend_from_slice(&pts.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.push(segment_type);
        bytes.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn pgs_pcs(width: u16, height: u16, state: u8, object_count: u8) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&width.to_be_bytes());
        payload.extend_from_slice(&height.to_be_bytes());
        payload.push(0x10);
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.push(state);
        payload.push(0);
        payload.push(0);
        payload.push(object_count);
        if object_count > 0 {
            payload.extend_from_slice(&1u16.to_be_bytes());
            payload.push(0);
            payload.push(0);
            payload.extend_from_slice(&10u16.to_be_bytes());
            payload.extend_from_slice(&10u16.to_be_bytes());
        }
        payload
    }

    fn pgs_pds() -> Vec<u8> {
        vec![0, 0, 0, 16, 128, 128, 0, 1, 235, 128, 128, 255]
    }

    fn pgs_ods() -> Vec<u8> {
        let data = [
            0, 4, 0, 2, 0x00, 0x84, 0x01, 0x00, 0x00, 0x00, 0x84, 0x01, 0x00, 0x00,
        ];
        let mut payload = Vec::with_capacity(7 + data.len());
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.push(0);
        payload.push(0xc0);
        let len = data.len() as u32;
        payload.push((len >> 16) as u8);
        payload.push((len >> 8) as u8);
        payload.push(len as u8);
        payload.extend_from_slice(&data);
        payload
    }

    fn pgs_display(pts: u32, composition_state: u8) -> Vec<u8> {
        let mut sup = Vec::new();
        sup.extend(pgs_packet(
            pts,
            0x16,
            &pgs_pcs(100, 100, composition_state, 1),
        ));
        sup.extend(pgs_packet(pts, 0x14, &pgs_pds()));
        sup.extend(pgs_packet(pts, 0x15, &pgs_ods()));
        sup.extend(pgs_packet(pts, 0x80, &[]));
        sup
    }

    fn pgs_clear(pts: u32) -> Vec<u8> {
        let mut sup = Vec::new();
        sup.extend(pgs_packet(pts, 0x16, &pgs_pcs(100, 100, 0, 0)));
        sup.extend(pgs_packet(pts, 0x80, &[]));
        sup
    }

    /// 两条 PGS 字幕：1000–2000ms、2100–3000ms（文本相同且间隔仅 100ms）。
    fn sample_pgs_sup() -> Vec<u8> {
        let mut sup = Vec::new();
        sup.extend(pgs_display(90_000, 0x80));
        sup.extend(pgs_clear(180_000));
        sup.extend(pgs_display(189_000, 0x00));
        sup.extend(pgs_clear(270_000));
        sup
    }

    #[tokio::test]
    async fn pgs_native_timestamps_are_exported_without_merging() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-pgs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let task_dir = dir.join("task");
        std::fs::create_dir_all(&task_dir).unwrap();

        // 1) 合成 .sup → 渲染为 frames/000001.jpg、frames/000002.jpg。
        let sup_path = dir.join("track.sup");
        std::fs::write(&sup_path, sample_pgs_sup()).unwrap();
        let rendered =
            crate::pgs::render_pgs_sup_to_frames(&sup_path, &task_dir.join("frames"), 90).unwrap();
        assert_eq!(rendered.len(), 2);
        assert_eq!((rendered[0].start_ms, rendered[0].end_ms), (1000, 2000));
        assert_eq!((rendered[1].start_ms, rendered[1].end_ms), (2100, 3000));

        // 2) 与真实流水线一致：PGS 渲染结果 → manifest（记录 pgs_subtitle_index）。
        let entries = pgs_rendered_to_entries(&rendered).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mkv"),
                width: 100,
                height: 100,
                duration_ms: 4000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
            },
            Roi::new(0.0, 0.0, 1.0, 1.0),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            18,
            entries,
        )
        .with_pgs_subtitle_index(Some(0));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        // 文本完全相同、间隔 100ms：普通流水线会合并，PGS 必须保留两条原生时间轴。
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 2,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "同一句话".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "同一句话".into(),
                        en: String::new(),
                    },
                ],
            })
            .unwrap();

        // 3) 续跑仅导出：pgs_mode 必须从 manifest 恢复，且不触发任何网络请求。
        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ..Default::default()
        };
        let report = run(&cfg).await.expect("PGS 续跑导出");
        assert_eq!(report.segments_exported, 2, "PGS 原生时间戳不得被合并");
        assert_eq!(report.frames_kept, 2);

        let text = std::fs::read_to_string(dir.join("out.srt")).unwrap();
        assert!(
            text.contains("00:00:01,000 --> 00:00:02,000"),
            "缺少第一条原生时间戳：{text}"
        );
        assert!(
            text.contains("00:00:02,100 --> 00:00:03,000"),
            "缺少第二条原生时间戳：{text}"
        );

        // 4) 空 PGS 必须给出清晰可读错误。
        let err = pgs_rendered_to_entries(&[]).unwrap_err();
        assert!(err.to_string().contains("未解析到有效字幕画面"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pgs_export_merges_50ms_gap_only_and_keeps_1460ms_repeat() {
        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-pgs-merge-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let task_dir = dir.join("task");
        let frames_dir = task_dir.join("frames");
        std::fs::create_dir_all(&frames_dir).unwrap();

        let entries = vec![
            FrameEntry {
                id: 1,
                start_ms: 1000,
                end_ms: 2000,
                image: "frames/000001.jpg".into(),
            },
            FrameEntry {
                id: 2,
                start_ms: 2040,
                end_ms: 3000,
                image: "frames/000002.jpg".into(),
            },
            FrameEntry {
                id: 3,
                start_ms: 4460,
                end_ms: 5200,
                image: "frames/000003.jpg".into(),
            },
        ];
        for entry in &entries {
            std::fs::write(task_dir.join(&entry.image), b"stub").unwrap();
        }
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mkv"),
                width: 100,
                height: 100,
                duration_ms: 6000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
            },
            Roi::new(0.0, 0.0, 1.0, 1.0),
            OcrMode::Auto,
            2.0,
            DedupMode::Iou,
            512,
            18,
            entries,
        )
        .with_pgs_subtitle_index(Some(0));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 3,
                mode: OcrMode::Auto,
                attempts: 1,
                items: vec![
                    SubtitleItem {
                        id: 1,
                        zh: "重复台词".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 2,
                        zh: "重复台词".into(),
                        en: String::new(),
                    },
                    SubtitleItem {
                        id: 3,
                        zh: "重复台词".into(),
                        en: String::new(),
                    },
                ],
            })
            .unwrap();

        let cfg = RunConfig {
            resume_dir: Some(task_dir.clone()),
            output: Some(dir.join("out.srt")),
            api: test_api(),
            ..Default::default()
        };
        let report = run(&cfg).await.expect("PGS 导出兜底合并");
        assert_eq!(report.segments_exported, 2, "40ms 应合并，1460ms 应保留");
        let text = std::fs::read_to_string(dir.join("out.srt")).unwrap();
        assert!(text.contains("00:00:01,000 --> 00:00:03,000"), "{text}");
        assert!(text.contains("00:00:04,460 --> 00:00:05,200"), "{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn extract_pgs_frames_respects_cancellation_at_every_step() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ocr-pipeline-pgs-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let video = dir.join("movie.mkv");
        std::fs::write(&video, b"dummy").unwrap();

        let sup_source = dir.join("source.sup");
        std::fs::write(&sup_source, sample_pgs_sup()).unwrap();

        // 假 ffmpeg：直接把最后一个参数作为输出路径，写入合成 .sup。
        let fake_ffmpeg = dir.join("fake-ffmpeg.sh");
        std::fs::write(
            &fake_ffmpeg,
            format!(
                "#!/bin/sh\nfor arg do out=\"$arg\"; done\ncp \"{}\" \"$out\"\n",
                sup_source.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let tools = FfmpegTools {
            ffmpeg: fake_ffmpeg,
            ffprobe: PathBuf::from("/bin/true"),
        };

        // 1) 进入提取前已取消：绝不调用 ffmpeg，也不创建 track.sup。
        let task_pre = dir.join("task-pre");
        std::fs::create_dir_all(&task_pre).unwrap();
        let cancel_pre = Arc::new(AtomicBool::new(true));
        let hooks_pre = PipelineHooks::default().with_cancel(cancel_pre);
        let res_pre = extract_pgs_frames(&tools, &video, 0, &task_pre, &hooks_pre).unwrap();
        assert!(res_pre.cancelled);
        assert!(!task_pre.join("track.sup").exists());

        // 2) 提取 .sup 后取消：用 ProgressCallback 在 Extract 开始后置位取消，模拟“提取 .sup 完成后检测到取消”。
        let task_post = dir.join("task-post");
        std::fs::create_dir_all(&task_post).unwrap();
        let cancel_post = Arc::new(AtomicBool::new(false));
        let cancel_trigger = cancel_post.clone();
        let hooks_post = PipelineHooks::default()
            .with_cancel(cancel_post)
            .with_progress(move |_| {
                cancel_trigger.store(true, Ordering::Relaxed);
            });
        let res_post = extract_pgs_frames(&tools, &video, 0, &task_post, &hooks_post).unwrap();
        assert!(res_post.cancelled);
        assert!(task_post.join("track.sup").is_file());
        assert!(!task_post.join("frames").join("000001.jpg").exists());

        let _ = std::fs::remove_dir_all(&dir);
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
            subtitle_streams: Vec::new(),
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

    #[tokio::test]
    async fn failed_batch_emits_immediately_with_accumulated_tokens() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let dir =
            std::env::temp_dir().join(format!("ocr-pipeline-fail-event-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let frames_dir = dir.join("frames");
        std::fs::create_dir_all(&frames_dir).unwrap();

        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=5u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            img.save(dir.join(&rel)).unwrap();
            frames.push(FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: id as u64 * 1000 + 500,
                image: rel,
            });
        }
        let store = TaskStore::open(&dir).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 6000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            frames,
        );
        store.save_manifest(&manifest).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let req_seq = Arc::new(AtomicUsize::new(0));
        let first_ok_done = Arc::new(Notify::new());
        let fail_event_seen = Arc::new(Notify::new());

        let seq_srv = req_seq.clone();
        let first_ok_srv = first_ok_done.clone();
        let fail_seen_srv = fail_event_seen.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let seq_srv = seq_srv.clone();
                let first_ok_srv = first_ok_srv.clone();
                let fail_seen_srv = fail_seen_srv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let headers_end = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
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
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    while buf.len() < headers_end + len {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let idx = seq_srv.fetch_add(1, Ordering::SeqCst);
                    if idx == 1 {
                        // 等待首个成功批次累计到 token 后，再触发失败响应。
                        let _ =
                            tokio::time::timeout(Duration::from_secs(2), first_ok_srv.notified())
                                .await;
                        let body = r#"{"error":{"message":"invalid api key"}}"#;
                        let resp = format!(
                            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else {
                        if idx >= 2 {
                            // 后续并发批次阻塞至失败事件被回调立即收到，验证失败不等待全部调度结束。
                            let _ = tokio::time::timeout(
                                Duration::from_secs(2),
                                fail_seen_srv.notified(),
                            )
                            .await;
                        }
                        let content = serde_json::json!({
                            "items": [{ "id": 1, "zh": format!("行{idx}"), "en": "line" }]
                        })
                        .to_string();
                        let payload = serde_json::json!({
                            "choices": [{ "message": { "role": "assistant", "content": content } }],
                            "usage": { "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120 }
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                    let _ = stream.flush().await;
                });
            }
        });

        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let first_ok_cb = first_ok_done.clone();
        let fail_seen_cb = fail_event_seen.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
            if ev.stage == PipelineStage::Recognize && !ev.batch_failed && ev.tokens >= 120 {
                first_ok_cb.notify_waiters();
            }
            if ev.batch_failed {
                fail_seen_cb.notify_waiters();
            }
        });

        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(dir.join("out.srt")),
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 3,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let report = run_with(&cfg, hooks).await.expect("流水线应完成其余批次");
        server.abort();

        let captured = events.lock().unwrap();
        let failed_ev = captured
            .iter()
            .find(|ev| ev.batch_failed)
            .expect("应收到失败批次实时事件");
        assert!(
            failed_ev.tokens >= 120,
            "失败事件必须携带已累计 token，实际为 {}",
            failed_ev.tokens
        );
        assert_eq!(failed_ev.failed_batches, 1);
        assert_eq!(failed_ev.failed_batch_indices.len(), 1);
        assert_eq!(report.batch_errors, 1);
        assert_eq!(report.usage.total_tokens, 480);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dual_roi_resume_accumulates_progress_and_handles_missing_secondary_manifest() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir =
            std::env::temp_dir().join(format!("ocr-pipeline-dual-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let primary_frames_dir = dir.join("frames");
        let secondary_dir = dir.join("secondary");
        let secondary_frames_dir = secondary_dir.join("frames");
        std::fs::create_dir_all(&primary_frames_dir).unwrap();
        std::fs::create_dir_all(&secondary_frames_dir).unwrap();

        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let make_frames = |base_dir: &Path, count: u32, offset_ms: u64| -> Vec<FrameEntry> {
            (1..=count)
                .map(|id| {
                    let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
                    img.save(base_dir.join(&rel)).unwrap();
                    FrameEntry {
                        id,
                        start_ms: offset_ms + id as u64 * 1000,
                        end_ms: offset_ms + id as u64 * 1000 + 500,
                        image: rel,
                    }
                })
                .collect()
        };

        let video_meta = VideoMeta {
            path: dir.join("dummy.mp4"),
            width: 320,
            height: 240,
            duration_ms: 10_000,
            fps: 24.0,
            bit_depth: None,
            codec: None,
            pix_fmt: None,
            subtitle_streams: Vec::new(),
        };

        // 1) 主框 manifest 持久化双框配置（2 批），且已完成第 1 批；副框 manifest 已存在（1 批未完成）。
        let primary_store = TaskStore::open(&dir).unwrap();
        let primary_manifest = Manifest::new(
            video_meta.clone(),
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            make_frames(&dir, 2, 0),
        )
        .with_dual_roi(
            SubtitleAlignment::An1,
            Some(Roi::new(0.1, 0.05, 0.8, 0.1)),
            SubtitleAlignment::An9,
        );
        primary_store.save_manifest(&primary_manifest).unwrap();
        primary_store
            .append_result(&BatchRecord {
                batch_index: 0,
                first_id: 1,
                last_id: 1,
                mode: OcrMode::Bilingual,
                attempts: 1,
                items: vec![SubtitleItem {
                    id: 1,
                    zh: "主旧".into(),
                    en: String::new(),
                }],
            })
            .unwrap();

        let secondary_store = TaskStore::open(&secondary_dir).unwrap();
        let secondary_manifest = Manifest::new(
            video_meta.clone(),
            Roi::new(0.1, 0.05, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            make_frames(&secondary_dir, 1, 5000),
        );
        secondary_store.save_manifest(&secondary_manifest).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let headers_end = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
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
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    while buf.len() < headers_end + len {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let content = serde_json::json!({
                        "items": [{ "id": 1, "zh": "识别", "en": "ok" }]
                    })
                    .to_string();
                    let payload = serde_json::json!({
                        "choices": [{ "message": { "role": "assistant", "content": content } }],
                        "usage": { "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120 }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        let events = Arc::new(std::sync::Mutex::new(Vec::<ProgressEvent>::new()));
        let events_cb = events.clone();
        let hooks = PipelineHooks::default().with_progress(move |ev| {
            events_cb.lock().unwrap().push(ev.clone());
        });

        // 续跑配置不显式传 secondary_roi / alignment，应从主框 manifest.json 自动恢复。
        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(dir.join("out.srt")),
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 3,
                timeout_secs: 5,
                json_object: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let report = run_with(&cfg, hooks).await.expect("双框续跑应成功");
        server.abort();

        assert_eq!(report.batches_total, 3);
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(report.batches_run, 2);
        assert_eq!(report.usage.total_tokens, 240);
        assert_eq!(report.usage.prompt_tokens, 200);
        assert_eq!(report.usage.completion_tokens, 40);

        let srt = std::fs::read_to_string(dir.join("out.srt")).unwrap();
        assert!(srt.contains("{\\an1}主旧"), "主框位置标签应恢复：{srt}");
        assert!(srt.contains("{\\an9}识别"), "副框位置标签应恢复：{srt}");

        // 副框阶段所有进度事件必须在主框已完成基数上累加，绝不归零。
        {
            let captured = events.lock().unwrap();
            let after_primary = captured
                .iter()
                .skip_while(|e| e.batches_total == 2)
                .collect::<Vec<_>>();
            assert!(!after_primary.is_empty());
            for ev in &after_primary {
                assert!(
                    ev.batches_done >= 2 && ev.batches_total >= 2,
                    "副框进度不应归零：{ev:?}"
                );
                assert!(
                    ev.tokens >= 120 && ev.prompt_tokens >= 100 && ev.completion_tokens >= 20,
                    "副框 Token 不应归零：{ev:?}"
                );
            }
        }

        // 2) 当 secondary/manifest.json 缺失时，绝不应报「缺少 manifest.json」，应沿用主框 video.path + secondary_roi 走重抽帧路径。
        std::fs::remove_file(secondary_dir.join(crate::MANIFEST_FILE)).unwrap();
        // 故意不提供真实视频，验证不会报错为「续跑目录缺少 manifest.json」，而是进入视频探针/抽帧流程。
        let err = run_with(&cfg, PipelineHooks::default()).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains("续跑目录缺少 manifest.json"),
            "缺失副框 manifest 时不应按续跑缺文件报错，实际：{msg}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn low_rpm_pipeline_cancellation_stops_without_marking_batch_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir =
            std::env::temp_dir().join(format!("ocr-pipeline-rpm-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let frames_dir = dir.join("frames");
        std::fs::create_dir_all(&frames_dir).unwrap();

        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=4u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            img.save(dir.join(&rel)).unwrap();
            frames.push(FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: id as u64 * 1000 + 500,
                image: rel,
            });
        }
        let store = TaskStore::open(&dir).unwrap();
        let manifest = Manifest::new(
            VideoMeta {
                path: dir.join("dummy.mp4"),
                width: 320,
                height: 240,
                duration_ms: 5000,
                fps: 24.0,
                bit_depth: None,
                codec: None,
                pix_fmt: None,
                subtitle_streams: Vec::new(),
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            DedupMode::Iou,
            512,
            1,
            frames,
        );
        store.save_manifest(&manifest).unwrap();

        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hits_srv = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let headers_end = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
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
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    while buf.len() < headers_end + len {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let content = serde_json::json!({
                        "items": [{ "id": 1, "zh": "第一批", "en": "one" }]
                    })
                    .to_string();
                    let payload = serde_json::json!({
                        "choices": [{ "message": { "role": "assistant", "content": content } }],
                        "usage": { "prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60 }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_cb = cancel.clone();
        let hooks = PipelineHooks::default()
            .with_cancel(cancel)
            .with_progress(move |ev| {
                if ev.stage == PipelineStage::Recognize && ev.batches_done >= 1 {
                    cancel_cb.store(true, Ordering::Relaxed);
                }
            });

        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            output: Some(dir.join("out.srt")),
            api: crate::config::ApiConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-vl".into(),
                concurrency: 4,
                timeout_secs: 5,
                json_object: true,
                rpm: Some(1), // 60s 间隔
                ..Default::default()
            },
            ..Default::default()
        };

        let started = Instant::now();
        let report = run_with(&cfg, hooks).await.expect("低 RPM 取消不应报错");
        server.abort();

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "取消耗时过长：{:?}",
            started.elapsed()
        );
        assert!(report.cancelled);
        assert_eq!(report.batch_errors, 0, "取消不得被记为批次失败");
        assert!(report.failed_batch_indices.is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 1, "取消后不得继续发包");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
