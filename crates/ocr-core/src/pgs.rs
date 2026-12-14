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
/// 最短有效 PGS 显示事件时长（毫秒），用于过滤淡入/淡出闪帧。
pub const MIN_PGS_EVENT_MS: u64 = 250;
/// 连续同图刷新（如 `0x40` Acquisition Point）合并的最大间隔（毫秒）。
const MAX_PGS_DUPLICATE_GAP_MS: u64 = 50;
/// 混合到黑底后，可见像素的最小 alpha 阈值。
const MIN_VISIBLE_ALPHA: u8 = 16;
/// 混合到黑底后，可见像素的最小 RGB 亮度上限阈值。
const MIN_VISIBLE_LUMA: u8 = 16;
/// 单条事件至少包含的可见像素数（低于此值视为全黑/残影空帧）。
const MIN_VISIBLE_PIXELS: usize = 4;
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

/// 事件发射过滤/合并缓冲：仅在确认无需与下一条合并后才真正落盘/回调。
struct PgsEventEmitter<'a, C, F> {
    last_kept: Option<PgsEvent>,
    is_cancelled: &'a mut C,
    on_event: &'a mut F,
}

impl<'a, C, F> PgsEventEmitter<'a, C, F>
where
    C: FnMut() -> bool,
    F: FnMut(PgsEvent) -> Result<()>,
{
    fn new(is_cancelled: &'a mut C, on_event: &'a mut F) -> Self {
        Self {
            last_kept: None,
            is_cancelled,
            on_event,
        }
    }

    fn emit_kept(&mut self, event: PgsEvent) -> Result<bool> {
        if (self.is_cancelled)() {
            return Ok(true);
        }
        (self.on_event)(event)?;
        Ok(false)
    }

    /// 推入一条已确定起止时间的事件；返回 `Ok(true)` 表示触发了取消。
    fn push(&mut self, event: PgsEvent) -> Result<bool> {
        let duration = event.end_ms.saturating_sub(event.start_ms);
        if duration < MIN_PGS_EVENT_MS {
            if let Some(prev) = &mut self.last_kept {
                let gap = event.start_ms.saturating_sub(prev.end_ms);
                if gap <= MAX_PGS_DUPLICATE_GAP_MS && events_visually_similar(prev, &event) {
                    prev.end_ms = prev.end_ms.max(event.end_ms);
                }
            }
            return Ok(false);
        }

        if let Some(prev) = &mut self.last_kept {
            let gap = event.start_ms.saturating_sub(prev.end_ms);
            if gap <= MAX_PGS_DUPLICATE_GAP_MS && events_visually_similar(prev, &event) {
                prev.end_ms = prev.end_ms.max(event.end_ms);
                return Ok(false);
            }
            let to_emit = std::mem::replace(prev, event);
            return self.emit_kept(to_emit);
        }

        self.last_kept = Some(event);
        Ok(false)
    }

    fn finish(&mut self) -> Result<bool> {
        if let Some(last) = self.last_kept.take() {
            return self.emit_kept(last);
        }
        Ok(false)
    }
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
    let mut emitter = PgsEventEmitter::new(&mut is_cancelled, &mut on_event);
    let mut pos = 0usize;

    while pos + 13 <= data.len() {
        if (emitter.is_cancelled)() {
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
                let cancelled = state.settle_display_set(&mut emitter)?;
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
        if emitter.push(last)? {
            return Ok(true);
        }
    }
    emitter.finish()
}

impl ParserState {
    /// END 段触发一个完整 Display Set 结算；若前一条待收尾事件已确定结束时间，送入发射层过滤/合并。
    fn settle_display_set<C, F>(&mut self, emitter: &mut PgsEventEmitter<'_, C, F>) -> Result<bool>
    where
        C: FnMut() -> bool,
        F: FnMut(PgsEvent) -> Result<()>,
    {
        let Some(presentation) = self.presentation.take() else {
            return Ok(false);
        };
        let pts_ms = presentation.pts_ms;

        if let Some(mut prev) = self.pending_event.take() {
            prev.end_ms = pts_ms.max(prev.start_ms);
            if emitter.push(prev)? {
                return Ok(true);
            }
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

#[inline]
fn blend_over_black(color: [u8; 4]) -> [u8; 3] {
    let alpha = color[3] as u32;
    [
        (color[0] as u32 * alpha / 255) as u8,
        (color[1] as u32 * alpha / 255) as u8,
        (color[2] as u32 * alpha / 255) as u8,
    ]
}

#[inline]
fn is_visible_pixel(color: [u8; 4]) -> bool {
    if color[3] < MIN_VISIBLE_ALPHA {
        return false;
    }
    let blended = blend_over_black(color);
    blended[0].max(blended[1]).max(blended[2]) >= MIN_VISIBLE_LUMA
}

/// 比较两帧尺寸一致的 PGS 渲染图是否视觉相似（基于活跃像素差异）。
fn events_visually_similar(a: &PgsEvent, b: &PgsEvent) -> bool {
    if a.width != b.width || a.height != b.height || a.rgb.len() != b.rgb.len() {
        return false;
    }
    let mut active_pixels = 0usize;
    let mut differing_pixels = 0usize;
    let mut total_diff = 0u64;
    for (pa, pb) in a.rgb.chunks_exact(3).zip(b.rgb.chunks_exact(3)) {
        let ma = pa[0].max(pa[1]).max(pa[2]);
        let mb = pb[0].max(pb[1]).max(pb[2]);
        if ma < MIN_VISIBLE_LUMA && mb < MIN_VISIBLE_LUMA {
            continue;
        }
        active_pixels += 1;
        let max_diff = pa[0]
            .abs_diff(pb[0])
            .max(pa[1].abs_diff(pb[1]))
            .max(pa[2].abs_diff(pb[2]));
        total_diff += max_diff as u64;
        if max_diff > 24 {
            differing_pixels += 1;
        }
    }
    if active_pixels == 0 {
        return true;
    }
    differing_pixels * 20 <= active_pixels && total_diff <= active_pixels as u64 * 12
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
    let mut visible_count = 0usize;
    for (y, row) in canvas.chunks_exact(canvas_width).enumerate() {
        for (x, pixel) in row.iter().enumerate() {
            if is_visible_pixel(*pixel) {
                visible_count += 1;
                tight_x0 = tight_x0.min(x);
                tight_y0 = tight_y0.min(y);
                tight_x1 = tight_x1.max(x + 1);
                tight_y1 = tight_y1.max(y + 1);
            }
        }
    }
    if visible_count < MIN_VISIBLE_PIXELS {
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
    let raw_height = crop_y1.saturating_sub(crop_y0);
    if out_width == 0 || raw_height == 0 {
        return Ok(None);
    }

    // 折叠连续超长（> 2 * PADDING_PX）纯黑横带为 PADDING_PX，避免双层/标语+对白把单帧拉高。
    let pad_rows = PADDING_PX as usize;
    let collapse_threshold = pad_rows * 2;
    let max_rgb_len = out_width
        .checked_mul(raw_height)
        .and_then(|p| p.checked_mul(3))
        .ok_or_else(|| invalid("输出 RGB 缓冲区大小溢出"))?;
    let mut rgb = Vec::with_capacity(max_rgb_len);
    let mut out_height = 0usize;
    let mut y = crop_y0;
    while y < crop_y1 {
        let row_slice = &canvas[y * canvas_width + crop_x0..y * canvas_width + crop_x1];
        let row_has_visible = row_slice.iter().any(|px| is_visible_pixel(*px));
        if row_has_visible {
            for &color in row_slice {
                rgb.extend_from_slice(&blend_over_black(color));
            }
            out_height += 1;
            y += 1;
            continue;
        }
        let run_start = y;
        while y < crop_y1 {
            let s = &canvas[y * canvas_width + crop_x0..y * canvas_width + crop_x1];
            if s.iter().any(|px| is_visible_pixel(*px)) {
                break;
            }
            y += 1;
        }
        let run_len = y - run_start;
        if run_len > collapse_threshold {
            rgb.resize(rgb.len() + pad_rows * out_width * 3, 0);
            out_height += pad_rows;
        } else {
            for row_y in run_start..y {
                let s = &canvas[row_y * canvas_width + crop_x0..row_y * canvas_width + crop_x1];
                for &color in s {
                    rgb.extend_from_slice(&blend_over_black(color));
                }
            }
            out_height += run_len;
        }
    }

    if out_height == 0 {
        return Ok(None);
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
        // DS1 (Epoch Start 0x80): 定义 palette 0 的 entry 1 (白色) 与 object #1 (2x2, index 1)。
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
        let rle = [0x01, 0x01, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00];
        sup.extend(packet(
            90_000,
            SEGMENT_ODS,
            &ods_first_payload(1, 0xc0, (4 + rle.len()) as u32, 2, 2, &rle),
        ));
        sup.extend(packet(90_000, SEGMENT_END, &[]));

        // 1900ms 清屏（gap=100ms > 50ms，避免与 DS2 触发同图刷新合并）。
        sup.extend(packet(
            171_000,
            SEGMENT_PCS,
            &pcs_payload(100, 100, 0x00, 0, &[]),
        ));
        sup.extend(packet(171_000, SEGMENT_END, &[]));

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
        assert_eq!((events[0].start_ms, events[0].end_ms), (1000, 1900));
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
        let rle = [0x01, 0x01, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00];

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
            &ods_first_payload(1, 0xc0, (4 + rle.len()) as u32, 2, 2, &rle),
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

    #[allow(clippy::too_many_arguments)]
    fn push_display_event(
        sup: &mut Vec<u8>,
        start_ms: u64,
        state: u8,
        object_id: u16,
        palette_entries: &[(u8, u8, u8, u8, u8)],
        width: u16,
        height: u16,
        rle: &[u8],
        pos: (u16, u16),
    ) {
        let pts = (start_ms * 90) as u32;
        sup.extend(packet(
            pts,
            SEGMENT_PCS,
            &pcs_payload(300, 300, state, 0, &[(object_id, pos.0, pos.1)]),
        ));
        sup.extend(packet(pts, SEGMENT_PDS, &pds_payload(0, palette_entries)));
        sup.extend(packet(
            pts,
            SEGMENT_ODS,
            &ods_first_payload(object_id, 0xc0, (4 + rle.len()) as u32, width, height, rle),
        ));
        sup.extend(packet(pts, SEGMENT_END, &[]));
    }

    fn push_clear_event(sup: &mut Vec<u8>, ms: u64) {
        let pts = (ms * 90) as u32;
        sup.extend(packet(
            pts,
            SEGMENT_PCS,
            &pcs_payload(300, 300, 0x00, 0, &[]),
        ));
        sup.extend(packet(pts, SEGMENT_END, &[]));
    }

    #[test]
    fn filters_faded_and_sparse_ghost_frames_and_closes_previous_end_ms() {
        let mut sup = Vec::new();
        let white_4x2 = [0x00, 0x84, 0x01, 0x00, 0x00, 0x00, 0x84, 0x01, 0x00, 0x00];
        let sparse_3x1 = [0x01, 0x01, 0x01, 0x00, 0x00];

        // 1000..2000ms 正常字幕（8 个可见像素）。
        push_display_event(
            &mut sup,
            1000,
            0x80,
            1,
            &[(0, 16, 128, 128, 0), (1, 235, 128, 128, 255)],
            4,
            2,
            &white_4x2,
            (20, 20),
        );
        // 2000ms 淡出尾帧：alpha = 10 (< 16) -> 必须收尾前一条 end_ms=2000 且不生成空帧。
        push_display_event(
            &mut sup,
            2000,
            0x00,
            2,
            &[(0, 16, 128, 128, 0), (1, 235, 128, 128, 10)],
            4,
            2,
            &white_4x2,
            (20, 20),
        );
        // 2500ms 纯黑像素帧（alpha=255 但 RGB=0 < 16）-> 过滤。
        push_display_event(
            &mut sup,
            2500,
            0x00,
            3,
            &[(0, 16, 128, 128, 0), (1, 16, 128, 128, 255)],
            4,
            2,
            &white_4x2,
            (20, 20),
        );
        // 3000ms 仅有 3 个可见像素（< 4）的残影 -> 过滤。
        push_display_event(
            &mut sup,
            3000,
            0x00,
            4,
            &[(0, 16, 128, 128, 0), (1, 235, 128, 128, 255)],
            3,
            1,
            &sparse_3x1,
            (20, 20),
        );
        push_clear_event(&mut sup, 3500);

        let events = parse_pgs_sup(&sup).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!((events[0].start_ms, events[0].end_ms), (1000, 2000));
    }

    #[test]
    fn filters_short_flash_events_keeps_500ms_and_extends_similar_tail() {
        let mut sup = Vec::new();
        let white_4x2 = [0x00, 0x84, 0x01, 0x00, 0x00, 0x00, 0x84, 0x01, 0x00, 0x00];
        let red_4x2 = [0x00, 0x84, 0x02, 0x00, 0x00, 0x00, 0x84, 0x02, 0x00, 0x00];
        let pal = [
            (0, 16, 128, 128, 0),
            (1, 235, 128, 128, 255),
            (2, 81, 240, 90, 255),
        ];

        // 1) 1000..2000ms 正常字幕（白）。
        push_display_event(&mut sup, 1000, 0x80, 1, &pal, 4, 2, &white_4x2, (20, 20));
        // 2) 2000..2042ms 42ms 异色过渡闪帧（红）-> 丢弃。
        push_display_event(&mut sup, 2000, 0x00, 2, &pal, 4, 2, &red_4x2, (20, 20));
        push_clear_event(&mut sup, 2042);

        // 3) 2100..2225ms 125ms 异色过渡闪帧（红）-> 丢弃。
        push_display_event(&mut sup, 2100, 0x00, 2, &pal, 4, 2, &red_4x2, (20, 20));
        push_clear_event(&mut sup, 2225);

        // 4) 3000..3500ms 500ms 正常短字幕（红，>= 250ms）-> 保留。
        push_display_event(&mut sup, 3000, 0x00, 2, &pal, 4, 2, &red_4x2, (20, 20));
        push_clear_event(&mut sup, 3500);

        // 5) 4000..5000ms 正常字幕（白），紧跟 5000..5120ms 同图短尾帧（< 250ms, gap=0ms）-> 延展至 5120ms。
        push_display_event(&mut sup, 4000, 0x00, 1, &pal, 4, 2, &white_4x2, (20, 20));
        push_display_event(&mut sup, 5000, 0x40, 1, &pal, 4, 2, &white_4x2, (20, 20));
        push_clear_event(&mut sup, 5120);

        // 6) 5600..5700ms 远距同图闪帧（< 250ms, gap=480ms > 50ms）-> 丢弃，不得把上一条拉长跨越空白。
        push_display_event(&mut sup, 5600, 0x00, 1, &pal, 4, 2, &white_4x2, (20, 20));
        push_clear_event(&mut sup, 5700);

        let events = parse_pgs_sup(&sup).unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!((events[0].start_ms, events[0].end_ms), (1000, 2000));
        assert_eq!((events[1].start_ms, events[1].end_ms), (3000, 3500));
        assert_eq!((events[2].start_ms, events[2].end_ms), (4000, 5120));
    }

    #[test]
    fn merges_adjacent_duplicate_refresh_within_50ms_only() {
        let mut sup = Vec::new();
        let white_4x2 = [0x00, 0x84, 0x01, 0x00, 0x00, 0x00, 0x84, 0x01, 0x00, 0x00];
        let pal = [(0, 16, 128, 128, 0), (1, 235, 128, 128, 255)];

        // 1000..2000ms 首次显示。
        push_display_event(&mut sup, 1000, 0x80, 1, &pal, 4, 2, &white_4x2, (20, 20));
        push_clear_event(&mut sup, 2000);
        // 2040..3000ms（gap=40ms <= 50ms，0x40 Acquisition Point 同图刷新）-> 合并延展到 3000ms。
        push_display_event(&mut sup, 2040, 0x40, 1, &pal, 4, 2, &white_4x2, (20, 20));
        push_clear_event(&mut sup, 3000);
        // 3100..4000ms（gap=100ms > 50ms）-> 不合并，保留为独立字幕。
        push_display_event(&mut sup, 3100, 0x40, 1, &pal, 4, 2, &white_4x2, (20, 20));
        push_clear_event(&mut sup, 4000);

        let events = parse_pgs_sup(&sup).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!((events[0].start_ms, events[0].end_ms), (1000, 3000));
        assert_eq!((events[1].start_ms, events[1].end_ms), (3100, 4000));
    }

    #[test]
    fn collapses_tall_blank_band_between_distant_objects() {
        let mut sup = Vec::new();
        let white_4x2 = [0x00, 0x84, 0x01, 0x00, 0x00, 0x00, 0x84, 0x01, 0x00, 0x00];
        let pal = [(0, 16, 128, 128, 0), (1, 235, 128, 128, 255)];

        // 顶部标语 object #1 (y=10..12) 与底部对白 object #2 (y=210..212)，中间相隔 198px 纯黑空带。
        sup.extend(packet(
            90_000,
            SEGMENT_PCS,
            &pcs_payload(300, 300, 0x80, 0, &[(1, 20, 10), (2, 20, 210)]),
        ));
        sup.extend(packet(90_000, SEGMENT_PDS, &pds_payload(0, &pal)));
        sup.extend(packet(
            90_000,
            SEGMENT_ODS,
            &ods_first_payload(1, 0xc0, (4 + white_4x2.len()) as u32, 4, 2, &white_4x2),
        ));
        sup.extend(packet(
            90_000,
            SEGMENT_ODS,
            &ods_first_payload(2, 0xc0, (4 + white_4x2.len()) as u32, 4, 2, &white_4x2),
        ));
        sup.extend(packet(90_000, SEGMENT_END, &[]));
        push_clear_event(&mut sup, 2000);

        let events = parse_pgs_sup(&sup).unwrap();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        // 原生 10 + 2 + 198 + 2 + 12 = 224；折叠 198px 空带为 PADDING_PX(12) 后：
        // 顶垫 10px（画布从 y=0 开始） + 2px + 折叠空带 12px + 2px + 底垫 12px = 38px。
        assert_eq!(ev.width, 28);
        assert_eq!(ev.height, 38);
        let w = ev.width as usize;
        let top_px = (10 * w + 12) * 3;
        let mid_black = (15 * w + 12) * 3;
        let bottom_px = (24 * w + 12) * 3;
        assert!(ev.rgb[top_px] > 250);
        assert_eq!(&ev.rgb[mid_black..mid_black + 3], &[0, 0, 0]);
        assert!(ev.rgb[bottom_px] > 250);
    }
}
