//! 纯 Rust 的 Blu-ray PGS（`.sup`）解析与渲染。
//!
//! 输入是标准 Presentation Graphic Stream 字节流：每个 packet 以 `"PG"` 魔数、
//! 90kHz 的 PTS/DTS、1 字节段类型和 2 字节大端长度开头。模块负责把 PGS 的
//! PDS（调色板）、ODS（RLE 位图）、PCS（画面合成）与 END 段还原成带时间轴
//! 的 RGB24 图像事件，并裁掉透明区域、补黑边后落盘为 JPEG，供 VLM 识别。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::error::{OcrError, Result};

const SEGMENT_PDS: u8 = 0x14;
const SEGMENT_ODS: u8 = 0x15;
const SEGMENT_PCS: u8 = 0x16;
const SEGMENT_WDS: u8 = 0x17;
const SEGMENT_END: u8 = 0x80;

/// 紧致裁剪后上下左右补的黑边（像素）。
const PADDING_PX: i32 = 12;
/// 末尾没有清屏包时的兜底时长。
const FALLBACK_DURATION_MS: u64 = 3000;
/// PCS Epoch Start 状态标识。
const COMPOSITION_STATE_EPOCH_START: u8 = 0x80;
/// 单个维度上限（覆盖 4K UHD 及 4096 方阵，防畸形包 OOM）。
const MAX_DIMENSION: u32 = 4096;
/// 单幅位图/画布像素总数上限（4096 * 4096）。
const MAX_PIXELS: u32 = 16_777_216;
/// 单个 ODS 对象分片累计 RLE 字节上限（16 MiB）。
const MAX_OBJECT_BYTES: usize = 16 * 1024 * 1024;

/// 一条 PGS 显示事件（已按非透明像素紧致裁剪并补黑边）。
#[derive(Debug, Clone, PartialEq)]
pub struct PgsEvent {
    pub start_ms: u64,
    pub end_ms: u64,
    pub width: u32,
    pub height: u32,
    /// 纯黑底 RGB24 像素，长度恒为 `width * height * 3`。
    pub rgb: Vec<u8>,
}

/// `render_pgs_sup_to_frames` 落盘后的单帧描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgsRenderedFrame {
    pub id: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub width: u32,
    pub height: u32,
    /// 写入的 JPEG 绝对/相对路径。
    pub image: PathBuf,
}

/// 可取消的 PGS 流式渲染结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgsRenderOutcome {
    pub frames: Vec<PgsRenderedFrame>,
    pub cancelled: bool,
}

/// RGBA 调色板（8-bit 索引到 RGBA）。
type Palette = [[u8; 4]; 256];

#[derive(Debug, Clone, Copy)]
struct CompositionObject {
    object_id: u16,
    x: i32,
    y: i32,
    /// `(crop_x, crop_y, crop_w, crop_h)`，仅当 composition_flag 的 0x80 置位。
    crop: Option<(u32, u32, u32, u32)>,
}

#[derive(Debug, Clone)]
struct Presentation {
    width: u32,
    height: u32,
    palette_id: u8,
    objects: Vec<CompositionObject>,
    pts_ms: u64,
    composition_state: u8,
}

#[derive(Debug, Default)]
struct PgsObject {
    width: u32,
    height: u32,
    /// 拼接后的纯 RLE 数据（不含 4 字节宽高头）。
    data: Vec<u8>,
    complete: bool,
}

#[derive(Debug, Clone)]
struct Placement {
    x: i32,
    y: i32,
    /// 输出到画布上的宽高（已应用 cropping）。
    width: u32,
    height: u32,
    /// 在原始对象位图中的裁剪起点。
    src_x: u32,
    src_y: u32,
    /// 原始对象位图宽度（像素索引数组的 stride）。
    source_width: u32,
    /// 解码后的调色板索引（`source_width * source_height`）。
    pixels: Vec<u8>,
}

/// 90kHz 32-bit PTS 回绕展开器，保证超过 13.25 小时的流或回绕时间戳单调递增。
#[derive(Default)]
struct PtsUnwrapper {
    last_raw: Option<u32>,
    wrap_offset: u64,
}

impl PtsUnwrapper {
    fn unwrap_ms(&mut self, raw_pts: u32) -> u64 {
        if let Some(prev) = self.last_raw {
            if prev > raw_pts && (prev - raw_pts) > (u32::MAX / 2) {
                self.wrap_offset = self.wrap_offset.saturating_add(1u64 << 32);
            }
        }
        self.last_raw = Some(raw_pts);
        self.wrap_offset.saturating_add(raw_pts as u64) / 90
    }
}

#[derive(Default)]
struct ParserState {
    palettes: HashMap<u8, Palette>,
    objects: HashMap<u16, PgsObject>,
    presentation: Option<Presentation>,
    last_palette: Option<u8>,
    pts: PtsUnwrapper,
    /// 仅在内存中保留当前尚未确定结束时间的一条显示事件。
    pending_event: Option<PgsEvent>,
}

/// 解析内存中的 `.sup` 数据，返回按时间排序的显示事件。
pub fn parse_pgs_sup(data: &[u8]) -> Result<Vec<PgsEvent>> {
    let mut events = Vec::new();
    stream_pgs_sup(
        data,
        || false,
        |event| {
            events.push(event);
            Ok(())
        },
    )?;
    Ok(events)
}

