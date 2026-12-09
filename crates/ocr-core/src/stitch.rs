use std::path::PathBuf;

use crate::error::{OcrError, Result};
use crate::types::FrameEntry;

/// 拼图参数：每批 15~20 行（默认 18），宽度默认 1280，左侧编号 + 4px 分隔线。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StitchConfig {
    pub width: u32,
    pub batch_size: usize,
    /// 左侧局部编号黑底白字区域的像素宽（随缩放比例适配）。
    pub label_width: u32,
    pub separator_px: u32,
    pub jpeg_quality: u8,
}

impl Default for StitchConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            batch_size: 18,
            label_width: 72,
            separator_px: 4,
            jpeg_quality: 88,
        }
    }
}

/// 全局帧区间 -> 每批 `(batch_index, frames)`。
pub fn plan_batches(frames: &[FrameEntry], batch_size: usize) -> Vec<(u32, &[FrameEntry])> {
    if batch_size == 0 {
        return Vec::new();
    }
    frames
        .chunks(batch_size)
        .enumerate()
        .map(|(i, chunk)| (i as u32, chunk))
        .collect()
}

/// 局部编号 `1..N` -> `[01]` 形式（宽度随 N 自适应）。
pub fn label_for(local_index: usize, total: usize) -> String {
    let width = total.max(1).to_string().len().max(2);
    format!("[{local_index:0width$}]")
}

/// 局部编号解码回全局 id 的映射说明：`global_id = batch.first_id + local - 1`。
pub fn global_id(first_id: u32, local_index: usize) -> u32 {
    first_id + local_index as u32 - 1
}

/// 单行拼图源（已裁剪关键帧 + 全局 id）。
#[derive(Debug, Clone)]
pub struct SpriteRow {
    pub global_id: u32,
    pub image: PathBuf,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// 拼图产物描述。
#[derive(Debug, Clone)]
pub struct SpriteBatch {
    pub batch_index: u32,
    pub first_id: u32,
    pub last_id: u32,
    pub rows: Vec<SpriteRow>,
    pub output: PathBuf,
}

/// 读取单帧图片为 RGB 图像（拼图输入）。
pub fn load_frame(path: &std::path::Path) -> Result<image::RgbImage> {
    let img = image::open(path)
        .map_err(|e| OcrError::Media(format!("读取关键帧失败 {}：{e}", path.display())))?;
    Ok(img.to_rgb8())
}

/// 阶段三：纵向拼图渲染（下一步实现编号绘制与分隔线）。
pub fn render_sprite(_rows: &[SpriteRow], _cfg: &StitchConfig, _output: &PathBuf) -> Result<SpriteBatch> {
    Err(OcrError::NotImplemented("stitch::render_sprite（纵向拼图与编号绘制）"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_are_chunked_in_order() {
        let frames: Vec<FrameEntry> = (1..=40)
            .map(|id| FrameEntry {
                id,
                start_ms: id as u64,
                end_ms: id as u64 + 1,
                image: format!("{id}.jpg").into(),
            })
            .collect();
        let batches = plan_batches(&frames, 18);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].1.len(), 18);
        assert_eq!(batches[2].1.last().unwrap().id, 40);
    }

    #[test]
    fn label_padding_follows_total() {
        assert_eq!(label_for(1, 18), "[01]");
        assert_eq!(label_for(100, 120), "[100]");
        assert_eq!(global_id(19, 2), 20);
    }
}
