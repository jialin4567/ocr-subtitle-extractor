//! 基于 `tract-onnx` 的跨平台文本检测器（PP-OCRv6_tiny_det / DBNet）。
//!
//! 默认模型通过 `include_bytes!` 内嵌进二进制，避免分发时额外携带模型文件；
//! 不同画布尺寸的优化运行计划按 `(canvas_h, canvas_w)` 缓存，推理时仅短暂持锁取
//! `Arc` 计划，真正推理过程不持锁，可安全并发调用。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use tract_onnx::prelude::*;

use crate::auto_roi::{
    dbnet_postprocess_exact, DbPostProcessParams, TextBox, TextDetector, DB_MIN_AREA, DB_MIN_SIDE,
};
use crate::error::{OcrError, Result};

/// 内嵌的默认文本检测模型（`PaddlePaddle/PP-OCRv6_tiny_det_onnx`，1,780,590 bytes）。
const DEFAULT_MODEL_BYTES: &[u8] = include_bytes!("../assets/models/ppocrv6_tiny_det.onnx");

/// 默认模型 SHA256，与 `assets/models/SHA256SUMS` 保持一致。
#[cfg(test)]
const DEFAULT_MODEL_SHA256: &str =
    "193bab7a04fca699a6c82e6abb5b81bdb28177f0abd4062552b04908dafb19f8";
#[cfg(test)]
const DEFAULT_MODEL_BYTES_LEN: usize = 1_780_590;

const FULL_FRAME_CANVAS_W: usize = 640;
const FULL_FRAME_CANVAS_H: usize = 384;

const HIGH_RES_CANVAS_W: usize = 960;
const HIGH_RES_CANVAS_H: usize = 544;

const ROI_MAX_WIDTH: usize = 640;
const ROI_MAX_HEIGHT: usize = 384;
const ROI_MIN_HEIGHT: usize = 64;
const MAX_CACHED_PLANS: usize = 16;

/// 超宽浅 ROI 的离散宽度 bucket（均为 32 的倍数，上限受 16 个计划缓存约束）。
const WIDE_ROI_WIDTH_BUCKETS: [usize; 3] = [960, 1088, 1280];
/// 超宽浅 ROI 的目标有效高度下限。
const WIDE_ROI_TARGET_HEIGHT: usize = 48;
/// 触发超宽浅 ROI 扩展的最小原始高度。
const WIDE_ROI_MIN_SOURCE_HEIGHT: usize = 36;
/// 触发超宽浅 ROI 扩展的基线缩放高度上界（严格小于该值）。
const WIDE_ROI_BASELINE_HEIGHT_LIMIT: usize = 32;

/// 预处理归一化参数（与 PaddleOCR `NormalizeImage` 一致，按 BGR 通道顺序应用）。
const NORM_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const NORM_STD: [f32; 3] = [0.229, 0.224, 0.225];

type CachedPlan = RunnableModel<TypedFact, Box<dyn TypedOp>>;

/// ROI 文本检测明细：归一化文本框（相对原始 ROI，`[0.0, 1.0]`）与概率图峰值。
#[derive(Debug, Clone)]
pub struct RoiTextDetection {
    /// ROI 归一化坐标下的文本框（左上原点）。
    pub boxes: Vec<TextBox>,
    /// 有效缩放区域（不含右侧/底部补零）内概率图的最大值，便于诊断。
    pub max_prob: f32,
}

/// 纯 Rust 文本检测器：内嵌 PP-OCRv6_tiny_det ONNX + tract-onnx 推理。
pub struct TractTextDetector {
    plans: Mutex<HashMap<(usize, usize), Arc<CachedPlan>>>,
}

impl Default for TractTextDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl TractTextDetector {
    pub fn new() -> Self {
        Self {
            plans: Mutex::new(HashMap::new()),
        }
    }

