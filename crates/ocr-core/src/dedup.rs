use crate::types::{DedupAction, DedupDecision, DedupMode};

/// 单帧灰度缓冲（裁剪后的 ROI）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrayFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl GrayFrame {
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Self {
        debug_assert_eq!(data.len(), (width as usize) * (height as usize));
        Self { width, height, data }
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

/// 去重阈值语义：
/// - `iou`：前景重合度 **低于** 阈值即判定为新字幕（`drop` 表示丢弃当前帧）。
/// - `mad`：灰度绝对差均值 **低于** 阈值即判定为重复。
#[derive(Debug, Clone, Copy)]
pub struct DedupConfig {
    pub mode: DedupMode,
    pub threshold: f32,
}

impl Default for DedupConfig {
    fn default() -> Self {
        Self {
            mode: DedupMode::Iou,
            threshold: 0.80,
        }
    }
}

/// Otsu 自适应阈值，返回使类间方差最大的阈值（0~255）。
pub fn otsu_threshold(gray: &[u8]) -> u8 {
    if gray.is_empty() {
        return 0;
    }
    let mut hist = [0u32; 256];
    for &v in gray {
        hist[v as usize] += 1;
    }
    let total = gray.len() as f64;
    let sum_all: f64 = hist
        .iter()
        .enumerate()
        .map(|(i, &c)| i as f64 * c as f64)
        .sum();

    let (mut best_t, mut best_var) = (0u8, -1.0f64);
    let mut w_bg = 0f64;
    let mut sum_bg = 0f64;
    for t in 0..256 {
        w_bg += hist[t] as f64;
        if w_bg == 0.0 {
            continue;
        }
        let w_fg = total - w_bg;
        if w_fg == 0.0 {
            break;
        }
        sum_bg += t as f64 * hist[t] as f64;
        let m_bg = sum_bg / w_bg;
        let m_fg = (sum_all - sum_bg) / w_fg;
        let var = w_bg * w_fg * (m_bg - m_fg) * (m_bg - m_fg);
        if var > best_var {
            best_var = var;
            best_t = t as u8;
        }
    }
    best_t
}

/// 按 Otsu 自适应阈值二值化：白字（高亮）前景记为 `true`。
pub fn binarize(gray: &GrayFrame) -> Vec<bool> {
    binarize_with(gray, otsu_threshold(&gray.data))
}

pub fn binarize_with(gray: &GrayFrame, threshold: u8) -> Vec<bool> {
    gray.data.iter().map(|&v| v > threshold).collect()
}

/// 前景像素 IoU（交并比），抵抗动态背景干扰。
pub fn foreground_iou(a: &[bool], b: &[bool]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut inter = 0usize;
    let mut union = 0usize;
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (*x, *y);
        if x || y {
            union += 1;
            if x && y {
                inter += 1;
            }
        }
    }
    if union == 0 {
        1.0
    } else {
        inter as f32 / union as f32
    }
}

/// 灰度绝对差均值（MAD 对照模式）。
pub fn mad(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 1.0;
    }
    let sum: u64 = a
        .iter()
        .zip(b)
        .map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as u64)
        .sum();
    sum as f32 / (a.len() as f32 * 255.0)
}

/// 计算相似度分数（0~1，越大越相似），供决策与日志。
pub fn similarity(prev: &GrayFrame, cur: &GrayFrame, cfg: &DedupConfig) -> f32 {
    match cfg.mode {
        DedupMode::Iou => {
            let a = binarize(prev);
            let b = binarize(cur);
            foreground_iou(&a, &b)
        }
        DedupMode::Mad => 1.0 - mad(&prev.data, &cur.data),
    }
}

/// 输出该帧的保留/丢弃决策与可调参的日志字段。
pub fn decide(frame_index: u32, prev: &GrayFrame, cur: &GrayFrame, cfg: &DedupConfig) -> DedupDecision {
    let score = similarity(prev, cur, cfg);
    let is_dup = match cfg.mode {
        DedupMode::Iou => score >= cfg.threshold,
        DedupMode::Mad => score >= cfg.threshold,
    };
    DedupDecision {
        frame_index,
        score,
        threshold: cfg.threshold,
        action: if is_dup { DedupAction::Drop } else { DedupAction::Keep },
    }
}

pub const DEFAULT_MIN_FG_RATIO: f32 = 0.0005;

/// 空白帧过滤（宁松勿严）：仅剔除几乎无高亮像素的纯背景帧。
pub fn is_blank(gray: &GrayFrame, min_fg_ratio: f32) -> bool {
    if gray.is_empty() {
        return true;
    }
    let t = otsu_threshold(&gray.data);
    let fg = gray.data.iter().filter(|&&v| v > t).count();
    (fg as f32 / gray.len() as f32) < min_fg_ratio
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(pixels: &[u8]) -> GrayFrame {
        GrayFrame::new(pixels.len() as u32, 1, pixels.to_vec())
    }

    #[test]
    fn otsu_separates_two_clusters() {
        let data: Vec<u8> = std::iter::repeat(10).take(50).chain(std::iter::repeat(240).take(50)).collect();
        let t = otsu_threshold(&data);
        assert!((10..240).contains(&t));
    }

    #[test]
    fn identical_frames_are_duplicates() {
        let a = frame(&[0, 255, 0, 255, 200, 0, 0, 0]);
        let cfg = DedupConfig::default();
        let d = decide(1, &a, &a.clone(), &cfg);
        assert_eq!(d.action, DedupAction::Drop);
        assert!(d.score > 0.99);
    }

    #[test]
    fn different_frames_are_kept() {
        let a = frame(&[0, 0, 0, 0, 0, 0, 0, 0]);
        let b = frame(&[255, 255, 255, 255, 255, 255, 255, 255]);
        let cfg = DedupConfig::default();
        assert_eq!(decide(2, &a, &b, &cfg).action, DedupAction::Keep);
    }
}
