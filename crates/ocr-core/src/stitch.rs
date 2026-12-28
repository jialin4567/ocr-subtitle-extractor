use std::path::{Path, PathBuf};

use image::{Rgb, RgbImage};

use crate::error::{OcrError, Result};
use crate::types::FrameEntry;

/// VLM 对输入图像的最小边长。
///
/// 千问/豆包等模型要求宽高大于 10px，部分实现要求至少 28px；统一按 32px 兜底，
/// 避免单点 PGS、极窄/极矮 ROI 或测试连接图触发 `invalid_parameter_error`。
pub const MIN_VLM_SIDE: u32 = 32;

/// 拼图单行最小内容高度（不足时上下补黑居中），保证 `[NN]` 编号清晰且不压分隔线。
pub const MIN_ROW_HEIGHT: u32 = 28;

/// 拼图最小字幕内容区宽度（扣除左右两侧编号列后至少保留）。
pub const MIN_CONTENT_WIDTH: u32 = 64;

/// 极窄源图的最大横向放大倍数（超出后水平居中于内容区，避免单字被拉成巨高条带）。
pub const MAX_ROW_UPSCALE: f64 = 2.0;

const LABEL_BG_COLOR: Rgb<u8> = Rgb([28, 28, 28]);
const LABEL_DIVIDER_COLOR: Rgb<u8> = Rgb([120, 120, 120]);
const LABEL_DIVIDER_PX: u32 = 2;
const NEAR_BLACK_LUMA_THRESHOLD: u8 = 16;
const MIN_VISIBLE_PIXELS: usize = 4;

/// 拼图参数：每批 1~30 行（默认 8），总宽默认 1280，左右双侧编号 + 6px 三层分隔带。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StitchConfig {
    pub width: u32,
    pub batch_size: usize,
    /// 单侧局部编号黑底白字区域宽度（总宽的一部分，左右两侧镜像对称；`0` 表示跳过两侧编号绘制）。
    pub label_width: u32,
    pub separator_px: u32,
    pub jpeg_quality: u8,
}

impl Default for StitchConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            batch_size: 8,
            label_width: 72,
            separator_px: 6,
            jpeg_quality: 88,
        }
    }
}

impl StitchConfig {
    /// 字幕内容区宽度（总宽扣除左右两侧编号列）。
    /// 按拼图总宽生成配置：单侧编号列宽随总宽等比适配（48~96px，且为内容区保留至少 64px）。
    pub fn for_width(width: u32, batch_size: usize) -> Self {
        let max_label_width = width.saturating_sub(MIN_CONTENT_WIDTH) / 2;
        let label_width = (width / 16).clamp(48, 96).min(max_label_width).max(1);
        Self {
            width,
            batch_size,
            label_width,
            ..Default::default()
        }
    }

    pub fn content_width(&self) -> u32 {
        self.width
            .saturating_sub(self.label_width.saturating_mul(2))
            .max(MIN_CONTENT_WIDTH)
    }

    pub fn validate(&self) -> Result<()> {
        if self.batch_size < 1 || self.batch_size > 30 {
            return Err(OcrError::Config(format!(
                "batch_size 应在 1~30，实际 {}",
                self.batch_size
            )));
        }
        if self.width < 256 || self.label_width > (self.width - MIN_CONTENT_WIDTH) / 2 {
            return Err(OcrError::Config(format!(
                "拼图宽度/编号列配置不合理：width={} label_width={}（左右双侧）",
                self.width, self.label_width
            )));
        }
        if !(1..=100).contains(&self.jpeg_quality) {
            return Err(OcrError::Config("JPEG 质量应在 1~100".into()));
        }
        Ok(())
    }
}

/// 单行拼图源（已裁剪关键帧 + 全局 id）。
#[derive(Debug, Clone)]
pub struct SpriteRow {
    pub global_id: u32,
    pub image: PathBuf,
    pub start_ms: u64,
    pub end_ms: u64,
}

impl SpriteRow {
    pub fn from_entry(entry: &FrameEntry, task_dir: &Path) -> Self {
        let image = if entry.image.is_absolute() {
            entry.image.clone()
        } else {
            task_dir.join(&entry.image)
        };
        Self {
            global_id: entry.id,
            image,
            start_ms: entry.start_ms,
            end_ms: entry.end_ms,
        }
    }
}