    /// 进程级单例，复用已加载/优化的模型计划。
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<TractTextDetector> = OnceLock::new();
        GLOBAL.get_or_init(Self::new)
    }

    /// 轻量判定一个 ROI 是否包含文本（供去重后无字幕帧过滤）。
    ///
    /// 等比缩放到宽 ≤640、高 ≤384（超宽浅 ROI 按离散宽度 bucket 扩展到 ≤1280），
    /// 右下补零到 32 倍数且最小高 64，使用召回优先阈值
    /// `prob_thresh=0.20, box_thresh=0.30`。
    pub fn detect_roi_has_text(&self, rgb: &[u8], width: u32, height: u32) -> Result<bool> {
        let detail = self.detect_roi_detail(rgb, width, height)?;
        Ok(!detail.boxes.is_empty())
    }

    /// 检测 ROI 内文本并返回明细：框坐标精确映射回原始 ROI 归一化坐标。
    ///
    /// 等比缩放到宽 ≤640、高 ≤384（超宽浅 ROI 按离散宽度 bucket 扩展到 ≤1280），
    /// 右下补零到 32 倍数且最小高 64；推理后按有效缩放区域（去掉右侧/底部补零）
    /// 还原坐标并 clamp 到 `[0.0, 1.0]`。
    pub fn detect_roi_detail(
        &self,
        rgb: &[u8],
        width: u32,
        height: u32,
    ) -> Result<RoiTextDetection> {
        if width == 0 || height == 0 {
            return Ok(RoiTextDetection {
                boxes: Vec::new(),
                max_prob: 0.0,
            });
        }
        validate_rgb(rgb, width, height)?;

        let src_w = width as usize;
        let src_h = height as usize;
        let geometry = compute_roi_resize_geometry(src_w, src_h);
        let nw = geometry.scaled_w;
        let nh = geometry.scaled_h;
        let canvas_w = geometry.canvas_w;
        let canvas_h = geometry.canvas_h;

        let input = resize_to_chw(rgb, src_w, src_h, nw, nh, canvas_w, canvas_h);
        let (prob, map_w, map_h) = self.run_plan(canvas_h, canvas_w, input)?;
        let params = DbPostProcessParams {
            thresh: 0.20,
            box_thresh: 0.30,
            unclip_ratio: 1.6,
            min_area: 4.0,
            min_side: 2.0,
        };
        // 有效缩放区域：整数扫描上界排除右侧/底部补零，精确浮点长度用于坐标回映射。
        let (valid_map_w, valid_map_h, valid_exact_w, valid_exact_h) =
            compute_valid_map_bounds(nw, nh, canvas_w, canvas_h, map_w, map_h);
        let mut max_prob = 0.0f32;
        for y in 0..valid_map_h {
            let row = &prob[y * map_w..y * map_w + valid_map_w];
            for &p in row {
                if p > max_prob {
                    max_prob = p;
                }
            }
        }
        max_prob = max_prob.clamp(0.0, 1.0);

        // 仅在有效缩放区域内扫描并直接映射回原始 ROI 归一化坐标。
        let raw_boxes = dbnet_postprocess_exact(
            &prob,
            map_w,
            map_h,
            valid_map_w,
            valid_map_h,
            valid_exact_w,
            valid_exact_h,
            &params,
        );
        let mut boxes = Vec::with_capacity(raw_boxes.len());
        for b in raw_boxes {
            let x0 = b.x.clamp(0.0, 1.0);
            let y0 = b.y.clamp(0.0, 1.0);
            let x1 = (b.x + b.w).clamp(0.0, 1.0);
            let y1 = (b.y + b.h).clamp(0.0, 1.0);
            let bw = x1 - x0;
            let bh = y1 - y0;
            if bw <= 0.0 || bh <= 0.0 {
                continue;
            }
            boxes.push(TextBox {
                x: x0,
                y: y0,
                w: bw,
                h: bh,
                confidence: b.confidence.clamp(0.0, 1.0),
            });
        }

        Ok(RoiTextDetection { boxes, max_prob })
    }

    /// 高清单帧文本检测（960×544 letterbox + 召回优先阈值）。
    ///
    /// 供「框选当前帧」识别细手写体/小字；坐标精确映射回原始整帧 `[0.0, 1.0]`。
    pub fn detect_high_res(&self, rgb: &[u8], width: u32, height: u32) -> Result<Vec<TextBox>> {
        let params = DbPostProcessParams {
            thresh: 0.20,
            box_thresh: 0.42,
            unclip_ratio: 1.6,
            min_area: 4.0,
            min_side: 2.0,
        };
        self.detect_frame_with_canvas(
            rgb,
            width,
            height,
            HIGH_RES_CANVAS_W,
            HIGH_RES_CANVAS_H,
            &params,
        )
    }

    fn detect_frame_with_canvas(
        &self,
        rgb: &[u8],
        width: u32,
        height: u32,
        canvas_w: usize,
        canvas_h: usize,
        params: &DbPostProcessParams,
    ) -> Result<Vec<TextBox>> {
        if width == 0 || height == 0 {
            return Ok(Vec::new());
        }
        validate_rgb(rgb, width, height)?;

        let src_w = width as usize;
        let src_h = height as usize;
        let scale = (canvas_w as f32 / src_w as f32).min(canvas_h as f32 / src_h as f32);
        let nw =
            (((src_w as f32 * scale / 32.0).round_ties_even() as usize) * 32).clamp(32, canvas_w);
        let nh =
            (((src_h as f32 * scale / 32.0).round_ties_even() as usize) * 32).clamp(32, canvas_h);

        let input = resize_to_chw(rgb, src_w, src_h, nw, nh, canvas_w, canvas_h);
        let (prob, map_w, map_h) = self.run_plan(canvas_h, canvas_w, input)?;
        // 有效缩放区域：整数扫描上界排除右侧/底部补零，精确浮点长度用于坐标回映射。
        let (valid_map_w, valid_map_h, valid_exact_w, valid_exact_h) =
            compute_valid_map_bounds(nw, nh, canvas_w, canvas_h, map_w, map_h);
        // 仅在有效缩放区域内扫描并直接映射回原始帧归一化坐标。
        let raw_boxes = dbnet_postprocess_exact(
            &prob,
            map_w,
            map_h,
            valid_map_w,
            valid_map_h,
            valid_exact_w,
            valid_exact_h,
            params,
        );
        let mut boxes = Vec::with_capacity(raw_boxes.len());
        for b in raw_boxes {
            let x0 = b.x.clamp(0.0, 1.0);
            let y0 = b.y.clamp(0.0, 1.0);
            let x1 = (b.x + b.w).clamp(0.0, 1.0);
            let y1 = (b.y + b.h).clamp(0.0, 1.0);
            let bw = x1 - x0;
            let bh = y1 - y0;
            if bw <= 0.0 || bh <= 0.0 {
                continue;
            }
            boxes.push(TextBox {
                x: x0,
                y: y0,
                w: bw,
                h: bh,
                confidence: b.confidence.clamp(0.0, 1.0),
            });
        }
        Ok(boxes)
    }

    fn plan_for(&self, canvas_h: usize, canvas_w: usize) -> Result<Arc<CachedPlan>> {
        {
            let guard = self
                .plans
                .lock()
                .map_err(|_| OcrError::Config("文本检测模型缓存锁已污染".into()))?;
            if let Some(plan) = guard.get(&(canvas_h, canvas_w)) {
                return Ok(Arc::clone(plan));
            }
        }

        let plan = Self::build_plan(canvas_h, canvas_w)?;
        let mut guard = self
            .plans
            .lock()
            .map_err(|_| OcrError::Config("文本检测模型缓存锁已污染".into()))?;
        if guard.len() >= MAX_CACHED_PLANS && !guard.contains_key(&(canvas_h, canvas_w)) {
            guard.clear();
        }
        let entry = guard.entry((canvas_h, canvas_w)).or_insert_with(|| plan);
        Ok(Arc::clone(entry))
    }

    fn build_plan(canvas_h: usize, canvas_w: usize) -> Result<Arc<CachedPlan>> {
        let mut cursor = std::io::Cursor::new(DEFAULT_MODEL_BYTES);
        let model = tract_onnx::onnx()
            .with_ignore_value_info(true)
            .model_for_read(&mut cursor)
            .map_err(|e| OcrError::Parse(format!("文本检测模型解析失败：{e}")))?;
        let model = model
            .with_input_fact(
                0,
                InferenceFact::dt_shape(
                    f32::datum_type(),
                    tvec![1, 3, canvas_h as i64, canvas_w as i64],
                ),
            )
            .map_err(|e| OcrError::Parse(format!("文本检测模型输入形状设置失败：{e}")))?;
        let plan = model
            .into_optimized()
            .map_err(|e| OcrError::Parse(format!("文本检测模型优化失败：{e}")))?
            .into_runnable()
            .map_err(|e| OcrError::Parse(format!("文本检测模型编译失败：{e}")))?;
        Ok(plan)
    }

    fn run_plan(
        &self,
        canvas_h: usize,
        canvas_w: usize,
        input: Vec<f32>,
    ) -> Result<(Vec<f32>, usize, usize)> {
        let plan = self.plan_for(canvas_h, canvas_w)?;
        let array = tract_ndarray::Array4::<f32>::from_shape_vec((1, 3, canvas_h, canvas_w), input)
            .map_err(|e| OcrError::Config(format!("文本检测输入张量形状错误：{e}")))?;

        let outputs = plan
            .run(tvec!(array.into_tensor().into()))
            .map_err(|e| OcrError::Parse(format!("文本检测推理失败：{e}")))?;
        let output = outputs
            .first()
            .ok_or_else(|| OcrError::Parse("文本检测模型未返回输出".into()))?;
        let view = output
            .to_plain_array_view::<f32>()
            .map_err(|e| OcrError::Parse(format!("文本检测输出类型错误：{e}")))?;
        let shape = view.shape();
        if shape.len() != 4 || shape[1] != 1 {
            return Err(OcrError::Parse(format!("文本检测输出形状异常：{shape:?}")));
        }
        let map_h = shape[2];
        let map_w = shape[3];
        let prob: Vec<f32> = match view.as_slice() {
            Some(slice) => slice.to_vec(),
            None => view.iter().copied().collect(),
        };
        Ok((prob, map_w, map_h))
    }
}