/// 流式解析 `.sup` 并在下一条事件/清屏/EOF 时立刻结算并回调上一条事件。
///
/// 返回 `Ok(true)` 表示在落盘前被 `is_cancelled` 中止。
fn stream_pgs_sup<F>(
    data: &[u8],
    mut is_cancelled: impl FnMut() -> bool,
    mut on_event: F,
) -> Result<bool>
where
    F: FnMut(PgsEvent) -> Result<()>,
{
    let mut state = ParserState::default();
    let mut pos = 0usize;

    while pos + 13 <= data.len() {
        if is_cancelled() {
            return Ok(true);
        }
        if &data[pos..pos + 2] != b"PG" {
            return Err(invalid("packet 缺少 PG 魔数"));
        }
        let pts = u32::from_be_bytes([data[pos + 2], data[pos + 3], data[pos + 4], data[pos + 5]]);
        let segment_type = data[pos + 10];
        let segment_size = u16::from_be_bytes([data[pos + 11], data[pos + 12]]) as usize;
        let payload_start = pos + 13;
        let payload_end = payload_start
            .checked_add(segment_size)
            .ok_or_else(|| invalid("段长度溢出"))?;
        if payload_end > data.len() {
            return Err(invalid("段长度超出文件大小"));
        }
        let payload = &data[payload_start..payload_end];
        let pts_ms = state.pts.unwrap_ms(pts);

        match segment_type {
            SEGMENT_PCS => {
                let presentation = parse_presentation(payload, pts_ms)?;
                // 仅 Epoch Start（0x80）开启新纪元并清空旧调色板与对象表。
                if presentation.composition_state == COMPOSITION_STATE_EPOCH_START {
                    state.objects.clear();
                    state.palettes.clear();
                    state.last_palette = None;
                }
                state.presentation = Some(presentation);
            }
            SEGMENT_PDS => {
                let id = update_palette(payload, &mut state.palettes)?;
                state.last_palette = Some(id);
            }
            SEGMENT_ODS => handle_object_segment(&mut state.objects, payload)?,
            SEGMENT_WDS => {}
            SEGMENT_END => {
                let cancelled = state.settle_display_set(&mut is_cancelled, &mut on_event)?;
                if cancelled {
                    return Ok(true);
                }
            }
            _ => {
                // 未知段按规范忽略，保证向前兼容。
            }
        }
        pos = payload_end;
    }

    if let Some(last) = state.pending_event.take() {
        if is_cancelled() {
            return Ok(true);
        }
        on_event(last)?;
    }

    Ok(false)
}

impl ParserState {
    /// END 段触发一个完整 Display Set 结算；若前一条待收尾事件已确定结束时间，立刻回调释放内存。
    fn settle_display_set<F>(
        &mut self,
        is_cancelled: &mut impl FnMut() -> bool,
        on_event: &mut F,
    ) -> Result<bool>
    where
        F: FnMut(PgsEvent) -> Result<()>,
    {
        let Some(presentation) = self.presentation.take() else {
            return Ok(false);
        };
        let pts_ms = presentation.pts_ms;

        if let Some(mut prev) = self.pending_event.take() {
            prev.end_ms = pts_ms.max(prev.start_ms);
            if is_cancelled() {
                return Ok(true);
            }
            on_event(prev)?;
        }

        if presentation.objects.is_empty() {
            // 清屏包已用来收尾上一条字幕，不产生新事件。
            return Ok(false);
        }

        let palette = self
            .palettes
            .get(&presentation.palette_id)
            .or_else(|| self.last_palette.and_then(|id| self.palettes.get(&id)))
            .or_else(|| self.palettes.values().next());
        let Some(palette) = palette else {
            return Ok(false);
        };

        if let Some((width, height, rgb)) = compose_event(&presentation, &self.objects, palette)? {
            self.pending_event = Some(PgsEvent {
                start_ms: pts_ms,
                end_ms: pts_ms.saturating_add(FALLBACK_DURATION_MS),
                width,
                height,
                rgb,
            });
        }
        Ok(false)
    }
}

fn invalid(message: impl Into<String>) -> OcrError {
    OcrError::Media(format!("PGS 解析失败：{}", message.into()))
}

fn validate_dimensions(label: &str, width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 {
        return Err(invalid(format!("{label}尺寸无效：{width}x{height}")));
    }
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(invalid(format!(
            "{label}尺寸超过上限 {MAX_DIMENSION}：{width}x{height}"
        )));
    }
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| invalid(format!("{label}像素总数溢出：{width}x{height}")))?;
    if pixels > MAX_PIXELS {
        return Err(invalid(format!(
            "{label}像素总数超过上限 {MAX_PIXELS}：{width}x{height}"
        )));
    }
    Ok(())
}