/// 拼图产物：JPEG 字节 + 尺寸/行数/质量元信息。
#[derive(Debug, Clone)]
pub struct SpriteInfo {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub rows: usize,
    pub quality: u8,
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

/// 局部编号解码回全局 id：`global_id = batch.first_id + local - 1`。
pub fn global_id(first_id: u32, local_index: usize) -> u32 {
    first_id + local_index as u32 - 1
}

// ---------------------------------------------------------------------------
// 内置 5x7 点阵字形（仅数字与方括号，零字体依赖）
// ---------------------------------------------------------------------------

fn glyph(ch: char) -> Option<[u8; 7]> {
    let g = match ch {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111,
        ],
        '3' => [
            0b11111, 0b00010, 0b00100, 0b00010, 0b00001, 0b10001, 0b01110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        '[' => [
            0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110,
        ],
        ']' => [
            0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110,
        ],
        _ => return None,
    };
    Some(g)
}

const GLYPH_W: u32 = 5;
const GLYPH_H: u32 = 7;
const GLYPH_GAP: u32 = 1;

fn text_units(text: &str) -> u32 {
    let chars = text.chars().count() as u32;
    if chars == 0 {
        0
    } else {
        chars * (GLYPH_W + GLYPH_GAP) - GLYPH_GAP
    }
}

/// 在 `area` 内居中绘制点阵文本，返回是否至少绘制了一个字形。
fn draw_text(
    canvas: &mut RgbImage,
    area_x: u32,
    area_y: u32,
    area_w: u32,
    area_h: u32,
    text: &str,
    color: Rgb<u8>,
) -> bool {
    let units_w = text_units(text);
    if units_w == 0 {
        return false;
    }
    let units_h = GLYPH_H;
    // 连 1 倍字形都放不下时不绘制，避免缩放被钳制到 1 后溢出到编号栏/内容区。
    if area_w < units_w || area_h < units_h {
        return false;
    }
    let scale_w = area_w.saturating_sub(8) / units_w.max(1);
    let scale_h = area_h.saturating_sub(8) / units_h;
    let scale = scale_w.min(scale_h).clamp(1, 8);
    let text_w = units_w * scale;
    let text_h = units_h * scale;
    let mut x = area_x.saturating_add(area_w.saturating_sub(text_w) / 2);
    let y = area_y.saturating_add(area_h.saturating_sub(text_h) / 2);
    let area_end_x = area_x.saturating_add(area_w);
    let area_end_y = area_y.saturating_add(area_h);
    let mut drew = false;

    for ch in text.chars() {
        let Some(bits) = glyph(ch) else {
            x = x.saturating_add((GLYPH_W + GLYPH_GAP) * scale);
            continue;
        };
        drew = true;
        for (row, bits) in bits.iter().enumerate() {
            for col in 0..GLYPH_W {
                if bits & (1 << (GLYPH_W - 1 - col)) == 0 {
                    continue;
                }
                let px = x.saturating_add(col * scale);
                let py = y.saturating_add(row as u32 * scale);
                for dy in 0..scale {
                    for dx in 0..scale {
                        let (px, py) = (px.saturating_add(dx), py.saturating_add(dy));
                        if px >= area_x
                            && px < area_end_x
                            && py >= area_y
                            && py < area_end_y
                            && px < canvas.width()
                            && py < canvas.height()
                        {
                            canvas.put_pixel(px, py, color);
                        }
                    }
                }
            }
        }
        x = x.saturating_add((GLYPH_W + GLYPH_GAP) * scale);
    }
    drew
}

// ---------------------------------------------------------------------------
// 渲染
// ---------------------------------------------------------------------------

/// 拼图预处理结果：将全近黑空白切片前置拦截，只把非空行写入拼图。
#[derive(Debug, Clone)]
pub struct PreparedSpriteChunk {
    pub sprite: Option<SpriteInfo>,
    /// 写入拼图的原始行下标（1-based 拼图行号对应此列表下标 + 1）。
    pub active_indices: Vec<usize>,
    /// 被拦截为全近黑空白的原始行下标。
    pub blank_indices: Vec<usize>,
}

/// 快速检查图像是否全近黑（满足 `max(r, g, b) >= 16` 的像素少于 4 个）。
pub fn is_near_black_image(img: &RgbImage) -> bool {
    let mut visible = 0usize;
    for px in img.pixels() {
        if px.0[0].max(px.0[1]).max(px.0[2]) >= NEAR_BLACK_LUMA_THRESHOLD {
            visible += 1;
            if visible >= MIN_VISIBLE_PIXELS {
                return false;
            }
        }
    }
    true
}

/// 按上限放大倍数等比缩放并嵌入 `(content_w, max(scaled_h, MIN_ROW_HEIGHT))` 黑底居中画布。
fn resize_for_row(img: &RgbImage, content_w: u32) -> RgbImage {
    let src_w = img.width().max(1);
    let src_h = img.height().max(1);
    let max_w = ((src_w as f64) * MAX_ROW_UPSCALE).round().max(1.0) as u32;
    let scaled_w = content_w.min(max_w).max(1);
    let scaled_h = ((src_h as f64 * scaled_w as f64) / src_w as f64)
        .round()
        .max(2.0) as u32;

    let resized = if scaled_w == src_w && scaled_h == src_h {
        img.clone()
    } else {
        image::imageops::resize(
            img,
            scaled_w,
            scaled_h,
            image::imageops::FilterType::Triangle,
        )
    };

    let row_h = scaled_h.max(MIN_ROW_HEIGHT);
    if scaled_w == content_w && scaled_h == row_h {
        return resized;
    }
    let mut row_canvas = RgbImage::from_pixel(content_w, row_h, Rgb([0, 0, 0]));
    let offset_x = (content_w - scaled_w) / 2;
    let offset_y = (row_h - scaled_h) / 2;
    image::imageops::replace(&mut row_canvas, &resized, offset_x as i64, offset_y as i64);
    row_canvas
}

fn open_rgb_image(path: &Path, label: &str) -> Result<RgbImage> {
    let img = image::open(path)
        .map_err(|e| OcrError::Media(format!("读取{label}失败 {}：{e}", path.display())))?
        .to_rgb8();
    if img.width() == 0 || img.height() == 0 {
        return Err(OcrError::Media(format!(
            "{label}尺寸非法：{}",
            path.display()
        )));
    }
    Ok(img)
}

/// 缩放单行图像到内容区（用于拼图与测试）。
fn scale_row(path: &Path, target_w: u32) -> Result<RgbImage> {
    let img = open_rgb_image(path, "关键帧")?;
    Ok(resize_for_row(&img, target_w))
}

/// 预处理一批拼图行：前置拦截全近黑空图，仅将非空帧等比缩放并拼成一张拼图。
pub fn prepare_sprite_chunk(rows: &[SpriteRow], cfg: &StitchConfig) -> Result<PreparedSpriteChunk> {
    cfg.validate()?;
    if rows.is_empty() {
        return Err(OcrError::Config("拼图行数为 0".into()));
    }

    let content_w = cfg.content_width();
    let mut scaled = Vec::with_capacity(rows.len());
    let mut active_indices = Vec::with_capacity(rows.len());
    let mut blank_indices = Vec::new();

    for (idx, row) in rows.iter().enumerate() {
        let img = open_rgb_image(&row.image, "关键帧")?;
        if is_near_black_image(&img) {
            blank_indices.push(idx);
        } else {
            scaled.push(resize_for_row(&img, content_w));
            active_indices.push(idx);
        }
    }

    let sprite = if scaled.is_empty() {
        None
    } else {
        Some(render_scaled(&scaled, cfg)?)
    };

    Ok(PreparedSpriteChunk {
        sprite,
        active_indices,
        blank_indices,
    })
}

/// 纵向拼图：每行等比缩放 + 左右双侧 `[NN]` 编号 + 行间高对比分隔带。
pub fn render_sprite(rows: &[SpriteRow], cfg: &StitchConfig) -> Result<SpriteInfo> {
    cfg.validate()?;
    if rows.is_empty() {
        return Err(OcrError::Config("拼图行数为 0".into()));
    }

    let content_w = cfg.content_width();
    let scaled: Vec<RgbImage> = rows
        .iter()
        .map(|r| scale_row(&r.image, content_w))
        .collect::<Result<_>>()?;
    render_scaled(&scaled, cfg)
}

/// 单帧拼图（预览试识别用）：内存 JPEG → 与批量拼图完全一致的编号/缩放布局。
///
/// 不落盘，直接返回 JPEG 字节，避免污染任务目录。
pub fn render_single_jpeg(jpeg: &[u8], cfg: &StitchConfig) -> Result<SpriteInfo> {
    cfg.validate()?;
    let img = image::load_from_memory(jpeg)
        .map_err(|e| OcrError::Media(format!("读取预览帧失败：{e}")))?
        .to_rgb8();
    if img.width() == 0 || img.height() == 0 {
        return Err(OcrError::Media("预览帧尺寸非法".into()));
    }
    let scaled = resize_for_row(&img, cfg.content_width());
    render_scaled(&[scaled], cfg)
}

/// 多帧内存拼图：将内存 JPEG 字节切片按与 `render_sprite` 完全一致的缩放、
/// 双侧 `[01]..[kk]` 编号与 JPEG 编码布局拼成一张图，全程不落盘。
pub fn render_sprite_from_jpegs(jpegs: &[&[u8]], cfg: &StitchConfig) -> Result<Vec<u8>> {
    cfg.validate()?;
    if jpegs.is_empty() {
        return Err(OcrError::Config("拼图行数为 0".into()));
    }
    let content_w = cfg.content_width();
    let scaled = jpegs
        .iter()
        .enumerate()
        .map(|(index, jpeg)| {
            let img = image::load_from_memory(jpeg)
                .map_err(|e| OcrError::Media(format!("读取第 {} 行拼图帧失败：{e}", index + 1)))?
                .to_rgb8();
            if img.width() == 0 || img.height() == 0 {
                return Err(OcrError::Media(format!(
                    "第 {} 行拼图帧尺寸非法",
                    index + 1
                )));
            }
            Ok(resize_for_row(&img, content_w))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(render_scaled(&scaled, cfg)?.jpeg)
}

/// 若 JPEG 宽或高小于 [`MIN_VLM_SIDE`]，在右下角补黑边到最小边长（不拉伸内容）。
///
/// 供 `smoke` 等直接发送外部 JPEG 的入口兜底；拼图/预览路径在 `render_scaled`
/// 内已保证尺寸。尺寸已达标时原样返回，避免重复编码。
pub fn ensure_min_bounds(jpeg: &[u8]) -> Result<Vec<u8>> {
    let img = image::load_from_memory(jpeg)
        .map_err(|e| OcrError::Media(format!("读取 VLM 输入图失败：{e}")))?
        .to_rgb8();
    if img.width() >= MIN_VLM_SIDE && img.height() >= MIN_VLM_SIDE {
        return Ok(jpeg.to_vec());
    }
    let canvas_w = img.width().max(MIN_VLM_SIDE);
    let canvas_h = img.height().max(MIN_VLM_SIDE);
    let mut canvas = RgbImage::from_pixel(canvas_w, canvas_h, Rgb([0, 0, 0]));
    image::imageops::replace(&mut canvas, &img, 0, 0);

    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 92);
    encoder
        .encode_image(&canvas)
        .map_err(|e| OcrError::Media(format!("VLM 输入图补边编码失败：{e}")))?;
    Ok(out)
}

fn render_scaled(scaled: &[RgbImage], cfg: &StitchConfig) -> Result<SpriteInfo> {
    let sep_total = cfg.separator_px * (scaled.len().saturating_sub(1)) as u32;
    let total_h: u32 = scaled.iter().map(|i| i.height()).sum::<u32>() + sep_total;
    // 极窄/极矮 ROI 或单点 PGS 图形缩放后可能只剩几像素；右下补黑边到最小边长，
    // 不拉伸内容，也不改变已有布局坐标。
    let out_w = cfg.width.max(MIN_VLM_SIDE);
    let out_h = total_h.max(1).max(MIN_VLM_SIDE);
    let mut canvas = RgbImage::from_pixel(out_w, out_h, Rgb([0, 0, 0]));

    let sep_color = Rgb([255, 215, 0]);
    let sep_dark = Rgb([0, 0, 0]);
    let side_label_w = cfg.label_width.min(canvas.width());
    let show_labels = side_label_w > 0;
    let divider_w = if show_labels {
        LABEL_DIVIDER_PX.min(side_label_w)
    } else {
        0
    };
    let label_bg_w = side_label_w.saturating_sub(divider_w);
    let right_label_x = canvas.width().saturating_sub(side_label_w);
    let mut y = 0u32;
    for (index, img) in scaled.iter().enumerate() {
        let row_h = img.height();
        let row_end = y.saturating_add(row_h).min(canvas.height());
        // 左侧编号柱：深灰底色 + 靠内容区 2px 亮灰竖线。
        // 右侧编号柱镜像对称：靠内容区 2px 亮灰竖线 + 深灰底色；
        // label_width=0 时两侧均跳过编号背景、竖线与文字绘制。
        if show_labels {
            for row_y in y..row_end {
                for x in 0..label_bg_w {
                    canvas.put_pixel(x, row_y, LABEL_BG_COLOR);
                }
                for x in label_bg_w..side_label_w {
                    canvas.put_pixel(x, row_y, LABEL_DIVIDER_COLOR);
                }
                for x in right_label_x..right_label_x.saturating_add(divider_w) {
                    canvas.put_pixel(x, row_y, LABEL_DIVIDER_COLOR);
                }
                for x in right_label_x.saturating_add(divider_w)
                    ..right_label_x.saturating_add(side_label_w)
                {
                    canvas.put_pixel(x, row_y, LABEL_BG_COLOR);
                }
            }
        }
        // 内容区（仅写入左右编号列之间，避免越界覆盖右侧编号）
        for (row_y, row) in img.rows().enumerate() {
            let dest_y = y.saturating_add(row_y as u32);
            if dest_y >= canvas.height() {
                break;
            }
            for (col_x, px) in row.enumerate() {
                let x = cfg.label_width.saturating_add(col_x as u32);
                if x < right_label_x {
                    canvas.put_pixel(x, dest_y, *px);
                }
            }
        }
        let label = label_for(index + 1, scaled.len());
        // 左右两侧编号（深灰底白字，镜像对称）
        if show_labels {
            draw_text(
                &mut canvas,
                0,
                y,
                label_bg_w,
                row_h,
                &label,
                Rgb([255, 255, 255]),
            );
            draw_text(
                &mut canvas,
                right_label_x.saturating_add(divider_w),
                y,
                label_bg_w,
                row_h,
                &label,
                Rgb([255, 255, 255]),
            );
        }
        y = y.saturating_add(row_h);

        // 行间分隔带（最后一行不画）：separator_px >= 3 时为黑-黄-黑三层高对比。
        if index + 1 < scaled.len() {
            let h = cfg.separator_px.min(canvas.height().saturating_sub(y));
            for dy in 0..h {
                let color = if cfg.separator_px >= 3 && (dy == 0 || dy + 1 == cfg.separator_px) {
                    sep_dark
                } else {
                    sep_color
                };
                for x in 0..canvas.width() {
                    canvas.put_pixel(x, y + dy, color);
                }
            }
            y = y.saturating_add(h);
        }
    }

    let mut jpeg = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(
        &mut jpeg,
        cfg.jpeg_quality.clamp(1, 100),
    );
    encoder
        .encode_image(&canvas)
        .map_err(|e| OcrError::Media(format!("拼图 JPEG 编码失败：{e}")))?;

    Ok(SpriteInfo {
        jpeg,
        width: canvas.width(),
        height: canvas.height(),
        rows: scaled.len(),
        quality: cfg.jpeg_quality,
    })
}

/// 渲染并落盘（调试与冒烟测试）。
pub fn render_sprite_to_file(
    rows: &[SpriteRow],
    cfg: &StitchConfig,
    output: &Path,
) -> Result<SpriteInfo> {
    let info = render_sprite(rows, cfg)?;
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(output, &info.jpeg)?;
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ocr-stitch-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_row_image(dir: &Path, name: &str, w: u32, h: u32, offset: u32) -> SpriteRow {
        let mut img = RgbImage::from_pixel(w, h, Rgb([0, 0, 0]));
        for y in 0..h / 2 {
            for x in offset..(offset + w / 4).min(w) {
                img.put_pixel(x, y, Rgb([255, 255, 255]));
            }
        }
        let path = dir.join(name);
        img.save(&path).unwrap();
        SpriteRow {
            global_id: 1,
            image: path,
            start_ms: 0,
            end_ms: 500,
        }
    }

    #[test]
    fn batches_are_chunked_in_order() {
        let frames: Vec<FrameEntry> = (1..=40)
            .map(|id| FrameEntry {
                id,
                start_ms: id as u64,
                end_ms: id as u64 + 1,
                image: format!("{id}.jpg").into(),
                source: None,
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

    #[test]
    fn sprite_geometry_is_exact_and_aspect_preserved() {
        let dir = temp_dir("geom");
        let rows: Vec<SpriteRow> = (0..3)
            .map(|i| write_row_image(&dir, &format!("{i}.png"), 160, 40, 10 + i * 10))
            .collect();
        let cfg = StitchConfig {
            width: 320,
            label_width: 72,
            separator_px: 6,
            batch_size: 8,
            jpeg_quality: 98,
        };
        let info = render_sprite(&rows, &cfg).unwrap();
        let content_w = 320 - 72 * 2;
        let row_h = ((40.0 * content_w as f64) / 160.0).round() as u32;
        assert_eq!(info.width, 320);
        assert_eq!(info.height, row_h * 3 + 6 * 2);
        assert_eq!(info.rows, 3);
        assert!(info.jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(info.jpeg.len() > 2_000);

        let img = image::load_from_memory(&info.jpeg).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (320, info.height));
        // 6px 分隔带：上下各 1px 黑边，中间 4px 亮黄（JPEG 压缩后允许轻微色偏）
        for x in [4, 160, 315] {
            let top = img.get_pixel(x, row_h).0;
            assert!(
                top[0] < 80 && top[1] < 80 && top[2] < 80,
                "分隔带顶黑边异常 x={x}：{top:?}"
            );
            for y in (row_h + 1)..(row_h + 5) {
                let mid = img.get_pixel(x, y).0;
                assert!(
                    mid[0] > 200 && mid[1] > 180 && mid[2] < 100,
                    "分隔带黄色中间层异常 x={x} y={y}：{mid:?}"
                );
            }
            let bottom = img.get_pixel(x, row_h + 5).0;
            assert!(
                bottom[0] < 80 && bottom[1] < 80 && bottom[2] < 80,
                "分隔带底黑边异常 x={x}：{bottom:?}"
            );
        }
        // 左侧编号区有白色点阵（JPEG 压缩后允许轻微色偏）
        let white = (0..70)
            .flat_map(|x| (0..row_h).map(move |y| (x, y)))
            .filter(|(x, y)| {
                let px = img.get_pixel(*x, *y).0;
                px[0] > 220 && px[1] > 220 && px[2] > 220
            })
            .count();
        assert!(white > 10, "左侧编号点阵像素过少：{white}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dual_side_label_columns_use_default_separator_and_batch_size() {
        let dir = temp_dir("dual-labels");
        let rows = vec![
            write_row_image(&dir, "a.png", 160, 40, 10),
            write_row_image(&dir, "b.png", 160, 40, 20),
        ];
        let default_cfg = StitchConfig::default();
        assert_eq!(default_cfg.batch_size, 8);
        assert_eq!(default_cfg.separator_px, 6);
        let cfg = StitchConfig {
            width: 320,
            label_width: 72,
            jpeg_quality: 98,
            ..default_cfg
        };
        let info = render_sprite(&rows, &cfg).unwrap();
        let content_w = 320 - 72 * 2;
        let row_h = ((40.0 * content_w as f64) / 160.0).round() as u32;
        assert_eq!(info.width, 320, "总宽必须严格等于配置宽度");
        assert_eq!(info.height, row_h * 2 + 6);

        let img = image::load_from_memory(&info.jpeg).unwrap().to_rgb8();
        let right_label_x = 320 - 72;
        // 左侧：深灰底 + 靠内容区 2px 亮灰竖线。
        let left_bg = img.get_pixel(3, 3).0;
        assert!(
            (10..=50).contains(&left_bg[0])
                && (10..=50).contains(&left_bg[1])
                && (10..=50).contains(&left_bg[2]),
            "左侧编号深灰底色异常：{left_bg:?}"
        );
        let left_div = img.get_pixel(70, 3).0;
        assert!(
            (90..=150).contains(&left_div[0])
                && (90..=150).contains(&left_div[1])
                && (90..=150).contains(&left_div[2]),
            "左侧编号内竖线异常：{left_div:?}"
        );
        // 右侧镜像：靠内容区 2px 亮灰竖线 + 深灰底。
        let right_div = img.get_pixel(right_label_x, 3).0;
        assert!(
            (90..=150).contains(&right_div[0])
                && (90..=150).contains(&right_div[1])
                && (90..=150).contains(&right_div[2]),
            "右侧编号内竖线异常：{right_div:?}"
        );
        let right_bg = img.get_pixel(316, 3).0;
        assert!(
            (10..=50).contains(&right_bg[0])
                && (10..=50).contains(&right_bg[1])
                && (10..=50).contains(&right_bg[2]),
            "右侧编号深灰底色异常：{right_bg:?}"
        );
        // 左右两侧编号栏内都应有白色点阵字形。
        let white_in = |x0: u32, x1: u32| {
            (x0..x1)
                .flat_map(|x| (0..row_h).map(move |y| (x, y)))
                .filter(|(x, y)| {
                    let px = img.get_pixel(*x, *y).0;
                    px[0] > 220 && px[1] > 220 && px[2] > 220
                })
                .count()
        };
        let left_white = white_in(0, 70);
        let right_white = white_in(right_label_x + 2, 320);
        assert!(left_white > 10, "左侧编号点阵像素过少：{left_white}");
        assert!(right_white > 10, "右侧编号点阵像素过少：{right_white}");

        // 6px 默认分隔带：整宽 1px 黑 + 4px 黄 + 1px 黑。
        for x in [4, 160, 315] {
            let top = img.get_pixel(x, row_h).0;
            assert!(
                top[0] < 80 && top[1] < 80 && top[2] < 80,
                "默认分隔带顶黑边异常 x={x}：{top:?}"
            );
            for y in (row_h + 1)..(row_h + 5) {
                let mid = img.get_pixel(x, y).0;
                assert!(
                    mid[0] > 200 && mid[1] > 180 && mid[2] < 100,
                    "默认分隔带黄色层异常 x={x} y={y}：{mid:?}"
                );
            }
            let bottom = img.get_pixel(x, row_h + 5).0;
            assert!(
                bottom[0] < 80 && bottom[1] < 80 && bottom[2] < 80,
                "默认分隔带底黑边异常 x={x}：{bottom:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thin_separator_below_three_pixels_stays_pure_yellow() {
        let dir = temp_dir("thin-sep");
        let rows = vec![
            write_row_image(&dir, "a.png", 160, 40, 10),
            write_row_image(&dir, "b.png", 160, 40, 20),
        ];
        let cfg = StitchConfig {
            width: 320,
            label_width: 72,
            separator_px: 2,
            jpeg_quality: 100,
            ..Default::default()
        };
        let info = render_sprite(&rows, &cfg).unwrap();
        let content_w = 320 - 72 * 2;
        let row_h = ((40.0 * content_w as f64) / 160.0).round() as u32;
        assert_eq!(info.height, row_h * 2 + 2);
        let img = image::load_from_memory(&info.jpeg).unwrap().to_rgb8();
        for y in row_h..(row_h + 2) {
            let px = img.get_pixel(160, y).0;
            assert!(
                px[0] > 200 && px[1] > 180 && px[2] < 100,
                "细分隔线应保持纯亮黄 y={y}：{px:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn narrow_configs_clamp_label_width_and_never_panic() {
        for width in [0u32, 1, 32, 64, 128, 255, 256, 512, 1280, 4096] {
            let cfg = StitchConfig::for_width(width, 8);
            assert_eq!(cfg.width, width);
            assert!(cfg.content_width() >= 64, "width={width}");
            if width >= 256 {
                assert!(
                    cfg.label_width.saturating_mul(2) + 64 <= width,
                    "width={width} label={}",
                    cfg.label_width
                );
                assert!(cfg.validate().is_ok(), "width={width}");
            } else {
                assert!(cfg.validate().is_err(), "合法宽度不应小于 256：{width}");
            }
        }

        // 256px 窄画布下双侧编号占满允许上限，内容区仍有 64px 且渲染不 panic。
        let cfg = StitchConfig {
            width: 256,
            label_width: 96,
            jpeg_quality: 95,
            ..Default::default()
        };
        assert_eq!(cfg.content_width(), 64);
        assert!(cfg.validate().is_ok());
        let dir = temp_dir("narrow");
        let rows = vec![write_row_image(&dir, "narrow.png", 64, 20, 0)];
        let info = render_sprite(&rows, &cfg).unwrap();
        assert_eq!(info.width, 256);
        // 编号列超出允许上限时必须报配置错误而不是 panic。
        let bad = StitchConfig {
            label_width: 97,
            ..cfg
        };
        assert!(bad.validate().is_err());
        assert!(render_sprite(&rows, &bad).is_err());
        let _ = std::fs::remove_dir_all(&dir);

        // 极端超窄/非法宽度直接进入渲染路径也不能下溢或 panic。
        let tiny = StitchConfig {
            width: 0,
            label_width: u32::MAX,
            separator_px: 6,
            jpeg_quality: 90,
            ..Default::default()
        };
        let scaled = vec![RgbImage::from_pixel(1, 1, Rgb([255, 255, 255]))];
        let info = render_scaled(&scaled, &tiny).unwrap();
        assert!(info.width >= MIN_VLM_SIDE);
        assert!(info.height >= MIN_VLM_SIDE);
    }

    #[test]
    fn extreme_aspect_ratio_is_padded_to_vlm_min() {
        let dir = temp_dir("vlm-min");
        // 4000x1 的极扁行缩放到内容宽后高度只有 2px，必须补边到 MIN_VLM_SIDE。
        let rows = vec![write_row_image(&dir, "wide.png", 4000, 1, 0)];
        let cfg = StitchConfig {
            width: 256,
            label_width: 64,
            separator_px: 4,
            batch_size: 1,
            jpeg_quality: 85,
        };
        let info = render_sprite(&rows, &cfg).unwrap();
        assert!(info.width >= MIN_VLM_SIDE);
        assert_eq!(info.height, MIN_VLM_SIDE);
        let img = image::load_from_memory(&info.jpeg).unwrap().to_rgb8();
        assert!(img.width() >= MIN_VLM_SIDE && img.height() >= MIN_VLM_SIDE);
        assert_eq!(img.width(), 256, "补边不应改变原有宽度");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_min_bounds_pads_tiny_jpeg_and_keeps_large_one() {
        let tiny = RgbImage::from_pixel(8, 8, Rgb([255, 255, 255]));
        let mut tiny_jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut tiny_jpeg, 90)
            .encode_image(&tiny)
            .unwrap();
        let padded = ensure_min_bounds(&tiny_jpeg).unwrap();
        let img = image::load_from_memory(&padded).unwrap();
        assert!(img.width() >= MIN_VLM_SIDE && img.height() >= MIN_VLM_SIDE);

        let large = RgbImage::from_pixel(64, 64, Rgb([0, 0, 0]));
        let mut large_jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut large_jpeg, 90)
            .encode_image(&large)
            .unwrap();
        assert_eq!(ensure_min_bounds(&large_jpeg).unwrap(), large_jpeg);
    }

    #[test]
    fn render_writes_file_and_rejects_bad_config() {
        let dir = temp_dir("file");
        let rows = vec![write_row_image(&dir, "a.png", 160, 40, 8)];
        let out = dir.join("out/sprite.jpg");
        let info = render_sprite_to_file(&rows, &StitchConfig::default(), &out).unwrap();
        assert!(out.is_file());
        assert!(info.width == 1280);

        let bad = StitchConfig {
            batch_size: 0,
            ..Default::default()
        };
        assert!(render_sprite(&rows, &bad).is_err());
        assert!(render_sprite(&[], &StitchConfig::default()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn label_text_never_exceeds_area() {
        let mut canvas = RgbImage::from_pixel(40, 20, Rgb([0, 0, 0]));
        assert!(draw_text(
            &mut canvas,
            0,
            0,
            40,
            20,
            &label_for(1, 9),
            Rgb([255, 255, 255])
        ));
        assert!(!draw_text(
            &mut canvas,
            0,
            0,
            40,
            20,
            "",
            Rgb([255, 255, 255])
        ));
    }

    #[test]
    fn zero_and_tiny_label_width_never_intrude_into_content_area() {
        for label_width in [0u32, 8u32] {
            let cfg = StitchConfig {
                width: 256,
                label_width,
                jpeg_quality: 100,
                ..Default::default()
            };
            assert!(
                cfg.validate().is_ok(),
                "width=256 label_width={label_width} 应通过校验"
            );
            let scaled = vec![RgbImage::from_pixel(
                cfg.content_width(),
                MIN_ROW_HEIGHT,
                Rgb([0, 0, 0]),
            )];
            let info = render_scaled(&scaled, &cfg).unwrap();
            let img = image::load_from_memory(&info.jpeg).unwrap().to_rgb8();
            assert_eq!(img.width(), 256);
            assert_eq!(img.height(), MIN_VLM_SIDE);
            assert!(img.height() >= MIN_ROW_HEIGHT);

            // label_width=0 时整张图都不应出现编号像素；极窄编号栏下仅允许编号栏内出现。
            let (x0, x1) = if label_width == 0 {
                (0, 256)
            } else {
                (label_width + 2, 256 - label_width - 2)
            };
            for y in 0..MIN_ROW_HEIGHT {
                for x in x0..x1 {
                    let px = img.get_pixel(x, y).0;
                    assert!(
                        px[0] < 80 && px[1] < 80 && px[2] < 80,
                        "label_width={label_width} 内容区被编号像素侵入 x={x} y={y} px={px:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn min_row_height_and_label_column_anchors_are_rendered() {
        let dir = temp_dir("anchors");
        // 800x6 极矮图缩放到 content_w=568 后仅 4px 高，必须补黑居中到 MIN_ROW_HEIGHT(28)。
        let rows = vec![
            write_row_image(&dir, "a.png", 800, 6, 100),
            write_row_image(&dir, "b.png", 800, 6, 200),
        ];
        let cfg = StitchConfig {
            width: 640,
            label_width: 72,
            separator_px: 4,
            batch_size: 2,
            jpeg_quality: 98,
        };
        let info = render_sprite(&rows, &cfg).unwrap();
        assert_eq!(info.height, MIN_ROW_HEIGHT * 2 + 4);

        let img = image::load_from_memory(&info.jpeg).unwrap().to_rgb8();
        // 编号柱边缘背景接近深灰 [28, 28, 28]。
        let bg = img.get_pixel(3, 3).0;
        assert!(
            (15..=45).contains(&bg[0]) && (15..=45).contains(&bg[1]) && (15..=45).contains(&bg[2]),
            "编号区深灰底色异常：{bg:?}"
        );
        // x=70..72 为 2px 亮灰竖线 [120, 120, 120]。
        let div = img.get_pixel(70, 3).0;
        assert!(
            (95..=145).contains(&div[0])
                && (95..=145).contains(&div[1])
                && (95..=145).contains(&div[2]),
            "编号柱右边缘竖线异常：{div:?}"
        );
        // 内容区上下黑边保持接近纯黑。
        let pad = img.get_pixel(90, 2).0;
        assert!(pad[0] < 16 && pad[1] < 16 && pad[2] < 16, "{pad:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn narrow_source_respects_max_row_upscale_and_centers_horizontally() {
        let dir = temp_dir("upscale-cap");
        let mut narrow = RgbImage::from_pixel(60, 30, Rgb([0, 0, 0]));
        for y in 10..20 {
            for x in 20..40 {
                narrow.put_pixel(x, y, Rgb([255, 255, 255]));
            }
        }
        let path = dir.join("narrow.png");
        narrow.save(&path).unwrap();
        let rows = vec![SpriteRow {
            global_id: 1,
            image: path,
            start_ms: 0,
            end_ms: 500,
        }];
        let cfg = StitchConfig {
            width: 1280,
            label_width: 72,
            separator_px: 4,
            batch_size: 1,
            jpeg_quality: 95,
        };
        let info = render_sprite(&rows, &cfg).unwrap();
        // 60x30 按 MAX_ROW_UPSCALE=2.0 放大到 120x60（若不限制会拉成 604px 巨高条带）。
        assert_eq!(info.height, 60);

        let img = image::load_from_memory(&info.jpeg).unwrap().to_rgb8();
        let center_x = 72 + cfg.content_width() / 2;
        let center = img.get_pixel(center_x, 30).0;
        assert!(
            center[0] > 200 && center[1] > 200 && center[2] > 200,
            "内容应水平居中：{center:?}"
        );
        let left_margin = img.get_pixel(100, 30).0;
        let right_margin = img.get_pixel(1200, 30).0;
        assert!(left_margin[0] < 16 && right_margin[0] < 16);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn near_black_frames_are_intercepted_before_stitching() {
        let mut three_visible = RgbImage::from_pixel(40, 20, Rgb([0, 0, 0]));
        for x in 0..3 {
            three_visible.put_pixel(x, 0, Rgb([20, 20, 20]));
        }
        assert!(is_near_black_image(&three_visible));

        let dim_noise = RgbImage::from_pixel(40, 20, Rgb([15, 15, 15]));
        assert!(is_near_black_image(&dim_noise));

        let mut four_visible = three_visible;
        four_visible.put_pixel(3, 0, Rgb([16, 0, 0]));
        assert!(!is_near_black_image(&four_visible));

        let dir = temp_dir("blank-intercept");
        let r0 = write_row_image(&dir, "0.png", 160, 40, 10);
        let blank_path = dir.join("1.png");
        dim_noise.save(&blank_path).unwrap();
        let r1 = SpriteRow {
            global_id: 2,
            image: blank_path,
            start_ms: 500,
            end_ms: 900,
        };
        let r2 = write_row_image(&dir, "2.png", 160, 40, 20);

        let cfg = StitchConfig {
            width: 320,
            label_width: 72,
            separator_px: 4,
            batch_size: 4,
            jpeg_quality: 85,
        };
        let prepared = prepare_sprite_chunk(&[r0, r1.clone(), r2], &cfg).unwrap();
        assert_eq!(prepared.active_indices, vec![0, 2]);
        assert_eq!(prepared.blank_indices, vec![1]);
        assert_eq!(prepared.sprite.unwrap().rows, 2);

        let all_blank = prepare_sprite_chunk(&[r1.clone(), r1], &cfg).unwrap();
        assert!(all_blank.sprite.is_none());
        assert!(all_blank.active_indices.is_empty());
        assert_eq!(all_blank.blank_indices, vec![0, 1]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