impl TextDetector for TractTextDetector {
    fn name(&self) -> &'static str {
        "tract-ppocrv6-tiny-det"
    }

    fn detect(&self, rgb: &[u8], width: u32, height: u32) -> Result<Vec<TextBox>> {
        let params = DbPostProcessParams {
            thresh: 0.3,
            box_thresh: 0.5,
            unclip_ratio: 1.6,
            min_area: DB_MIN_AREA,
            min_side: DB_MIN_SIDE,
        };
        self.detect_frame_with_canvas(
            rgb,
            width,
            height,
            FULL_FRAME_CANVAS_W,
            FULL_FRAME_CANVAS_H,
            &params,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RoiResizeGeometry {
    scaled_w: usize,
    scaled_h: usize,
    canvas_w: usize,
    canvas_h: usize,
}

/// 计算 ROI 预处理的缩放尺寸与画布尺寸。
///
/// 常规路径保持等比缩放到宽 ≤640、高 ≤384。仅当 ROI 超宽且基线缩放后高度过浅
/// （`width > 640 && baseline_scaled_h < 32 && height >= 36`）时，才按离散宽度
/// bucket 扩展，保证有效高度尽量达到 48px 且从不超过原始宽度（不放大）。
fn compute_roi_resize_geometry(src_w: usize, src_h: usize) -> RoiResizeGeometry {
    let baseline_scale = (ROI_MAX_WIDTH as f32 / src_w as f32)
        .min(ROI_MAX_HEIGHT as f32 / src_h as f32)
        .min(1.0);
    let baseline_scaled_w =
        ((src_w as f32 * baseline_scale).round() as usize).clamp(1, ROI_MAX_WIDTH);
    let baseline_scaled_h =
        ((src_h as f32 * baseline_scale).round() as usize).clamp(1, ROI_MAX_HEIGHT);

    let wide_roi_trigger = src_w > ROI_MAX_WIDTH
        && baseline_scaled_h < WIDE_ROI_BASELINE_HEIGHT_LIMIT
        && src_h >= WIDE_ROI_MIN_SOURCE_HEIGHT;
    if wide_roi_trigger {
        let chosen_bucket = WIDE_ROI_WIDTH_BUCKETS
            .iter()
            .copied()
            .find(|&bucket| {
                if bucket >= src_w {
                    return true;
                }
                let scale = (bucket as f32 / src_w as f32)
                    .min(ROI_MAX_HEIGHT as f32 / src_h as f32)
                    .min(1.0);
                let scaled_h = ((src_h as f32 * scale).round() as usize).clamp(1, ROI_MAX_HEIGHT);
                scaled_h >= WIDE_ROI_TARGET_HEIGHT
            })
            .unwrap_or(WIDE_ROI_WIDTH_BUCKETS[WIDE_ROI_WIDTH_BUCKETS.len() - 1]);
        let scale = (chosen_bucket as f32 / src_w as f32)
            .min(ROI_MAX_HEIGHT as f32 / src_h as f32)
            .min(1.0);
        let scaled_w = ((src_w as f32 * scale).round() as usize).clamp(1, chosen_bucket);
        let scaled_h = ((src_h as f32 * scale).round() as usize).clamp(1, ROI_MAX_HEIGHT);
        let canvas_w = chosen_bucket;
        let canvas_h = (scaled_h.div_ceil(32) * 32).max(ROI_MIN_HEIGHT);
        return RoiResizeGeometry {
            scaled_w,
            scaled_h,
            canvas_w,
            canvas_h,
        };
    }

    RoiResizeGeometry {
        scaled_w: baseline_scaled_w,
        scaled_h: baseline_scaled_h,
        canvas_w: baseline_scaled_w.div_ceil(32) * 32,
        canvas_h: (baseline_scaled_h.div_ceil(32) * 32).max(ROI_MIN_HEIGHT),
    }
}

/// 计算概率图上的有效区域边界，返回 `(scan_w, scan_h, exact_w, exact_h)`：
/// - `exact_w` / `exact_h`：缩放后有效区域在概率图上的精确浮点长度，用于坐标回映射；
/// - `scan_w` / `scan_h`：连通域扫描上界，对精确长度向上取整并限制在概率图尺寸内。
fn compute_valid_map_bounds(
    resized_w: usize,
    resized_h: usize,
    canvas_w: usize,
    canvas_h: usize,
    map_w: usize,
    map_h: usize,
) -> (usize, usize, f32, f32) {
    let exact_w = if canvas_w == 0 || map_w == 0 {
        1e-6
    } else {
        (resized_w as f32 * map_w as f32 / canvas_w as f32).clamp(1e-6, map_w as f32)
    };
    let exact_h = if canvas_h == 0 || map_h == 0 {
        1e-6
    } else {
        (resized_h as f32 * map_h as f32 / canvas_h as f32).clamp(1e-6, map_h as f32)
    };
    let scan_w = (exact_w.ceil() as usize).clamp(1, map_w.max(1));
    let scan_h = (exact_h.ceil() as usize).clamp(1, map_h.max(1));
    (scan_w, scan_h, exact_w, exact_h)
}

pub(crate) fn validate_rgb(rgb: &[u8], width: u32, height: u32) -> Result<()> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3))
        .unwrap_or(usize::MAX);
    if rgb.len() < expected {
        return Err(OcrError::Config(format!(
            "RGB 帧数据长度不足：实际 {} 字节，期望至少 {} 字节（{}x{}）",
            rgb.len(),
            expected,
            width,
            height
        )));
    }
    Ok(())
}

