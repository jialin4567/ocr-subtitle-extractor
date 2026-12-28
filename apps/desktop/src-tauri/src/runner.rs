//! 任务执行器：对接 `ocr_core::pipeline::run_with`，负责进度节流、日志、状态落库。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::dto::{
    ExportSettings, IpcError, LogPayload, OutputPolicy, PipelineReportDto, ProgressPayload,
    RegionPipelineReportDto, ResumableTaskDto, RunSettings, Settings, TaskDto, TaskProgress,
    TaskStatePayload, TaskStatus,
};
use crate::event_sink::EventSink;
use crate::state::{AppState, InterruptedFinish};
use ocr_core::config::{EndTimeMode, RunConfig};
use ocr_core::error::OcrError;
use ocr_core::pipeline::{
    count_valid_batches, PipelineHooks, PipelineStage, ProgressEvent, RegionKind,
    RegionPipelineReport,
};
use ocr_core::store::TaskStore;
use ocr_core::types::{
    normalize_region_name, normalize_style_rule, Manifest, RegionRole, Roi, SubtitleAlignment,
    SubtitleRegionConfig, MAX_SUBTITLE_REGIONS,
};

pub const EVENT_PROGRESS: &str = "task://progress";
pub const EVENT_LOG: &str = "task://log";
pub const EVENT_STATE: &str = "task://state";
/// 完整成功导出 SRT 后写入任务目录的白名单标记文件名。
pub const COMPLETED_MARKER: &str = ".completed";
/// 用户取消终态标记：存在此标记的任务重启后不再导入为可续跑任务。
pub const CANCELLED_MARKER: &str = ".cancelled";
/// 任务创建/启动时固化到任务目录的运行参数快照，重启续跑优先读取它。
pub const TASK_RUN_SETTINGS_FILE: &str = "task_run_settings.json";

const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "task".to_string()
    } else {
        trimmed.chars().take(80).collect()
    }
}

static TASK_SEQ: AtomicU64 = AtomicU64::new(0);

/// 新任务目录：`<root>/<毫秒时间戳>-<全局序号>-<视频名>`。
///
/// 时间戳在前保证按 `task_id` 字典序即入队顺序；全局序号消除同毫秒冲突。
pub fn task_dir_for(root: &Path, input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "task".into());
    let seq = TASK_SEQ.fetch_add(1, Ordering::Relaxed);
    root.join(format!("{:013}-{seq:06}-{}", now_ms(), sanitize(&stem)))
}

pub fn task_name(input: &Path) -> String {
    input
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "未命名".into())
}

/// 任务运行参数快照路径：`<task_dir>/task_run_settings.json`。
pub fn task_run_settings_path(task_dir: &Path) -> PathBuf {
    task_dir.join(TASK_RUN_SETTINGS_FILE)
}

/// 原子写入任务运行参数快照（临时文件 + fsync + rename）。
pub fn save_task_run_settings(task_dir: &Path, run: &RunSettings) -> Result<(), OcrError> {
    use std::io::Write as _;

    std::fs::create_dir_all(task_dir)
        .map_err(|e| OcrError::Store(format!("无法创建任务目录 {}：{e}", task_dir.display())))?;
    let path = task_run_settings_path(task_dir);
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = std::fs::File::create(&tmp)
            .map_err(|e| OcrError::Store(format!("写入 {} 失败：{e}", tmp.display())))?;
        serde_json::to_writer_pretty(&mut f, run)
            .map_err(|e| OcrError::Store(format!("序列化任务运行参数失败：{e}")))?;
        f.write_all(b"\n")
            .map_err(|e| OcrError::Store(format!("写入 {} 失败：{e}", tmp.display())))?;
        f.sync_all()
            .map_err(|e| OcrError::Store(format!("同步 {} 失败：{e}", tmp.display())))?;
    }
    std::fs::rename(&tmp, &path)
        .map_err(|e| OcrError::Store(format!("替换 {} 失败：{e}", path.display())))?;
    Ok(())
}

