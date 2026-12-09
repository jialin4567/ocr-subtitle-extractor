use crate::config::RunConfig;
use crate::error::{OcrError, Result};
use crate::store::TaskStore;

/// 一次运行的统计摘要（进度展示与回归测试共用）。
#[derive(Debug, Clone, Default)]
pub struct RunSummary {
    pub frames_extracted: u64,
    pub frames_kept: u64,
    pub batches_total: u64,
    pub batches_done: u64,
    pub items_parsed: u64,
    pub items_failed: u64,
    pub segments_exported: u64,
    pub output: Option<std::path::PathBuf>,
}

/// 阶段编排骨架：
/// 抽帧 → 去重 → 拼图 → 并发识别 → 断点续跑 → 后处理 → 导出。
///
/// 本阶段只完成参数校验与计划展示，逐模块实现在下一步接通。
pub async fn run(cfg: &RunConfig) -> Result<RunSummary> {
    cfg.validate()?;
    tracing::debug!(fps = cfg.fps, batch_size = cfg.batch_size, "pipeline 启动");
    if cfg.dry_run {
        return Ok(RunSummary::default());
    }
    let _ = TaskStore::open(resolve_task_dir(cfg))?;
    Err(OcrError::NotImplemented(
        "pipeline::run（抽帧→去重→拼图→识别→导出 主流程）",
    ))
}

/// 任务目录：`--resume` 指定，否则默认 `./tasks/<视频名>-<时间戳>`（阶段 2 由 UI 决定）。
pub fn resolve_task_dir(cfg: &RunConfig) -> std::path::PathBuf {
    if let Some(dir) = &cfg.resume_dir {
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
    std::path::PathBuf::from("tasks").join(format!("{stem}-{stamp}"))
}

/// 阶段 1 的「预估批次」：仅依据已知参数给出提示，不读取视频。
pub fn estimate_batches(duration_ms: u64, fps: f32, batch_size: u32) -> u64 {
    let frames = (duration_ms as f64 / 1000.0 * fps as f64).ceil() as u64;
    frames.div_ceil(batch_size.max(1) as u64)
}