/// 简易大端读取游标，越界统一转为媒体错误。
struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn u8(&mut self) -> Result<u8> {
        let byte = *self
            .data
            .get(self.pos)
            .ok_or_else(|| invalid("段数据提前结束"))?;
        self.pos += 1;
        Ok(byte)
    }

    fn u16(&mut self) -> Result<u16> {
        let bytes = self.bytes(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u24(&mut self) -> Result<u32> {
        let bytes = self.bytes(3)?;
        Ok(((bytes[0] as u32) << 16) | ((bytes[1] as u32) << 8) | bytes[2] as u32)
    }

    fn bytes(&mut self, count: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(count)
            .ok_or_else(|| invalid("段长度溢出"))?;
        if end > self.data.len() {
            return Err(invalid("段数据提前结束"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn rest(&mut self) -> &'a [u8] {
        let slice = &self.data[self.pos..];
        self.pos = self.data.len();
        slice
    }
}

fn parse_presentation(payload: &[u8], pts_ms: u64) -> Result<Presentation> {
    let mut cursor = Cursor::new(payload);
    let width = cursor.u16()? as u32;
    let height = cursor.u16()? as u32;
    validate_dimensions("PCS 画布", width, height)?;
    let _frame_rate = cursor.u8()?;
    let _composition_number = cursor.u16()?;
    let state = cursor.u8()?;
    let _palette_update_flag = cursor.u8()?;
    let palette_id = cursor.u8()?;
    let object_count = cursor.u8()? as usize;

    let mut objects = Vec::with_capacity(object_count.min(64));
    for _ in 0..object_count {
        let object_id = cursor.u16()?;
        let _window_id = cursor.u8()?;
        let flags = cursor.u8()?;
        let x = cursor.u16()? as i32;
        let y = cursor.u16()? as i32;
        let crop = if flags & 0x80 != 0 {
            Some((
                cursor.u16()? as u32,
                cursor.u16()? as u32,
                cursor.u16()? as u32,
                cursor.u16()? as u32,
            ))
        } else {
            None
        };
        objects.push(CompositionObject {
            object_id,
            x,
            y,
            crop,
        });
    }

    Ok(Presentation {
        width,
        height,
        palette_id,
        objects,
        pts_ms,
        composition_state: state & 0xC0,
    })
}

fn update_palette(payload: &[u8], palettes: &mut HashMap<u8, Palette>) -> Result<u8> {
    let palette_id = *payload.first().ok_or_else(|| invalid("PDS 段为空"))?;

    // 标准 PDS：palette_id + version + N * 5 字节。
    // 兼容少数省略 version 的 4 字节实现。
    let (entries_start, stride) = if payload.len() >= 2 && (payload.len() - 2) % 5 == 0 {
        (2usize, 5usize)
    } else if !payload.is_empty() && (payload.len() - 1) % 4 == 0 {
        (1usize, 4usize)
    } else {
        (2usize, 5usize)
    };

    // 同 palette_id 增量覆盖指定 entry，未提及的 entry 保留不变。
    let palette = palettes
        .entry(palette_id)
        .or_insert_with(|| [[0u8; 4]; 256]);
    let mut index = entries_start;
    while index + stride <= payload.len() {
        let entry_id = payload[index] as usize;
        if stride == 5 {
            let y = payload[index + 1];
            let cr = payload[index + 2];
            let cb = payload[index + 3];
            let alpha = payload[index + 4];
            palette[entry_id] = ycbcr_to_rgba(y, cr, cb, alpha);
        } else {
            // 4 字节条目：Y, Cr, Cb, Alpha（无 version）。
            let y = payload[index + 1];
            let cr = payload[index + 2];
            let cb = payload[index + 3];
            palette[entry_id] = ycbcr_to_rgba(y, cr, cb, 255);
        }
        index += stride;
    }

    Ok(palette_id)
}

fn handle_object_segment(objects: &mut HashMap<u16, PgsObject>, payload: &[u8]) -> Result<()> {
    let mut cursor = Cursor::new(payload);
    let object_id = cursor.u16()?;
    let _object_version = cursor.u8()?;
    let sequence_flags = cursor.u8()?;

    let is_first = sequence_flags & 0x80 != 0;
    let is_last = sequence_flags & 0x40 != 0;

    if is_first {
        // 标准 PGS 仅首片携带 3 字节 object_data_length + 2 字节 width + 2 字节 height。
        let _object_data_length = cursor.u24()?;
        let width = cursor.u16()? as u32;
        let height = cursor.u16()? as u32;
        validate_dimensions("ODS 对象", width, height)?;
        let rle_chunk = cursor.rest();
        if rle_chunk.len() > MAX_OBJECT_BYTES {
            return Err(invalid(format!(
                "ODS 对象 #{object_id} 数据超过 {MAX_OBJECT_BYTES} 字节上限"
            )));
        }
        objects.insert(
            object_id,
            PgsObject {
                width,
                height,
                data: rle_chunk.to_vec(),
                complete: is_last,
            },
        );
    } else {
        // 续片在 4 字节头后直接是 RLE 字节流。
        let rle_chunk = cursor.rest();
        let object = objects
            .get_mut(&object_id)
            .ok_or_else(|| invalid(format!("ODS 续片缺少首片（object_id={object_id}）")))?;
        if object.complete {
            return Err(invalid(format!(
                "ODS 对象 #{object_id} 已结束却收到多余续片"
            )));
        }
        let next_len = object
            .data
            .len()
            .checked_add(rle_chunk.len())
            .ok_or_else(|| invalid("ODS 对象字节长度溢出"))?;
        if next_len > MAX_OBJECT_BYTES {
            return Err(invalid(format!(
                "ODS 对象 #{object_id} 分片累计大小超过 {MAX_OBJECT_BYTES} 字节上限"
            )));
        }
        object.data.extend_from_slice(rle_chunk);
        if is_last {
            object.complete = true;
        }
    }
    Ok(())
}

/// 将 Display Set 合成、紧致裁剪并补黑边，输出 RGB24。
fn compose_event(
    presentation: &Presentation,
    objects: &HashMap<u16, PgsObject>,
    palette: &Palette,
) -> Result<Option<(u32, u32, Vec<u8>)>> {
    let mut placements: Vec<Placement> = Vec::new();
    for composition in &presentation.objects {
        let Some(object) = objects.get(&composition.object_id) else {
            continue;
        };
        if !object.complete {
            return Err(invalid(format!(
                "ODS 对象 #{} 缺少结束分片",
                composition.object_id
            )));
        }
        if object.width == 0 || object.height == 0 || object.data.is_empty() {
            continue;
        }
        let pixels = decode_rle(&object.data, object.width as usize, object.height as usize)?;

        let (src_x, src_y, out_width, out_height) = match composition.crop {
            Some((crop_x, crop_y, crop_w, crop_h)) => {
                let crop_x = crop_x.min(object.width);
                let crop_y = crop_y.min(object.height);
                let crop_w = crop_w.min(object.width.saturating_sub(crop_x));
                let crop_h = crop_h.min(object.height.saturating_sub(crop_y));
                (crop_x, crop_y, crop_w, crop_h)
            }
            None => (0, 0, object.width, object.height),
        };
        if out_width == 0 || out_height == 0 {
            continue;
        }

        placements.push(Placement {
            x: composition.x,
            y: composition.y,
            width: out_width,
            height: out_height,
            src_x,
            src_y,
            source_width: object.width,
            pixels,
        });
    }
    if placements.is_empty() {
        return Ok(None);
    }

    let (min_x, min_y, max_x, max_y) = union_bounds(&placements);
    let video_width = presentation.width as i32;
    let video_height = presentation.height as i32;

    let mut canvas_x0 = min_x.saturating_sub(PADDING_PX);
    let mut canvas_y0 = min_y.saturating_sub(PADDING_PX);
    let mut canvas_x1 = max_x.saturating_add(PADDING_PX);
    let mut canvas_y1 = max_y.saturating_add(PADDING_PX);
    if video_width > 0 {
        canvas_x0 = canvas_x0.max(0);
        canvas_x1 = canvas_x1.min(video_width);
    }
    if video_height > 0 {
        canvas_y0 = canvas_y0.max(0);
        canvas_y1 = canvas_y1.min(video_height);
    }
    if canvas_x1 <= canvas_x0 || canvas_y1 <= canvas_y0 {
        return Ok(None);
    }

    let canvas_width = (canvas_x1 - canvas_x0) as usize;
    let canvas_height = (canvas_y1 - canvas_y0) as usize;
    let canvas_pixels = canvas_width
        .checked_mul(canvas_height)
        .ok_or_else(|| invalid("合成画布像素总数溢出"))?;
    if canvas_pixels > MAX_PIXELS as usize {
        return Err(invalid("合成画布像素总数超过上限"));
    }
    let mut canvas = vec![[0u8, 0, 0, 0]; canvas_pixels];

    for placement in &placements {
        for row in 0..placement.height as usize {
            let target_y = placement.y + row as i32 - canvas_y0;
            if target_y < 0 || target_y >= canvas_height as i32 {
                continue;
            }
            let source_row = (placement.src_y as usize + row) * placement.source_width as usize;
            for col in 0..placement.width as usize {
                let target_x = placement.x + col as i32 - canvas_x0;
                if target_x < 0 || target_x >= canvas_width as i32 {
                    continue;
                }
                let source_index = source_row + placement.src_x as usize + col;
                let Some(&palette_index) = placement.pixels.get(source_index) else {
                    continue;
                };
                let color = palette[palette_index as usize];
                if color[3] == 0 {
                    continue;
                }
                canvas[target_y as usize * canvas_width + target_x as usize] = color;
            }
        }
    }

    let (mut tight_x0, mut tight_y0, mut tight_x1, mut tight_y1) =
        (canvas_width, canvas_height, 0usize, 0usize);
    let mut found = false;
    for (y, row) in canvas.chunks_exact(canvas_width).enumerate() {
        for (x, pixel) in row.iter().enumerate() {
            if pixel[3] > 0 {
                found = true;
                tight_x0 = tight_x0.min(x);
                tight_y0 = tight_y0.min(y);
                tight_x1 = tight_x1.max(x + 1);
                tight_y1 = tight_y1.max(y + 1);
            }
        }
    }
    if !found {
        return Ok(None);
    }

    let crop_x0 = (tight_x0 as i32).saturating_sub(PADDING_PX).max(0) as usize;
    let crop_y0 = (tight_y0 as i32).saturating_sub(PADDING_PX).max(0) as usize;
    let crop_x1 = (tight_x1 as i32)
        .saturating_add(PADDING_PX)
        .min(canvas_width as i32) as usize;
    let crop_y1 = (tight_y1 as i32)
        .saturating_add(PADDING_PX)
        .min(canvas_height as i32) as usize;

    let out_width = crop_x1.saturating_sub(crop_x0);
    let out_height = crop_y1.saturating_sub(crop_y0);
    if out_width == 0 || out_height == 0 {
        return Ok(None);
    }

    let rgb_len = out_width
        .checked_mul(out_height)
        .and_then(|p| p.checked_mul(3))
        .ok_or_else(|| invalid("输出 RGB 缓冲区大小溢出"))?;
    let mut rgb = Vec::with_capacity(rgb_len);
    for y in crop_y0..crop_y1 {
        for x in crop_x0..crop_x1 {
            let color = canvas[y * canvas_width + x];
            // 透明区域落在纯黑底上；半透明边缘按 alpha 与黑色混合。
            let alpha = color[3] as u32;
            rgb.push((color[0] as u32 * alpha / 255) as u8);
            rgb.push((color[1] as u32 * alpha / 255) as u8);
            rgb.push((color[2] as u32 * alpha / 255) as u8);
        }
    }

    Ok(Some((out_width as u32, out_height as u32, rgb)))
}

fn union_bounds(placements: &[Placement]) -> (i32, i32, i32, i32) {
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for placement in placements {
        min_x = min_x.min(placement.x);
        min_y = min_y.min(placement.y);
        max_x = max_x.max(placement.x.saturating_add(placement.width as i32));
        max_y = max_y.max(placement.y.saturating_add(placement.height as i32));
    }
    (min_x, min_y, max_x, max_y)
}

/// 解码标准 PGS RLE：显式维护 `x / y` 坐标，无条件响应 EOL（保留透明空行）。
fn decode_rle(data: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
    let total = width
        .checked_mul(height)
        .ok_or_else(|| invalid("RLE 像素缓冲区大小溢出"))?;
    if total > MAX_PIXELS as usize {
        return Err(invalid("RLE 像素总数超过上限"));
    }
    let mut output = vec![0u8; total];
    let mut index = 0usize;
    let mut x = 0usize;
    let mut y = 0usize;

    while index < data.len() {
        let byte = data[index];
        index += 1;
        if byte != 0 {
            if y >= height || x >= width {
                return Err(invalid("RLE 单像素超出对象边界"));
            }
            output[y * width + x] = byte;
            x += 1;
            continue;
        }
        let flags = *data
            .get(index)
            .ok_or_else(|| invalid("RLE 控制指令被截断"))?;
        index += 1;
        match flags {
            0x00 => {
                // EOL 无条件换行（即便当前行 x == 0，也必须保留透明空行）。
                if y >= height {
                    return Err(invalid("RLE 换行超出对象高度"));
                }
                y += 1;
                x = 0;
            }
            0x01..=0x3f => {
                let run = flags as usize;
                check_run_bounds(x, y, run, width, height)?;
                x += run;
            }
            0x40..=0x7f => {
                let lo = *data
                    .get(index)
                    .ok_or_else(|| invalid("RLE 长透明游程被截断"))?
                    as usize;
                index += 1;
                let run = (((flags - 0x40) as usize) << 8) | lo;
                check_run_bounds(x, y, run, width, height)?;
                x += run;
            }
            0x80..=0xbf => {
                let run = (flags - 0x80) as usize;
                let color = *data
                    .get(index)
                    .ok_or_else(|| invalid("RLE 彩色游程被截断"))?;
                index += 1;
                check_run_bounds(x, y, run, width, height)?;
                let row_start = y * width + x;
                output[row_start..row_start + run].fill(color);
                x += run;
            }
            0xc0..=0xff => {
                let lo = *data
                    .get(index)
                    .ok_or_else(|| invalid("RLE 长彩色游程被截断"))?
                    as usize;
                index += 1;
                let color = *data
                    .get(index)
                    .ok_or_else(|| invalid("RLE 长彩色游程缺少颜色值"))?;
                index += 1;
                let run = (((flags - 0xc0) as usize) << 8) | lo;
                check_run_bounds(x, y, run, width, height)?;
                let row_start = y * width + x;
                output[row_start..row_start + run].fill(color);
                x += run;
            }
        }
    }

    Ok(output)
}

fn check_run_bounds(x: usize, y: usize, run: usize, width: usize, height: usize) -> Result<()> {
    if y >= height {
        return Err(invalid("RLE 游程超出对象高度"));
    }
    let end_x = x
        .checked_add(run)
        .ok_or_else(|| invalid("RLE 游程长度溢出"))?;
    if end_x > width {
        return Err(invalid(format!(
            "RLE 行内游程越界（x={x}, run={run}, width={width}）"
        )));
    }
    Ok(())
}

/// PGS 调色板为 YCbCrA，按 BT.709（HD 标准）转换为 RGBA。
fn ycbcr_to_rgba(y: u8, cr: u8, cb: u8, alpha: u8) -> [u8; 4] {
    let luma = (y as f32 - 16.0) * 1.164;
    let chroma_cr = cr as f32 - 128.0;
    let chroma_cb = cb as f32 - 128.0;
    let r = luma + 1.5748 * chroma_cr;
    let g = luma - 0.1873 * chroma_cb - 0.4681 * chroma_cr;
    let b = luma + 1.8556 * chroma_cb;
    [clamp_u8(r), clamp_u8(g), clamp_u8(b), alpha]
}

fn clamp_u8(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

/// 解析 `.sup` 并流式把每条字幕写成 `frames/{id:06}.jpg`（id 从 1 连续编号）。
pub fn render_pgs_sup_to_frames(
    sup_path: &Path,
    frames_dir: &Path,
    jpeg_quality: u8,
) -> Result<Vec<PgsRenderedFrame>> {
    let outcome =
        render_pgs_sup_to_frames_with_cancel(sup_path, frames_dir, jpeg_quality, || false)?;
    Ok(outcome.frames)
}

/// 解析 `.sup` 并逐事件流式落盘为 JPEG，支持每条事件落盘前响应取消回调。
pub fn render_pgs_sup_to_frames_with_cancel(
    sup_path: &Path,
    frames_dir: &Path,
    jpeg_quality: u8,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<PgsRenderOutcome> {
    if is_cancelled() {
        return Ok(PgsRenderOutcome {
            frames: Vec::new(),
            cancelled: true,
        });
    }
    let data =
        std::fs::read(sup_path).map_err(|e| OcrError::Media(format!("读取 PGS 字幕失败：{e}")))?;
    std::fs::create_dir_all(frames_dir)?;

    let quality = jpeg_quality.clamp(1, 100);
    let mut frames = Vec::new();
    let mut next_id = 1u32;

    let cancelled = stream_pgs_sup(&data, &mut is_cancelled, |event| {
        let id = next_id;
        next_id += 1;
        let image = frames_dir.join(format!("{id:06}.jpg"));
        let img = image::RgbImage::from_raw(event.width, event.height, event.rgb)
            .ok_or_else(|| invalid("帧尺寸与像素数据不匹配"))?;
        let mut buffer = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buffer, quality);
        encoder
            .encode_image(&img)
            .map_err(|e| OcrError::Media(format!("PGS JPEG 编码失败：{e}")))?;
        std::fs::write(&image, buffer)?;

        frames.push(PgsRenderedFrame {
            id,
            start_ms: event.start_ms,
            end_ms: event.end_ms,
            width: event.width,
            height: event.height,
            image,
        });
        Ok(())
    })?;

    Ok(PgsRenderOutcome { frames, cancelled })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(pts: u32, segment_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(13 + payload.len());
        bytes.extend_from_slice(b"PG");
        bytes.extend_from_slice(&pts.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.push(segment_type);
        bytes.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn pcs_payload(
        width: u16,
        height: u16,
        state: u8,
        palette_id: u8,
        objects: &[(u16, u16, u16)],
    ) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&width.to_be_bytes());
        payload.extend_from_slice(&height.to_be_bytes());
        payload.push(0x10);
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.push(state);
        payload.push(0x00);
        payload.push(palette_id);
        payload.push(objects.len() as u8);
        for &(object_id, x, y) in objects {
            payload.extend_from_slice(&object_id.to_be_bytes());
            payload.push(0);
            payload.push(0);
            payload.extend_from_slice(&x.to_be_bytes());
            payload.extend_from_slice(&y.to_be_bytes());
        }
        payload
    }

    fn pds_payload(palette_id: u8, entries: &[(u8, u8, u8, u8, u8)]) -> Vec<u8> {
        let mut payload = vec![palette_id, 0];
        for &(id, y, cr, cb, alpha) in entries {
            payload.push(id);
            payload.push(y);
            payload.push(cr);
            payload.push(cb);
            payload.push(alpha);
        }
        payload
    }

    fn ods_first_payload(
        object_id: u16,
        sequence_flags: u8,
        total_object_data_len: u32,
        width: u16,
        height: u16,
        rle_chunk: &[u8],
    ) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&object_id.to_be_bytes());
        payload.push(0);
        payload.push(sequence_flags);
        payload.push((total_object_data_len >> 16) as u8);
        payload.push((total_object_data_len >> 8) as u8);
        payload.push(total_object_data_len as u8);
        payload.extend_from_slice(&width.to_be_bytes());
        payload.extend_from_slice(&height.to_be_bytes());
        payload.extend_from_slice(rle_chunk);
        payload
    }

    fn ods_continuation_payload(object_id: u16, sequence_flags: u8, rle_chunk: &[u8]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&object_id.to_be_bytes());
        payload.push(0);
        payload.push(sequence_flags);
        payload.extend_from_slice(rle_chunk);
        payload
    }

    fn sample_sup(clear: bool) -> Vec<u8> {
        let mut sup = Vec::new();
        // 显示：100x100 画面，对象放在 (20,20)，4x2 白色像素。
        sup.extend(packet(
            90_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x80, 0, &[(1, 20, 20)]),
        ));
        sup.extend(packet(
            90_000,
            SEGMENT_PDS,
            &pds_payload(0, &[(0, 16, 128, 128, 0), (1, 235, 128, 128, 255)]),
        ));
        // 两行各 4 个索引 1 的像素 + EOL（0x00 0x00）。
        let rle = [
            0x00, 0x84, 0x01, 0x00, 0x00, // row 0
            0x00, 0x84, 0x01, 0x00, 0x00, // row 1
        ];
        let total_len = (4 + rle.len()) as u32;
        // 真实 PGS 三分片：首片含 object_data_length + 宽高；中/末片 4 字节头后直接接 RLE。
        sup.extend(packet(
            90_000,
            SEGMENT_ODS,
            &ods_first_payload(1, 0x80, total_len, 4, 2, &rle[..3]),
        ));
        sup.extend(packet(
            90_000,
            SEGMENT_ODS,
            &ods_continuation_payload(1, 0x00, &rle[3..7]),
        ));
        sup.extend(packet(
            90_000,
            SEGMENT_ODS,
            &ods_continuation_payload(1, 0x40, &rle[7..]),
        ));
        sup.extend(packet(90_000, SEGMENT_END, &[]));

        if clear {
            // 3 秒后清屏。
            sup.extend(packet(
                270_000,
                SEGMENT_PCS,
                &pcs_payload(100, 100, 0x00, 0, &[]),
            ));
            sup.extend(packet(270_000, SEGMENT_END, &[]));
        }
        sup
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("ocr-pgs-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_fragmented_ods_timestamps_and_tight_crop() {
        let events = parse_pgs_sup(&sample_sup(true)).unwrap();
        assert_eq!(events.len(), 1);

        let event = &events[0];
        assert_eq!(event.start_ms, 1000);
        assert_eq!(event.end_ms, 3000);
        // 4x2 像素 + 上下左右各 12px 黑边。
        assert_eq!((event.width, event.height), (28, 26));
        assert_eq!(event.rgb.len(), 28 * 26 * 3);

        // 白色像素位于裁剪图内的 (12,12)。
        let offset = (12 * 28 + 12) * 3;
        assert!(
            event.rgb[offset] > 250,
            "{:?}",
            &event.rgb[offset..offset + 3]
        );
        assert!(event.rgb[offset + 1] > 250);
        assert!(event.rgb[offset + 2] > 250);
        // 左上角是补出来的纯黑边。
        assert_eq!(&event.rgb[..3], &[0, 0, 0]);
    }

    #[test]
    fn missing_clear_uses_fallback_duration() {
        let events = parse_pgs_sup(&sample_sup(false)).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].start_ms, 1000);
        assert_eq!(events[0].end_ms, 1000 + FALLBACK_DURATION_MS);
    }

    #[test]
    fn single_packet_ods_and_newline_rle_are_supported() {
        let mut sup = Vec::new();
        sup.extend(packet(
            9_000,
            SEGMENT_PCS,
            &pcs_payload(40, 40, 0x40, 0, &[(7, 20, 20)]),
        ));
        sup.extend(packet(
            9_000,
            SEGMENT_PDS,
            &pds_payload(0, &[(0, 16, 128, 128, 0), (2, 81, 240, 90, 255)]),
        ));
        // 每行 2 个索引 2，然后换行；两行共 4 个非透明像素。
        let rle = [0x02, 0x02, 0x00, 0x00, 0x02, 0x02, 0x00, 0x00];
        sup.extend(packet(
            9_000,
            SEGMENT_ODS,
            &ods_first_payload(7, 0xc0, (4 + rle.len()) as u32, 4, 2, &rle),
        ));
        sup.extend(packet(9_000, SEGMENT_END, &[]));

        let events = parse_pgs_sup(&sup).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].start_ms, 100);
        // 2x2 非透明像素 + 12px 黑边。
        assert_eq!((events[0].width, events[0].height), (26, 26));

        // 红色系调色板：R 通道明显高于 B 通道。
        let offset = (12 * 26 + 12) * 3;
        assert!(
            events[0].rgb[offset] > events[0].rgb[offset + 2],
            "{:?}",
            &events[0].rgb[offset..offset + 3]
        );
    }

    #[test]
    fn render_writes_numbered_jpegs() {
        let dir = temp_dir("render");
        let sup_path = dir.join("movie.sup");
        std::fs::write(&sup_path, sample_sup(true)).unwrap();
        let frames_dir = dir.join("frames");

        let frames = render_pgs_sup_to_frames(&sup_path, &frames_dir, 90).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].id, 1);
        assert_eq!((frames[0].width, frames[0].height), (28, 26));
        assert!(frames[0].image.ends_with("000001.jpg"));
        assert!(frames[0].image.is_file());

        let image = image::open(&frames[0].image).unwrap();
        assert_eq!((image.width(), image.height()), (28, 26));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_non_pgs_input() {
        let err = parse_pgs_sup(b"not a pgs stream").unwrap_err();
        assert!(matches!(err, OcrError::Media(_)), "{err}");
    }

    #[test]
    fn bt709_palette_conversion_is_sane() {
        let white = ycbcr_to_rgba(235, 128, 128, 255);
        assert!(white[0] > 250 && white[1] > 250 && white[2] > 250);
        assert_eq!(white[3], 255);

        let black = ycbcr_to_rgba(16, 128, 128, 255);
        assert_eq!(&black[..3], &[0, 0, 0]);
    }

    #[test]
    fn rejects_invalid_dimensions_and_overflow() {
        assert!(validate_dimensions("测试", 0, 100).is_err());
        assert!(validate_dimensions("测试", 100, 0).is_err());
        assert!(validate_dimensions("测试", 4097, 10).is_err());
        assert!(validate_dimensions("测试", 10, 4097).is_err());
        assert!(validate_dimensions("测试", u32::MAX, 2).is_err());
        assert!(validate_dimensions("测试", 4096, 4096).is_ok());

        // PCS 0x0 画布拒绝。
        let bad_pcs = packet(9_000, SEGMENT_PCS, &pcs_payload(0, 100, 0x80, 0, &[]));
        assert!(matches!(parse_pgs_sup(&bad_pcs), Err(OcrError::Media(_))));

        // ODS 超大尺寸拒绝。
        let bad_ods = packet(
            9_000,
            SEGMENT_ODS,
            &ods_first_payload(1, 0xc0, 5, 4097, 2, &[0x00, 0x00]),
        );
        assert!(matches!(parse_pgs_sup(&bad_ods), Err(OcrError::Media(_))));
    }

    #[test]
    fn rejects_oversized_ods_fragments_and_orphan_continuation() {
        // 缺少首片的续片直接报错。
        let orphan = packet(
            9_000,
            SEGMENT_ODS,
            &ods_continuation_payload(9, 0x40, &[0x00, 0x00]),
        );
        assert!(matches!(parse_pgs_sup(&orphan), Err(OcrError::Media(_))));

        // 累计超过 16 MiB 时报错。
        let mut objects = HashMap::new();
        let big = vec![0x01u8; 8 * 1024 * 1024];
        handle_object_segment(
            &mut objects,
            &ods_first_payload(1, 0x80, 20_000_000, 100, 100, &big),
        )
        .unwrap();
        handle_object_segment(&mut objects, &ods_continuation_payload(1, 0x00, &big)).unwrap();
        let err = handle_object_segment(&mut objects, &ods_continuation_payload(1, 0x40, &[0x01]))
            .unwrap_err();
        assert!(matches!(err, OcrError::Media(_)), "{err}");
    }

    #[test]
    fn pds_incremental_update_preserves_entries_and_reuses_objects() {
        let mut sup = Vec::new();
        // DS1 (Epoch Start 0x80): 定义 palette 0 的 entry 1 (白色) 与 object #1 (2x1, index 1)。
        sup.extend(packet(
            90_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x80, 0, &[(1, 20, 20)]),
        ));
        sup.extend(packet(
            90_000,
            SEGMENT_PDS,
            &pds_payload(0, &[(0, 16, 128, 128, 0), (1, 235, 128, 128, 255)]),
        ));
        let rle = [0x01, 0x01, 0x00, 0x00];
        sup.extend(packet(
            90_000,
            SEGMENT_ODS,
            &ods_first_payload(1, 0xc0, (4 + rle.len()) as u32, 2, 1, &rle),
        ));
        sup.extend(packet(90_000, SEGMENT_END, &[]));

        // DS2 (Acquisition Point 0x40): 增量更新 entry 2 为红色（未提及 entry 1），并复用 object #1（无 ODS）。
        sup.extend(packet(
            180_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x40, 0, &[(1, 20, 20)]),
        ));
        sup.extend(packet(
            180_000,
            SEGMENT_PDS,
            &pds_payload(0, &[(2, 81, 240, 90, 255)]),
        ));
        sup.extend(packet(180_000, SEGMENT_END, &[]));

        // DS3 (Normal 0x00): 将 entry 1 改为红色，仍复用 object #1（无 ODS）。
        sup.extend(packet(
            270_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x00, 0, &[(1, 20, 20)]),
        ));
        sup.extend(packet(
            270_000,
            SEGMENT_PDS,
            &pds_payload(0, &[(1, 81, 240, 90, 255)]),
        ));
        sup.extend(packet(270_000, SEGMENT_END, &[]));

        // 清屏。
        sup.extend(packet(
            360_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x00, 0, &[]),
        ));
        sup.extend(packet(360_000, SEGMENT_END, &[]));

        let events = parse_pgs_sup(&sup).unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!((events[0].start_ms, events[0].end_ms), (1000, 2000));
        assert_eq!((events[1].start_ms, events[1].end_ms), (2000, 3000));
        assert_eq!((events[2].start_ms, events[2].end_ms), (3000, 4000));

        // DS2 期间 entry 1 必须保留为白色。
        let px = (12 * events[1].width as usize + 12) * 3;
        assert!(
            events[1].rgb[px] > 250 && events[1].rgb[px + 1] > 250 && events[1].rgb[px + 2] > 250
        );

        // DS3 将 entry 1 更新为红色，R 明显高于 B。
        let px3 = (12 * events[2].width as usize + 12) * 3;
        assert!(events[2].rgb[px3] > events[2].rgb[px3 + 2]);
    }

    #[test]
    fn rle_preserves_transparent_blank_rows_and_rejects_truncation_or_oob() {
        // 4x3：第 0 行全白，第 1 行纯透明空行（仅 0x00 0x00），第 2 行全白。
        let rle_with_blank_row = [
            0x00, 0x84, 0x01, 0x00, 0x00, // row 0
            0x00, 0x00, // row 1：空行 EOL
            0x00, 0x84, 0x01, 0x00, 0x00, // row 2
        ];
        let mut sup = Vec::new();
        sup.extend(packet(
            90_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x80, 0, &[(1, 20, 20)]),
        ));
        sup.extend(packet(
            90_000,
            SEGMENT_PDS,
            &pds_payload(0, &[(0, 16, 128, 128, 0), (1, 235, 128, 128, 255)]),
        ));
        sup.extend(packet(
            90_000,
            SEGMENT_ODS,
            &ods_first_payload(
                1,
                0xc0,
                (4 + rle_with_blank_row.len()) as u32,
                4,
                3,
                &rle_with_blank_row,
            ),
        ));
        sup.extend(packet(90_000, SEGMENT_END, &[]));

        let events = parse_pgs_sup(&sup).unwrap();
        assert_eq!(events.len(), 1);
        // 4x3 + 上下左右各 12px 黑边 = 28x27（若空行被吞则会错成 28x26）。
        assert_eq!((events[0].width, events[0].height), (28, 27));
        let w = events[0].width as usize;
        // row 0 (y=12) 为白，row 1 (y=13) 为纯黑，row 2 (y=14) 为白。
        let row0 = (12 * w + 12) * 3;
        let row1 = (13 * w + 12) * 3;
        let row2 = (14 * w + 12) * 3;
        assert!(events[0].rgb[row0] > 250);
        assert_eq!(&events[0].rgb[row1..row1 + 3], &[0, 0, 0]);
        assert!(events[0].rgb[row2] > 250);

        // 截断 RLE 指令。
        assert!(decode_rle(&[0x00], 4, 2).is_err());
        assert!(decode_rle(&[0x00, 0x40], 4, 2).is_err());
        assert!(decode_rle(&[0x00, 0x82], 4, 2).is_err());
        assert!(decode_rle(&[0x00, 0xc0, 0x01], 4, 2).is_err());
        // 越界 RLE 游程。
        assert!(decode_rle(&[0x00, 0x85, 0x01], 4, 2).is_err());
        assert!(decode_rle(&[0x00, 0x00, 0x00, 0x00, 0x01], 4, 2).is_err());
    }

    #[test]
    fn pts_32bit_wraparound_stays_monotonic() {
        let mut sup = Vec::new();
        let pre_wrap = u32::MAX - 90_000 + 1; // 距离 2^32 还差 90_000 ticks (1s)
        let rle = [0x01, 0x00, 0x00];

        // 字幕 1：在回绕前 1s 出现，回绕后 1s（raw = 90_000）清屏，持续应为 2000ms。
        sup.extend(packet(
            pre_wrap,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x80, 0, &[(1, 10, 10)]),
        ));
        sup.extend(packet(
            pre_wrap,
            SEGMENT_PDS,
            &pds_payload(0, &[(0, 16, 128, 128, 0), (1, 235, 128, 128, 255)]),
        ));
        sup.extend(packet(
            pre_wrap,
            SEGMENT_ODS,
            &ods_first_payload(1, 0xc0, (4 + rle.len()) as u32, 1, 1, &rle),
        ));
        sup.extend(packet(pre_wrap, SEGMENT_END, &[]));

        // 回绕后清屏（raw = 90_000）。
        sup.extend(packet(
            90_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x00, 0, &[]),
        ));
        sup.extend(packet(90_000, SEGMENT_END, &[]));

        // 字幕 2：回绕后 2s（raw = 180_000）出现，3s（raw = 270_000）清屏。
        sup.extend(packet(
            180_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x00, 0, &[(1, 10, 10)]),
        ));
        sup.extend(packet(180_000, SEGMENT_END, &[]));
        sup.extend(packet(
            270_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x00, 0, &[]),
        ));
        sup.extend(packet(270_000, SEGMENT_END, &[]));

        let events = parse_pgs_sup(&sup).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].end_ms - events[0].start_ms, 2000);
        assert_eq!(events[1].start_ms, events[0].end_ms + 1000);
        assert_eq!(events[1].end_ms - events[1].start_ms, 1000);
    }

    #[test]
    fn streaming_render_respects_cancellation() {
        let dir = temp_dir("render-cancel");
        let sup_path = dir.join("two.sup");
        let mut sup = sample_sup(true);
        // 第二条字幕：4s - 5s。
        sup.extend(packet(
            360_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x00, 0, &[(1, 20, 20)]),
        ));
        sup.extend(packet(360_000, SEGMENT_END, &[]));
        sup.extend(packet(
            450_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x00, 0, &[]),
        ));
        sup.extend(packet(450_000, SEGMENT_END, &[]));
        std::fs::write(&sup_path, sup).unwrap();

        let frames_dir = dir.join("frames");
        let outcome = render_pgs_sup_to_frames_with_cancel(&sup_path, &frames_dir, 90, || {
            // 第一帧落盘后立即触发取消，阻止第二帧写入。
            frames_dir.join("000001.jpg").is_file()
        })
        .unwrap();

        assert!(outcome.cancelled);
        assert_eq!(outcome.frames.len(), 1);
        assert!(frames_dir.join("000001.jpg").is_file());
        assert!(!frames_dir.join("000002.jpg").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