/// 读取任务运行参数快照；文件缺失或损坏时返回 `None`，由调用方回退 manifest。
pub fn load_task_run_settings(task_dir: &Path) -> Option<RunSettings> {
    let bytes = std::fs::read(task_run_settings_path(task_dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 旧任务缺少运行参数快照时，从 manifest 已有字段恢复，其余使用默认值。
pub fn run_settings_from_manifest(manifest: &Manifest) -> RunSettings {
    let mut run = RunSettings {
        mode: manifest.mode,
        target_language: manifest.target_language.clone(),
        fps: manifest.fps,
        dedup_mode: manifest.dedup_mode,
        stitch_width: manifest.stitch_width,
        batch_size: manifest.batch_size,
        ..RunSettings::default()
    };
    if let Some(enabled) = manifest.vad_enabled {
        run.vad.enabled = enabled;
    }
    if let Some(thresh) = manifest.pixel_diff_thresh {
        run.pixel_diff_thresh = thresh;
    }
    if let Some(min_duration) = manifest.min_duration_ms {
        run.min_duration_ms = min_duration;
    }
    if let Some(mode) = manifest.end_time_mode.as_deref() {
        run.end_time_mode = match mode {
            "last_frame" => EndTimeMode::LastFrame,
            "next_frame" => EndTimeMode::NextFrame,
            _ => run.end_time_mode,
        };
    }
    run
}

/// 由设置 + 单任务参数构造 core 配置；区域锚点转换失败时向上返回配置错误。
#[allow(clippy::too_many_arguments)]
pub fn build_run_config(
    input: Option<PathBuf>,
    roi: Option<ocr_core::types::Roi>,
    primary_alignment: ocr_core::types::SubtitleAlignment,
    secondary_roi: Option<ocr_core::types::Roi>,
    secondary_alignment: ocr_core::types::SubtitleAlignment,
    primary_wrap: ocr_core::types::SubtitleWrap,
    secondary_wrap: ocr_core::types::SubtitleWrap,
    regions: Vec<crate::dto::SubtitleRegionDto>,
    style_rule: Option<String>,
    run: &crate::dto::RunSettings,
    export: &crate::dto::ExportSettings,
    api: &crate::dto::ApiSettings,
    task_dir: Option<PathBuf>,
    resume_dir: Option<PathBuf>,
    output: Option<PathBuf>,
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
    pgs_subtitle_index: Option<usize>,
) -> Result<RunConfig, OcrError> {
    let normalized_style_rule =
        normalize_style_rule(style_rule.as_deref()).map_err(OcrError::Config)?;
    if !regions.is_empty() && normalized_style_rule.is_some() {
        return Err(OcrError::Config(
            "已提供 regions 时不得同时设置顶层 style_rule（请写入对应字幕区域）".into(),
        ));
    }
    let mut regions = regions
        .iter()
        .map(|region| {
            region.to_config_with_expand(
                f64::from(run.anchor_expand_x),
                f64::from(run.anchor_expand_y),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(style_rule) = normalized_style_rule {
        // 旧单框/双框请求的顶层规则只能映射到显式主 ROI 对应的首区域，避免被 core
        // `effective_regions()` 中固定的 `style_rule = None` 静默丢弃，或把副框
        // 当作首区域而丢失规则。`regions` 非空已在上方拒绝，此处必为空。
        let Some(primary_roi) = roi else {
            return Err(OcrError::Config(
                "顶层 style_rule 需要配合 roi（主字幕区域）使用，缺少可应用的旧主 ROI".into(),
            ));
        };
        if pgs_subtitle_index.is_some() {
            return Err(OcrError::Config(
                "PGS 任务不支持顶层 style_rule 视觉样式筛选规则".into(),
            ));
        }
        regions.push(SubtitleRegionConfig {
            slot: 1,
            roi: primary_roi,
            mode: Some(run.mode),
            alignment: primary_alignment,
            wrap: primary_wrap.clone(),
            anchor: None,
            style_rule: Some(style_rule),
            role: RegionRole::General,
            name: None,
        });
        if let Some(secondary_roi) = secondary_roi {
            regions.push(SubtitleRegionConfig {
                slot: (regions.len() + 1) as u8,
                roi: secondary_roi,
                mode: Some(run.mode),
                alignment: secondary_alignment,
                wrap: secondary_wrap.clone(),
                anchor: None,
                style_rule: None,
                role: RegionRole::General,
                name: None,
            });
        }
    }
    Ok(RunConfig {
        input,
        roi,
        primary_alignment,
        secondary_roi,
        secondary_alignment,
        primary_wrap,
        secondary_wrap,
        regions,
        mode: run.mode,
        target_language: run.target_language.clone(),
        fps: run.fps,
        text_det_dedup: run.text_det_dedup,
        pixel_diff_thresh: run.pixel_diff_thresh,
        min_duration_ms: run.min_duration_ms,
        end_time_mode: run.end_time_mode,
        min_gap_ms: run.min_gap_ms,
        anchor_expand_x: run.anchor_expand_x,
        anchor_expand_y: run.anchor_expand_y,
        dedup_mode: run.dedup_mode,
        dedup_iou_threshold: Some(run.iou_threshold),
        dedup_mad_threshold: Some(run.mad_threshold),
        stitch_width: run.stitch_width,
        batch_size: run.batch_size,
        export: export.mode,
        encoding: export.encoding,
        output,
        resume_dir,
        task_dir,
        api: api.to_api_config(),
        proxy_url: api.proxy_url_opt(),
        ffmpeg_path: ffmpeg,
        ffprobe_path: ffprobe,
        pgs_subtitle_index,
        dry_run: false,
        vad: run.vad.clone(),
        pre_ocr_filter: run.pre_ocr_filter.clone(),
    })
}

pub fn report_to_dto(report: &ocr_core::pipeline::PipelineReport) -> PipelineReportDto {
    PipelineReportDto {
        total_ms: report.total.as_millis() as u64,
        probe_ms: report.stages.probe.as_millis() as u64,
        extract_ms: report.stages.extract.as_millis() as u64,
        recognize_ms: report.stages.recognize.as_millis() as u64,
        export_ms: report.stages.export.as_millis() as u64,
        frames_extracted: report.frames_extracted,
        frames_kept: report.frames_kept,
        batches_total: report.batches_total,
        batches_skipped: report.batches_skipped,
        batches_run: report.batches_run,
        requests: report.requests,
        prompt_tokens: report.usage.prompt_tokens,
        completion_tokens: report.usage.completion_tokens,
        total_tokens: report.usage.total_tokens,
        failed_rows: report.failed_rows,
        items_parsed: report.items_parsed,
        segments_exported: report.segments_exported,
        output: report.output.as_ref().map(|p| p.display().to_string()),
        task_dir: report.task_dir.display().to_string(),
        cancelled: report.cancelled,
        batch_errors: report.batch_errors,
        failed_batch_indices: report.failed_batch_indices.clone(),
        regions: report.regions.iter().map(region_report_to_dto).collect(),
    }
}

fn region_report_to_dto(row: &RegionPipelineReport) -> RegionPipelineReportDto {
    RegionPipelineReportDto {
        slot: row.slot,
        kind: row.kind.as_str().to_string(),
        det_frames: row.det_frames,
        blank_frames_filtered: row.blank_frames_filtered,
        cloud_keyframes: row.cloud_keyframes,
        cloud_batches: row.cloud_batches,
        segments_exported: row.segments_exported,
        pre_ocr_mode: row.pre_ocr_mode.clone(),
        pre_ocr_filtered: row.pre_ocr_filtered,
        pre_ocr_would_filter: row.pre_ocr_would_filter,
        pre_ocr_visual_rescued: row.pre_ocr_visual_rescued,
        pre_ocr_weak_speech_rescued: row.pre_ocr_weak_speech_rescued,
        pre_ocr_box_visual_passed: row.pre_ocr_box_visual_passed,
        pre_ocr_box_visual_unknown: row.pre_ocr_box_visual_unknown,
        vad_gap_rescued_frames: row.vad_gap_rescued_frames,
        role: row.role,
        name: row.name.clone(),
    }
}

fn region_kind_label(kind: RegionKind) -> &'static str {
    match kind {
        RegionKind::Anchor => "字幕行",
        RegionKind::Box => "区域框",
    }
}

/// 区域日志展示标签：默认保持旧格式；有角色或自定义名称时追加括号标签。
fn format_region_display_tag(kind: RegionKind, role: RegionRole, name: Option<&str>) -> String {
    let kind_label = region_kind_label(kind);
    let role_short = role.short_label();
    let name = normalize_region_name(name);
    match (name.as_deref(), role_short) {
        (Some(name), None) => format!("{kind_label}（{name}）"),
        (Some(name), Some(role_short)) if name.contains(role_short) => {
            format!("{kind_label}（{name}）")
        }
        (Some(name), Some(role_short)) => format!("{kind_label}（{role_short} · {name}）"),
        (None, Some(role_short)) => format!("{kind_label}（{role_short}）"),
        (None, None) => kind_label.to_string(),
    }
}

fn format_roi_brief(roi: &Roi) -> String {
    format!(
        "x={:.3} y={:.3} w={:.3} h={:.3}",
        roi.x, roi.y, roi.w, roi.h
    )
}

#[derive(Debug, Clone, PartialEq)]
struct LoggedRegionContext {
    pgs_subtitle_index: Option<usize>,
    regions: Vec<SubtitleRegionConfig>,
}

fn resolve_task_dir_for_log(cfg: &RunConfig) -> Option<PathBuf> {
    cfg.resume_dir.clone().or_else(|| cfg.task_dir.clone())
}

fn load_primary_manifest_for_log(cfg: &RunConfig) -> Option<Manifest> {
    cfg.resume_dir.as_ref()?;
    let dir = resolve_task_dir_for_log(cfg)?;
    let store = TaskStore::open(&dir).ok()?;
    if !store.has_manifest() {
        return None;
    }
    store.load_manifest().ok()
}

/// 按槽位查找本次请求的区域名称，避免请求区域顺序变化造成错配。
fn requested_region_name_for_slot(cfg: &RunConfig, slot: u8) -> Option<String> {
    cfg.regions
        .iter()
        .find(|requested| requested.slot == slot)
        .and_then(|requested| normalize_region_name(requested.name.as_deref()))
}

/// 与 core `resolve_effective_regions` 对齐：续跑时优先主 manifest 的显式 `regions`，
/// 否则回退主 manifest ROI + 显式/主 manifest `secondary_roi` + 已有 `secondary/manifest.json`。
fn resolve_resume_log_regions(
    cfg: &RunConfig,
    manifest: &Manifest,
    task_dir: &Path,
) -> Vec<SubtitleRegionConfig> {
    if !manifest.regions.is_empty() {
        let mut regions: Vec<_> = manifest
            .regions
            .iter()
            .take(MAX_SUBTITLE_REGIONS)
            .cloned()
            .collect();
        for region in regions.iter_mut() {
            // role 以冻结清单为准；若本次显式提交了名称则沿用归一化后的请求名称。
            region.name = normalize_region_name(region.name.as_deref());
            if let Some(requested_name) = requested_region_name_for_slot(cfg, region.slot) {
                region.name = Some(requested_name);
            }
        }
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
    let primary_style = normalize_style_rule(manifest.effective_style_rule.as_deref())
        .ok()
        .flatten();
    let primary_name = requested_region_name_for_slot(cfg, 1);
    let mut regions = vec![SubtitleRegionConfig {
        slot: 1,
        roi: primary_roi,
        mode: Some(manifest.mode),
        alignment: primary_alignment,
        wrap: primary_wrap,
        anchor: None,
        style_rule: primary_style,
        role: RegionRole::General,
        name: primary_name,
    }];

    let secondary_dir = task_dir.join("secondary");
    let has_secondary_manifest = secondary_dir.join(ocr_core::MANIFEST_FILE).is_file();
    let secondary_manifest = if has_secondary_manifest {
        TaskStore::open(&secondary_dir)
            .ok()
            .and_then(|store| store.load_manifest().ok())
    } else {
        None
    };
    let secondary_roi = cfg.secondary_roi.or(manifest.secondary_roi);
    if secondary_roi.is_some() || has_secondary_manifest {
        let roi = secondary_roi
            .or_else(|| secondary_manifest.as_ref().map(|m| m.roi))
            .unwrap_or(primary_roi);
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
        let secondary_style = secondary_manifest.as_ref().and_then(|m| {
            normalize_style_rule(m.effective_style_rule.as_deref())
                .ok()
                .flatten()
        });
        let secondary_name = requested_region_name_for_slot(cfg, 2);
        regions.push(SubtitleRegionConfig {
            slot: (regions.len() + 1) as u8,
            roi,
            mode: Some(manifest.mode),
            alignment,
            wrap,
            anchor: None,
            style_rule: secondary_style,
            role: RegionRole::General,
            name: secondary_name,
        });
    }
    regions
}

fn resolve_logged_region_context(cfg: &RunConfig) -> LoggedRegionContext {
    let resuming = cfg.resume_dir.is_some();
    let primary_manifest = load_primary_manifest_for_log(cfg);
    let pgs_subtitle_index = cfg
        .pgs_subtitle_index
        .or_else(|| primary_manifest.as_ref().and_then(|m| m.pgs_subtitle_index));
    let regions = if !cfg.regions.is_empty() {
        cfg.regions
            .iter()
            .take(MAX_SUBTITLE_REGIONS)
            .cloned()
            .collect()
    } else if !resuming {
        cfg.effective_regions()
    } else if let Some(manifest) = &primary_manifest {
        let task_dir = resolve_task_dir_for_log(cfg).unwrap_or_default();
        resolve_resume_log_regions(cfg, manifest, &task_dir)
    } else {
        cfg.effective_regions()
    };
    LoggedRegionContext {
        pgs_subtitle_index,
        regions,
    }
}

fn format_region_start_summary_for_context(ctx: &LoggedRegionContext) -> String {
    if ctx.pgs_subtitle_index.is_some() {
        return "框区：PGS 直出模式，不启用主/副框区".to_string();
    }
    if ctx.regions.is_empty() {
        return "框区：未启用任何字幕区域".to_string();
    }
    let items: Vec<String> = ctx
        .regions
        .iter()
        .map(|region| {
            let kind = if region.anchor.is_some() {
                RegionKind::Anchor
            } else {
                RegionKind::Box
            };
            format!(
                "#{} {}（{}）",
                region.slot,
                format_region_display_tag(kind, region.role, region.name.as_deref()),
                format_roi_brief(&region.roi)
            )
        })
        .collect();
    format!(
        "框区：共 {} 个区域：{}",
        ctx.regions.len(),
        items.join("；")
    )
}

/// 任务开始时的有效区域摘要：PGS 判定（含续跑主 manifest）与有效区域来源均与 core 对齐，
/// 兼容旧单/双框、旧续跑 secondary manifest 与 1~6 个混合区域。
pub fn format_region_start_summary(cfg: &RunConfig) -> String {
    format_region_start_summary_for_context(&resolve_logged_region_context(cfg))
}

fn format_region_metrics(region: &RegionPipelineReport) -> String {
    format!(
        "本地检测 {} 帧，空框拦截 {} 帧，云端识别关键帧总数 {} 帧 / 计划批次 {} 批，产出字幕 {} 条",
        region.det_frames,
        region.blank_frames_filtered,
        region.cloud_keyframes,
        region.cloud_batches,
        region.segments_exported
    )
}

/// 单个区域诊断摘要：编号/类型、本地检测帧、空框拦截、云端关键帧总量/计划批次、产出条数；
/// 非 `Off` 前置过滤模式且有统计时追加过滤诊断。
pub fn format_region_report_line(region: &RegionPipelineReport) -> String {
    let mut line = format!(
        "按区域诊断 #{} {}：{}",
        region.slot,
        format_region_display_tag(region.kind, region.role, region.name.as_deref()),
        format_region_metrics(region)
    );
    let uses_visual_gate = region.kind == RegionKind::Box || region.role.skips_speech_vad();
    if uses_visual_gate {
        match region.pre_ocr_mode.as_str() {
            "observe"
                if region.pre_ocr_would_filter > 0
                    || region.pre_ocr_box_visual_passed > 0
                    || region.pre_ocr_box_visual_unknown > 0 =>
            {
                line.push_str(&format!(
                    "，视觉观察可拦截 {} 帧（视觉通过 {} / 视觉未知放行 {}）",
                    region.pre_ocr_would_filter,
                    region.pre_ocr_box_visual_passed,
                    region.pre_ocr_box_visual_unknown
                ));
            }
            "enforce"
                if region.pre_ocr_filtered > 0
                    || region.pre_ocr_box_visual_passed > 0
                    || region.pre_ocr_box_visual_unknown > 0 =>
            {
                line.push_str(&format!(
                    "，视觉拦截 {} 帧（视觉通过 {} / 视觉未知放行 {}）",
                    region.pre_ocr_filtered,
                    region.pre_ocr_box_visual_passed,
                    region.pre_ocr_box_visual_unknown
                ));
            }
            // `off` / 空串（旧 JSON）及零统计保持既有文案完全不变。
            _ => {}
        }
    } else {
        match region.pre_ocr_mode.as_str() {
            "observe"
                if region.pre_ocr_would_filter > 0
                    || region.pre_ocr_visual_rescued > 0
                    || region.pre_ocr_weak_speech_rescued > 0 =>
            {
                line.push_str(&format!(
                    "，前置观察可拦截 {} 帧（视觉豁免 {} / 弱人声豁免 {}）",
                    region.pre_ocr_would_filter,
                    region.pre_ocr_visual_rescued,
                    region.pre_ocr_weak_speech_rescued
                ));
            }
            "enforce"
                if region.pre_ocr_filtered > 0
                    || region.pre_ocr_visual_rescued > 0
                    || region.pre_ocr_weak_speech_rescued > 0 =>
            {
                line.push_str(&format!(
                    "，静音拦截 {} 帧（视觉豁免 {} / 弱人声豁免 {}）",
                    region.pre_ocr_filtered,
                    region.pre_ocr_visual_rescued,
                    region.pre_ocr_weak_speech_rescued
                ));
            }
            // `off` / 空串（旧 JSON）及零统计保持既有文案完全不变。
            _ => {}
        }
    }
    line
}

/// 逐区域诊断摘要行；PGS 直出模式使用 PGS 专用标签且不显示框区类型。
pub fn format_region_report_lines_for(
    regions: &[RegionPipelineReport],
    pgs_subtitle_index: Option<usize>,
) -> Vec<String> {
    if let Some(index) = pgs_subtitle_index {
        regions
            .iter()
            .map(|region| {
                format!(
                    "按区域诊断 PGS 轨 #{}（统计槽位 #{}）：{}",
                    index,
                    region.slot,
                    format_region_metrics(region)
                )
            })
            .collect()
    } else {
        regions.iter().map(format_region_report_line).collect()
    }
}

/// 逐区域诊断摘要行（空列表返回空；非 PGS 模式）。
pub fn format_region_report_lines(regions: &[RegionPipelineReport]) -> Vec<String> {
    format_region_report_lines_for(regions, None)
}

fn status_for_stage(stage: PipelineStage) -> TaskStatus {
    match stage {
        PipelineStage::Probe => TaskStatus::Probing,
        PipelineStage::Extract => TaskStatus::Extracting,
        PipelineStage::Recognize | PipelineStage::Export => TaskStatus::Recognizing,
        PipelineStage::Done => TaskStatus::Done,
    }
}

/// 进度节流：阶段变化或距上次 ≥200ms 才推送；首事件必定推送。
#[derive(Debug, Default)]
struct Throttle {
    first: bool,
    last: Option<Instant>,
    stage: Option<String>,
}

impl Throttle {
    fn new() -> Self {
        Self {
            first: true,
            last: None,
            stage: None,
        }
    }

    fn check(&mut self, stage: &str) -> bool {
        let now = Instant::now();
        let stage_changed = self.stage.as_deref() != Some(stage);
        let elapsed = self
            .last
            .map(|last| now.duration_since(last) >= PROGRESS_INTERVAL)
            .unwrap_or(true);
        if self.first || stage_changed || elapsed {
            self.first = false;
            self.last = Some(now);
            self.stage = Some(stage.to_string());
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ResumableProgressSummary {
    batches_done: usize,
    batches_total: usize,
    frames_kept: usize,
    incomplete: bool,
}

fn summarize_resumable_dir(
    dir: &Path,
    manifest: &ocr_core::types::Manifest,
) -> ResumableProgressSummary {
    let Ok(store) = TaskStore::open(dir) else {
        return ResumableProgressSummary {
            batches_done: 0,
            batches_total: 0,
            frames_kept: 0,
            incomplete: false,
        };
    };
    let records = store.load_results().map(|(r, _)| r).unwrap_or_default();
    let batch_size = manifest.batch_size.max(1) as usize;
    let primary_frames = manifest.frames.len();
    let primary_total = primary_frames.div_ceil(batch_size);
    // 与 ocr-core 续跑判定完全一致：模式/items/首尾 id 均匹配才算已完成。
    let primary_done = count_valid_batches(manifest, &records);

    let secondary_dir = dir.join("secondary");
    let has_secondary_manifest = secondary_dir.join(ocr_core::MANIFEST_FILE).is_file();
    let is_dual = manifest.pgs_subtitle_index.is_none()
        && (manifest.secondary_roi.is_some() || has_secondary_manifest);

    if !is_dual {
        return ResumableProgressSummary {
            batches_done: primary_done,
            batches_total: primary_total,
            frames_kept: primary_frames,
            incomplete: primary_frames > 0 && primary_done < primary_total,
        };
    }

    if has_secondary_manifest {
        if let Ok(sec_store) = TaskStore::open(&secondary_dir) {
            if let Ok(sec_manifest) = sec_store.load_manifest() {
                let sec_records = sec_store.load_results().map(|(r, _)| r).unwrap_or_default();
                let sec_batch_size = sec_manifest.batch_size.max(1) as usize;
                let sec_frames = sec_manifest.frames.len();
                let sec_total = sec_frames.div_ceil(sec_batch_size);
                let sec_done = count_valid_batches(&sec_manifest, &sec_records);

                let total_frames = primary_frames + sec_frames;
                let primary_incomplete = primary_frames > 0 && primary_done < primary_total;
                let secondary_incomplete = sec_frames > 0 && sec_done < sec_total;
                return ResumableProgressSummary {
                    batches_done: primary_done + sec_done,
                    batches_total: primary_total + sec_total,
                    frames_kept: total_frames,
                    incomplete: total_frames > 0 && (primary_incomplete || secondary_incomplete),
                };
            }
        }
    }

    // 双框任务但副框尚未写出 manifest.json：副框尚未完成抽帧/识别，仍需出现在可续跑列表中。
    ResumableProgressSummary {
        batches_done: primary_done,
        batches_total: primary_total,
        frames_kept: primary_frames,
        incomplete: true,
    }
}

#[cfg(test)]
static FAIL_CANCELLED_MARKER_DIRS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<PathBuf>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
static FAIL_PROBE_CANCELLED_DIRS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<PathBuf>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn set_fail_cancelled_marker_dir(dir: &Path, fail: bool) {
    let norm = crate::state::normalize_dir_path(dir);
    let set = FAIL_CANCELLED_MARKER_DIRS.get_or_init(|| std::sync::Mutex::new(Default::default()));
    let mut guard = set.lock().unwrap();
    if fail {
        guard.insert(norm);
    } else {
        guard.remove(&norm);
    }
}

#[cfg(test)]
fn should_fail_cancelled_marker(dir: &Path) -> bool {
    let norm = crate::state::normalize_dir_path(dir);
    FAIL_CANCELLED_MARKER_DIRS
        .get_or_init(|| std::sync::Mutex::new(Default::default()))
        .lock()
        .unwrap()
        .contains(&norm)
}

#[cfg(test)]
fn set_fail_probe_cancelled_dir(dir: &Path, fail: bool) {
    let norm = crate::state::normalize_dir_path(dir);
    let set = FAIL_PROBE_CANCELLED_DIRS.get_or_init(|| std::sync::Mutex::new(Default::default()));
    let mut guard = set.lock().unwrap();
    if fail {
        guard.insert(norm);
    } else {
        guard.remove(&norm);
    }
}

#[cfg(test)]
fn should_fail_probe_cancelled_dir(dir: &Path) -> bool {
    let norm = crate::state::normalize_dir_path(dir);
    FAIL_PROBE_CANCELLED_DIRS
        .get_or_init(|| std::sync::Mutex::new(Default::default()))
        .lock()
        .unwrap()
        .contains(&norm)
}

/// 探测任务目录是否存在且为目录：仅 `NotFound` 视为未创建（返回 `Ok(false)`），
/// `PermissionDenied` 等探测错误直接向上返回 `Err`。
pub(crate) fn probe_cancelled_dir(task_dir: &Path) -> std::io::Result<bool> {
    if task_dir.as_os_str().is_empty() {
        return Ok(false);
    }
    #[cfg(test)]
    if should_fail_probe_cancelled_dir(task_dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "injected task_dir metadata permission denied",
        ));
    }
    match std::fs::metadata(task_dir) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// 仅在任务目录真实存在时写入 `.cancelled` 标记；绝不伪造不存在的等待目录，也保留全部产物。
pub fn write_cancelled_marker(task_dir: &Path) -> std::io::Result<()> {
    if !probe_cancelled_dir(task_dir)? {
        return Ok(());
    }
    #[cfg(test)]
    if should_fail_cancelled_marker(task_dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "injected write_cancelled_marker permission denied",
        ));
    }
    std::fs::write(task_dir.join(CANCELLED_MARKER), b"cancelled\n")
}

/// 扫描任务根目录，读取 manifest + results 还原已暂停/部分失败任务的批进度。
pub fn read_resumable(tasks_root: &Path) -> Vec<ResumableTaskDto> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(tasks_root) else {
        return out;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir()
            || dir.join(COMPLETED_MARKER).is_file()
            || dir.join(CANCELLED_MARKER).is_file()
        {
            continue;
        }
        let Ok(store) = TaskStore::open(&dir) else {
            continue;
        };
        if !store.has_manifest() {
            continue;
        }
        let Ok(manifest) = store.load_manifest() else {
            continue;
        };
        let summary = summarize_resumable_dir(&dir, &manifest);
        if !summary.incomplete {
            continue;
        }
        let secondary_roi = manifest
            .secondary_roi
            .map(crate::dto::RoiDto::from)
            .or_else(|| {
                let sec_dir = dir.join("secondary");
                sec_dir
                    .join(ocr_core::MANIFEST_FILE)
                    .is_file()
                    .then(|| TaskStore::open(&sec_dir).ok())
                    .flatten()
                    .and_then(|s| s.load_manifest().ok())
                    .map(|m| crate::dto::RoiDto::from(m.roi))
            });
        let name = manifest
            .video
            .path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| {
                dir.file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default()
            });
        // 优先加载任务创建/启动时固化的运行参数快照；旧任务回退 manifest 字段。
        let run =
            load_task_run_settings(&dir).unwrap_or_else(|| run_settings_from_manifest(&manifest));
        out.push(ResumableTaskDto {
            task_id: dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            task_dir: dir.display().to_string(),
            video_path: manifest.video.path.display().to_string(),
            name,
            mode: manifest.mode,
            target_language: manifest.target_language.clone(),
            primary_alignment: manifest.primary_alignment,
            secondary_roi,
            secondary_alignment: manifest.secondary_alignment,
            primary_wrap: manifest.primary_wrap.clone(),
            secondary_wrap: manifest.secondary_wrap.clone(),
            regions: manifest
                .regions
                .iter()
                .map(crate::dto::SubtitleRegionDto::from_config)
                .collect(),
            pgs_subtitle_index: manifest.pgs_subtitle_index,
            run,
            batches_done: summary.batches_done,
            batches_total: summary.batches_total,
            frames_kept: summary.frames_kept,
            status: TaskStatus::Paused,
        });
    }
    out.sort_by(|a, b| a.task_dir.cmp(&b.task_dir));
    out
}

/// 把可续跑扫描结果还原为内存队列任务（`list_resumable_tasks` 与单测共用）。
pub fn task_from_resumable(item: &ResumableTaskDto) -> TaskDto {
    TaskDto {
        task_id: item.task_id.clone(),
        path: item.video_path.clone(),
        name: item.name.clone(),
        status: TaskStatus::Paused,
        task_dir: item.task_dir.clone(),
        roi: None,
        primary_alignment: item.primary_alignment,
        secondary_roi: item.secondary_roi.clone(),
        secondary_alignment: item.secondary_alignment,
        primary_wrap: item.primary_wrap.clone(),
        secondary_wrap: item.secondary_wrap.clone(),
        regions: item.regions.clone(),
        style_rule: None,
        pgs_subtitle_index: item.pgs_subtitle_index,
        run: item.run.clone(),
        export: ExportSettings::default(),
        progress: TaskProgress {
            frames_extracted: 0,
            frames_kept: item.frames_kept as u64,
            batches_done: item.batches_done,
            batches_total: item.batches_total,
            tokens: 0,
            resumed_from: (item.batches_done > 0).then_some(item.batches_done),
            ..Default::default()
        },
        aspect_deviation_percent: None,
        srt_path: None,
        subtitle_count: None,
        failed_rows: None,
        batch_errors: None,
        error: None,
        resumable: true,
        cancelling: false,
        state_seq: 0,
    }
}

/// 队列调度：空闲且允许自动推进时，串行启动下一条等待任务。
/// 任务结束（完成/失败/暂停）后由 `run_task` 再次调用，实现自动推进。
pub fn pump(events: &Arc<dyn EventSink>, state: &Arc<AppState>) {
    loop {
        let Some((task, run_id)) = state.claim_next_waiting() else {
            return;
        };
        let settings = state.settings_snapshot();
        let prepared = cfg_for_queued_task(&task, &settings).and_then(|cfg| {
            save_task_run_settings(Path::new(&task.task_dir), &task.run)?;
            Ok(cfg)
        });
        let cfg = match prepared {
            Ok(cfg) => cfg,
            Err(err) => {
                let ipc = IpcError::from(err);
                let applied = state.finish_with_error_if(&task.task_id, run_id, ipc.clone());
                // 配置失败不得留下卡死的 active：先按代次释放槽位，再对外发终态事件并继续调度。
                let cleared = state.clear_active_if(&task.task_id, run_id);
                if applied {
                    log(
                        events,
                        state,
                        "error",
                        Some(&task.task_id),
                        Some("task"),
                        &format!("任务配置无效：{ipc}"),
                    );
                    emit_state(events, state, &task.task_id);
                }
                if !cleared {
                    return;
                }
                continue;
            }
        };
        // 认领即进入 probing：立即推送状态，避免前端在首个进度事件前一直显示「等待」。
        emit_state(events, state, &task.task_id);
        let events2 = events.clone();
        let state2 = state.clone();
        let id = task.task_id.clone();
        tauri::async_runtime::spawn(async move {
            run_task(events2, state2, id, run_id, cfg).await;
        });
        return;
    }
}

/// 队列任务配置：任务目录已有完整 manifest 即走断点续跑。
///
/// 重启恢复任务可能没有 ROI；只有 manifest 存在时 `resume_dir` 才能让
/// `RunConfig::validate` 跳过 input/roi 校验，因此这里必须以磁盘状态为准。
pub fn cfg_for_queued_task(task: &TaskDto, settings: &Settings) -> Result<RunConfig, OcrError> {
    let has_manifest = Path::new(&task.task_dir)
        .join(ocr_core::MANIFEST_FILE)
        .is_file();
    cfg_from_task(task, settings, has_manifest)
}

/// 单次执行收尾的发布计划：状态迁移已完成，等 `active` 按代次释放后再统一写日志与发事件。
struct RunTerminalPlan {
    logs: Vec<(&'static str, String)>,
    state_payload: TaskStatePayload,
    progress_payload: Option<ProgressPayload>,
}

/// 在后台任务中执行一次流水线：先按代次释放 `active` 槽位，再对外发终态/暂停事件。
pub async fn run_task(
    events: Arc<dyn EventSink>,
    state: Arc<AppState>,
    task_id: String,
    run_id: u64,
    cfg: RunConfig,
) {
    let terminal = run_task_inner(&events, &state, &task_id, run_id, cfg).await;
    // 旧执行器（暂停后已继续）不得清空新执行器的 active，也不得重复推进队列。
    let cleared = state.clear_active_if(&task_id, run_id);
    if cleared {
        if let Some(plan) = terminal {
            publish_terminal_plan(&events, &state, &task_id, &plan);
        }
        pump(&events, &state);
    }
}

fn publish_terminal_plan(
    events: &Arc<dyn EventSink>,
    state: &AppState,
    task_id: &str,
    plan: &RunTerminalPlan,
) {
    for (level, text) in &plan.logs {
        log(events, state, level, Some(task_id), Some("task"), text);
    }
    events.emit_state(&plan.state_payload);
    if let Some(progress) = &plan.progress_payload {
        events.emit_progress(progress);
    }
}

/// 中断收尾的发布计划：按状态机统一裁决落为 `Cancelled` 或 `Paused`。
fn finish_interrupted_plan(
    state: &AppState,
    task_id: &str,
    run_id: u64,
) -> Option<RunTerminalPlan> {
    let outcome = state.finish_interrupted_if(task_id, run_id)?;
    let task = state.task(task_id)?;
    let (level, message) = match outcome {
        InterruptedFinish::Cancelled => (
            "info",
            "任务已取消：已保留任务记录与磁盘产物供诊断追溯（不写完成标记）",
        ),
        InterruptedFinish::Paused => ("info", "任务已暂停：已保留断点，可随时继续"),
    };
    let mut logs = vec![(level, message.to_string())];
    if task.status == TaskStatus::Cancelled {
        if let Some(err) = &task.error {
            logs.push(("error", format!("写入取消标记失败：{err}")));
        }
    }
    Some(RunTerminalPlan {
        logs,
        state_payload: state_payload_for_task(&task, None),
        progress_payload: None,
    })
}

/// 失败/配置错误收尾的发布计划：统一经状态机裁决，并遵循既有 `Cancel > Pause` 意图。
fn finish_error_plan(
    state: &AppState,
    task_id: &str,
    run_id: u64,
    ipc: IpcError,
) -> Option<RunTerminalPlan> {
    if !state.finish_with_error_if(task_id, run_id, ipc.clone()) {
        return None;
    }
    let _ = state.take_cancel_intent(task_id);
    let task = state.task(task_id)?;
    let (level, text) = match task.status {
        TaskStatus::Cancelled => (
            "info",
            "任务已取消：已保留任务记录与磁盘产物供诊断追溯（不写完成标记）".to_string(),
        ),
        TaskStatus::Paused => ("info", "任务已暂停：已保留断点，可随时继续".to_string()),
        _ => ("error", format!("执行失败：{ipc}")),
    };
    let mut logs = vec![(level, text)];
    if task.status == TaskStatus::Cancelled {
        if let Some(err) = &task.error {
            logs.push(("error", format!("写入取消标记失败：{err}")));
        }
    }
    Some(RunTerminalPlan {
        logs,
        state_payload: state_payload_for_task(&task, None),
        progress_payload: None,
    })
}

async fn run_task_inner(
    events: &Arc<dyn EventSink>,
    state: &Arc<AppState>,
    task_id: &str,
    run_id: u64,
    cfg: RunConfig,
) -> Option<RunTerminalPlan> {
    let cancel = state.cancel_flag(task_id)?;
    // 认领后、真正执行前被暂停/取消：按控制意图落态，保留断点或取消记录。
    if cancel.load(Ordering::SeqCst) {
        return finish_interrupted_plan(state, task_id, run_id);
    }
    let _permit = state.queue.clone().acquire_owned().await.ok()?;
    // 等信号量期间可能已被暂停/继续（run_id 变化）：取消或过期都不再执行。
    if cancel.load(Ordering::SeqCst) || state.run_id(task_id) != Some(run_id) {
        if state.run_id(task_id) == Some(run_id) {
            return finish_interrupted_plan(state, task_id, run_id);
        }
        return None;
    }

    let resume_from = cfg.resume_dir.as_ref().and_then(|dir| {
        let store = TaskStore::open(dir).ok()?;
        let manifest = store.load_manifest().ok()?;
        Some(summarize_resumable_dir(dir, &manifest).batches_done)
    });
    if let Some(n) = resume_from {
        state.update_task_if(task_id, run_id, |t| t.progress.resumed_from = Some(n));
    }
    let resumed_from = resume_from.unwrap_or(0);
    let resumed_opt = (resumed_from > 0).then_some(resumed_from);

    let model = cfg.api.model.clone();
    let model_for_events = model.clone();
    let throttle = Arc::new(Mutex::new(Throttle::new()));
    let last_decoder = Arc::new(Mutex::new(None::<String>));
    let last_status = Arc::new(Mutex::new(None::<TaskStatus>));
    let progress_events = events.clone();
    let progress_state = state.clone();
    let progress_task = task_id.to_string();
    let progress_cancel = cancel.clone();
    let hooks = PipelineHooks {
        progress: Some(Arc::new(move |ev: &ProgressEvent| {
            // 暂停后、或任务已被移除/继续（run_id 变化）时，旧执行器不得再改状态或发事件。
            if progress_cancel.load(Ordering::SeqCst)
                || progress_state.run_id(&progress_task) != Some(run_id)
            {
                return;
            }
            let stage = ev.stage.as_str();
            let decoder = {
                let mut last = last_decoder.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(value) = &ev.decoder {
                    *last = Some(value.clone());
                }
                last.clone()
            };
            progress_state.update_progress_if(
                &progress_task,
                run_id,
                TaskProgress {
                    frames_extracted: ev.frames_extracted,
                    frames_kept: ev.frames_kept as u64,
                    batches_done: ev.batches_done,
                    batches_total: ev.batches_total,
                    tokens: ev.tokens,
                    prompt_tokens: ev.prompt_tokens,
                    completion_tokens: ev.completion_tokens,
                    resumed_from: resumed_opt,
                    failed_batches: ev.failed_batches,
                    failed_batch_indices: ev.failed_batch_indices.clone(),
                    model: Some(model_for_events.clone()),
                    decoder: decoder.clone(),
                },
            );
            // 阶段切换立即同步状态，避免前端在「等待」上停留。
            if ev.stage != PipelineStage::Done {
                let status = status_for_stage(ev.stage);
                progress_state.set_status_if(&progress_task, run_id, status);
                let changed = {
                    let mut last = last_status.lock().unwrap_or_else(|e| e.into_inner());
                    if *last != Some(status) {
                        *last = Some(status);
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    emit_state(&progress_events, &progress_state, &progress_task);
                }
            }
            // 结构化实时日志：阶段摘要 + 每批完成/失败/重试。
            if let Some(message) = &ev.message {
                let level = if ev.batch_failed { "error" } else { "info" };
                log(
                    &progress_events,
                    &progress_state,
                    level,
                    Some(&progress_task),
                    Some(stage),
                    message,
                );
                if let Some(index) = ev.batch_index.filter(|_| !ev.batch_failed) {
                    let requests = ev.batch_requests.unwrap_or(1);
                    let splits = ev.batch_splits.unwrap_or(0);
                    let retries = ev.batch_retries.unwrap_or(0);
                    if splits > 0 || retries > 0 || requests > 1 {
                        let mut reasons = Vec::new();
                        if splits > 0 {
                            reasons.push(format!("拆批 {splits} 次"));
                        }
                        if retries > 0 {
                            reasons.push(format!("重试 {retries} 次"));
                        }
                        let detail = if reasons.is_empty() {
                            format!("{requests} 次请求")
                        } else {
                            format!("{requests} 次请求（{}）", reasons.join("，"))
                        };
                        log(
                            &progress_events,
                            &progress_state,
                            "warn",
                            Some(&progress_task),
                            Some(stage),
                            &format!("recognize 批次 #{} 经 {detail} 成功", index + 1),
                        );
                    }
                }
            }
            let emit = throttle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .check(stage);
            if emit {
                let payload_status = if ev.stage == PipelineStage::Done {
                    if ev.failed_batches > 0 {
                        TaskStatus::Partial
                    } else {
                        TaskStatus::Done
                    }
                } else {
                    status_for_stage(ev.stage)
                };
                let payload = ProgressPayload {
                    task_id: progress_task.clone(),
                    stage: stage.to_string(),
                    status: payload_status,
                    frames_extracted: ev.frames_extracted,
                    frames_kept: ev.frames_kept as u64,
                    batches_done: ev.batches_done,
                    batches_total: ev.batches_total,
                    tokens: ev.tokens,
                    prompt_tokens: ev.prompt_tokens,
                    completion_tokens: ev.completion_tokens,
                    resumed_from: resumed_opt,
                    message: ev.message.clone(),
                    failed_batches: ev.failed_batches,
                    failed_batch_indices: ev.failed_batch_indices.clone(),
                    model: Some(model_for_events.clone()),
                    decoder,
                };
                progress_events.emit_progress(&payload);
            }
        })),
        cancel: Some(cancel),
    };

    if state.run_id(task_id) != Some(run_id) {
        return None;
    }
    let video_name = state
        .task(task_id)
        .map(|t| t.name)
        .unwrap_or_else(|| task_id.to_string());
    let decode_plan = ocr_core::ffmpeg::HwAccel::candidates()
        .iter()
        .map(|hw| hw.label())
        .collect::<Vec<_>>()
        .join(" → ");
    let region_ctx = resolve_logged_region_context(&cfg);
    if let Some(index) = region_ctx.pgs_subtitle_index {
        log(
            events,
            state,
            "info",
            Some(task_id),
            Some("task"),
            &format!(
                "开始执行：{video_name}，模型 {model}，使用内封 PGS 字幕轨 #{index} 直出 OCR（免视频抽帧）"
            ),
        );
    } else {
        log(
            events,
            state,
            "info",
            Some(task_id),
            Some("task"),
            &format!("开始执行：{video_name}，模型 {model}，解码器策略 {decode_plan}"),
        );
    }
    if resumed_from > 0 {
        log(
            events,
            state,
            "info",
            Some(task_id),
            Some("task"),
            &format!("检测到断点，已从第 {resumed_from} 批之后续接"),
        );
    }
    let region_summary = format_region_start_summary_for_context(&region_ctx);
    log(
        events,
        state,
        "info",
        Some(task_id),
        Some("task"),
        &region_summary,
    );

    // 清理可能残留的旧完成标记（例如同一目录重新运行/续跑）。
    if let Some(dir) = cfg.resume_dir.as_ref().or(cfg.task_dir.as_ref()) {
        let _ = std::fs::remove_file(dir.join(COMPLETED_MARKER));
    }

    let result = ocr_core::pipeline::run_with(&cfg, hooks).await;
    // 旧执行器收尾（例如用户已暂停后继续）不得覆写新条目。
    if state.run_id(task_id) != Some(run_id) {
        return None;
    }
    match result {
        Ok(report) => {
            let dto = report_to_dto(&report);
            // 完成副作用前先原子建立不可撤销终结提交点：已存在 Cancel/Pause/Remove 时驳回完成。
            if !state.try_begin_completion_if(task_id, run_id) {
                return finish_interrupted_plan(state, task_id, run_id);
            }
            // 仅当完整导出 SRT 成功且无批/行级失败时，写入 `.completed` 标记并按开关清理 `frames/`。
            let report_for_finalize = report.clone();
            let auto_clean = state.settings_snapshot().auto_clean_frames;
            let mut finalize_messages: Vec<(&'static str, String)> = Vec::new();
            if let Ok((_, info_msg, warn_msg)) = tokio::task::spawn_blocking(move || {
                finalize_completed_dir(&report_for_finalize, auto_clean)
            })
            .await
            {
                if let Some(msg) = info_msg {
                    finalize_messages.push(("info", msg));
                }
                if let Some(msg) = warn_msg {
                    finalize_messages.push(("warn", msg));
                }
            }
            if !state.finish_with_report_if(task_id, run_id, dto.clone()) {
                return None;
            }
            // 异步收尾期间可能已续跑并切换 run_id：旧执行器静默退出，不写摘要/区域日志或发终态事件。
            let plan = build_terminal_success_plan(
                state,
                task_id,
                run_id,
                &report,
                &dto,
                region_ctx.pgs_subtitle_index,
                finalize_messages,
                resumed_opt,
                &model,
            )?;
            Some(RunTerminalPlan {
                logs: plan.logs,
                state_payload: plan.state_payload,
                progress_payload: Some(plan.progress_payload),
            })
        }
        Err(err) => {
            let ipc = IpcError::from(err);
            finish_error_plan(state, task_id, run_id, ipc)
        }
    }
}

pub fn state_payload_for_task(
    task: &TaskDto,
    report: Option<PipelineReportDto>,
) -> TaskStatePayload {
    TaskStatePayload {
        task_id: task.task_id.clone(),
        status: task.status,
        report,
        error: task.error.clone(),
        progress: Some(task.progress.clone()),
        cancelling: task.cancelling,
        state_seq: task.state_seq,
    }
}

struct TerminalSuccessPlan {
    logs: Vec<(&'static str, String)>,
    state_payload: TaskStatePayload,
    progress_payload: ProgressPayload,
}

/// 收尾后的单一发布计划：先校验 `run_id` 仍归属当前执行，再生成终态摘要/区域日志、
/// 携带完整报告的 `task://state` 与 `task://progress` 负载。
#[allow(clippy::too_many_arguments)]
fn build_terminal_success_plan(
    state: &AppState,
    task_id: &str,
    run_id: u64,
    report: &ocr_core::pipeline::PipelineReport,
    dto: &PipelineReportDto,
    pgs_subtitle_index: Option<usize>,
    finalize_messages: Vec<(&'static str, String)>,
    resumed_opt: Option<usize>,
    model: &str,
) -> Option<TerminalSuccessPlan> {
    if state.run_id(task_id) != Some(run_id) {
        return None;
    }
    let task = state.task(task_id)?;
    let done = dto.batches_done();
    let output = report
        .output
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<未生成>".into());
    let text = if report.cancelled {
        format!(
            "已暂停：完成 {}/{} 批，已保留已完成批次，可随时续跑",
            done, report.batches_total
        )
    } else if report.batch_errors > 0 {
        format!(
            "部分失败：{} 批失败（可续跑补齐），导出 {} 条字幕，{} token，总耗时 {} ms，输出 {}",
            report.batch_errors,
            report.segments_exported,
            report.usage.total_tokens,
            report.total.as_millis(),
            output
        )
    } else {
        format!(
            "完成：{} 条字幕，{} token，总耗时 {} ms，输出 {}",
            report.segments_exported,
            report.usage.total_tokens,
            report.total.as_millis(),
            output
        )
    };
    let mut logs = finalize_messages;
    logs.push(("info", text.clone()));
    if task.status == TaskStatus::Cancelled {
        if let Some(err) = &task.error {
            logs.push(("error", format!("写入取消标记失败：{err}")));
        }
    }
    for line in format_region_report_lines_for(&report.regions, pgs_subtitle_index) {
        logs.push(("info", line));
    }
    let state_payload = state_payload_for_task(&task, Some(dto.clone()));
    let progress_payload = ProgressPayload {
        task_id: task.task_id.clone(),
        stage: "done".into(),
        status: task.status,
        frames_extracted: report.frames_extracted,
        frames_kept: report.frames_kept,
        batches_done: done,
        batches_total: report.batches_total,
        tokens: report.usage.total_tokens,
        prompt_tokens: report.usage.prompt_tokens,
        completion_tokens: report.usage.completion_tokens,
        resumed_from: resumed_opt,
        message: Some(text),
        failed_batches: report.batch_errors,
        failed_batch_indices: report.failed_batch_indices.clone(),
        model: Some(model.to_string()),
        decoder: task.progress.decoder.clone(),
    };
    Some(TerminalSuccessPlan {
        logs,
        state_payload,
        progress_payload,
    })
}

pub fn emit_state(events: &Arc<dyn EventSink>, state: &AppState, task_id: &str) {
    if let Some(task) = state.task(task_id) {
        let payload = state_payload_for_task(&task, None);
        events.emit_state(&payload);
    }
}

pub fn log(
    events: &Arc<dyn EventSink>,
    state: &AppState,
    level: &str,
    task_id: Option<&str>,
    stage: Option<&str>,
    text: &str,
) {
    if let Some(entry) = append_log_entry(state, level, task_id, stage, text) {
        events.emit_log(&entry);
    }
}

/// 构造并经持久化管线落盘 + 内存缓冲写入同一条日志，返回一致的 `LogPayload`。
/// 若底层日志管线分配 ID 失败，返回 `None` 而不写入 `id = 0` 哨兵条目。
pub(crate) fn append_log_entry(
    state: &AppState,
    level: &str,
    task_id: Option<&str>,
    stage: Option<&str>,
    text: &str,
) -> Option<LogPayload> {
    let record = state
        .log_pipeline
        .record_app_log(level, task_id.map(str::to_string), text)?;
    let entry = LogPayload {
        id: record.id,
        ts: record.ts_ms,
        level: record.level.to_ascii_lowercase(),
        task_id: record.task_id,
        stage: stage.map(str::to_string),
        text: record.message,
        source: record.source,
    };
    state.push_log(entry.clone());
    Some(entry)
}

/// 判断流水线是否完全成功：未取消、无整批失败、无单行失败且已生成 SRT 文件。
pub fn is_fully_succeeded(report: &ocr_core::pipeline::PipelineReport) -> bool {
    !report.cancelled
        && report.batch_errors == 0
        && report.failed_rows == 0
        && report.output.as_ref().is_some_and(|p| p.is_file())
}

/// 完全成功后写入 `.completed` 标记；仅在完全成功且 `auto_clean_frames == true` 时清理 `frames/` 与 `secondary/frames/`。
pub fn finalize_completed_dir(
    report: &ocr_core::pipeline::PipelineReport,
    auto_clean_frames: bool,
) -> (bool, Option<String>, Option<String>) {
    if !is_fully_succeeded(report) {
        return (false, None, None);
    }
    let mut warn_msg = std::fs::write(report.task_dir.join(COMPLETED_MARKER), b"completed\n")
        .err()
        .map(|e| format!("写入完成标记失败：{e}"));
    let mut info_msg = None;
    if auto_clean_frames {
        let mut cleaned = false;
        for frames_dir in [
            report.task_dir.join("frames"),
            report.task_dir.join("secondary").join("frames"),
        ] {
            if frames_dir.is_dir() {
                match std::fs::remove_dir_all(&frames_dir) {
                    Ok(()) => {
                        cleaned = true;
                    }
                    Err(e) => {
                        let msg = format!("自动清理关键帧失败：{e}");
                        warn_msg = Some(match warn_msg {
                            Some(prev) => format!("{prev}；{msg}"),
                            None => msg,
                        });
                    }
                }
            }
        }
        if cleaned {
            info_msg =
                Some("已自动清理关键帧缓存（保留 manifest.json / results.jsonl）".to_string());
        }
    }
    (true, info_msg, warn_msg)
}

/// 由任务信息构造新的执行配置（resume 时只带目录与设置）。
pub fn cfg_from_task(
    task: &TaskDto,
    settings: &Settings,
    resume: bool,
) -> Result<RunConfig, OcrError> {
    let task_dir = PathBuf::from(&task.task_dir);
    let api = settings.effective_api();
    let output = match settings.output_policy {
        OutputPolicy::VideoDir => None,
        OutputPolicy::TaskDir => Some(task_dir.join("output.srt")),
    };
    let secondary_roi = task.secondary_roi.as_ref().map(|r| r.to_roi());
    if resume {
        // 显式提交了区域配置（旧顶层规则或显式 regions）时，必须保留主 ROI 与完整
        // 区域列表，由 core 与冻结清单比对；未显式提交时保持 roi=None 以继承清单。
        let top_level_style_rule =
            normalize_style_rule(task.style_rule.as_deref()).map_err(OcrError::Config)?;
        let has_explicit_region_config = top_level_style_rule.is_some() || !task.regions.is_empty();
        let resume_roi = if has_explicit_region_config {
            task.roi.as_ref().map(|r| r.to_roi())
        } else {
            None
        };
        build_run_config(
            None,
            resume_roi,
            task.primary_alignment,
            secondary_roi,
            task.secondary_alignment,
            task.primary_wrap.clone(),
            task.secondary_wrap.clone(),
            task.regions.clone(),
            task.style_rule.clone(),
            &task.run,
            &task.export,
            &api,
            None,
            Some(task_dir.clone()),
            output.clone(),
            settings.ffmpeg_pathbuf(),
            settings.ffprobe_pathbuf(),
            task.pgs_subtitle_index,
        )
    } else {
        build_run_config(
            Some(PathBuf::from(&task.path)),
            task.roi.as_ref().map(|r| r.to_roi()),
            task.primary_alignment,
            secondary_roi,
            task.secondary_alignment,
            task.primary_wrap.clone(),
            task.secondary_wrap.clone(),
            task.regions.clone(),
            task.style_rule.clone(),
            &task.run,
            &task.export,
            &api,
            Some(task_dir.clone()),
            None,
            output,
            settings.ffmpeg_pathbuf(),
            settings.ffprobe_pathbuf(),
            task.pgs_subtitle_index,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{ExportSettings, RoiDto, RunSettings, SubtitleRegionDto};
    use ocr_core::config::EndTimeMode;
    use ocr_core::types::{
        BatchRecord, FrameEntry, Manifest, OcrMode, Roi, SubtitleAnchorLine, SubtitleItem,
        SubtitleRegionConfig, VideoMeta,
    };
    use ocr_core::vad::VadConfig;
    use std::sync::atomic::{AtomicBool, AtomicU64};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-runner-{tag}-{}-{}-{}",
            std::process::id(),
            now_ms(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manifest_with(batch_size: usize, frames: usize) -> Manifest {
        let entries: Vec<FrameEntry> = (1..=frames as u32)
            .map(|id| FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: (id as u64 + 1) * 1000,
                image: PathBuf::from(format!("frames/{id:06}.jpg")),
                source: None,
            })
            .collect();
        Manifest::new(
            VideoMeta {
                path: PathBuf::from("/videos/ep1.mp4"),
                width: 1920,
                height: 1080,
                duration_ms: 60_000,
                fps: 30.0,
                bit_depth: Some(8),
                codec: Some("h264".into()),
                pix_fmt: Some("yuv420p".into()),
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Bilingual,
            2.0,
            ocr_core::types::DedupMode::Iou,
            1280,
            batch_size as u32,
            entries,
        )
    }

    /// 构造与 core `record_in_manifest` 完全匹配的有效记录。
    fn valid_record(manifest: &Manifest, index: usize) -> BatchRecord {
        let chunk: Vec<&FrameEntry> = manifest
            .frames
            .chunks(manifest.batch_size.max(1) as usize)
            .nth(index)
            .map(|c| c.iter().collect())
            .unwrap_or_default();
        BatchRecord {
            batch_index: index as u32,
            first_id: chunk.first().map(|f| f.id).unwrap_or(0),
            last_id: chunk.last().map(|f| f.id).unwrap_or(0),
            mode: manifest.mode,
            attempts: 1,
            items: chunk
                .iter()
                .map(|f| SubtitleItem {
                    id: f.id,
                    zh: format!("第{}行", f.id),
                    en: String::new(),
                })
                .collect(),
        }
    }

    fn task_for(dir: &Path, roi: Option<RoiDto>) -> TaskDto {
        TaskDto {
            task_id: dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            path: "/videos/ep1.mp4".into(),
            name: "ep1.mp4".into(),
            status: TaskStatus::Waiting,
            task_dir: dir.display().to_string(),
            roi,
            primary_alignment: ocr_core::types::SubtitleAlignment::An2,
            secondary_roi: None,
            secondary_alignment: ocr_core::types::SubtitleAlignment::An8,
            primary_wrap: ocr_core::types::SubtitleWrap::default(),
            secondary_wrap: ocr_core::types::SubtitleWrap::default(),
            regions: Vec::new(),
            style_rule: None,
            pgs_subtitle_index: None,
            run: RunSettings::default(),
            export: ExportSettings::default(),
            progress: TaskProgress::default(),
            aspect_deviation_percent: None,
            srt_path: None,
            subtitle_count: None,
            failed_rows: None,
            batch_errors: None,
            error: None,
            resumable: false,
            cancelling: false,
            state_seq: 0,
        }
    }

    #[test]
    fn throttle_emits_first_stage_change_and_interval() {
        let mut t = Throttle::new();
        assert!(t.check("probe"));
        assert!(!t.check("probe"));
        assert!(t.check("extract"));
        assert!(!t.check("extract"));
        // 手动推进上次时间，模拟 200ms 窗口。
        t.last = Some(Instant::now() - PROGRESS_INTERVAL);
        assert!(t.check("extract"));
    }

    #[test]
    fn task_dir_is_sanitized_and_unique() {
        let root = temp_dir("dirs");
        let a = task_dir_for(&root, Path::new("/videos/第一集:01?.mp4"));
        let b = task_dir_for(&root, Path::new("/videos/第一集:01?.mp4"));
        let name = a.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.ends_with("-第一集_01_"), "{name}");
        assert!(!name.contains('/'));
        assert!(a.starts_with(&root));
        // 同毫秒批量导入也不得冲突（全局序号兜底）。
        assert_ne!(a, b);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn settings_with_valid_api() -> Settings {
        let mut settings = Settings::default();
        settings.api.base_url = "https://example.com/v1".into();
        settings.api.api_key = "sk-test-123456".into();
        settings.api.model = "test-model".into();
        settings
    }

    #[test]
    fn queued_task_uses_manifest_to_decide_resume() {
        let root = temp_dir("resume-config");
        let dir = root.join("1700000000000-000001-ep1");
        let store = TaskStore::open(&dir).unwrap();
        let manifest = manifest_with(18, 40);
        store.save_manifest(&manifest).unwrap();
        let settings = settings_with_valid_api();

        // 重启恢复任务没有 ROI：有 manifest 时必须走续跑，否则 validate 必败。
        let task = task_for(&dir, None);
        let cfg = cfg_for_queued_task(&task, &settings).unwrap();
        assert_eq!(cfg.resume_dir.as_deref(), Some(dir.as_path()));
        assert!(cfg.input.is_none());
        assert!(cfg.roi.is_none());
        cfg.validate().expect("manifest 续跑配置应通过校验");

        // 同会话暂停任务带 ROI，也必须以磁盘 manifest 为准走续跑，避免重抽帧。
        let task_with_roi = task_for(
            &dir,
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        let cfg = cfg_for_queued_task(&task_with_roi, &settings).unwrap();
        assert_eq!(cfg.resume_dir.as_deref(), Some(dir.as_path()));
        assert!(cfg.roi.is_none());

        // 尚无 manifest（抽帧中途暂停）：只能新跑，保留 input/roi。
        let fresh = root.join("1700000000001-000002-fresh");
        let task = task_for(
            &fresh,
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        let cfg = cfg_for_queued_task(&task, &settings).unwrap();
        assert!(cfg.resume_dir.is_none());
        assert!(cfg.input.is_some());
        assert!(cfg.roi.is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resumable_scan_counts_only_valid_batches() {
        let root = temp_dir("resume");
        let dir = root.join("1700000000000-000001-ep1");
        let store = TaskStore::open(&dir).unwrap();
        let manifest = manifest_with(18, 40).with_target_language(Some("韩语".into()));
        store.save_manifest(&manifest).unwrap();
        store.append_result(&valid_record(&manifest, 0)).unwrap();
        // 空 items / 模式不符 / 帧 id 越界记录均不得计入进度。
        let mut empty = valid_record(&manifest, 1);
        empty.items.clear();
        store.append_result(&empty).unwrap();
        let mut wrong_mode = valid_record(&manifest, 1);
        wrong_mode.mode = OcrMode::Zh;
        store.append_result(&wrong_mode).unwrap();
        let mut out_of_range = valid_record(&manifest, 1);
        out_of_range.batch_index = 99;
        for item in &mut out_of_range.items {
            item.id += 10_000;
        }
        out_of_range.first_id = out_of_range.items[0].id;
        out_of_range.last_id = out_of_range.items.last().map(|item| item.id).unwrap_or(0);
        store.append_result(&out_of_range).unwrap();

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1, "{list:?}");
        let item = &list[0];
        assert_eq!(item.batches_done, 1);
        assert_eq!(item.batches_total, 3);
        assert_eq!(item.frames_kept, 40);
        assert_eq!(item.name, "ep1.mp4");
        assert_eq!(item.target_language.as_deref(), Some("韩语"));
        assert_eq!(item.status, TaskStatus::Paused);

        // 补齐剩余有效批次后，不再出现在可续跑列表。
        store.append_result(&valid_record(&manifest, 1)).unwrap();
        assert_eq!(read_resumable(&root)[0].batches_done, 2);
        store.append_result(&valid_record(&manifest, 2)).unwrap();
        assert!(read_resumable(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resumable_and_config_restore_pgs_track() {
        let root = temp_dir("resume-pgs");
        let dir = root.join("pgs-task");
        let store = TaskStore::open(&dir).unwrap();
        let manifest = manifest_with(18, 40).with_pgs_subtitle_index(Some(3));
        store.save_manifest(&manifest).unwrap();
        store.append_result(&valid_record(&manifest, 0)).unwrap();

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].pgs_subtitle_index, Some(3));

        let settings = settings_with_valid_api();
        let mut task = task_for(&dir, None);
        task.pgs_subtitle_index = Some(3);
        let cfg = cfg_for_queued_task(&task, &settings).unwrap();
        assert_eq!(cfg.resume_dir.as_deref(), Some(dir.as_path()));
        assert_eq!(cfg.pgs_subtitle_index, Some(3));
        cfg.validate().expect("PGS 续跑配置应通过校验");

        // 新跑任务也必须把 PGS 轨道透传给 core。
        let fresh = task_for(&root.join("pgs-fresh"), None);
        let mut fresh = fresh;
        fresh.pgs_subtitle_index = Some(2);
        let cfg = cfg_from_task(&fresh, &settings, false).unwrap();
        assert_eq!(cfg.pgs_subtitle_index, Some(2));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cfg_from_task_passes_dual_roi_alignment_and_active_profile_rpm() {
        use ocr_core::types::{SubtitleAlignment, SubtitleWrap};

        let root = temp_dir("dual-roi");
        let mut task = task_for(
            &root.join("dual"),
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        task.primary_alignment = SubtitleAlignment::An1;
        task.secondary_roi = Some(RoiDto {
            x: 0.1,
            y: 0.05,
            w: 0.8,
            h: 0.1,
        });
        task.secondary_alignment = SubtitleAlignment::An8;
        task.primary_wrap = SubtitleWrap::new("(", ")");
        task.secondary_wrap = SubtitleWrap::new("【", "】");

        let mut settings = Settings::default();
        settings.api.rpm = Some(30);
        let cfg = cfg_from_task(&task, &settings, false).unwrap();
        assert_eq!(cfg.primary_alignment, SubtitleAlignment::An1);
        assert_eq!(cfg.secondary_alignment, SubtitleAlignment::An8);
        assert_eq!(cfg.primary_wrap, SubtitleWrap::new("(", ")"));
        assert_eq!(cfg.secondary_wrap, SubtitleWrap::new("【", "】"));
        let secondary = cfg.secondary_roi.expect("副框区应透传");
        assert!((secondary.y - 0.05).abs() < f32::EPSILON);
        assert_eq!(cfg.api.rpm, Some(30));

        // 活跃配置档命中时，运行配置必须使用该档 API 与 RPM。
        settings.profiles.push(crate::dto::ProviderProfileDto {
            id: "p1".into(),
            name: "P1".into(),
            api: crate::dto::ApiSettings {
                base_url: "https://p1.example.com/v1".into(),
                api_key: "sk-p1-123456".into(),
                model: "model-p1".into(),
                rpm: Some(120),
                ..Default::default()
            },
            input_cost_per_million: None,
            output_cost_per_million: None,
            currency: "CNY".into(),
        });
        settings.active_ocr_profile_id = Some("p1".into());
        let cfg = cfg_from_task(&task, &settings, false).unwrap();
        assert_eq!(cfg.api.model, "model-p1");
        assert_eq!(cfg.api.rpm, Some(120));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_run_config_passes_phase3_settings_vad_and_region_anchors() {
        let root = temp_dir("phase3-config");
        let video = root.join("ep1.mp4");
        std::fs::write(&video, b"video").unwrap();
        let mut task = task_for(
            &root.join("phase3"),
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        task.path = video.display().to_string();
        let vad = VadConfig {
            enabled: true,
            threshold: 0.62,
            hysteresis: 0.21,
            min_speech_ms: 320,
            min_silence_ms: 140,
            pad_ms: 45,
        };
        task.run = RunSettings {
            fps: 8.0,
            iou_threshold: 0.75,
            mad_threshold: 0.03,
            stitch_width: 1536,
            batch_size: 12,
            text_det_dedup: false,
            pixel_diff_thresh: 42,
            min_duration_ms: 350,
            end_time_mode: EndTimeMode::LastFrame,
            min_gap_ms: 120,
            anchor_expand_x: 0.35,
            anchor_expand_y: 0.2,
            vad: vad.clone(),
            pre_ocr_filter: ocr_core::config::PreOcrFilterConfig {
                mode: ocr_core::config::PreOcrFilterMode::Enforce,
                weak_speech_prob_thresh: 0.2,
                audio_window_margin_ms: 250,
                ..Default::default()
            },
            ..RunSettings::default()
        };
        let omitted: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "anchor": {
                "id": 1,
                "cx": 0.5,
                "cy": 0.88,
                "height": 0.06,
                "language": "zh"
            }
        }))
        .unwrap();
        let explicit: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r2",
            "slot": 2,
            "roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1},
            "anchor": {
                "id": 2,
                "cx": 0.4,
                "cy": 0.1,
                "height": 0.07,
                "language": "en",
                "dedup_expand_x": 0.5,
                "dedup_expand_y": 0.15
            }
        }))
        .unwrap();
        task.regions = vec![omitted, explicit];

        let settings = settings_with_valid_api();
        let cfg = cfg_from_task(&task, &settings, false).unwrap();
        assert_eq!(cfg.fps, 8.0);
        assert_eq!(cfg.dedup_iou_threshold, Some(0.75));
        assert_eq!(cfg.dedup_mad_threshold, Some(0.03));
        assert_eq!(cfg.stitch_width, 1536);
        assert_eq!(cfg.batch_size, 12);
        assert!(!cfg.text_det_dedup);
        assert_eq!(cfg.pixel_diff_thresh, 42);
        assert_eq!(cfg.min_duration_ms, 350);
        assert_eq!(cfg.end_time_mode, EndTimeMode::LastFrame);
        assert_eq!(cfg.min_gap_ms, 120);
        assert_eq!(cfg.anchor_expand_x, 0.35);
        assert_eq!(cfg.anchor_expand_y, 0.2);
        assert_eq!(cfg.vad, vad);
        assert_eq!(
            cfg.pre_ocr_filter.mode,
            ocr_core::config::PreOcrFilterMode::Enforce
        );
        assert_eq!(cfg.pre_ocr_filter.weak_speech_prob_thresh, 0.2);
        assert_eq!(cfg.pre_ocr_filter.audio_window_margin_ms, 250);
        cfg.validate().expect("Phase 3 配置应通过 core 校验");

        assert_eq!(cfg.regions.len(), 2);
        let anchor0 = cfg.regions[0].anchor.as_ref().expect("锚点应透传");
        assert_eq!(anchor0.id, 1);
        assert_eq!(anchor0.language.as_deref(), Some("zh"));
        assert!((anchor0.dedup_expand_x - f64::from(0.35_f32)).abs() < 1e-12);
        assert!((anchor0.dedup_expand_y - f64::from(0.2_f32)).abs() < 1e-12);

        let anchor1 = cfg.regions[1].anchor.as_ref().expect("锚点应透传");
        assert_eq!(anchor1.id, 2);
        assert_eq!(anchor1.language.as_deref(), Some("en"));
        assert!((anchor1.dedup_expand_x - 0.5).abs() < 1e-12);
        assert!((anchor1.dedup_expand_y - 0.15).abs() < 1e-12);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_run_config_normalizes_legacy_top_level_style_rule_for_single_and_dual_roi() {
        use ocr_core::types::SubtitleAlignment;

        let root = temp_dir("legacy-style-rule");
        let video = root.join("ep1.mp4");
        std::fs::write(&video, b"video").unwrap();
        let settings = settings_with_valid_api();
        let primary_roi = Roi::new(0.1, 0.8, 0.8, 0.1);
        let secondary_roi = Roi::new(0.1, 0.05, 0.8, 0.1);

        // 旧单框：顶层 style_rule 归一化后落到隐式单区域。
        let mut single = task_for(
            &root.join("single"),
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        single.path = video.display().to_string();
        single.style_rule = Some("  忽略花体  \r\n第二行  ".into());
        let cfg = cfg_from_task(&single, &settings, false).unwrap();
        assert_eq!(cfg.regions.len(), 1);
        assert_eq!(cfg.regions[0].slot, 1);
        assert_eq!(cfg.regions[0].roi, primary_roi);
        assert_eq!(
            cfg.regions[0].style_rule.as_deref(),
            Some("忽略花体\n第二行")
        );
        assert_eq!(cfg.primary_alignment, SubtitleAlignment::An2);
        assert_eq!(cfg.roi, Some(primary_roi));
        cfg.validate().expect("旧单框带样式规则配置应通过校验");

        // 旧双框：仅主区域携带顶层规则，副区域保持 None。
        let mut dual = single.clone();
        dual.secondary_roi = Some(RoiDto {
            x: 0.1,
            y: 0.05,
            w: 0.8,
            h: 0.1,
        });
        dual.secondary_alignment = SubtitleAlignment::An8;
        let cfg = cfg_from_task(&dual, &settings, false).unwrap();
        assert_eq!(cfg.regions.len(), 2);
        assert_eq!(cfg.regions[0].slot, 1);
        assert_eq!(cfg.regions[0].roi, primary_roi);
        assert_eq!(
            cfg.regions[0].style_rule.as_deref(),
            Some("忽略花体\n第二行")
        );
        assert_eq!(cfg.regions[1].slot, 2);
        assert_eq!(cfg.regions[1].roi, secondary_roi);
        assert_eq!(cfg.regions[1].style_rule, None);
        assert_eq!(cfg.roi, Some(primary_roi));
        assert_eq!(cfg.secondary_roi, Some(secondary_roi));
        cfg.validate().expect("旧双框带样式规则配置应通过校验");

        // 空白规则归一化为 None，不生成显式区域。
        let mut blank = single.clone();
        blank.style_rule = Some(" \r\n  ".into());
        let cfg = cfg_from_task(&blank, &settings, false).unwrap();
        assert!(cfg.regions.is_empty());

        // 非法规则/超长规则显式拒绝。
        for bad in ["花体\u{0007}规则".to_string(), "花".repeat(501)] {
            let mut task = single.clone();
            task.style_rule = Some(bad);
            let err = cfg_from_task(&task, &settings, false).unwrap_err();
            assert!(matches!(err, OcrError::Config(_)), "{err:?}");
        }

        // 顶层规则缺少主 ROI 时显式报配置错误（即使存在副 ROI / PGS）。
        let mut no_roi = single.clone();
        no_roi.roi = None;
        let err = cfg_from_task(&no_roi, &settings, false).unwrap_err();
        assert!(matches!(err, OcrError::Config(_)), "{err:?}");
        if let OcrError::Config(msg) = err {
            assert!(msg.contains("需要配合 roi"), "{msg}");
        }

        let mut no_primary_with_secondary = no_roi.clone();
        no_primary_with_secondary.secondary_roi = Some(RoiDto {
            x: 0.1,
            y: 0.05,
            w: 0.8,
            h: 0.1,
        });
        no_primary_with_secondary.pgs_subtitle_index = Some(0);
        for resume in [false, true] {
            let err = cfg_from_task(&no_primary_with_secondary, &settings, resume).unwrap_err();
            assert!(matches!(err, OcrError::Config(_)), "{err:?}");
            if let OcrError::Config(msg) = err {
                assert!(msg.contains("需要配合 roi"), "{msg}");
            }
        }

        // 已提供 regions 时禁止再设置顶层 style_rule。
        let mut conflict = single;
        conflict.regions = vec![serde_json::from_value(serde_json::json!({
            "id": "r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1}
        }))
        .unwrap()];
        let err = cfg_from_task(&conflict, &settings, false).unwrap_err();
        assert!(matches!(err, OcrError::Config(_)), "{err:?}");
        if let OcrError::Config(msg) = err {
            assert!(msg.contains("不得同时设置顶层"), "{msg}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_pgs_style_rule_rejected_with_primary_roi_in_build_run_config() {
        let root = temp_dir("legacy-pgs-style-rule");
        let video = root.join("ep1.mp4");
        std::fs::write(&video, b"video").unwrap();
        let settings = settings_with_valid_api();
        let mut task = task_for(
            &root.join("pgs"),
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        task.path = video.display().to_string();
        task.pgs_subtitle_index = Some(0);
        task.style_rule = Some("忽略花体".into());

        for resume in [false, true] {
            let err = cfg_from_task(&task, &settings, resume).unwrap_err();
            assert!(matches!(err, OcrError::Config(_)), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("style_rule"), "{msg}");
        }

        // 去掉规则（或仅空白规则）后，合法 PGS 请求不被该校验拒绝。
        task.style_rule = None;
        cfg_from_task(&task, &settings, false).expect("无规则 PGS 应放行");
        task.style_rule = Some(" \r\n ".into());
        cfg_from_task(&task, &settings, false).expect("空白规则 PGS 应放行");

        let _ = std::fs::remove_dir_all(&root);
    }

    fn write_resume_frame(dir: &Path) {
        let frames = dir.join("frames");
        std::fs::create_dir_all(&frames).unwrap();
        let img = image::RgbImage::from_pixel(16, 8, image::Rgb([255, 255, 255]));
        img.save(frames.join("000001.jpg")).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_single_roi_style_rule_resume_matches_new_run_and_passes_frozen_validation() {
        use ocr_core::pipeline::{self, PipelineHooks};
        use ocr_core::types::SubtitleAlignment;

        let root = temp_dir("legacy-style-single-resume");
        let task_dir = root.join("task");
        write_resume_frame(&task_dir);
        let primary_roi = Roi::new(0.1, 0.8, 0.8, 0.1);
        let normalized_rule = "忽略连笔花体\n第二行";
        let manifest = manifest_with(4, 1)
            .with_regions(vec![SubtitleRegionConfig {
                slot: 1,
                roi: primary_roi,
                mode: None,
                alignment: SubtitleAlignment::An2,
                wrap: Default::default(),
                anchor: None,
                style_rule: Some(normalized_rule.into()),
                role: RegionRole::General,
                name: None,
            }])
            .with_effective_style_rule(Some(normalized_rule.into()));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&manifest).unwrap();
        store.append_result(&valid_record(&manifest, 0)).unwrap();

        let mut task = task_for(
            &task_dir,
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        task.style_rule = Some("  忽略连笔花体  \r\n第二行  ".into());
        task.run.mode = OcrMode::Bilingual;
        task.run.fps = 2.0;
        task.run.batch_size = 4;
        task.run.stitch_width = 1280;
        task.run.vad.enabled = false;
        let mut settings = settings_with_valid_api();
        settings.output_policy = OutputPolicy::TaskDir;

        let new_cfg = cfg_from_task(&task, &settings, false).unwrap();
        let resume_cfg = cfg_from_task(&task, &settings, true).unwrap();
        assert_eq!(resume_cfg.regions.len(), 1);
        assert_eq!(resume_cfg.regions, new_cfg.regions);
        assert_eq!(resume_cfg.regions[0].slot, 1);
        assert_eq!(resume_cfg.regions[0].roi, primary_roi);
        assert_eq!(
            resume_cfg.regions[0].style_rule.as_deref(),
            Some(normalized_rule)
        );

        let report = pipeline::run_with(&resume_cfg, PipelineHooks::default())
            .await
            .expect("旧单框续跑配置应与冻结清单一致并通过校验");
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(report.batches_run, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_dual_roi_style_rule_resume_keeps_slots_and_frozen_check_rejects_rule_tamper() {
        use ocr_core::pipeline::{self, PipelineHooks};
        use ocr_core::types::SubtitleAlignment;

        let root = temp_dir("legacy-style-dual-resume");
        let task_dir = root.join("task");
        let secondary_dir = task_dir.join("secondary");
        write_resume_frame(&task_dir);
        write_resume_frame(&secondary_dir);
        let primary_roi = Roi::new(0.1, 0.8, 0.8, 0.1);
        let secondary_roi = Roi::new(0.1, 0.05, 0.8, 0.1);
        let normalized_rule = "忽略连笔花体\n第二行";
        let region1 = SubtitleRegionConfig {
            slot: 1,
            roi: primary_roi,
            mode: None,
            alignment: SubtitleAlignment::An2,
            wrap: Default::default(),
            anchor: None,
            style_rule: Some(normalized_rule.into()),
            role: RegionRole::General,
            name: None,
        };
        let region2 = SubtitleRegionConfig {
            slot: 2,
            roi: secondary_roi,
            mode: None,
            alignment: SubtitleAlignment::An8,
            wrap: Default::default(),
            anchor: None,
            style_rule: None,
            role: RegionRole::General,
            name: None,
        };
        let primary_manifest = manifest_with(4, 1)
            .with_dual_roi(
                SubtitleAlignment::An2,
                Some(secondary_roi),
                SubtitleAlignment::An8,
            )
            .with_regions(vec![region1, region2])
            .with_effective_style_rule(Some(normalized_rule.into()));
        let store = TaskStore::open(&task_dir).unwrap();
        store.save_manifest(&primary_manifest).unwrap();
        store
            .append_result(&valid_record(&primary_manifest, 0))
            .unwrap();

        let mut secondary_manifest = manifest_with(4, 1).with_effective_style_rule(None);
        secondary_manifest.roi = secondary_roi;
        secondary_manifest.primary_alignment = SubtitleAlignment::An8;
        let secondary_store = TaskStore::open(&secondary_dir).unwrap();
        secondary_store.save_manifest(&secondary_manifest).unwrap();
        secondary_store
            .append_result(&valid_record(&secondary_manifest, 0))
            .unwrap();

        let mut task = task_for(
            &task_dir,
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        task.secondary_roi = Some(RoiDto {
            x: 0.1,
            y: 0.05,
            w: 0.8,
            h: 0.1,
        });
        task.secondary_alignment = SubtitleAlignment::An8;
        task.style_rule = Some("  忽略连笔花体  \r\n第二行  ".into());
        task.run.mode = OcrMode::Bilingual;
        task.run.fps = 2.0;
        task.run.batch_size = 4;
        task.run.stitch_width = 1280;
        task.run.vad.enabled = false;
        let mut settings = settings_with_valid_api();
        settings.output_policy = OutputPolicy::TaskDir;

        let new_cfg = cfg_from_task(&task, &settings, false).unwrap();
        let mut resume_cfg = cfg_from_task(&task, &settings, true).unwrap();
        assert_eq!(resume_cfg.regions.len(), 2);
        assert_eq!(resume_cfg.regions, new_cfg.regions);
        assert_eq!(resume_cfg.regions[0].slot, 1);
        assert_eq!(resume_cfg.regions[0].roi, primary_roi);
        assert_eq!(
            resume_cfg.regions[0].style_rule.as_deref(),
            Some(normalized_rule)
        );
        assert_eq!(resume_cfg.regions[1].slot, 2);
        assert_eq!(resume_cfg.regions[1].roi, secondary_roi);
        assert_eq!(resume_cfg.regions[1].style_rule, None);

        let report = pipeline::run_with(&resume_cfg, PipelineHooks::default())
            .await
            .expect("旧双框续跑配置应与冻结清单一致并通过校验");
        assert_eq!(report.batches_skipped, 2);
        assert_eq!(report.batches_run, 0);

        // 篡改首框规则必须由冻结校验拒绝，且不得静默丢规则恢复运行。
        resume_cfg.regions[0].style_rule = Some("篡改后的规则".into());
        let err = pipeline::run_with(&resume_cfg, PipelineHooks::default())
            .await
            .expect_err("首框规则与冻结清单不一致必须拒绝续跑");
        assert!(matches!(err, OcrError::Config(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("与冻结清单不一致"), "{msg}");
        assert!(msg.contains("请新建任务目录"), "{msg}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_run_config_passes_explicit_region_style_rules() {
        let root = temp_dir("explicit-style-rule");
        let video = root.join("ep1.mp4");
        std::fs::write(&video, b"video").unwrap();
        let settings = settings_with_valid_api();
        let mut task = task_for(
            &root.join("explicit"),
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        task.path = video.display().to_string();
        let keep: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "styleRule": "  仅保留花体  \r\n第二行  "
        }))
        .unwrap();
        let plain: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r2",
            "slot": 2,
            "roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1}
        }))
        .unwrap();
        task.regions = vec![keep, plain];
        let cfg = cfg_from_task(&task, &settings, false).unwrap();
        assert_eq!(cfg.regions.len(), 2);
        assert_eq!(
            cfg.regions[0].style_rule.as_deref(),
            Some("仅保留花体\n第二行")
        );
        assert_eq!(cfg.regions[1].style_rule, None);
        cfg.validate().expect("显式多区域样式规则配置应通过校验");

        // 显式区域内非法规则也必须拒绝。
        task.regions[0].style_rule = Some("花体\u{0007}".into());
        assert!(matches!(
            cfg_from_task(&task, &settings, false).unwrap_err(),
            OcrError::Config(_)
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn region_log_legacy_resume_reads_effective_style_rule_from_manifests() {
        let root = temp_dir("region-log-style-resume");
        let dir = root.join("1700000000004-000005-legacy-style");
        std::fs::create_dir_all(&dir).unwrap();
        let primary = manifest_with(4, 1)
            .with_dual_roi(
                ocr_core::types::SubtitleAlignment::An2,
                Some(Roi::new(0.2, 0.05, 0.6, 0.1)),
                ocr_core::types::SubtitleAlignment::An8,
            )
            .with_effective_style_rule(Some("  仅保留花体  \r\n第二行  ".into()));
        TaskStore::open(&dir)
            .unwrap()
            .save_manifest(&primary)
            .unwrap();
        let secondary_dir = dir.join("secondary");
        std::fs::create_dir_all(&secondary_dir).unwrap();
        let mut secondary =
            manifest_with(4, 1).with_effective_style_rule(Some("  忽略花体  ".into()));
        secondary.roi = Roi::new(0.2, 0.05, 0.6, 0.1);
        TaskStore::open(&secondary_dir)
            .unwrap()
            .save_manifest(&secondary)
            .unwrap();

        let settings = settings_with_valid_api();
        let task = task_for(&dir, None);
        let cfg = cfg_from_task(&task, &settings, true).unwrap();
        assert!(cfg.regions.is_empty());

        let ctx = resolve_logged_region_context(&cfg);
        assert_eq!(ctx.regions.len(), 2);
        assert_eq!(
            ctx.regions[0].style_rule.as_deref(),
            Some("仅保留花体\n第二行")
        );
        assert_eq!(ctx.regions[1].style_rule.as_deref(), Some("忽略花体"));

        // 非法旧清单规则安全回退 None，不阻断续跑。
        let mut bad_primary = manifest_with(4, 1);
        bad_primary.effective_style_rule = Some("花体\u{0007}".into());
        let bad_regions = resolve_resume_log_regions(&cfg, &bad_primary, &dir);
        assert_eq!(bad_regions[0].style_rule, None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finalize_completed_dir_requires_zero_errors_and_exported_srt() {
        use ocr_core::pipeline::PipelineReport;

        let setup_dir = |tag: &str| {
            let dir = temp_dir(tag);
            let frames = dir.join("frames");
            std::fs::create_dir_all(&frames).unwrap();
            std::fs::write(frames.join("000001.jpg"), b"img").unwrap();
            let srt = dir.join("out.srt");
            std::fs::write(&srt, b"1\n00:00:01,000 --> 00:00:02,000\nhi\n").unwrap();
            (dir, frames, srt)
        };

        // 1) 完全成功且开启 auto_clean_frames：写入 .completed 并删除 frames/。
        let (dir1, frames1, srt1) = setup_dir("ok-clean");
        let ok_report = PipelineReport {
            task_dir: dir1.clone(),
            output: Some(srt1),
            ..Default::default()
        };
        let (marked, info, warn) = finalize_completed_dir(&ok_report, true);
        assert!(marked);
        assert!(info.is_some());
        assert!(warn.is_none());
        assert!(dir1.join(COMPLETED_MARKER).is_file());
        assert!(!frames1.exists());
        let _ = std::fs::remove_dir_all(&dir1);

        // 2) failed_rows > 0：不得写入 .completed，也不得删除 frames/。
        let (dir2, frames2, srt2) = setup_dir("failed-rows");
        let failed_rows_report = PipelineReport {
            task_dir: dir2.clone(),
            output: Some(srt2),
            failed_rows: 1,
            ..Default::default()
        };
        let (marked, _, _) = finalize_completed_dir(&failed_rows_report, true);
        assert!(!marked);
        assert!(!dir2.join(COMPLETED_MARKER).exists());
        assert!(frames2.is_dir());
        let _ = std::fs::remove_dir_all(&dir2);

        // 3) batch_errors > 0：不得写入 .completed，也不得删除 frames/。
        let (dir3, frames3, srt3) = setup_dir("batch-err");
        let batch_err_report = PipelineReport {
            task_dir: dir3.clone(),
            output: Some(srt3),
            batch_errors: 1,
            ..Default::default()
        };
        let (marked, _, _) = finalize_completed_dir(&batch_err_report, true);
        assert!(!marked);
        assert!(!dir3.join(COMPLETED_MARKER).exists());
        assert!(frames3.is_dir());
        let _ = std::fs::remove_dir_all(&dir3);

        // 4) cancelled 或缺少导出 SRT 文件：不得写入 .completed，也不得删除 frames/。
        let (dir4, frames4, _) = setup_dir("no-srt");
        let missing_srt_report = PipelineReport {
            task_dir: dir4.clone(),
            output: Some(dir4.join("missing.srt")),
            ..Default::default()
        };
        assert!(!finalize_completed_dir(&missing_srt_report, true).0);
        assert!(!dir4.join(COMPLETED_MARKER).exists());
        assert!(frames4.is_dir());
        let _ = std::fs::remove_dir_all(&dir4);

        // 5) 双框任务完全成功且 auto_clean_frames == true：同时清理 frames/ 与 secondary/frames/。
        let (dir5, frames5, srt5) = setup_dir("dual-clean");
        let sec_frames5 = dir5.join("secondary").join("frames");
        std::fs::create_dir_all(&sec_frames5).unwrap();
        std::fs::write(sec_frames5.join("000001.jpg"), b"img2").unwrap();
        let dual_ok_report = PipelineReport {
            task_dir: dir5.clone(),
            output: Some(srt5),
            ..Default::default()
        };
        let (marked, info, warn) = finalize_completed_dir(&dual_ok_report, true);
        assert!(marked);
        assert!(info.is_some());
        assert!(warn.is_none());
        assert!(!frames5.exists());
        assert!(!sec_frames5.exists());
        let _ = std::fs::remove_dir_all(&dir5);
    }

    #[test]
    fn resumable_scan_merges_dual_roi_and_restores_alignments() {
        use ocr_core::types::SubtitleAlignment;

        let root = temp_dir("resume-dual");
        let dir = root.join("1700000000000-000001-ep1");
        let sec_dir = dir.join("secondary");
        let store = TaskStore::open(&dir).unwrap();
        let sec_roi = Roi::new(0.1, 0.05, 0.8, 0.1);
        let primary_manifest = manifest_with(18, 40).with_dual_roi(
            SubtitleAlignment::An1,
            Some(sec_roi),
            SubtitleAlignment::An9,
        );
        store.save_manifest(&primary_manifest).unwrap();
        // 主框完成全部 3 批，但副框尚未生成 secondary/manifest.json → 仍应出现在可续跑列表。
        for i in 0..3 {
            store
                .append_result(&valid_record(&primary_manifest, i))
                .unwrap();
        }

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].primary_alignment, SubtitleAlignment::An1);
        assert_eq!(list[0].secondary_alignment, SubtitleAlignment::An9);
        assert!(list[0].secondary_roi.is_some());
        assert_eq!(list[0].batches_done, 3);
        assert_eq!(list[0].batches_total, 3);

        // 写入 secondary/manifest.json（2 批），完成第 0 批 → 合并为 4 / 5 批。
        let sec_store = TaskStore::open(&sec_dir).unwrap();
        let sec_manifest = manifest_with(18, 25);
        sec_store.save_manifest(&sec_manifest).unwrap();
        sec_store
            .append_result(&valid_record(&sec_manifest, 0))
            .unwrap();

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].batches_done, 4);
        assert_eq!(list[0].batches_total, 5);
        assert_eq!(list[0].frames_kept, 65);

        // 副框也补齐全部批次 → 主/副均已完成，不再出现在可续跑列表。
        sec_store
            .append_result(&valid_record(&sec_manifest, 1))
            .unwrap();
        assert!(read_resumable(&root).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    struct MockServer {
        base: String,
        hits: Arc<std::sync::atomic::AtomicUsize>,
        join: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.join.abort();
        }
    }

    async fn start_mock_server() -> MockServer {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let join = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let counter = counter.clone();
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
                    counter.fetch_add(1, Ordering::SeqCst);
                    let content = serde_json::json!({
                        "items": [{ "id": 1, "zh": "后续", "en": "later" }]
                    })
                    .to_string();
                    let payload = serde_json::json!({
                        "choices": [{ "message": { "role": "assistant", "content": content } }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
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
        MockServer {
            base: format!("http://{addr}"),
            hits,
            join,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_resume_preserves_phase3_run_settings() {
        use ocr_core::pipeline::{self, PipelineHooks};
        use ocr_core::types::{SubtitleAlignment, SubtitleRegionConfig, SubtitleWrap};

        let root = temp_dir("phase3-restart");
        let custom_vad = VadConfig {
            enabled: true,
            threshold: 0.62,
            hysteresis: 0.21,
            min_speech_ms: 320,
            min_silence_ms: 140,
            pad_ms: 45,
        };
        let snapshot = RunSettings {
            fps: 8.0,
            iou_threshold: 0.75,
            mad_threshold: 0.03,
            stitch_width: 1536,
            batch_size: 4,
            mode: OcrMode::Bilingual,
            target_language: Some("韩语".into()),
            text_det_dedup: false,
            pixel_diff_thresh: 42,
            min_duration_ms: 0,
            end_time_mode: EndTimeMode::LastFrame,
            min_gap_ms: 0,
            anchor_expand_x: 0.35,
            anchor_expand_y: 0.2,
            vad: custom_vad.clone(),
            ..RunSettings::default()
        };

        // ---- 场景 1：80ms 字幕在 min_duration_ms=0 / min_gap_ms=0 快照下续跑导出 ----
        let task_dir = root.join("1700000000000-000001-short");
        let store = TaskStore::open(&task_dir).unwrap();
        let frames_dir = task_dir.join("frames");
        std::fs::create_dir_all(&frames_dir).unwrap();
        let frame_img = image::RgbImage::from_pixel(64, 32, image::Rgb([255, 255, 255]));
        let mut frames = Vec::new();
        for id in 1..=5u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            frame_img.save(task_dir.join(&rel)).unwrap();
            let (start, end) = if id == 1 {
                (1000, 1080)
            } else {
                (id as u64 * 1000, id as u64 * 1000 + 500)
            };
            frames.push(FrameEntry {
                id,
                start_ms: start,
                end_ms: end,
                image: rel,
                source: None,
            });
        }
        let video_path = root.join("ep1.mp4");
        std::fs::write(&video_path, b"video").unwrap();
        let mut manifest = Manifest::new(
            VideoMeta {
                path: video_path.clone(),
                width: 1920,
                height: 1080,
                duration_ms: 60_000,
                fps: 30.0,
                bit_depth: Some(8),
                codec: Some("h264".into()),
                pix_fmt: Some("yuv420p".into()),
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            snapshot.mode,
            snapshot.fps,
            snapshot.dedup_mode,
            snapshot.stitch_width,
            snapshot.batch_size,
            frames,
        )
        .with_target_language(snapshot.target_language.clone())
        .with_wrap(SubtitleWrap::default(), SubtitleWrap::default());
        // manifest 字段故意与快照冲突，证明恢复时优先使用 task_run_settings.json。
        manifest.vad_enabled = Some(false);
        manifest.pixel_diff_thresh = Some(7);
        manifest.min_duration_ms = Some(200);
        manifest.end_time_mode = Some("next_frame".into());
        store.save_manifest(&manifest).unwrap();
        let mut batch0 = valid_record(&manifest, 0);
        batch0.items[0].zh = "短字幕".into();
        batch0.items[0].en = "short".into();
        for item in batch0.items.iter_mut().skip(1) {
            item.zh.clear();
            item.en.clear();
        }
        store.append_result(&batch0).unwrap();
        save_task_run_settings(&task_dir, &snapshot).unwrap();

        let mock = start_mock_server().await;
        let mut settings = Settings::default();
        settings.api.base_url = format!("{}/v1", mock.base);
        settings.api.api_key = "sk-test-123456".into();
        settings.api.model = "mock-vl".into();
        settings.output_policy = OutputPolicy::TaskDir;
        // 全局设置改为完全不同的 Phase 3 参数，不得影响已有任务续跑。
        settings.run = RunSettings {
            fps: 1.0,
            stitch_width: 512,
            batch_size: 18,
            min_duration_ms: 300,
            min_gap_ms: 80,
            pixel_diff_thresh: 9,
            end_time_mode: EndTimeMode::NextFrame,
            anchor_expand_x: 0.1,
            anchor_expand_y: 0.05,
            vad: VadConfig::default(),
            ..RunSettings::default()
        };

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1, "应恢复 1 个未完成任务：{list:?}");
        let item = &list[0];
        assert_eq!(item.run.min_duration_ms, 0);
        assert_eq!(item.run.min_gap_ms, 0);
        assert_eq!(item.run.pixel_diff_thresh, 42);
        assert_eq!(item.run.end_time_mode, EndTimeMode::LastFrame);
        assert_eq!(item.run.vad, custom_vad);
        assert_eq!(item.frames_kept, 5);
        assert_eq!(item.batches_done, 1);
        assert_eq!(item.batches_total, 2);

        let task = task_from_resumable(item);
        assert_eq!(task.progress.frames_kept, 5);
        assert_eq!(task.progress.batches_done, 1);
        assert_eq!(task.progress.resumed_from, Some(1));
        let cfg = cfg_for_queued_task(&task, &settings).unwrap();
        assert_eq!(cfg.resume_dir.as_deref(), Some(task_dir.as_path()));
        assert!(cfg.input.is_none());
        assert!(cfg.roi.is_none());
        assert_eq!(cfg.min_duration_ms, 0);
        assert_eq!(cfg.min_gap_ms, 0);
        assert_eq!(cfg.pixel_diff_thresh, 42);
        assert_eq!(cfg.end_time_mode, EndTimeMode::LastFrame);
        assert_eq!(cfg.vad, custom_vad);
        assert_eq!(cfg.fps, 8.0);
        assert_eq!(cfg.stitch_width, 1536);
        assert_eq!(cfg.batch_size, 4);
        assert_eq!(cfg.target_language.as_deref(), Some("韩语"));
        assert!(!cfg.text_det_dedup);
        assert_eq!(cfg.anchor_expand_x, 0.35);
        assert_eq!(cfg.anchor_expand_y, 0.2);
        cfg.validate().expect("恢复后的 Phase 3 配置应通过校验");

        let report = pipeline::run_with(&cfg, PipelineHooks::default())
            .await
            .expect("续跑导出应成功");
        assert_eq!(report.frames_extracted, 0, "续跑必须复用已有帧，不得重抽帧");
        assert_eq!(report.frames_kept, 5);
        assert_eq!(report.batches_skipped, 1);
        assert_eq!(
            report.batches_run,
            1,
            "batches_done={} total={} frames={} parsed={} failed={}",
            report.batches_skipped + report.batches_run,
            report.batches_total,
            report.frames_kept,
            report.items_parsed,
            report.failed_rows
        );
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
        let content = std::fs::read_to_string(task_dir.join("output.srt")).unwrap();
        assert!(
            content.contains("00:00:01,000 --> 00:00:01,080"),
            "80ms 字幕不得被默认 min_duration_ms=100 过滤：{content}"
        );
        assert!(content.contains("短字幕"), "{content}");
        assert_eq!(report.segments_exported, 2);

        // ---- 场景 2：双区域任务只完成首区域抽帧，重启后保留参数与锚点拓展并复用已有帧 ----
        let dual_dir = root.join("1700000000001-000002-dual");
        let dual_store = TaskStore::open(&dual_dir).unwrap();
        let dual_frames_dir = dual_dir.join("frames");
        std::fs::create_dir_all(&dual_frames_dir).unwrap();
        let mut dual_frames = Vec::new();
        for id in 1..=2u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            let bytes = format!("kept-primary-frame-{id}");
            std::fs::write(dual_dir.join(&rel), bytes).unwrap();
            dual_frames.push(FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: id as u64 * 1000 + 500,
                image: rel,
                source: None,
            });
        }
        let region1: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r1",
            "slot": 1,
            "roi": {"x": 0.1, "y": 0.8, "w": 0.8, "h": 0.1},
            "anchor": {
                "id": 1,
                "cx": 0.5,
                "cy": 0.88,
                "height": 0.06,
                "language": "zh"
            }
        }))
        .unwrap();
        let region2: SubtitleRegionDto = serde_json::from_value(serde_json::json!({
            "id": "r2",
            "slot": 2,
            "roi": {"x": 0.1, "y": 0.05, "w": 0.8, "h": 0.1},
            "anchor": {
                "id": 2,
                "cx": 0.4,
                "cy": 0.1,
                "height": 0.07,
                "language": "en",
                "dedup_expand_x": 0.5,
                "dedup_expand_y": 0.15
            }
        }))
        .unwrap();
        let dual_regions: Vec<SubtitleRegionConfig> = vec![
            region1
                .to_config_with_expand(f64::from(0.35_f32), f64::from(0.2_f32))
                .unwrap(),
            region2
                .to_config_with_expand(f64::from(0.35_f32), f64::from(0.2_f32))
                .unwrap(),
        ];
        let dual_run = RunSettings {
            fps: 6.0,
            stitch_width: 1280,
            batch_size: 4,
            mode: OcrMode::Bilingual,
            text_det_dedup: true,
            ..snapshot.clone()
        };
        let dual_video = root.join("dual.mp4");
        std::fs::write(&dual_video, b"video").unwrap();
        let mut dual_manifest = Manifest::new(
            VideoMeta {
                path: dual_video,
                width: 1920,
                height: 1080,
                duration_ms: 60_000,
                fps: 30.0,
                bit_depth: Some(8),
                codec: Some("h264".into()),
                pix_fmt: Some("yuv420p".into()),
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            dual_regions[0].roi,
            dual_run.mode,
            dual_run.fps,
            dual_run.dedup_mode,
            dual_run.stitch_width,
            dual_run.batch_size,
            dual_frames,
        )
        .with_dual_roi(
            SubtitleAlignment::An2,
            Some(dual_regions[1].roi),
            SubtitleAlignment::An8,
        )
        .with_regions(dual_regions.clone());
        dual_manifest.pixel_diff_thresh = Some(7);
        dual_manifest.end_time_mode = Some("next_frame".into());
        dual_manifest.min_duration_ms = Some(200);
        dual_manifest.vad_enabled = Some(false);
        dual_store.save_manifest(&dual_manifest).unwrap();
        // 首个区域识别批次已完成，但第二区域尚未抽帧（无 secondary/manifest.json）。
        dual_store
            .append_result(&valid_record(&dual_manifest, 0))
            .unwrap();
        save_task_run_settings(&dual_dir, &dual_run).unwrap();

        let list = read_resumable(&root);
        assert_eq!(list.len(), 1, "双区域缺副框 manifest 仍应可续跑：{list:?}");
        let dual_item = &list[0];
        assert_eq!(dual_item.task_id, "1700000000001-000002-dual");
        assert_eq!(dual_item.frames_kept, 2);
        assert_eq!(dual_item.run.pixel_diff_thresh, 42);
        assert_eq!(dual_item.run.end_time_mode, EndTimeMode::LastFrame);
        assert_eq!(dual_item.run.vad, custom_vad);
        assert_eq!(dual_item.run.min_duration_ms, 0);
        assert_eq!(dual_item.run.min_gap_ms, 0);
        assert_eq!(dual_item.run.fps, 6.0);
        assert_eq!(dual_item.run.stitch_width, 1280);
        assert_eq!(dual_item.regions.len(), 2);

        let dual_task = task_from_resumable(dual_item);
        assert_eq!(dual_task.regions.len(), 2);
        let dual_cfg = cfg_for_queued_task(&dual_task, &settings).unwrap();
        assert_eq!(dual_cfg.resume_dir.as_deref(), Some(dual_dir.as_path()));
        assert!(dual_cfg.input.is_none());
        assert!(dual_cfg.roi.is_none());
        assert_eq!(dual_cfg.pixel_diff_thresh, 42);
        assert_eq!(dual_cfg.end_time_mode, EndTimeMode::LastFrame);
        assert_eq!(dual_cfg.vad, custom_vad);
        assert_eq!(dual_cfg.min_duration_ms, 0);
        assert_eq!(dual_cfg.min_gap_ms, 0);
        assert_eq!(dual_cfg.fps, 6.0);
        assert_eq!(dual_cfg.stitch_width, 1280);
        assert_eq!(dual_cfg.regions.len(), 2);
        let anchor0 = dual_cfg.regions[0]
            .anchor
            .as_ref()
            .expect("首区域锚点应保留");
        assert_eq!(anchor0.id, 1);
        assert!((anchor0.dedup_expand_x - f64::from(0.35_f32)).abs() < 1e-12);
        assert!((anchor0.dedup_expand_y - f64::from(0.2_f32)).abs() < 1e-12);
        let anchor1 = dual_cfg.regions[1]
            .anchor
            .as_ref()
            .expect("次区域锚点应保留");
        assert_eq!(anchor1.id, 2);
        assert!((anchor1.dedup_expand_x - 0.5).abs() < 1e-12);
        assert!((anchor1.dedup_expand_y - 0.15).abs() < 1e-12);
        dual_cfg.validate().expect("双区域恢复配置应通过校验");
        // 已有帧与 manifest 保持原样，续跑通过 resume_dir 复用，不重抽首区域。
        let validated = pipeline::load_and_validate_manifest(&dual_store, &dual_dir)
            .expect("已有帧应仍完整可复用");
        assert_eq!(validated.frames.len(), 2);
        for id in 1..=2u32 {
            let bytes = std::fs::read(dual_dir.join(format!("frames/{id:06}.jpg"))).unwrap();
            assert_eq!(bytes, format!("kept-primary-frame-{id}").into_bytes());
        }

        // ---- 场景 3：旧任务无快照时回退 manifest 字段 + RunSettings::default() ----
        let legacy_dir = root.join("1700000000002-000003-legacy");
        let legacy_store = TaskStore::open(&legacy_dir).unwrap();
        let legacy_frames_dir = legacy_dir.join("frames");
        std::fs::create_dir_all(&legacy_frames_dir).unwrap();
        let mut legacy_frames = Vec::new();
        for id in 1..=6u32 {
            let rel = PathBuf::from(format!("frames/{id:06}.jpg"));
            std::fs::write(legacy_dir.join(&rel), b"img").unwrap();
            legacy_frames.push(FrameEntry {
                id,
                start_ms: id as u64 * 1000,
                end_ms: id as u64 * 1000 + 500,
                image: rel,
                source: None,
            });
        }
        let mut legacy_manifest = Manifest::new(
            VideoMeta {
                path: root.join("legacy.mp4"),
                width: 1920,
                height: 1080,
                duration_ms: 60_000,
                fps: 30.0,
                bit_depth: Some(8),
                codec: Some("h264".into()),
                pix_fmt: Some("yuv420p".into()),
                subtitle_streams: Vec::new(),
                container: None,
                audio_codec: None,
            },
            Roi::new(0.1, 0.8, 0.8, 0.1),
            OcrMode::Zh,
            2.0,
            ocr_core::types::DedupMode::Iou,
            1280,
            4,
            legacy_frames,
        )
        .with_target_language(Some("日语".into()));
        legacy_manifest.vad_enabled = Some(true);
        legacy_manifest.pixel_diff_thresh = Some(42);
        legacy_manifest.min_duration_ms = Some(0);
        legacy_manifest.end_time_mode = Some("last_frame".into());
        legacy_store.save_manifest(&legacy_manifest).unwrap();
        legacy_store
            .append_result(&valid_record(&legacy_manifest, 0))
            .unwrap();
        assert!(!task_run_settings_path(&legacy_dir).exists());

        let list = read_resumable(&root);
        let legacy_item = list
            .iter()
            .find(|item| item.task_id == "1700000000002-000003-legacy")
            .expect("旧任务应从 manifest 回退恢复");
        let legacy_run = &legacy_item.run;
        assert_eq!(legacy_run.mode, OcrMode::Zh);
        assert_eq!(legacy_run.target_language.as_deref(), Some("日语"));
        assert_eq!(legacy_run.batch_size, 4);
        assert_eq!(legacy_run.stitch_width, 1280);
        assert_eq!(legacy_run.pixel_diff_thresh, 42);
        assert_eq!(legacy_run.min_duration_ms, 0);
        assert_eq!(legacy_run.end_time_mode, EndTimeMode::LastFrame);
        assert!(legacy_run.vad.enabled);
        assert_eq!(legacy_run.vad.threshold, VadConfig::default().threshold);
        assert_eq!(legacy_run.min_gap_ms, RunSettings::default().min_gap_ms);
        assert_eq!(
            legacy_run.anchor_expand_x,
            RunSettings::default().anchor_expand_x
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_settings_from_manifest_restores_explicit_vad_enabled_false() {
        let mut manifest = manifest_with(4, 1);
        manifest.vad_enabled = Some(false);
        let run = run_settings_from_manifest(&manifest);
        assert!(!run.vad.enabled, "manifest 显式关闭 VAD 必须恢复为 false");
        assert_eq!(run.vad.threshold, VadConfig::default().threshold);

        manifest.vad_enabled = None;
        let run = run_settings_from_manifest(&manifest);
        assert!(run.vad.enabled, "缺省 manifest 应沿用新的默认开启");
    }

    fn cfg_for_region_logs(tag: &str) -> RunConfig {
        let dir = temp_dir(tag);
        let settings = settings_with_valid_api();
        let task = task_for(
            &dir,
            Some(RoiDto {
                x: 0.1,
                y: 0.8,
                w: 0.8,
                h: 0.1,
            }),
        );
        let cfg = cfg_from_task(&task, &settings, false).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        cfg
    }

    fn region_config(slot: u8, roi: Roi, anchor: bool) -> SubtitleRegionConfig {
        let mut region =
            SubtitleRegionConfig::new(slot, roi, ocr_core::types::SubtitleAlignment::default());
        if anchor {
            region.anchor = Some(SubtitleAnchorLine::default());
        }
        region
    }

    #[test]
    fn region_start_summary_covers_single_dual_and_mixed_regions() {
        // PGS 直出模式保留独立分支。
        let mut pgs_cfg = cfg_for_region_logs("region-log-pgs");
        pgs_cfg.pgs_subtitle_index = Some(0);
        assert_eq!(
            format_region_start_summary(&pgs_cfg),
            "框区：PGS 直出模式，不启用主/副框区"
        );

        // 单区：旧字段 roi 回退为 1 个区域框。
        let mut single_cfg = cfg_for_region_logs("region-log-single");
        single_cfg.regions.clear();
        single_cfg.roi = Some(Roi::new(0.1, 0.8, 0.8, 0.1));
        single_cfg.secondary_roi = None;
        let single = format_region_start_summary(&single_cfg);
        assert!(single.contains("共 1 个区域"), "{single}");
        assert!(single.contains("#1 区域框"), "{single}");
        assert!(
            single.contains("x=0.100 y=0.800 w=0.800 h=0.100"),
            "{single}"
        );

        // 双区：旧字段 primary + secondary 回退为 2 个区域框。
        let mut dual_cfg = cfg_for_region_logs("region-log-dual");
        dual_cfg.regions.clear();
        dual_cfg.roi = Some(Roi::new(0.1, 0.8, 0.8, 0.1));
        dual_cfg.secondary_roi = Some(Roi::new(0.1, 0.05, 0.8, 0.1));
        let dual = format_region_start_summary(&dual_cfg);
        assert!(dual.contains("共 2 个区域"), "{dual}");
        assert!(dual.contains("#1 区域框"), "{dual}");
        assert!(dual.contains("#2 区域框"), "{dual}");
        assert!(dual.contains("y=0.050"), "{dual}");

        // 3+ 混合区域：字幕行（anchor）与区域框（box）混合枚举。
        let mut mixed_cfg = cfg_for_region_logs("region-log-mixed");
        mixed_cfg.regions = vec![
            region_config(1, Roi::new(0.1, 0.85, 0.8, 0.08), true),
            region_config(2, Roi::new(0.1, 0.70, 0.8, 0.08), false),
            region_config(3, Roi::new(0.1, 0.05, 0.8, 0.08), true),
        ];
        let mixed = format_region_start_summary(&mixed_cfg);
        assert!(mixed.contains("共 3 个区域"), "{mixed}");
        assert!(mixed.contains("#1 字幕行"), "{mixed}");
        assert!(mixed.contains("#2 区域框"), "{mixed}");
        assert!(mixed.contains("#3 字幕行"), "{mixed}");
        assert!(mixed.contains("y=0.050"), "{mixed}");
    }

    #[test]
    fn region_report_lines_include_all_five_metrics() {
        let regions = vec![
            RegionPipelineReport {
                slot: 1,
                kind: RegionKind::Anchor,
                det_frames: 120,
                blank_frames_filtered: 30,
                cloud_keyframes: 90,
                cloud_batches: 5,
                segments_exported: 17,
                ..Default::default()
            },
            RegionPipelineReport {
                slot: 2,
                kind: RegionKind::Box,
                det_frames: 80,
                blank_frames_filtered: 10,
                cloud_keyframes: 60,
                cloud_batches: 4,
                segments_exported: 9,
                ..Default::default()
            },
        ];
        let lines = format_region_report_lines(&regions);
        assert_eq!(lines.len(), 2);
        for needle in [
            "#1 字幕行",
            "本地检测 120 帧",
            "空框拦截 30 帧",
            "云端识别关键帧总数 90 帧",
            "计划批次 5 批",
            "产出字幕 17 条",
        ] {
            assert!(lines[0].contains(needle), "缺少 {needle}：{}", lines[0]);
        }
        for needle in [
            "#2 区域框",
            "本地检测 80 帧",
            "空框拦截 10 帧",
            "云端识别关键帧总数 60 帧",
            "计划批次 4 批",
            "产出字幕 9 条",
        ] {
            assert!(lines[1].contains(needle), "缺少 {needle}：{}", lines[1]);
        }
        assert!(format_region_report_lines(&[]).is_empty());
    }

    #[test]
    fn region_report_lines_use_total_and_plan_wording_for_resume_and_cancel() {
        let resumed = RegionPipelineReport {
            slot: 1,
            kind: RegionKind::Anchor,
            det_frames: 0,
            blank_frames_filtered: 0,
            cloud_keyframes: 12,
            cloud_batches: 3,
            segments_exported: 12,
            ..Default::default()
        };
        let canceled = RegionPipelineReport {
            slot: 2,
            kind: RegionKind::Box,
            det_frames: 4,
            blank_frames_filtered: 1,
            cloud_keyframes: 0,
            cloud_batches: 4,
            segments_exported: 0,
            ..Default::default()
        };
        let lines = format_region_report_lines(&[resumed, canceled]);
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].contains("云端识别关键帧总数 12 帧 / 计划批次 3 批"),
            "{}",
            lines[0]
        );
        assert!(!lines[0].contains("送云端关键帧"), "{}", lines[0]);
        assert!(
            lines[1].contains("云端识别关键帧总数 0 帧 / 计划批次 4 批"),
            "{}",
            lines[1]
        );
        assert!(lines[1].contains("产出字幕 0 条"), "{}", lines[1]);
    }

    #[test]
    fn report_to_dto_maps_region_stats() {
        let report = ocr_core::pipeline::PipelineReport {
            regions: vec![
                RegionPipelineReport {
                    slot: 2,
                    kind: RegionKind::Box,
                    det_frames: 15,
                    blank_frames_filtered: 3,
                    cloud_keyframes: 12,
                    cloud_batches: 2,
                    segments_exported: 4,
                    pre_ocr_mode: "observe".into(),
                    pre_ocr_filtered: 0,
                    pre_ocr_would_filter: 3,
                    pre_ocr_visual_rescued: 2,
                    pre_ocr_weak_speech_rescued: 1,
                    pre_ocr_box_visual_passed: 3,
                    pre_ocr_box_visual_unknown: 1,
                    vad_gap_rescued_frames: 2,
                    role: RegionRole::Note,
                    name: Some(" 注释区 ".into()),
                },
                RegionPipelineReport {
                    slot: 1,
                    kind: RegionKind::Anchor,
                    det_frames: 20,
                    blank_frames_filtered: 8,
                    cloud_keyframes: 10,
                    cloud_batches: 1,
                    segments_exported: 7,
                    pre_ocr_mode: "enforce".into(),
                    pre_ocr_filtered: 4,
                    pre_ocr_would_filter: 4,
                    pre_ocr_visual_rescued: 1,
                    pre_ocr_weak_speech_rescued: 2,
                    pre_ocr_box_visual_passed: 0,
                    pre_ocr_box_visual_unknown: 0,
                    vad_gap_rescued_frames: 0,
                    role: RegionRole::General,
                    name: None,
                },
            ],
            ..Default::default()
        };
        let dto = report_to_dto(&report);
        assert_eq!(dto.regions.len(), 2);
        assert_eq!(dto.regions[0].slot, 2);
        assert_eq!(dto.regions[0].kind, "box");
        assert_eq!(dto.regions[0].det_frames, 15);
        assert_eq!(dto.regions[0].blank_frames_filtered, 3);
        assert_eq!(dto.regions[0].cloud_keyframes, 12);
        assert_eq!(dto.regions[0].cloud_batches, 2);
        assert_eq!(dto.regions[0].segments_exported, 4);
        assert_eq!(dto.regions[0].pre_ocr_mode, "observe");
        assert_eq!(dto.regions[0].pre_ocr_filtered, 0);
        assert_eq!(dto.regions[0].pre_ocr_would_filter, 3);
        assert_eq!(dto.regions[0].pre_ocr_visual_rescued, 2);
        assert_eq!(dto.regions[0].pre_ocr_weak_speech_rescued, 1);
        assert_eq!(dto.regions[0].pre_ocr_box_visual_passed, 3);
        assert_eq!(dto.regions[0].pre_ocr_box_visual_unknown, 1);
        assert_eq!(dto.regions[0].vad_gap_rescued_frames, 2);
        assert_eq!(dto.regions[0].role, RegionRole::Note);
        assert_eq!(dto.regions[0].name.as_deref(), Some(" 注释区 "));
        assert_eq!(dto.regions[1].slot, 1);
        assert_eq!(dto.regions[1].kind, "anchor");
        assert_eq!(dto.regions[1].segments_exported, 7);
        assert_eq!(dto.regions[1].pre_ocr_mode, "enforce");
        assert_eq!(dto.regions[1].pre_ocr_filtered, 4);
        assert_eq!(dto.regions[1].pre_ocr_would_filter, 4);
        assert_eq!(dto.regions[1].pre_ocr_visual_rescued, 1);
        assert_eq!(dto.regions[1].pre_ocr_weak_speech_rescued, 2);
    }

    #[test]
    fn region_report_line_pre_ocr_suffix_for_off_observe_and_enforce() {
        let base = RegionPipelineReport {
            slot: 1,
            kind: RegionKind::Anchor,
            det_frames: 100,
            blank_frames_filtered: 20,
            cloud_keyframes: 80,
            cloud_batches: 4,
            segments_exported: 12,
            ..Default::default()
        };
        let base_line = format_region_report_line(&base);
        assert!(
            !base_line.contains("前置观察") && !base_line.contains("静音拦截"),
            "旧/空模式文案不得追加过滤诊断：{base_line}"
        );

        // Off 模式即使有统计也保持原有文案完全不变。
        let off = RegionPipelineReport {
            pre_ocr_mode: "off".into(),
            pre_ocr_filtered: 5,
            pre_ocr_would_filter: 5,
            pre_ocr_visual_rescued: 2,
            pre_ocr_weak_speech_rescued: 1,
            ..base.clone()
        };
        assert_eq!(format_region_report_line(&off), base_line);

        // Observe：仅显示可拦截与豁免/弱人声救回，不显示实际静音拦截。
        let observe = RegionPipelineReport {
            pre_ocr_mode: "observe".into(),
            pre_ocr_filtered: 0,
            pre_ocr_would_filter: 6,
            pre_ocr_visual_rescued: 3,
            pre_ocr_weak_speech_rescued: 2,
            ..base.clone()
        };
        let observe_line = format_region_report_line(&observe);
        assert!(
            observe_line.contains("前置观察可拦截 6 帧（视觉豁免 3 / 弱人声豁免 2）"),
            "{observe_line}"
        );
        assert!(!observe_line.contains("静音拦截"), "{observe_line}");

        // Enforce：显示实际静音拦截与豁免/弱人声救回。
        let enforce = RegionPipelineReport {
            pre_ocr_mode: "enforce".into(),
            pre_ocr_filtered: 4,
            pre_ocr_would_filter: 4,
            pre_ocr_visual_rescued: 1,
            pre_ocr_weak_speech_rescued: 2,
            ..base.clone()
        };
        let enforce_line = format_region_report_line(&enforce);
        assert!(
            enforce_line.contains("静音拦截 4 帧（视觉豁免 1 / 弱人声豁免 2）"),
            "{enforce_line}"
        );
        assert!(!enforce_line.contains("前置观察"), "{enforce_line}");

        // 非 Off 但全零统计保持简洁，不追加后缀。
        for mode in ["observe", "enforce"] {
            let zero = RegionPipelineReport {
                pre_ocr_mode: mode.into(),
                ..base.clone()
            };
            assert_eq!(format_region_report_line(&zero), base_line, "mode={mode}");
        }

        // 仅存在视觉/弱人声豁免统计时 Observe/Enforce 仍展示诊断。
        let observe_rescued_only = RegionPipelineReport {
            pre_ocr_mode: "observe".into(),
            pre_ocr_visual_rescued: 2,
            ..base.clone()
        };
        assert!(format_region_report_line(&observe_rescued_only)
            .contains("前置观察可拦截 0 帧（视觉豁免 2 / 弱人声豁免 0）"));
        let enforce_rescued_only = RegionPipelineReport {
            pre_ocr_mode: "enforce".into(),
            pre_ocr_weak_speech_rescued: 1,
            ..base
        };
        assert!(format_region_report_line(&enforce_rescued_only)
            .contains("静音拦截 0 帧（视觉豁免 0 / 弱人声豁免 1）"));
    }

    #[test]
    fn region_report_line_box_uses_visual_gate_copy() {
        let base = RegionPipelineReport {
            slot: 2,
            kind: RegionKind::Box,
            det_frames: 80,
            blank_frames_filtered: 10,
            cloud_keyframes: 60,
            cloud_batches: 4,
            segments_exported: 9,
            ..Default::default()
        };
        let base_line = format_region_report_line(&base);

        // Enforce：纯视觉门控文案，不得出现静音/弱人声字样。
        let enforce = RegionPipelineReport {
            pre_ocr_mode: "enforce".into(),
            pre_ocr_filtered: 5,
            pre_ocr_would_filter: 5,
            pre_ocr_box_visual_passed: 3,
            pre_ocr_box_visual_unknown: 2,
            ..base.clone()
        };
        let enforce_line = format_region_report_line(&enforce);
        assert!(
            enforce_line.contains("视觉拦截 5 帧（视觉通过 3 / 视觉未知放行 2）"),
            "{enforce_line}"
        );
        assert!(!enforce_line.contains("静音拦截"), "{enforce_line}");
        assert!(!enforce_line.contains("弱人声豁免"), "{enforce_line}");

        // Observe：纯视觉观察文案。
        let observe = RegionPipelineReport {
            pre_ocr_mode: "observe".into(),
            pre_ocr_would_filter: 4,
            pre_ocr_box_visual_passed: 2,
            pre_ocr_box_visual_unknown: 1,
            ..base.clone()
        };
        let observe_line = format_region_report_line(&observe);
        assert!(
            observe_line.contains("视觉观察可拦截 4 帧（视觉通过 2 / 视觉未知放行 1）"),
            "{observe_line}"
        );
        assert!(!observe_line.contains("静音拦截"), "{observe_line}");
        assert!(!observe_line.contains("弱人声豁免"), "{observe_line}");

        // 全零统计不追加后缀。
        for mode in ["observe", "enforce"] {
            let zero = RegionPipelineReport {
                pre_ocr_mode: mode.into(),
                ..base.clone()
            };
            assert_eq!(format_region_report_line(&zero), base_line, "mode={mode}");
        }

        // 旧/空/off 模式即使有统计也不追加后缀。
        let off = RegionPipelineReport {
            pre_ocr_mode: "off".into(),
            pre_ocr_filtered: 5,
            pre_ocr_would_filter: 5,
            pre_ocr_box_visual_passed: 3,
            pre_ocr_box_visual_unknown: 2,
            ..base
        };
        assert_eq!(format_region_report_line(&off), base_line);
    }

    #[test]
    fn region_report_line_formats_role_and_name_tags() {
        let line = |mut region: RegionPipelineReport| {
            if region.slot == 0 {
                region.slot = 1;
            }
            format_region_report_line(&region)
        };

        let note_box = line(RegionPipelineReport {
            slot: 2,
            kind: RegionKind::Box,
            role: RegionRole::Note,
            ..Default::default()
        });
        assert!(
            note_box.contains("按区域诊断 #2 区域框（注释）："),
            "{note_box}"
        );

        let named_note = line(RegionPipelineReport {
            slot: 2,
            kind: RegionKind::Box,
            role: RegionRole::Note,
            name: Some("  场景说明  ".into()),
            ..Default::default()
        });
        assert!(
            named_note.contains("区域框（注释 · 场景说明）"),
            "{named_note}"
        );

        // 名称已包含角色短标签时不重复拼接角色。
        let named_note_repeated = line(RegionPipelineReport {
            slot: 2,
            kind: RegionKind::Box,
            role: RegionRole::Note,
            name: Some("注释说明".into()),
            ..Default::default()
        });
        assert!(
            named_note_repeated.contains("区域框（注释说明）"),
            "{named_note_repeated}"
        );
        assert!(
            !named_note_repeated.contains("注释 · "),
            "{named_note_repeated}"
        );

        let ost_anchor = line(RegionPipelineReport {
            slot: 1,
            kind: RegionKind::Anchor,
            role: RegionRole::Ost,
            ..Default::default()
        });
        assert!(ost_anchor.contains("字幕行（OST）"), "{ost_anchor}");

        let ost_anchor_named = line(RegionPipelineReport {
            slot: 1,
            kind: RegionKind::Anchor,
            role: RegionRole::Ost,
            name: Some("OST 歌词".into()),
            ..Default::default()
        });
        assert!(
            ost_anchor_named.contains("字幕行（OST 歌词）"),
            "{ost_anchor_named}"
        );

        let ost_anchor_plain_name = line(RegionPipelineReport {
            slot: 1,
            kind: RegionKind::Anchor,
            role: RegionRole::Ost,
            name: Some("歌词".into()),
            ..Default::default()
        });
        assert!(
            ost_anchor_plain_name.contains("字幕行（OST · 歌词）"),
            "{ost_anchor_plain_name}"
        );

        let general_box_named = line(RegionPipelineReport {
            slot: 1,
            kind: RegionKind::Box,
            role: RegionRole::General,
            name: Some("主区域".into()),
            ..Default::default()
        });
        assert!(
            general_box_named.contains("区域框（主区域）"),
            "{general_box_named}"
        );

        let dialogue_anchor = line(RegionPipelineReport {
            slot: 1,
            kind: RegionKind::Anchor,
            role: RegionRole::Dialogue,
            ..Default::default()
        });
        assert!(
            dialogue_anchor.contains("字幕行（主对白）"),
            "{dialogue_anchor}"
        );
    }

    #[test]
    fn region_report_line_skipping_vad_anchor_uses_visual_gate_copy() {
        let enforce = RegionPipelineReport {
            slot: 1,
            kind: RegionKind::Anchor,
            role: RegionRole::Ost,
            name: None,
            pre_ocr_mode: "enforce".into(),
            pre_ocr_filtered: 5,
            pre_ocr_would_filter: 5,
            pre_ocr_box_visual_passed: 3,
            pre_ocr_box_visual_unknown: 2,
            ..Default::default()
        };
        let enforce_line = format_region_report_line(&enforce);
        assert!(
            enforce_line.contains("按区域诊断 #1 字幕行（OST）："),
            "{enforce_line}"
        );
        assert!(
            enforce_line.contains("视觉拦截 5 帧（视觉通过 3 / 视觉未知放行 2）"),
            "{enforce_line}"
        );
        assert!(!enforce_line.contains("静音拦截"), "{enforce_line}");
        assert!(!enforce_line.contains("弱人声豁免"), "{enforce_line}");

        let observe = RegionPipelineReport {
            slot: 1,
            kind: RegionKind::Anchor,
            role: RegionRole::Note,
            name: Some("注释行".into()),
            pre_ocr_mode: "observe".into(),
            pre_ocr_would_filter: 4,
            pre_ocr_box_visual_passed: 2,
            pre_ocr_box_visual_unknown: 1,
            ..Default::default()
        };
        let observe_line = format_region_report_line(&observe);
        assert!(
            observe_line.contains("视觉观察可拦截 4 帧（视觉通过 2 / 视觉未知放行 1）"),
            "{observe_line}"
        );
        assert!(!observe_line.contains("静音拦截"), "{observe_line}");
        assert!(!observe_line.contains("弱人声豁免"), "{observe_line}");

        // 非跳 VAD 的字幕行仍沿用音频门控文案。
        let dialogue_anchor = RegionPipelineReport {
            slot: 1,
            kind: RegionKind::Anchor,
            role: RegionRole::Dialogue,
            pre_ocr_mode: "enforce".into(),
            pre_ocr_filtered: 2,
            pre_ocr_visual_rescued: 1,
            ..Default::default()
        };
        let dialogue_line = format_region_report_line(&dialogue_anchor);
        assert!(
            dialogue_line.contains("静音拦截 2 帧（视觉豁免 1 / 弱人声豁免 0）"),
            "{dialogue_line}"
        );
    }

    #[test]
    fn region_start_summary_formats_role_and_name_tags() {
        let mut note_box = SubtitleRegionConfig::new(
            1,
            Roi::new(0.1, 0.8, 0.8, 0.1),
            ocr_core::types::SubtitleAlignment::An2,
        );
        note_box.role = RegionRole::Note;
        note_box.name = Some("  场景说明  ".into());
        let mut ost_anchor = SubtitleRegionConfig::new(
            2,
            Roi::new(0.1, 0.7, 0.8, 0.1),
            ocr_core::types::SubtitleAlignment::An8,
        );
        ost_anchor.role = RegionRole::Ost;
        ost_anchor.anchor = Some(SubtitleAnchorLine::default());
        let cfg = RunConfig {
            regions: vec![note_box, ost_anchor],
            ..Default::default()
        };
        let summary = format_region_start_summary(&cfg);
        assert!(
            summary.contains("#1 区域框（注释 · 场景说明）"),
            "{summary}"
        );
        assert!(summary.contains("#2 字幕行（OST）"), "{summary}");
    }

    #[test]
    fn region_log_resume_preserves_manifest_role_and_requested_name() {
        let root = temp_dir("region-log-resume-role-name");
        let dir = root.join("task");
        std::fs::create_dir_all(&dir).unwrap();
        let primary_roi = Roi::new(0.1, 0.8, 0.8, 0.1);
        let manifest_region = SubtitleRegionConfig {
            slot: 1,
            roi: primary_roi,
            mode: None,
            alignment: ocr_core::types::SubtitleAlignment::An2,
            wrap: Default::default(),
            anchor: None,
            style_rule: None,
            role: RegionRole::Note,
            name: Some("  清单名称  ".into()),
        };
        let manifest = manifest_with(4, 1).with_regions(vec![manifest_region]);
        let mut cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            ..Default::default()
        };

        // 无显式请求名：保留清单归一化名称与 role。
        let regions = resolve_resume_log_regions(&cfg, &manifest, &dir);
        assert_eq!(regions[0].role, RegionRole::Note);
        assert_eq!(regions[0].name.as_deref(), Some("清单名称"));

        // 显式请求名称覆盖名称，但 role 仍以清单为准。
        let mut requested =
            SubtitleRegionConfig::new(1, primary_roi, ocr_core::types::SubtitleAlignment::An2);
        requested.role = RegionRole::Ost;
        requested.name = Some("  请求名称  ".into());
        cfg.regions = vec![requested];
        let regions = resolve_resume_log_regions(&cfg, &manifest, &dir);
        assert_eq!(regions[0].role, RegionRole::Note);
        assert_eq!(regions[0].name.as_deref(), Some("请求名称"));

        // 请求未提供名称（None/空白）时保留清单名称。
        cfg.regions[0].name = Some("  \r\n ".into());
        let regions = resolve_resume_log_regions(&cfg, &manifest, &dir);
        assert_eq!(regions[0].name.as_deref(), Some("清单名称"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn region_log_resume_pairs_requested_names_by_slot() {
        let root = temp_dir("region-log-resume-slot-pairing");
        let dir = root.join("task");
        std::fs::create_dir_all(&dir).unwrap();
        let roi_for = |slot: u8| Roi::new(0.1, 0.1 * slot as f32, 0.8, 0.1);
        let manifest_region = |slot: u8, role: RegionRole, name: &str| SubtitleRegionConfig {
            slot,
            roi: roi_for(slot),
            mode: None,
            alignment: if slot == 1 {
                SubtitleAlignment::An2
            } else {
                SubtitleAlignment::An8
            },
            wrap: Default::default(),
            anchor: None,
            style_rule: None,
            role,
            name: Some(name.to_string()),
        };
        let manifest = manifest_with(4, 1).with_regions(vec![
            manifest_region(1, RegionRole::Dialogue, "  清单主对白  "),
            manifest_region(2, RegionRole::Note, "清单注释"),
            manifest_region(3, RegionRole::Ost, "清单OST"),
        ]);
        let requested = |slot: u8, name: &str| {
            let mut region = SubtitleRegionConfig::new(slot, roi_for(slot), SubtitleAlignment::An2);
            // 请求里的 role 不应覆盖冻结清单的 role。
            region.role = RegionRole::General;
            region.name = Some(name.to_string());
            region
        };
        let cfg = RunConfig {
            resume_dir: Some(dir.clone()),
            // 请求区域顺序与清单不同：名称必须按 slot 配对。
            regions: vec![
                requested(3, "  请求OST  "),
                requested(1, "请求主对白"),
                requested(2, "  \r\n "),
            ],
            ..Default::default()
        };
        let regions = resolve_resume_log_regions(&cfg, &manifest, &dir);
        assert_eq!(regions.len(), 3);
        let expected = [
            (1, RegionRole::Dialogue, Some("请求主对白")),
            (2, RegionRole::Note, Some("清单注释")),
            (3, RegionRole::Ost, Some("请求OST")),
        ];
        for (region, (slot, role, name)) in regions.iter().zip(expected) {
            assert_eq!(region.slot, slot);
            assert_eq!(region.role, role);
            assert_eq!(region.name.as_deref(), name);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    fn test_state() -> AppState {
        AppState::new(
            Settings::default(),
            PathBuf::from("/tmp/ocr-runner-settings.json"),
            PathBuf::from("/tmp/ocr-runner-tasks"),
            PathBuf::from("/tmp/ocr-runner-exe"),
        )
    }

    fn terminal_region_row() -> RegionPipelineReport {
        RegionPipelineReport {
            slot: 2,
            kind: RegionKind::Box,
            det_frames: 80,
            blank_frames_filtered: 10,
            cloud_keyframes: 60,
            cloud_batches: 4,
            segments_exported: 9,
            ..Default::default()
        }
    }

    #[test]
    fn terminal_state_report_carries_regions_for_done_partial_and_paused() {
        let cases = [
            (false, 0, TaskStatus::Done),
            (false, 1, TaskStatus::Partial),
            (true, 0, TaskStatus::Paused),
        ];
        for (idx, (cancelled, batch_errors, expected_status)) in cases.into_iter().enumerate() {
            let st = test_state();
            let dir = temp_dir(&format!("terminal-state-report-{idx}"));
            let task = task_for(&dir, None);
            let task_id = task.task_id.clone();
            st.insert_task(task, Arc::new(AtomicBool::new(false)));
            let run_id = st.run_id(&task_id).expect("run_id");
            let report = ocr_core::pipeline::PipelineReport {
                cancelled,
                batch_errors,
                regions: vec![terminal_region_row()],
                ..Default::default()
            };
            let dto = report_to_dto(&report);
            assert!(st.finish_with_report_if(&task_id, run_id, dto.clone()));
            let plan = build_terminal_success_plan(
                &st,
                &task_id,
                run_id,
                &report,
                &dto,
                None,
                Vec::new(),
                None,
                "mock-model",
            )
            .expect("当前 run 应生成终态发布计划");
            assert_eq!(plan.state_payload.status, expected_status);
            let emitted = plan
                .state_payload
                .report
                .expect("终态 state 必须携带 report");
            assert_eq!(emitted.regions.len(), 1);
            let row = &emitted.regions[0];
            assert_eq!(row.slot, 2);
            assert_eq!(row.kind, "box");
            assert_eq!(row.det_frames, 80);
            assert_eq!(row.blank_frames_filtered, 10);
            assert_eq!(row.cloud_keyframes, 60);
            assert_eq!(row.cloud_batches, 4);
            assert_eq!(row.segments_exported, 9);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn terminal_state_report_empty_regions_kept_out_of_json_and_stage_report_omitted() {
        let st = test_state();
        let dir = temp_dir("terminal-state-report-empty");
        let task = task_for(&dir, None);
        let task_id = task.task_id.clone();
        st.insert_task(task, Arc::new(AtomicBool::new(false)));
        let run_id = st.run_id(&task_id).expect("run_id");
        let report = ocr_core::pipeline::PipelineReport::default();
        let dto = report_to_dto(&report);
        assert!(dto.regions.is_empty());
        assert!(st.finish_with_report_if(&task_id, run_id, dto.clone()));
        let plan = build_terminal_success_plan(
            &st,
            &task_id,
            run_id,
            &report,
            &dto,
            None,
            Vec::new(),
            None,
            "mock-model",
        )
        .expect("当前 run 应生成终态发布计划");
        let terminal_json = serde_json::to_value(&plan.state_payload).unwrap();
        assert!(terminal_json.get("report").is_some(), "{terminal_json}");
        assert!(
            terminal_json["report"].get("regions").is_none(),
            "空 regions 必须从 JSON 省略：{terminal_json}"
        );

        let task = st.task(&task_id).unwrap();
        let stage_payload = state_payload_for_task(&task, None);
        let stage_json = serde_json::to_value(&stage_payload).unwrap();
        assert!(
            stage_json.get("report").is_none(),
            "普通阶段事件不得携带 report：{stage_json}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn region_log_pgs_start_and_terminal_use_pgs_label_with_all_metrics() {
        let dir = temp_dir("region-log-pgs-core");
        let settings = settings_with_valid_api();
        let task = task_for(&dir, None);
        let task_id = task.task_id.clone();
        let mut pgs_task = task.clone();
        pgs_task.pgs_subtitle_index = Some(0);
        let cfg = cfg_from_task(&pgs_task, &settings, false).unwrap();
        let ctx = resolve_logged_region_context(&cfg);
        assert_eq!(ctx.pgs_subtitle_index, Some(0));

        let start = format_region_start_summary(&cfg);
        assert!(start.contains("PGS 直出模式"), "{start}");
        assert!(!start.contains("#1 区域框"), "{start}");

        let rows = vec![RegionPipelineReport {
            slot: 1,
            kind: RegionKind::Box,
            det_frames: 120,
            blank_frames_filtered: 30,
            cloud_keyframes: 90,
            cloud_batches: 5,
            segments_exported: 17,
            ..Default::default()
        }];
        let report = ocr_core::pipeline::PipelineReport {
            regions: rows.clone(),
            ..Default::default()
        };
        let dto = report_to_dto(&report);
        assert_eq!(dto.regions[0].kind, "box", "DTO kind 必须保持 core 原值");

        let st = test_state();
        st.insert_task(task, Arc::new(AtomicBool::new(false)));
        let run_id = st.run_id(&task_id).expect("run_id");
        assert!(st.finish_with_report_if(&task_id, run_id, dto.clone()));
        let plan = build_terminal_success_plan(
            &st,
            &task_id,
            run_id,
            &report,
            &dto,
            ctx.pgs_subtitle_index,
            Vec::new(),
            None,
            "mock-model",
        )
        .expect("当前 run 应生成终态发布计划");
        let pgs_lines: Vec<_> = plan
            .logs
            .iter()
            .filter(|(_, text)| text.starts_with("按区域诊断"))
            .map(|(_, text)| text)
            .collect();
        assert_eq!(pgs_lines.len(), 1, "{:?}", plan.logs);
        let line = pgs_lines[0];
        assert!(line.contains("按区域诊断 PGS 轨 #0"), "{line}");
        for needle in [
            "本地检测 120 帧",
            "空框拦截 30 帧",
            "云端识别关键帧总数 90 帧",
            "计划批次 5 批",
            "产出字幕 17 条",
        ] {
            assert!(line.contains(needle), "缺少 {needle}：{line}");
        }
        assert!(!line.contains("#1 区域框"), "{line}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn region_log_legacy_resume_restores_secondary_manifest_regions() {
        let root = temp_dir("region-log-legacy-resume");
        let dir = root.join("1700000000003-000004-legacy-dual");
        std::fs::create_dir_all(&dir).unwrap();
        let primary = manifest_with(4, 1);
        TaskStore::open(&dir)
            .unwrap()
            .save_manifest(&primary)
            .unwrap();
        let secondary_dir = dir.join("secondary");
        std::fs::create_dir_all(&secondary_dir).unwrap();
        let mut secondary = manifest_with(4, 1);
        secondary.roi = Roi::new(0.2, 0.05, 0.6, 0.1);
        TaskStore::open(&secondary_dir)
            .unwrap()
            .save_manifest(&secondary)
            .unwrap();

        let settings = settings_with_valid_api();
        let task = task_for(&dir, None);
        let cfg = cfg_from_task(&task, &settings, true).unwrap();
        assert_eq!(cfg.resume_dir.as_deref(), Some(dir.as_path()));
        assert!(cfg.regions.is_empty());
        assert!(cfg.secondary_roi.is_none());

        let ctx = resolve_logged_region_context(&cfg);
        assert_eq!(ctx.regions.len(), 2, "旧续跑应还原主/副两区");
        assert_eq!(ctx.regions[0].slot, 1);
        assert_eq!(ctx.regions[1].slot, 2);
        assert_eq!(ctx.regions[0].roi, Roi::new(0.1, 0.8, 0.8, 0.1));
        assert_eq!(ctx.regions[1].roi, Roi::new(0.2, 0.05, 0.6, 0.1));

        let summary = format_region_start_summary(&cfg);
        assert!(summary.contains("共 2 个区域"), "{summary}");
        assert!(summary.contains("#1 区域框"), "{summary}");
        assert!(summary.contains("#2 区域框"), "{summary}");
        assert!(
            summary.contains("x=0.100 y=0.800 w=0.800 h=0.100"),
            "{summary}"
        );
        assert!(
            summary.contains("x=0.200 y=0.050 w=0.600 h=0.100"),
            "{summary}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_terminal_diagnostics_skips_old_run_after_resume_switch() {
        let st = test_state();
        let task = task_for(Path::new("/tmp/ocr-runner-stale-old"), None);
        let task_id = task.task_id.clone();
        st.insert_task(task, Arc::new(AtomicBool::new(false)));
        let old_run = st.run_id(&task_id).expect("old run_id");
        let report = ocr_core::pipeline::PipelineReport {
            cancelled: true,
            regions: vec![terminal_region_row()],
            ..Default::default()
        };
        let dto = report_to_dto(&report);
        assert!(st.finish_with_report_if(&task_id, old_run, dto.clone()));

        // 挂起旧执行的异步收尾，期间用户续跑并切换 run_id。
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let finalize = std::thread::spawn(move || {
            release_rx.recv().unwrap();
            vec![("info", "旧收尾日志".to_string())]
        });
        let resumed = st.try_resume_task(&task_id).expect("续跑应重置等待状态");
        assert_eq!(resumed.status, TaskStatus::Waiting);
        let new_run = st.run_id(&task_id).expect("new run_id");
        assert_ne!(old_run, new_run);

        release_tx.send(()).unwrap();
        let finalize_messages = finalize.join().unwrap();
        let plan = build_terminal_success_plan(
            &st,
            &task_id,
            old_run,
            &report,
            &dto,
            None,
            finalize_messages,
            None,
            "mock-model",
        );
        assert!(plan.is_none(), "旧 run 不得生成终态日志或报告事件");
        assert!(st.logs_snapshot(None, None, Some(&task_id)).is_empty());
        assert_eq!(st.task(&task_id).unwrap().status, TaskStatus::Waiting);
    }

    #[test]
    fn stale_terminal_diagnostics_emits_paused_summary_region_and_state_once() {
        let st = test_state();
        let task = task_for(Path::new("/tmp/ocr-runner-current-paused"), None);
        let task_id = task.task_id.clone();
        st.insert_task(task, Arc::new(AtomicBool::new(false)));
        let run_id = st.run_id(&task_id).expect("run_id");
        let report = ocr_core::pipeline::PipelineReport {
            cancelled: true,
            regions: vec![terminal_region_row()],
            ..Default::default()
        };
        let dto = report_to_dto(&report);
        assert!(st.finish_with_report_if(&task_id, run_id, dto.clone()));
        let plan = build_terminal_success_plan(
            &st,
            &task_id,
            run_id,
            &report,
            &dto,
            None,
            vec![("info", "收尾信息".to_string())],
            None,
            "mock-model",
        )
        .expect("当前 run 应正常发布终态");
        let summary_count = plan
            .logs
            .iter()
            .filter(|(_, text)| text.starts_with("已暂停："))
            .count();
        assert_eq!(summary_count, 1, "{:?}", plan.logs);
        let region_count = plan
            .logs
            .iter()
            .filter(|(_, text)| text.starts_with("按区域诊断"))
            .count();
        assert_eq!(region_count, 1, "{:?}", plan.logs);
        assert_eq!(plan.state_payload.status, TaskStatus::Paused);
        assert_eq!(
            plan.state_payload.report.as_ref().map(|r| r.regions.len()),
            Some(1)
        );
        assert_eq!(plan.progress_payload.status, TaskStatus::Paused);
        assert!(plan
            .progress_payload
            .message
            .as_deref()
            .is_some_and(|m| m.starts_with("已暂停：")));
    }

    #[test]
    fn append_log_entry_persists_once_and_matches_memory_id() {
        let root = temp_dir("logging-wire");
        let mut settings = Settings::default();
        settings.api.api_key = "sk-runner-secret-1234".into();
        let state = AppState::new_with_log_dir(
            settings,
            root.join("settings.json"),
            root.join("tasks"),
            root.join("exe"),
            root.join("logs"),
        );
        let entry = append_log_entry(
            &state,
            "warn",
            Some("task-1"),
            Some("recognize"),
            "failed key=sk-runner-secret-1234",
        )
        .expect("append_log_entry should succeed");
        assert_eq!(entry.source, "app");
        assert_eq!(entry.level, "warn");
        assert_eq!(entry.task_id.as_deref(), Some("task-1"));
        assert_eq!(entry.stage.as_deref(), Some("recognize"));
        assert!(entry.id >= 1);
        assert!(entry.text.contains("[REDACTED]"));
        assert!(!entry.text.contains("sk-runner-secret-1234"));

        let memory = state.logs_snapshot(None, None, None);
        assert_eq!(memory.len(), 1);
        assert_eq!(memory[0].id, entry.id);
        assert_eq!(memory[0].text, entry.text);

        assert!(state
            .log_pipeline
            .flush_and_shutdown(Duration::from_secs(2)));
        let persisted = state
            .log_pipeline
            .query_file_logs(&crate::logging::FileLogQuery::default());
        assert_eq!(persisted.len(), 1, "日志不得因 tracing 双写产生重复条目");
        assert_eq!(persisted[0].id, entry.id);
        assert_eq!(persisted[0].source, "app");
        assert_eq!(persisted[0].message, entry.text);

        drop(state);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn append_log_entry_skips_memory_log_on_reservation_failure() {
        let root = temp_dir("logging-reserve-fail");
        let secret_registry = Arc::new(crate::logging::SecretRegistry::new());
        let pipeline = Arc::new(crate::logging::LogPipeline::start_with_reserve_block(
            root.join("logs"),
            crate::logging::DEFAULT_MAX_FILE_BYTES,
            crate::logging::DEFAULT_MAX_BACKUPS,
            Arc::clone(&secret_registry),
            1,
        ));
        let state = AppState::from_parts(
            Settings::default(),
            root.join("settings.json"),
            root.join("tasks"),
            root.join("exe"),
            secret_registry,
            pipeline,
        );

        let initial = append_log_entry(&state, "info", None, None, "initial-ok")
            .expect("initial entry should succeed");
        assert!(initial.id >= 1);

        crate::logging::fail_next_id_reservation_for_test();
        assert!(
            append_log_entry(&state, "warn", None, None, "fail-1").is_none(),
            "预留失败不得返回伪事件"
        );
        crate::logging::fail_next_id_reservation_for_test();
        assert!(
            append_log_entry(&state, "error", None, None, "fail-2").is_none(),
            "连续预留失败不得返回重复 id=0 伪事件"
        );

        let memory_after_fail = state.logs_snapshot(None, None, None);
        assert_eq!(memory_after_fail.len(), 1);
        assert_eq!(memory_after_fail[0].id, initial.id);
        assert!(memory_after_fail.iter().all(|entry| entry.id != 0));

        let recovered = append_log_entry(&state, "warn", None, None, "recovered-ok")
            .expect("recovered entry should succeed");
        assert!(recovered.id > initial.id);
        assert_eq!(state.logs_snapshot(None, None, None).len(), 2);

        assert!(state
            .log_pipeline
            .flush_and_shutdown(Duration::from_secs(2)));
        drop(state);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tauri_task_state_payload() {
        use crate::event_sink::MemoryEventSink;
        let root = temp_dir("state-payload");
        let state = AppState::new(
            Settings::default(),
            root.join("settings.json"),
            root.join("tasks"),
            root.join("exe"),
        );
        let task_dir = state.tasks_root().join("state-payload-task");
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("output.srt"), b"1\n").unwrap();
        let task = task_for(&task_dir, None);
        let task_id = task.task_id.clone();
        state.insert_task(task, Arc::new(AtomicBool::new(false)));

        let sink = Arc::new(MemoryEventSink::new());
        let events: Arc<dyn EventSink> = sink.clone();
        emit_state(&events, &state, &task_id);
        let value = serde_json::to_value(sink.states_snapshot().last().unwrap()).unwrap();
        assert!(
            value.is_object(),
            "task://state 必须为单个 JSON 对象：{value}"
        );
        assert_eq!(value["task_id"].as_str(), Some(task_id.as_str()));
        assert_eq!(value["status"].as_str(), Some("waiting"));
        assert_eq!(value["cancelling"], false);
        assert!(value.get("report").is_none());

        // 成功终态事件同样必须是单对象，并携带完整 report。
        let (_, run_id) = state.claim_next_waiting().expect("应认领任务");
        assert!(state.try_begin_completion_if(&task_id, run_id));
        let report = ocr_core::pipeline::PipelineReport {
            frames_extracted: 4,
            frames_kept: 4,
            batches_total: 2,
            batches_run: 2,
            segments_exported: 3,
            output: Some(task_dir.join("output.srt")),
            task_dir: task_dir.clone(),
            ..Default::default()
        };
        let dto = report_to_dto(&report);
        assert!(state.finish_with_report_if(&task_id, run_id, dto.clone()));
        let plan = build_terminal_success_plan(
            &state,
            &task_id,
            run_id,
            &report,
            &dto,
            None,
            Vec::new(),
            None,
            "test-model",
        )
        .expect("成功终态计划应生成");
        assert!(state.clear_active_if(&task_id, run_id));
        let success_sink = Arc::new(MemoryEventSink::new());
        let success_events: Arc<dyn EventSink> = success_sink.clone();
        let terminal = RunTerminalPlan {
            logs: plan.logs,
            state_payload: plan.state_payload,
            progress_payload: Some(plan.progress_payload),
        };
        publish_terminal_plan(&success_events, &state, &task_id, &terminal);
        let success_value =
            serde_json::to_value(success_sink.states_snapshot().last().unwrap()).unwrap();
        assert!(
            success_value.is_object(),
            "成功 task://state 也必须为单个 JSON 对象：{success_value}"
        );
        assert_eq!(success_value["task_id"].as_str(), Some(task_id.as_str()));
        assert_eq!(success_value["status"].as_str(), Some("done"));
        assert_eq!(success_value["cancelling"], false);
        assert!(
            success_value["report"].is_object(),
            "成功事件必须携带 report：{success_value}"
        );
        assert_eq!(success_value["report"]["batches_total"].as_u64(), Some(2));
        assert_eq!(
            success_value["report"]["segments_exported"].as_u64(),
            Some(3)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn terminal_control_race() {
        use crate::event_sink::MemoryEventSink;
        use crate::task_service::TaskService;

        // ① 完成提交前接受 Cancel：完成提交点被拒，最终 Cancelled、无 .completed、帧保留。
        let root1 = temp_dir("terminal-race-cancel-before-commit");
        let state1 = Arc::new(AppState::new(
            Settings::default(),
            root1.join("settings.json"),
            root1.join("tasks"),
            root1.join("exe"),
        ));
        let task_dir1 = state1.tasks_root().join("race-cancel-before-commit");
        std::fs::create_dir_all(task_dir1.join("frames")).unwrap();
        std::fs::write(task_dir1.join("frames").join("000001.jpg"), b"frame").unwrap();
        std::fs::write(task_dir1.join("output.srt"), b"1\n").unwrap();
        let task1 = task_for(&task_dir1, None);
        let id1 = task1.task_id.clone();
        state1.insert_task(task1, Arc::new(AtomicBool::new(false)));
        let (_, run1) = state1.claim_next_waiting().expect("应认领任务");
        let accepted = state1
            .request_cancel_terminal(&id1)
            .expect("运行中取消应被接受");
        assert!(accepted.cancelling);
        assert!(
            !state1.try_begin_completion_if(&id1, run1),
            "已接受取消后不得进入完成提交点"
        );
        let plan1 = finish_interrupted_plan(&state1, &id1, run1).expect("取消收尾计划");
        assert_eq!(plan1.state_payload.status, TaskStatus::Cancelled);
        assert!(state1.clear_active_if(&id1, run1));
        let events1 = Arc::new(MemoryEventSink::new());
        let sink1: Arc<dyn EventSink> = events1.clone();
        publish_terminal_plan(&sink1, &state1, &id1, &plan1);
        let final1 = state1.task(&id1).expect("取消必须保留任务记录");
        assert_eq!(final1.status, TaskStatus::Cancelled);
        assert!(!final1.cancelling, "释放槽位后 cancelling 必须为 false");
        assert!(state1.active_task().is_none());
        assert!(
            !task_dir1.join(COMPLETED_MARKER).exists(),
            "取消不得写 .completed"
        );
        assert!(task_dir1.join(CANCELLED_MARKER).is_file());
        assert!(task_dir1.join("output.srt").is_file());
        assert!(
            task_dir1.join("frames").join("000001.jpg").is_file(),
            "取消必须保留帧目录"
        );
        assert!(events1.states_snapshot().last().is_some_and(|s| {
            s.task_id == id1 && s.status == TaskStatus::Cancelled && !s.cancelling
        }));
        let _ = std::fs::remove_dir_all(&root1);

        // ② 进入不可撤销完成提交点后 Cancel 被拒，释放槽位后仍为 Done 且 cancelling=false。
        let root2 = temp_dir("terminal-race-commit");
        let state2 = Arc::new(AppState::new(
            Settings::default(),
            root2.join("settings.json"),
            root2.join("tasks"),
            root2.join("exe"),
        ));
        let task_dir2 = state2.tasks_root().join("race-commit");
        std::fs::create_dir_all(&task_dir2).unwrap();
        std::fs::write(task_dir2.join("output.srt"), b"1\n").unwrap();
        let task2 = task_for(&task_dir2, None);
        let id2 = task2.task_id.clone();
        state2.insert_task(task2, Arc::new(AtomicBool::new(false)));
        let (_, run2) = state2.claim_next_waiting().expect("应认领任务");
        assert!(
            state2.try_begin_completion_if(&id2, run2),
            "无控制意图时应建立完成提交点"
        );
        let cancel_err = state2.request_cancel_terminal(&id2).unwrap_err();
        assert_eq!(cancel_err.code, "config");
        let pause_err = state2.request_pause(&id2).unwrap_err();
        assert_eq!(pause_err.code, "config");
        assert!(!state2.task(&id2).unwrap().cancelling);

        let report2 = ocr_core::pipeline::PipelineReport {
            frames_extracted: 4,
            frames_kept: 4,
            batches_total: 2,
            batches_run: 2,
            segments_exported: 3,
            output: Some(task_dir2.join("output.srt")),
            task_dir: task_dir2.clone(),
            ..Default::default()
        };
        let dto2 = report_to_dto(&report2);
        let (completed, _, _) = finalize_completed_dir(&report2, false);
        assert!(completed, "完整成功应写入 .completed");
        assert!(state2.finish_with_report_if(&id2, run2, dto2.clone()));
        let plan2 = build_terminal_success_plan(
            &state2,
            &id2,
            run2,
            &report2,
            &dto2,
            None,
            Vec::new(),
            None,
            "test-model",
        )
        .expect("成功终态计划应生成");
        // ① 写入 Done 后、释放 active 槽位前：请求取消或暂停必须直接被拒，且不得把 Done 改写为 cancelling=true。
        let post_done_cancel_err = state2.request_cancel_terminal(&id2).unwrap_err();
        assert_eq!(post_done_cancel_err.code, "config");
        let post_done_pause_err = state2.request_pause(&id2).unwrap_err();
        assert_eq!(post_done_pause_err.code, "config");
        let done_before_release = state2.task(&id2).unwrap();
        assert_eq!(done_before_release.status, TaskStatus::Done);
        assert!(
            !done_before_release.cancelling,
            "已落定 Done 后即使 active 未释放也绝不可置位 cancelling"
        );
        assert!(state2.clear_active_if(&id2, run2));
        let events2 = Arc::new(MemoryEventSink::new());
        let sink2: Arc<dyn EventSink> = events2.clone();
        let terminal2 = RunTerminalPlan {
            logs: plan2.logs,
            state_payload: plan2.state_payload,
            progress_payload: Some(plan2.progress_payload),
        };
        publish_terminal_plan(&sink2, &state2, &id2, &terminal2);
        let final2 = state2.task(&id2).expect("完成需保留任务记录");
        assert_eq!(final2.status, TaskStatus::Done);
        assert!(!final2.cancelling);
        assert!(state2.active_task().is_none());
        assert!(task_dir2.join(COMPLETED_MARKER).is_file());
        assert!(!task_dir2.join(CANCELLED_MARKER).exists());
        assert!(events2.states_snapshot().last().is_some_and(|s| {
            s.task_id == id2 && s.status == TaskStatus::Done && !s.cancelling
        }));
        let _ = std::fs::remove_dir_all(&root2);

        // ③ Cancel 后 Pause 被拒；随后配置/流水线错误仍落 Cancelled，不发 Paused/Error 终态。
        let root3 = temp_dir("terminal-race-cancel-then-error");
        let state3 = Arc::new(AppState::new(
            Settings::default(),
            root3.join("settings.json"),
            root3.join("tasks"),
            root3.join("exe"),
        ));
        let task_dir3 = state3.tasks_root().join("race-cancel-then-error");
        std::fs::create_dir_all(&task_dir3).unwrap();
        let task3 = task_for(&task_dir3, None);
        let id3 = task3.task_id.clone();
        state3.insert_task(task3, Arc::new(AtomicBool::new(false)));
        let (_, run3) = state3.claim_next_waiting().expect("应认领任务");
        let events3 = Arc::new(MemoryEventSink::new());
        let sink3: Arc<dyn EventSink> = events3.clone();
        let service3 = TaskService::new(state3.clone(), sink3.clone());
        let accepted3 = service3.cancel_task(&id3).expect("运行中取消应被接受");
        assert!(accepted3.cancelling);
        let pause_err3 = service3.pause_task(&id3).unwrap_err();
        assert_eq!(pause_err3.code, "config");
        assert!(
            pause_err3.message.contains("取消") || pause_err3.message.contains("无法暂停"),
            "{pause_err3}"
        );
        let still_running = state3.task(&id3).unwrap();
        assert!(still_running.status.is_running());
        assert!(still_running.cancelling, "Pause 被拒后不得清掉取消中的标记");

        let plan3 = finish_error_plan(
            &state3,
            &id3,
            run3,
            IpcError::new("config", "invalid config"),
        )
        .expect("错误收尾计划");
        assert_eq!(plan3.state_payload.status, TaskStatus::Cancelled);
        assert!(!plan3.state_payload.cancelling);
        assert!(state3.clear_active_if(&id3, run3));
        publish_terminal_plan(&sink3, &state3, &id3, &plan3);
        let final3 = state3.task(&id3).expect("取消必须保留任务记录");
        assert_eq!(final3.status, TaskStatus::Cancelled);
        assert!(!final3.cancelling);
        assert!(final3.error.is_none(), "取消终态不得携带错误");
        assert!(state3.active_task().is_none());
        assert!(task_dir3.join(CANCELLED_MARKER).is_file());
        assert!(!task_dir3.join(COMPLETED_MARKER).exists());
        let states3 = events3.states_snapshot();
        assert!(
            states3
                .iter()
                .all(|s| s.status != TaskStatus::Paused && s.status != TaskStatus::Error),
            "取消后不得再发 Paused/Error 终态事件：{states3:?}"
        );
        assert!(states3.last().is_some_and(|s| {
            s.task_id == id3 && s.status == TaskStatus::Cancelled && !s.cancelling
        }));
        assert!(events3
            .logs_snapshot()
            .iter()
            .all(|entry| entry.level != "error"));
        let _ = std::fs::remove_dir_all(&root3);

        // ④ 释放 active 后延迟旧 Paused 事件晚于新 Resume 到达：依据 state_seq，最终状态必须属于新一轮。
        let root4 = temp_dir("terminal-race-stale-paused-seq");
        let state4 = Arc::new(AppState::new(
            Settings::default(),
            root4.join("settings.json"),
            root4.join("tasks"),
            root4.join("exe"),
        ));
        let task_dir4 = state4.tasks_root().join("race-stale-paused");
        std::fs::create_dir_all(&task_dir4).unwrap();
        let mut task4 = task_for(&task_dir4, None);
        task4.roi = Some(RoiDto {
            x: 0.05,
            y: 0.8,
            w: 0.9,
            h: 0.12,
        });
        let id4 = task4.task_id.clone();
        state4.insert_task(task4, Arc::new(AtomicBool::new(false)));
        let (_, old_run) = state4.claim_next_waiting().expect("应认领旧轮任务");
        let events4 = Arc::new(MemoryEventSink::new());
        let sink4: Arc<dyn EventSink> = events4.clone();
        let service4 = TaskService::new(state4.clone(), sink4.clone());
        let pausing = service4.pause_task(&id4).expect("暂停运行任务应成功");
        assert!(pausing.cancelling);

        // 旧执行者生成 Paused 收尾计划并释放 active，但事件投递被延迟。
        let delayed_paused_plan =
            finish_interrupted_plan(&state4, &id4, old_run).expect("应生成旧 Paused 计划");
        let stale_paused_seq = delayed_paused_plan.state_payload.state_seq;
        assert_eq!(delayed_paused_plan.state_payload.status, TaskStatus::Paused);
        assert!(state4.clear_active_if(&id4, old_run));

        // 新一轮：先恢复并认领进入新一轮运行，先发布新一轮状态事件。
        let resumed = service4.resume_task(&id4).expect("释放 active 后应可恢复");
        assert!(resumed.state_seq > stale_paused_seq);
        let new_run = state4.run_id(&id4).expect("新轮应有 run_id");
        assert_ne!(new_run, old_run);

        // 此时延迟的旧 Paused 事件才迟到发布到总线上。
        publish_terminal_plan(&sink4, &state4, &id4, &delayed_paused_plan);

        // 模拟消费端按 state_seq 单调过滤应用事件：乱序晚到的旧 Paused 被忽略，最终状态属于新一轮。
        let mut applied_status = TaskStatus::Waiting;
        let mut last_seq = 0u64;
        for ev in events4.states_snapshot() {
            if ev.task_id != id4 {
                continue;
            }
            if ev.state_seq > 0 && ev.state_seq < last_seq {
                continue;
            }
            if ev.state_seq > 0 {
                last_seq = ev.state_seq;
            }
            applied_status = ev.status;
        }
        assert!(
            last_seq > stale_paused_seq,
            "新轮 state_seq={last_seq} 必须严格大于旧 Paused 的 {stale_paused_seq}"
        );
        assert_ne!(
            applied_status,
            TaskStatus::Paused,
            "过期 Paused 不得覆盖新一轮状态"
        );
        let current4 = state4.task(&id4).unwrap();
        assert_eq!(state4.run_id(&id4), Some(new_run));
        assert_ne!(current4.status, TaskStatus::Paused);
        let _ = std::fs::remove_dir_all(&root4);
    }

    #[tokio::test]
    async fn remove_task_race() {
        use crate::dto::RemoveTaskRequest;
        use crate::event_sink::MemoryEventSink;
        use crate::task_service::{remove_task_with_timeout, TaskService};

        // ①a Waiting 任务先登记移除后 claim_next_waiting 必须跳过，不得与删除目录重叠。
        let root1 = temp_dir("remove-waiting-registered");
        let state1 = Arc::new(AppState::new(
            Settings::default(),
            root1.join("settings.json"),
            root1.join("tasks"),
            root1.join("exe"),
        ));
        let task_dir1 = state1.tasks_root().join("waiting-remove-registered");
        std::fs::create_dir_all(&task_dir1).unwrap();
        std::fs::write(task_dir1.join("keep.txt"), b"data").unwrap();
        let task1 = task_for(&task_dir1, None);
        let id1 = task1.task_id.clone();
        state1.insert_task(task1, Arc::new(AtomicBool::new(false)));
        let ticket1 = state1.begin_remove_task(&id1).expect("应登记移除");
        assert!(ticket1.active_run_id.is_none());
        assert!(
            state1.claim_next_waiting().is_none(),
            "正在移除的任务不得被认领"
        );
        assert!(task_dir1.is_dir(), "登记移除时不得提前删除目录");
        assert!(state1.finalize_remove_task(&id1).is_ok());
        std::fs::remove_dir_all(&task_dir1).unwrap();
        assert!(state1.task(&id1).is_none());
        let _ = std::fs::remove_dir_all(&root1);

        // ①b Waiting 任务并发执行移除与 claim_next_waiting：
        // 无论谁先，删除目录与执行者持有 active / 使用任务目录都绝不重叠。
        for i in 0..6u8 {
            let root = temp_dir(&format!("remove-claim-race-{i}"));
            let state = Arc::new(AppState::new(
                Settings::default(),
                root.join("settings.json"),
                root.join("tasks"),
                root.join("exe"),
            ));
            let task_dir = state.tasks_root().join(format!("waiting-race-{i}"));
            std::fs::create_dir_all(&task_dir).unwrap();
            let task = task_for(&task_dir, None);
            let id = task.task_id.clone();
            state.insert_task(task, Arc::new(AtomicBool::new(false)));
            let req = RemoveTaskRequest {
                task_id: id.clone(),
                delete_dir: true,
            };
            let state_remove = state.clone();
            let remove_fut = async move {
                remove_task_with_timeout(&state_remove, &req, Duration::from_millis(500)).await
            };
            let state_claim = state.clone();
            let claim_fut = async move {
                let claimed = state_claim.claim_next_waiting();
                if let Some((task, run_id)) = claimed {
                    // 仍持有 active 时让出一次，给并发移除入口有机会运行并等待 active。
                    tokio::task::yield_now().await;
                    let dir_existed_while_active = Path::new(&task.task_dir).is_dir();
                    let wrote_probe =
                        std::fs::write(Path::new(&task.task_dir).join("probe.txt"), b"active")
                            .is_ok();
                    let released = state_claim.clear_active_if(&task.task_id, run_id);
                    Some((
                        task.task_id,
                        dir_existed_while_active,
                        wrote_probe,
                        released,
                    ))
                } else {
                    tokio::task::yield_now().await;
                    None
                }
            };
            let (remove_result, claim_result) = if i % 2 == 0 {
                let (remove_out, claim_out) = tokio::join!(remove_fut, claim_fut);
                (remove_out, claim_out)
            } else {
                let (claim_out, remove_out) = tokio::join!(claim_fut, remove_fut);
                (remove_out, claim_out)
            };
            match claim_result {
                Some((claimed_id, existed, wrote_probe, released)) => {
                    assert_eq!(claimed_id, id);
                    assert!(existed, "认领成功时任务目录不得已被删除");
                    assert!(wrote_probe, "执行者持有 active 期间目录必须可安全使用");
                    assert!(released);
                    assert!(
                        remove_result.is_ok(),
                        "移除应在 active 释放后完成：{remove_result:?}"
                    );
                    assert!(state.task(&id).is_none());
                    assert!(!task_dir.exists(), "等待 active 释放后应删除目录");
                }
                None => {
                    assert!(
                        remove_result.is_ok(),
                        "未被认领时移除应直接成功：{remove_result:?}"
                    );
                    assert!(state.task(&id).is_none());
                    assert!(!task_dir.exists());
                    assert!(state.active_task().is_none());
                }
            }
            let _ = std::fs::remove_dir_all(&root);
        }

        // ①c 执行者持有 active 时移除必须等待，不得提前删除目录；释放后才完成删除。
        let root2 = temp_dir("remove-active-wait");
        let state2 = Arc::new(AppState::new(
            Settings::default(),
            root2.join("settings.json"),
            root2.join("tasks"),
            root2.join("exe"),
        ));
        let task_dir2 = state2.tasks_root().join("active-remove-wait");
        std::fs::create_dir_all(&task_dir2).unwrap();
        let task2 = task_for(&task_dir2, None);
        let id2 = task2.task_id.clone();
        state2.insert_task(task2, Arc::new(AtomicBool::new(false)));
        let (_, run2) = state2.claim_next_waiting().expect("应认领任务");
        let req2 = RemoveTaskRequest {
            task_id: id2.clone(),
            delete_dir: true,
        };
        let state2_bg = state2.clone();
        let remove_handle = tokio::spawn(async move {
            remove_task_with_timeout(&state2_bg, &req2, Duration::from_secs(2)).await
        });
        for _ in 0..100 {
            if state2.task(&id2).is_some_and(|task| task.cancelling) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(
            state2.task(&id2).is_some_and(|task| task.cancelling),
            "移除应登记到运行任务"
        );
        assert!(state2.is_task_active(&id2));
        assert!(task_dir2.is_dir(), "等待执行者退出前不得删除目录");
        assert!(!remove_handle.is_finished(), "移除必须等待 active 释放");
        assert!(state2.clear_active_if(&id2, run2));
        let result2 = remove_handle.await.expect("移除任务不应 panic");
        assert!(result2.is_ok(), "等待退出后移除应成功：{result2:?}");
        assert!(state2.task(&id2).is_none());
        assert!(!task_dir2.exists(), "槽位释放后才删除目录");
        let _ = std::fs::remove_dir_all(&root2);

        // ② 运行任务登记 Remove 后原执行者退出，但移除收尾前 resume_task 必须拒绝且不分配新 run_id。
        let root3 = temp_dir("remove-resume-race");
        let state3 = Arc::new(AppState::new(
            Settings::default(),
            root3.join("settings.json"),
            root3.join("tasks"),
            root3.join("exe"),
        ));
        let task_dir3 = state3.tasks_root().join("remove-resume-race");
        std::fs::create_dir_all(&task_dir3).unwrap();
        let task3 = task_for(&task_dir3, None);
        let id3 = task3.task_id.clone();
        state3.insert_task(task3, Arc::new(AtomicBool::new(false)));
        let (_, run3) = state3.claim_next_waiting().expect("应认领任务");
        let ticket3 = state3.begin_remove_task(&id3).expect("运行中应可登记移除");
        assert_eq!(ticket3.active_run_id, Some(run3));
        assert!(state3.task(&id3).unwrap().cancelling);
        // 原执行者按 Remove 意图退出并释放 active，但移除尚未 finalize。
        let plan3 = finish_interrupted_plan(&state3, &id3, run3).expect("中断收尾计划");
        assert_eq!(plan3.state_payload.status, TaskStatus::Cancelled);
        assert!(state3.clear_active_if(&id3, run3));
        assert!(state3.active_task().is_none());
        let events3 = Arc::new(MemoryEventSink::new());
        let sink3: Arc<dyn EventSink> = events3.clone();
        let service3 = TaskService::new(state3.clone(), sink3);
        let err = service3.resume_task(&id3).unwrap_err();
        assert_eq!(err.code, "config");
        assert!(err.message.contains("移除"), "{err}");
        assert_eq!(state3.run_id(&id3), Some(run3), "被拒恢复不得分配新 run_id");
        assert_eq!(state3.task(&id3).unwrap().status, TaskStatus::Cancelled);
        assert!(
            state3.claim_next_waiting().is_none(),
            "移除中的任务不得被重新调度"
        );
        assert!(
            !state3.try_begin_completion_if(&id3, run3),
            "移除中的任务不得再进入完成提交点"
        );
        assert!(state3.finalize_remove_task(&id3).is_ok());
        assert!(state3.task(&id3).is_none());
        std::fs::remove_dir_all(&task_dir3).unwrap();
        let _ = std::fs::remove_dir_all(&root3);

        // ③ 带有效断点的暂停任务：list_resumable_tasks_for_state 扫出候选后、入表前在同步点暂停，
        // 执行移除并在删除目录附近恢复扫描，旧候选不得重现于结果或内存队列，且无新 run_id 启动。
        let root4 = temp_dir("remove-resumable-scan-race");
        let tasks_root4 = root4.join("tasks");
        let task_dir4 = tasks_root4.join("1700000000004-000004-paused-race");
        let manifest4 = manifest_with(18, 40);
        let store4 = TaskStore::open(&task_dir4).unwrap();
        store4.save_manifest(&manifest4).unwrap();
        store4.append_result(&valid_record(&manifest4, 0)).unwrap();

        let state4 = Arc::new(AppState::new(
            Settings::default(),
            root4.join("settings.json"),
            tasks_root4.clone(),
            root4.join("exe"),
        ));
        let restored4 = read_resumable(&tasks_root4);
        assert_eq!(restored4.len(), 1);
        let id4 = restored4[0].task_id.clone();
        state4
            .try_insert_task(
                task_from_resumable(&restored4[0]),
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
        let initial_run4 = state4.run_id(&id4).unwrap();

        let (scan_paused_tx, scan_paused_rx) = tokio::sync::oneshot::channel::<()>();
        let (scan_resume_tx, scan_resume_rx) = tokio::sync::oneshot::channel::<()>();
        *state4.list_resumable_after_scan_hook.lock().unwrap() = Some(Box::new(move || {
            Box::pin(async move {
                let _ = scan_paused_tx.send(());
                let _ = scan_resume_rx.await;
            })
        }));

        let (del_paused_tx, del_paused_rx) = tokio::sync::oneshot::channel::<()>();
        let (del_resume_tx, del_resume_rx) = tokio::sync::oneshot::channel::<()>();
        *state4.before_remove_dir_hook.lock().unwrap() = Some(Box::new(move || {
            Box::pin(async move {
                let _ = del_paused_tx.send(());
                let _ = del_resume_rx.await;
            })
        }));

        let state4_scan = state4.clone();
        let scan_handle = tokio::spawn(async move {
            crate::commands::list_resumable_tasks_for_state(&state4_scan).await
        });
        scan_paused_rx.await.unwrap();

        let state4_remove = state4.clone();
        let req4 = RemoveTaskRequest {
            task_id: id4.clone(),
            delete_dir: true,
        };
        let remove_handle = tokio::spawn(async move {
            remove_task_with_timeout(&state4_remove, &req4, Duration::from_secs(2)).await
        });
        del_paused_rx.await.unwrap();

        // 此时 finalize_remove_task 已完成，但 remove_dir_all 尚未删完：removing_dirs 仍持续保护该目录。
        assert!(state4.is_removing_dir(&task_dir4));
        assert!(state4.task(&id4).is_none());

        // 恢复扫描：旧候选必须被 removing_dirs 与原子复核过滤，绝不重新入表或出现在返回列表中。
        scan_resume_tx.send(()).unwrap();
        let scan_list = scan_handle.await.unwrap().unwrap();
        assert!(
            scan_list.is_empty(),
            "删目录期间恢复扫描不得返回已移除候选：{scan_list:?}"
        );
        assert!(state4.task(&id4).is_none(), "不得把已移除任务重新入表");
        assert!(
            state4.claim_next_waiting().is_none(),
            "不得启动任何新 run_id"
        );

        // 放行删目录并确认 RAII 守卫释放 removing_dirs。
        del_resume_tx.send(()).unwrap();
        remove_handle.await.unwrap().unwrap();
        assert!(!state4.is_removing_dir(&task_dir4));
        assert!(!task_dir4.exists());
        assert!(crate::commands::list_resumable_tasks_for_state(&state4)
            .await
            .unwrap()
            .is_empty());
        assert_ne!(Some(initial_run4), state4.run_id(&id4));
        assert!(state4.claim_next_waiting().is_none());
        let _ = std::fs::remove_dir_all(&root4);

        // ④ 阻塞删除进入测试屏障后，取消（drop）外层 remove future，立即触发恢复扫描：
        //    放开屏障前目录仍受 removing_dirs 保护（候选既不入表也不返回），实际删除完成后才释放。
        let root5 = temp_dir("remove-drop-future-guard");
        let tasks_root5 = root5.join("tasks");
        let task_dir5 = tasks_root5.join("1700000000005-000005-paused-drop-guard");
        let manifest5 = manifest_with(18, 40);
        let store5 = TaskStore::open(&task_dir5).unwrap();
        store5.save_manifest(&manifest5).unwrap();
        store5.append_result(&valid_record(&manifest5, 0)).unwrap();

        let state5 = Arc::new(AppState::new(
            Settings::default(),
            root5.join("settings.json"),
            tasks_root5.clone(),
            root5.join("exe"),
        ));
        let restored5 = read_resumable(&tasks_root5);
        assert_eq!(restored5.len(), 1);
        let id5 = restored5[0].task_id.clone();
        state5
            .try_insert_task(
                task_from_resumable(&restored5[0]),
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        *state5.blocking_remove_dir_hook.lock().unwrap() = Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        }));

        let req5 = RemoveTaskRequest {
            task_id: id5.clone(),
            delete_dir: true,
        };
        let mut remove_fut = Box::pin(remove_task_with_timeout(
            &state5,
            &req5,
            Duration::from_secs(2),
        ));
        tokio::select! {
            _ = &mut remove_fut => panic!("阻塞删除屏障未放行前 remove_fut 不应结束"),
            res = entered_rx => res.unwrap(),
        }
        // 外层 future 在阻塞删除进行中被取消（drop）。
        drop(remove_fut);

        assert!(
            state5.is_removing_dir(&task_dir5),
            "外层 remove future 被取消后，blocking 删除期间目录保护仍不得释放"
        );
        let scan_during_blocking = crate::commands::list_resumable_tasks_for_state(&state5)
            .await
            .unwrap();
        assert!(
            scan_during_blocking.is_empty(),
            "blocking 删除未完成前恢复扫描不得返回该候选：{scan_during_blocking:?}"
        );
        assert!(state5.task(&id5).is_none(), "不得把删除中任务重新入表");

        // 放行 blocking 删除并等待其完成删除与 RemoveDirGuard 释放。
        release_tx.send(()).unwrap();
        for _ in 0..200 {
            if !state5.is_removing_dir(&task_dir5) && !task_dir5.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!state5.is_removing_dir(&task_dir5));
        assert!(!task_dir5.exists());
        let _ = std::fs::remove_dir_all(&root5);
    }

    #[tokio::test]
    async fn cancelled_not_resumable_after_restart() {
        use crate::event_sink::MemoryEventSink;
        use crate::task_service::TaskService;

        let root = temp_dir("cancelled-not-resumable");
        let tasks_root = root.join("tasks");
        let paused_dir = tasks_root.join("1700000000001-000001-paused");
        let cancel_dir = tasks_root.join("1700000000002-000002-cancel");
        let manifest = manifest_with(18, 40);
        for dir in [&paused_dir, &cancel_dir] {
            let store = TaskStore::open(dir).unwrap();
            store.save_manifest(&manifest).unwrap();
            store.append_result(&valid_record(&manifest, 0)).unwrap();
            std::fs::write(dir.join("output.srt"), b"artifact\n").unwrap();
        }

        let first = Arc::new(AppState::new(
            Settings::default(),
            root.join("settings.json"),
            tasks_root.clone(),
            root.join("exe"),
        ));
        let restored = read_resumable(&tasks_root);
        assert_eq!(restored.len(), 2, "两处未完成断点最初都应可恢复");
        for item in &restored {
            first
                .try_insert_task(task_from_resumable(item), Arc::new(AtomicBool::new(false)))
                .unwrap();
        }
        let events = Arc::new(MemoryEventSink::new());
        let service = TaskService::new(first.clone(), events.clone());
        let cancel_id = cancel_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let paused_id = paused_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();

        // 1) 向已有断点目录注入目录探测错误与 .cancelled 写失败：
        //    首次取消（Paused）遇探测错误不得提交 Cancelled，保持原状态并返回 io 错误。
        set_fail_probe_cancelled_dir(&cancel_dir, true);
        let probe_err = service.cancel_task(&cancel_id).unwrap_err();
        assert_eq!(probe_err.code, "io");
        assert_eq!(
            first.task(&cancel_id).unwrap().status,
            TaskStatus::Paused,
            "目录探测失败时不得提交 Cancelled"
        );
        assert!(!cancel_dir.join(CANCELLED_MARKER).exists());
        set_fail_probe_cancelled_dir(&cancel_dir, false);

        // 注入写 .cancelled 失败：同样不得提交 Cancelled 状态。
        set_fail_cancelled_marker_dir(&cancel_dir, true);
        let cancel_err = service.cancel_task(&cancel_id).unwrap_err();
        assert_eq!(cancel_err.code, "io");
        assert_eq!(
            first.task(&cancel_id).unwrap().status,
            TaskStatus::Paused,
            "写入 .cancelled 失败时不得宣称取消持久化成功"
        );
        assert!(!cancel_dir.join(CANCELLED_MARKER).exists());

        // 恢复写权限后重试 cancel_task：成功持久化 .cancelled 并落入 Cancelled 终态。
        set_fail_cancelled_marker_dir(&cancel_dir, false);
        let cancelled = service
            .cancel_task(&cancel_id)
            .expect("恢复权限后重试取消应成功");
        assert_eq!(cancelled.status, TaskStatus::Cancelled);
        assert!(cancelled.error.is_none());
        assert!(cancel_dir.join(CANCELLED_MARKER).is_file());
        assert!(
            cancel_dir.join("output.srt").is_file(),
            "取消必须保留磁盘产物"
        );
        assert!(!cancel_dir.join(COMPLETED_MARKER).exists());

        // 2) 运行中任务取消收尾时写 .cancelled 失败：错误记录到日志与 TaskDto.error；
        //    恢复权限后再次调用 cancel_task 补写 .cancelled，清除持久化错误并确认终态。
        let running_cancel_dir = tasks_root.join("1700000000003-000003-running-cancel");
        let running_store = TaskStore::open(&running_cancel_dir).unwrap();
        running_store.save_manifest(&manifest).unwrap();
        running_store
            .append_result(&valid_record(&manifest, 0))
            .unwrap();
        std::fs::write(running_cancel_dir.join("output.srt"), b"running-artifact\n").unwrap();
        let running_cancel_id = running_cancel_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut running_dto = task_for(&running_cancel_dir, None);
        running_dto.task_id = running_cancel_id.clone();
        first
            .try_insert_task(running_dto, Arc::new(AtomicBool::new(false)))
            .unwrap();
        let (_, run_cancel_id) = first.claim_next_waiting().expect("应认领运行中任务");
        assert!(service.cancel_task(&running_cancel_id).unwrap().cancelling);

        set_fail_cancelled_marker_dir(&running_cancel_dir, true);
        let fail_plan = finish_interrupted_plan(&first, &running_cancel_id, run_cancel_id)
            .expect("应生成中断取消计划");
        assert!(first.clear_active_if(&running_cancel_id, run_cancel_id));
        let sink: Arc<dyn EventSink> = events.clone();
        publish_terminal_plan(&sink, &first, &running_cancel_id, &fail_plan);

        let after_fail = first.task(&running_cancel_id).unwrap();
        assert_eq!(after_fail.status, TaskStatus::Cancelled);
        assert!(
            after_fail.error.is_some(),
            "运行取消写 .cancelled 失败必须把原因记录到 TaskDto.error"
        );
        assert!(!running_cancel_dir.join(CANCELLED_MARKER).exists());
        assert!(events.logs_snapshot().iter().any(|entry| {
            entry.task_id.as_deref() == Some(running_cancel_id.as_str())
                && entry.level == "error"
                && entry.text.contains("取消标记")
        }));

        // 已取消任务在补写 .cancelled 时遇目录探测错误：保留错误并返回 io 错误；
        // 恢复目录权限并再次调用 cancel_task 补写 .cancelled 后清除错误。
        set_fail_cancelled_marker_dir(&running_cancel_dir, false);
        set_fail_probe_cancelled_dir(&running_cancel_dir, true);
        let retry_probe_err = service.cancel_task(&running_cancel_id).unwrap_err();
        assert_eq!(retry_probe_err.code, "io");
        assert!(
            first.task(&running_cancel_id).unwrap().error.is_some(),
            "补写遇目录探测失败时必须保留 TaskDto.error"
        );
        assert!(!running_cancel_dir.join(CANCELLED_MARKER).exists());

        set_fail_probe_cancelled_dir(&running_cancel_dir, false);
        let repaired = service
            .cancel_task(&running_cancel_id)
            .expect("恢复权限后应可补写 .cancelled");
        assert_eq!(repaired.status, TaskStatus::Cancelled);
        assert!(repaired.error.is_none(), "补写成功后应清除持久化错误");
        assert!(running_cancel_dir.join(CANCELLED_MARKER).is_file());
        drop(service);
        drop(first);

        // 模拟应用重启：全新内存状态从同一任务根目录恢复可续跑任务。
        let restarted = Arc::new(AppState::new(
            Settings::default(),
            root.join("settings.json"),
            tasks_root.clone(),
            root.join("exe"),
        ));
        let list = crate::commands::list_resumable_tasks_for_state(&restarted)
            .await
            .expect("重启扫描应成功");
        let ids: Vec<&str> = list.iter().map(|item| item.task_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![paused_id.as_str()],
            "重启后仅应恢复未取消任务：{ids:?}"
        );
        assert!(
            restarted.task(&paused_id).is_some(),
            "暂停任务应恢复入内存队列"
        );
        assert!(restarted.task(&cancel_id).is_none(), "已取消任务不得恢复");
        assert!(
            restarted.task(&running_cancel_id).is_none(),
            "补写取消标记后的任务重启不得恢复"
        );
        assert_eq!(
            restarted.task(&paused_id).unwrap().status,
            TaskStatus::Paused
        );
        assert_eq!(list[0].batches_done, 1);

        // 取消任务记录与产物仍在、带 .cancelled 标记且无 .completed。
        for dir in [&cancel_dir, &running_cancel_dir] {
            assert!(dir.is_dir());
            assert!(dir.join("manifest.json").is_file());
            assert!(dir.join("results.jsonl").is_file());
            assert!(dir.join("output.srt").is_file());
            assert!(dir.join(CANCELLED_MARKER).is_file());
            assert!(!dir.join(COMPLETED_MARKER).exists());
        }
        assert_eq!(
            std::fs::read_to_string(cancel_dir.join("output.srt")).unwrap(),
            "artifact\n"
        );
        assert_eq!(
            std::fs::read_to_string(running_cancel_dir.join("output.srt")).unwrap(),
            "running-artifact\n"
        );
        assert!(!paused_dir.join(CANCELLED_MARKER).exists());
        assert!(!paused_dir.join(COMPLETED_MARKER).exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