/// 将 RGB24 源图双线性缩放到 `dst_w × dst_h`，放到 `out_w × out_h` 画布左上角；
/// 其余区域补零（归一化前的 0 像素），输出 BGR + `/255` + ImageNet 归一化后的 CHW float32。
fn resize_to_chw(
    rgb: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    out_w: usize,
    out_h: usize,
) -> Vec<f32> {
    let plane = out_w * out_h;
    let mut out = vec![0.0f32; plane * 3];
    // 补零在归一化前发生：0 像素归一化后为 (0 - mean) / std。
    for c in 0..3 {
        let bg = (0.0 - NORM_MEAN[c]) / NORM_STD[c];
        out[c * plane..(c + 1) * plane].fill(bg);
    }
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || out_w == 0 || out_h == 0 {
        return out;
    }

    let write_pixel = |out: &mut [f32], x: usize, y: usize, r: f32, g: f32, b: f32| {
        let idx = y * out_w + x;
        out[idx] = (b / 255.0 - NORM_MEAN[0]) / NORM_STD[0];
        out[plane + idx] = (g / 255.0 - NORM_MEAN[1]) / NORM_STD[1];
        out[2 * plane + idx] = (r / 255.0 - NORM_MEAN[2]) / NORM_STD[2];
    };

    if dst_w == src_w && dst_h == src_h {
        for y in 0..dst_h.min(out_h) {
            for x in 0..dst_w.min(out_w) {
                let si = (y * src_w + x) * 3;
                write_pixel(
                    &mut out,
                    x,
                    y,
                    rgb[si] as f32,
                    rgb[si + 1] as f32,
                    rgb[si + 2] as f32,
                );
            }
        }
        return out;
    }

    // 与 OpenCV INTER_LINEAR 一致：像素中心对齐，边界钳制。
    let scale_x = src_w as f32 / dst_w as f32;
    let scale_y = src_h as f32 / dst_h as f32;
    let max_x = (src_w - 1) as f32;
    let max_y = (src_h - 1) as f32;
    for y in 0..dst_h.min(out_h) {
        let fy = ((y as f32 + 0.5) * scale_y - 0.5).clamp(0.0, max_y);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let wy = fy - y0 as f32;
        for x in 0..dst_w.min(out_w) {
            let fx = ((x as f32 + 0.5) * scale_x - 0.5).clamp(0.0, max_x);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(src_w - 1);
            let wx = fx - x0 as f32;

            let i00 = (y0 * src_w + x0) * 3;
            let i10 = (y0 * src_w + x1) * 3;
            let i01 = (y1 * src_w + x0) * 3;
            let i11 = (y1 * src_w + x1) * 3;

            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;

            let r = rgb[i00] as f32 * w00
                + rgb[i10] as f32 * w10
                + rgb[i01] as f32 * w01
                + rgb[i11] as f32 * w11;
            let g = rgb[i00 + 1] as f32 * w00
                + rgb[i10 + 1] as f32 * w10
                + rgb[i01 + 1] as f32 * w01
                + rgb[i11 + 1] as f32 * w11;
            let b = rgb[i00 + 2] as f32 * w00
                + rgb[i10 + 2] as f32 * w10
                + rgb[i01 + 2] as f32 * w01
                + rgb[i11 + 2] as f32 * w11;
            write_pixel(&mut out, x, y, r, g, b);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::path::PathBuf;

    #[test]
    fn embedded_model_bytes_length_and_sha256_match_manifest() {
        assert_eq!(DEFAULT_MODEL_BYTES.len(), DEFAULT_MODEL_BYTES_LEN);
        let digest = Sha256::digest(DEFAULT_MODEL_BYTES);
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        assert_eq!(hex, DEFAULT_MODEL_SHA256);
    }

    #[test]
    fn solid_color_rois_have_no_text() {
        let detector = TractTextDetector::global();

        let black = vec![0u8; 192 * 64 * 3];
        assert!(!detector
            .detect_roi_has_text(&black, 192, 64)
            .expect("纯黑 ROI 推理应成功"));

        let mut solid = vec![0u8; 320 * 96 * 3];
        for px in solid.chunks_exact_mut(3) {
            px[0] = 32;
            px[1] = 64;
            px[2] = 128;
        }
        assert!(!detector
            .detect_roi_has_text(&solid, 320, 96)
            .expect("单色 ROI 推理应成功"));
    }

    #[test]
    fn real_video_frame_detects_boxes_and_roi_has_text() {
        let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/spikes/2026-12-14-auto-roi-spike0/samples/video3_ko2.png");
        if !path.exists() {
            eprintln!("跳过真实帧测试：样例图片不存在 {}", path.display());
            return;
        }

        let img = image::open(&path).expect("样例视频帧应可解码").to_rgb8();
        let width = img.width();
        let height = img.height() as usize;
        let src_w = width as usize;
        let rgb = img.as_raw();

        let detector = TractTextDetector::global();
        let boxes = detector
            .detect(rgb, width, height as u32)
            .expect("整帧文本检测应成功");
        assert!(
            !boxes.is_empty(),
            "真实字幕帧应至少检出 1 个文本框：{path:?}"
        );
        for b in &boxes {
            assert!(b.x >= 0.0 && b.y >= 0.0 && b.w > 0.0 && b.h > 0.0, "{b:?}");
            assert!(b.x + b.w <= 1.0 + 1e-4 && b.y + b.h <= 1.0 + 1e-4, "{b:?}");
        }

        // 底部中文字幕行（正样本）：y=589..663
        let pos = crop_rows(rgb, src_w, 589.min(height), 663.min(height));
        assert!(
            detector
                .detect_roi_has_text(&pos.0, src_w as u32, pos.1)
                .expect("正样本 ROI 推理应成功"),
            "底部字幕条应判定为含文本"
        );

        // 画面上部人脸/纸张（负样本）：y=69..165
        let neg = crop_rows(rgb, src_w, 69.min(height), 165.min(height));
        assert!(
            !detector
                .detect_roi_has_text(&neg.0, src_w as u32, neg.1)
                .expect("负样本 ROI 推理应成功"),
            "无字幕画面条应判定为不含文本"
        );
    }

    #[test]
    fn roi_detail_maps_boxes_normalized_and_rejects_negative_roi() {
        let path: PathBuf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/spikes/2026-12-14-auto-roi-spike0/samples/video3_ko2.png");
        if !path.exists() {
            eprintln!(
                "跳过真实样本 ROI 明细测试：样例图片不存在 {}",
                path.display()
            );
            return;
        }

        let img = image::open(&path).expect("样例视频帧应可解码").to_rgb8();
        let src_w = img.width() as usize;
        let height = img.height() as usize;
        let rgb = img.as_raw();
        let detector = TractTextDetector::global();

        // 底部中文字幕行（正样本）：y=589..663
        let pos = crop_rows(rgb, src_w, 589.min(height), 663.min(height));
        let detail = detector
            .detect_roi_detail(&pos.0, src_w as u32, pos.1)
            .expect("正样本 ROI 明细推理应成功");
        assert!(
            !detail.boxes.is_empty(),
            "底部字幕 ROI 应检出至少 1 个文本框"
        );
        assert!(
            detail.max_prob.is_finite() && (0.0..=1.0).contains(&detail.max_prob),
            "max_prob 应在 [0, 1] 内：{}",
            detail.max_prob
        );
        for b in &detail.boxes {
            assert!(
                (0.0..=1.0).contains(&b.x)
                    && (0.0..=1.0).contains(&b.y)
                    && b.w > 0.0
                    && b.h > 0.0
                    && b.x + b.w <= 1.0 + 1e-5
                    && b.y + b.h <= 1.0 + 1e-5
                    && (0.0..=1.0).contains(&b.confidence),
                "ROI 文本框应为归一化坐标：{b:?}"
            );
        }

        // 画面上部人脸/纸张（负样本）：y=69..165
        let neg = crop_rows(rgb, src_w, 69.min(height), 165.min(height));
        let detail = detector
            .detect_roi_detail(&neg.0, src_w as u32, neg.1)
            .expect("负样本 ROI 明细推理应成功");
        assert!(
            detail.boxes.is_empty(),
            "无字幕 ROI 不应检出文本框：{:?}",
            detail.boxes
        );
    }

    #[test]
    fn dbnet_postprocess_excludes_letterbox_padding_and_maps_valid_region() {
        let map_w = 32usize;
        let map_h = 24usize;
        let valid_map_w = 24usize;
        let valid_map_h = 16usize;
        let orig_w = 240u32;
        let orig_h = 160u32;
        let mut prob = vec![0.0f32; map_w * map_h];

        // 有效区内的横向文字响应块：列 4..12、行 6..9（8×3）。
        for y in 6..9 {
            for x in 4..12 {
                prob[y * map_w + x] = 0.90;
            }
        }
        // 右侧补零区伪高概率块（列 26..30，位于 valid_map_w=24 之外）。
        for y in 4..8 {
            for x in 26..30 {
                prob[y * map_w + x] = 0.99;
            }
        }
        // 底部补零区伪高概率块（行 18..22，位于 valid_map_h=16 之外）。
        for y in 18..22 {
            for x in 6..14 {
                prob[y * map_w + x] = 0.99;
            }
        }

        let params = DbPostProcessParams {
            thresh: 0.20,
            box_thresh: 0.30,
            unclip_ratio: 1.6,
            min_area: 4.0,
            min_side: 2.0,
        };
        let boxes = crate::auto_roi::dbnet_postprocess(
            &prob,
            map_w,
            map_h,
            valid_map_w,
            valid_map_h,
            orig_w,
            orig_h,
            &params,
        );

        assert_eq!(boxes.len(), 1, "补零区伪框应被排除：{boxes:?}");
        let b = boxes[0];
        // 有效区块中心（格子中心坐标）：x=(4+12)/2=8，y=(6+9)/2=7.5。
        let expected_cx = 8.0 / valid_map_w as f32;
        let expected_cy = 7.5 / valid_map_h as f32;
        let actual_cx = b.x + b.w * 0.5;
        let actual_cy = b.y + b.h * 0.5;
        assert!(
            (actual_cx - expected_cx).abs() < 1e-4,
            "横向中心应精确映射：actual={actual_cx}, expected={expected_cx}, box={b:?}"
        );
        assert!(
            (actual_cy - expected_cy).abs() < 1e-4,
            "纵向中心应精确映射：actual={actual_cy}, expected={expected_cy}, box={b:?}"
        );
        assert!(
            b.x >= 0.0
                && b.y >= 0.0
                && b.w > 0.0
                && b.h > 0.0
                && b.x + b.w <= 1.0 + 1e-5
                && b.y + b.h <= 1.0 + 1e-5,
            "框应归一化且不越界：{b:?}"
        );
    }

    #[test]
    fn compute_valid_map_bounds_same_size_and_fractional_downsample() {
        // 同尺寸概率图：扫描上界与精确长度均等于概率图尺寸。
        let (scan_w, scan_h, exact_w, exact_h) =
            compute_valid_map_bounds(640, 64, 640, 64, 160, 16);
        assert_eq!((scan_w, scan_h), (160, 16));
        assert!((exact_w - 160.0).abs() < 1e-5, "{exact_w}");
        assert!((exact_h - 16.0).abs() < 1e-5, "{exact_h}");

        // 1600×68 缩到 640×27 放入 640×64 画布，概率图 160×16：
        // L_y = 27 * 16 / 64 = 6.75，V_y = ceil(6.75) = 7。
        let (scan_w, scan_h, exact_w, exact_h) =
            compute_valid_map_bounds(640, 27, 640, 64, 160, 16);
        assert_eq!(scan_w, 160);
        assert_eq!(scan_h, 7);
        assert!((exact_w - 160.0).abs() < 1e-5, "{exact_w}");
        assert!((exact_h - 6.75).abs() < 1e-5, "{exact_h}");
    }

    #[test]
    fn roi_geometry_expands_ultrawide_shallow_roi_to_discrete_bucket() {
        let g = compute_roi_resize_geometry(1601, 72);
        assert_eq!((g.scaled_w, g.scaled_h), (1088, 49));
        assert_eq!((g.canvas_w, g.canvas_h), (1088, 64));
    }

    #[test]
    fn roi_geometry_keeps_normal_aspect_roi_on_baseline_path() {
        // Bug 3 顶部 Free-mode ROI：基线缩放后高度 44 >= 32，不应触发超宽浅 ROI 扩展。
        let g = compute_roi_resize_geometry(1118, 77);
        assert_eq!((g.scaled_w, g.scaled_h), (640, 44));
        assert_eq!((g.canvas_w, g.canvas_h), (640, 64));
    }

    #[test]
    fn roi_geometry_caps_ultrawide_roi_at_max_bucket() {
        let g = compute_roi_resize_geometry(2560, 72);
        assert_eq!((g.scaled_w, g.scaled_h), (1280, 36));
        assert_eq!((g.canvas_w, g.canvas_h), (1280, 64));
    }

    #[test]
    fn roi_geometry_does_not_upscale_short_wide_roi() {
        let g = compute_roi_resize_geometry(800, 36);
        assert_eq!((g.scaled_w, g.scaled_h), (800, 36));
        assert_eq!((g.canvas_w, g.canvas_h), (960, 64));
    }

    #[test]
    fn roi_geometry_stops_at_first_bucket_at_or_above_width() {
        let g = compute_roi_resize_geometry(1000, 36);
        assert_eq!((g.scaled_w, g.scaled_h), (1000, 36));
        assert_eq!((g.canvas_w, g.canvas_h), (1088, 64));
    }

    #[test]
    fn roi_geometry_boundary_cases_stay_on_baseline_path() {
        let cases = [
            // 宽高均未超过基线阈值。
            ((500, 20), (500, 20), (512, 64)),
            // 宽度等于 640，不满足 width > 640。
            ((640, 36), (640, 36), (640, 64)),
            // 高度 35 < 36，不触发扩展。
            ((900, 35), (640, 25), (640, 64)),
            // 基线缩放高度恰为 32，不满足 baseline_scaled_h < 32。
            ((800, 40), (640, 32), (640, 64)),
        ];
        for ((src_w, src_h), expected_scaled, expected_canvas) in cases {
            let g = compute_roi_resize_geometry(src_w, src_h);
            assert_eq!(
                (g.scaled_w, g.scaled_h),
                expected_scaled,
                "scaled mismatch for {src_w}x{src_h}"
            );
            assert_eq!(
                (g.canvas_w, g.canvas_h),
                expected_canvas,
                "canvas mismatch for {src_w}x{src_h}"
            );
        }
    }

    #[test]
    fn wide_roi_full_width_bucket_valid_bounds_and_bbox_unmapping() {
        let g = compute_roi_resize_geometry(1601, 72);
        assert_eq!((g.scaled_w, g.scaled_h), (1088, 49));
        assert_eq!((g.canvas_w, g.canvas_h), (1088, 64));

        let (map_w, map_h) = (g.canvas_w / 4, g.canvas_h / 4);
        assert_eq!((map_w, map_h), (272, 16));
        let (scan_w, scan_h, exact_w, exact_h) =
            compute_valid_map_bounds(g.scaled_w, g.scaled_h, g.canvas_w, g.canvas_h, map_w, map_h);
        assert_eq!((scan_w, scan_h), (272, 13));
        assert!((exact_w - 272.0).abs() < 1e-5, "{exact_w}");
        // 49 * 16 / 64 = 12.25，底部补零应从扫描上界 13（ceil）之后排除。
        assert!((exact_h - 12.25).abs() < 1e-5, "{exact_h}");

        let mut prob = vec![0.0f32; map_w * map_h];
        for y in 4..7 {
            for x in 40..60 {
                prob[y * map_w + x] = 0.90;
            }
        }
        // 底部补零区伪高概率块（行 13..16，位于有效区之外）。
        for y in 13..16 {
            for x in 40..60 {
                prob[y * map_w + x] = 0.99;
            }
        }

        let params = DbPostProcessParams {
            thresh: 0.20,
            box_thresh: 0.30,
            unclip_ratio: 1.6,
            min_area: 4.0,
            min_side: 2.0,
        };
        let boxes = dbnet_postprocess_exact(
            &prob, map_w, map_h, scan_w, scan_h, exact_w, exact_h, &params,
        );
        assert_eq!(boxes.len(), 1, "底部补零区伪框应被排除：{boxes:?}");

        let area = 20.0f64 * 3.0;
        let d = area * 1.6 / (2.0 * (20.0 + 3.0));
        let expected_x = (40.0 - d) / 272.0;
        let expected_y = (4.0 - d) / 12.25;
        let expected_w = (20.0 + 2.0 * d) / 272.0;
        let expected_h = (3.0 + 2.0 * d) / 12.25;
        let b = boxes[0];
        assert!(
            (b.x as f64 - expected_x).abs() < 1e-4,
            "{b:?} vs {expected_x}"
        );
        assert!(
            (b.y as f64 - expected_y).abs() < 1e-4,
            "{b:?} vs {expected_y}"
        );
        assert!(
            (b.w as f64 - expected_w).abs() < 1e-4,
            "{b:?} vs {expected_w}"
        );
        assert!(
            (b.h as f64 - expected_h).abs() < 1e-4,
            "{b:?} vs {expected_h}"
        );
        // 若误用画布高 64（概率图高 16）作分母，高度会被明显低估。
        let canvas_skewed_h = (3.0 + 2.0 * d) / 16.0;
        assert!(
            (b.h as f64 - canvas_skewed_h).abs() > 1e-2,
            "不应使用 canvas_h 回映射：actual={}, skewed={canvas_skewed_h}",
            b.h
        );
        assert!(
            b.x >= 0.0
                && b.y >= 0.0
                && b.w > 0.0
                && b.h > 0.0
                && b.x + b.w <= 1.0 + 1e-5
                && b.y + b.h <= 1.0 + 1e-5,
            "框应归一化且不越界：{b:?}"
        );
    }

    #[test]
    fn wide_roi_right_padded_bucket_valid_bounds_and_bbox_unmapping() {
        let g = compute_roi_resize_geometry(800, 36);
        assert_eq!((g.scaled_w, g.scaled_h), (800, 36));
        assert_eq!((g.canvas_w, g.canvas_h), (960, 64));

        let (map_w, map_h) = (g.canvas_w / 4, g.canvas_h / 4);
        assert_eq!((map_w, map_h), (240, 16));
        let (scan_w, scan_h, exact_w, exact_h) =
            compute_valid_map_bounds(g.scaled_w, g.scaled_h, g.canvas_w, g.canvas_h, map_w, map_h);
        // 800 * 240 / 960 = 200，36 * 16 / 64 = 9。
        assert_eq!((scan_w, scan_h), (200, 9));
        assert!((exact_w - 200.0).abs() < 1e-5, "{exact_w}");
        assert!((exact_h - 9.0).abs() < 1e-5, "{exact_h}");

        let mut prob = vec![0.0f32; map_w * map_h];
        for y in 3..6 {
            for x in 30..54 {
                prob[y * map_w + x] = 0.90;
            }
        }
        // 右侧补零区伪高概率块（列 205..220，位于 valid_map_w=200 之外）。
        for y in 3..6 {
            for x in 205..220 {
                prob[y * map_w + x] = 0.99;
            }
        }
        // 底部补零区伪高概率块（行 10..14，位于 valid_map_h=9 之外）。
        for y in 10..14 {
            for x in 30..54 {
                prob[y * map_w + x] = 0.99;
            }
        }

        let params = DbPostProcessParams {
            thresh: 0.20,
            box_thresh: 0.30,
            unclip_ratio: 1.6,
            min_area: 4.0,
            min_side: 2.0,
        };
        let boxes = dbnet_postprocess_exact(
            &prob, map_w, map_h, scan_w, scan_h, exact_w, exact_h, &params,
        );
        assert_eq!(boxes.len(), 1, "左右/底部补零区伪框应被排除：{boxes:?}");

        let area = 24.0f64 * 3.0;
        let d = area * 1.6 / (2.0 * (24.0 + 3.0));
        let expected_x = (30.0 - d) / 200.0;
        let expected_y = (3.0 - d) / 9.0;
        let expected_w = (24.0 + 2.0 * d) / 200.0;
        let expected_h = (3.0 + 2.0 * d) / 9.0;
        let b = boxes[0];
        assert!(
            (b.x as f64 - expected_x).abs() < 1e-4,
            "{b:?} vs {expected_x}"
        );
        assert!(
            (b.y as f64 - expected_y).abs() < 1e-4,
            "{b:?} vs {expected_y}"
        );
        assert!(
            (b.w as f64 - expected_w).abs() < 1e-4,
            "{b:?} vs {expected_w}"
        );
        assert!(
            (b.h as f64 - expected_h).abs() < 1e-4,
            "{b:?} vs {expected_h}"
        );
        // 若误用 canvas_w=960（概率图宽 240）作分母，横向坐标会整体偏小。
        let canvas_skewed_x = (30.0 - d) / 240.0;
        assert!(
            (b.x as f64 - canvas_skewed_x).abs() > 1e-2,
            "不应使用 canvas_w 回映射：actual={}, skewed={canvas_skewed_x}",
            b.x
        );
        assert!(
            b.x >= 0.0
                && b.y >= 0.0
                && b.w > 0.0
                && b.h > 0.0
                && b.x + b.w <= 1.0 + 1e-5
                && b.y + b.h <= 1.0 + 1e-5,
            "框应归一化且不越界：{b:?}"
        );
    }

    #[test]
    fn dbnet_postprocess_exact_same_size_map_maps_to_fractional_truth() {
        let (map_w, map_h) = (32usize, 8usize);
        let mut prob = vec![0.0f32; map_w * map_h];
        for y in 2..4 {
            for x in 4..12 {
                prob[y * map_w + x] = 0.90;
            }
        }
        let (scan_w, scan_h, exact_w, exact_h) =
            compute_valid_map_bounds(32, 8, 32, 8, map_w, map_h);
        assert_eq!((scan_w, scan_h), (map_w, map_h));
        let params = DbPostProcessParams {
            thresh: 0.20,
            box_thresh: 0.30,
            unclip_ratio: 0.0,
            min_area: 1.0,
            min_side: 1.0,
        };
        let boxes = dbnet_postprocess_exact(
            &prob, map_w, map_h, scan_w, scan_h, exact_w, exact_h, &params,
        );
        assert_eq!(boxes.len(), 1, "{boxes:?}");
        let b = boxes[0];
        assert!((b.x - 4.0 / 32.0).abs() < 1e-5, "{b:?}");
        assert!((b.y - 2.0 / 8.0).abs() < 1e-5, "{b:?}");
        assert!((b.w - 8.0 / 32.0).abs() < 1e-5, "{b:?}");
        assert!((b.h - 2.0 / 8.0).abs() < 1e-5, "{b:?}");
    }

    #[test]
    fn dbnet_postprocess_exact_fractional_height_avoids_scale_skew_and_rejects_padding() {
        // 1600×68 缩到 640×27，画布 640×64，概率图 160×16：
        // 精确有效高 6.75，整数扫描上界 7。
        let (map_w, map_h) = (160usize, 16usize);
        let (scan_w, scan_h, exact_w, exact_h) =
            compute_valid_map_bounds(640, 27, 640, 64, map_w, map_h);
        assert_eq!((scan_w, scan_h), (160, 7));
        assert!((exact_h - 6.75).abs() < 1e-5, "{exact_h}");

        let mut prob = vec![0.0f32; map_w * map_h];
        // 有效区内文本块：列 20..36、行 2..4（16×2）。
        for y in 2..4 {
            for x in 20..36 {
                prob[y * map_w + x] = 0.90;
            }
        }
        // 底部补零区伪高概率块：位于扫描上界 7 之外，应被排除。
        for y in 7..12 {
            for x in 20..36 {
                prob[y * map_w + x] = 0.99;
            }
        }
        let params = DbPostProcessParams {
            thresh: 0.20,
            box_thresh: 0.30,
            unclip_ratio: 1.6,
            min_area: 4.0,
            min_side: 2.0,
        };
        let boxes = dbnet_postprocess_exact(
            &prob, map_w, map_h, scan_w, scan_h, exact_w, exact_h, &params,
        );
        assert_eq!(boxes.len(), 1, "补零区伪框应被排除：{boxes:?}");

        // 独立计算真值：bw=16, bh=2, d=32*1.6/(2*(16+2))。
        let d = 32.0f64 * 1.6 / (2.0 * (16.0 + 2.0));
        let expected_x = (20.0 - d) / 160.0;
        let expected_y = (2.0 - d) / 6.75;
        let expected_w = (16.0 + 2.0 * d) / 160.0;
        let expected_h = (2.0 + 2.0 * d) / 6.75;
        let b = boxes[0];
        assert!(
            (b.x as f64 - expected_x).abs() < 1e-4,
            "{b:?} vs {expected_x}"
        );
        assert!(
            (b.y as f64 - expected_y).abs() < 1e-4,
            "{b:?} vs {expected_y}"
        );
        assert!(
            (b.w as f64 - expected_w).abs() < 1e-4,
            "{b:?} vs {expected_w}"
        );
        assert!(
            (b.h as f64 - expected_h).abs() < 1e-4,
            "{b:?} vs {expected_h}"
        );
        // 若误用整数上界 7 作分母，高度会偏小约 3.57%，此处必须贴合精确真值。
        let skewed_h = (2.0 + 2.0 * d) / 7.0;
        assert!(
            (b.h as f64 - skewed_h).abs() > 1e-2,
            "不应出现整数上界缩放偏差：actual={}, skewed={skewed_h}",
            b.h
        );
    }

    fn crop_rows(rgb: &[u8], width: usize, y0: usize, y1: usize) -> (Vec<u8>, u32) {
        let start = y0 * width * 3;
        let end = y1 * width * 3;
        (rgb[start..end].to_vec(), (y1 - y0) as u32)
    }
}
