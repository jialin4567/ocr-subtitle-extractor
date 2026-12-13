import type { RoiDto } from "../ipc/types";

export const MIN_ROI = 0.02;

export type RoiHandle = "nw" | "n" | "ne" | "e" | "se" | "s" | "sw" | "w";
export type RoiDragMode = RoiHandle | "move" | "create";

function clamp01(v: number): number {
  if (!Number.isFinite(v)) return 0;
  return Math.min(1, Math.max(0, v));
}

/** 夹紧到画布内，保持 x/y ≥ 0 且 x+w ≤ 1。 */
export function clampRoi(roi: RoiDto): RoiDto {
  const x = clamp01(roi.x);
  const y = clamp01(roi.y);
  const w = Math.min(clamp01(roi.w), 1 - x);
  const h = Math.min(clamp01(roi.h), 1 - y);
  return { x, y, w, h };
}

/** ROI 是否已具备可提交的最小尺寸。 */
export function hasRoi(roi: RoiDto): boolean {
  return roi.w >= MIN_ROI && roi.h >= MIN_ROI;
}

function normalizeEdges(left: number, top: number, right: number, bottom: number, min: number): RoiDto {
  let l = clamp01(left);
  let t = clamp01(top);
  let r = clamp01(right);
  let b = clamp01(bottom);

  // 拖过对边时自动交换，形成翻转。
  if (r < l) [l, r] = [r, l];
  if (b < t) [t, b] = [b, t];

  if (r - l < min) {
    if (l + min <= 1) {
      r = l + min;
    } else {
      r = 1;
      l = 1 - min;
    }
  }
  if (b - t < min) {
    if (t + min <= 1) {
      b = t + min;
    } else {
      b = 1;
      t = 1 - min;
    }
  }
  return { x: l, y: t, w: r - l, h: b - t };
}

/**
 * 拖拽后的 ROI：dx/dy 为相对画布的位移比例。
 * 越界夹紧，最小尺寸 MIN_ROI，翻转时自动交换边。
 */
export function applyRoiDrag(
  start: RoiDto,
  mode: RoiDragMode,
  dx: number,
  dy: number,
  min = MIN_ROI,
): RoiDto {
  if (mode === "move") {
    const x = Math.min(1 - start.w, Math.max(0, start.x + dx));
    const y = Math.min(1 - start.h, Math.max(0, start.y + dy));
    return { x, y, w: start.w, h: start.h };
  }

  let left = start.x;
  let top = start.y;
  let right = start.x + start.w;
  let bottom = start.y + start.h;

  switch (mode) {
    case "nw":
      left += dx;
      top += dy;
      break;
    case "n":
      top += dy;
      break;
    case "ne":
      right += dx;
      top += dy;
      break;
    case "e":
      right += dx;
      break;
    case "se":
      right += dx;
      bottom += dy;
      break;
    case "s":
      bottom += dy;
      break;
    case "sw":
      left += dx;
      bottom += dy;
      break;
    case "w":
      left += dx;
      break;
  }
  return normalizeEdges(left, top, right, bottom, min);
}

/** 在空白画布上从 a 拖到 b 新建 ROI。 */
export function roiFromPoints(ax: number, ay: number, bx: number, by: number, min = MIN_ROI): RoiDto {
  return normalizeEdges(
    Math.min(ax, bx),
    Math.min(ay, by),
    Math.max(ax, bx),
    Math.max(ay, by),
    min,
  );
}

/** 相对比例 → 像素。 */
export function roiToPixels(roi: RoiDto, width: number, height: number) {
  const r = clampRoi(roi);
  return {
    x: Math.round(r.x * width),
    y: Math.round(r.y * height),
    w: Math.round(r.w * width),
    h: Math.round(r.h * height),
  };
}

/**
 * 像素 → 相对比例：供「区域设置」像素微调使用。
 * 先把坐标夹紧到画布内并保证至少 `MIN_ROI` 的宽高，再换算归一化 ROI，
 * 因此输入越界值（例如宽度超过画布）也不会产生非法区域。
 */
export function roiFromPixels(
  pixels: { x: number; y: number; w: number; h: number },
  width: number,
  height: number,
): RoiDto {
  const W = Number.isFinite(width) && width > 0 ? Math.round(width) : 0;
  const H = Number.isFinite(height) && height > 0 ? Math.round(height) : 0;
  if (W === 0 || H === 0) return { x: 0, y: 0, w: 0, h: 0 };

  const minW = Math.min(W, Math.max(1, Math.ceil(W * MIN_ROI)));
  const minH = Math.min(H, Math.max(1, Math.ceil(H * MIN_ROI)));
  const safeW = Number.isFinite(pixels.w) ? Math.round(pixels.w) : minW;
  const safeH = Number.isFinite(pixels.h) ? Math.round(pixels.h) : minH;
  const safeX = Number.isFinite(pixels.x) ? Math.round(pixels.x) : 0;
  const safeY = Number.isFinite(pixels.y) ? Math.round(pixels.y) : 0;
  // 先确定宽高，再把 x/y 夹到剩余空间内，保证越界时框尺寸不被动缩小。
  const rawW = Math.min(W, Math.max(minW, safeW));
  const rawH = Math.min(H, Math.max(minH, safeH));
  const x = Math.min(Math.max(0, safeX), W - rawW);
  const y = Math.min(Math.max(0, safeY), H - rawH);
  const w = Math.min(rawW, W - x);
  const h = Math.min(rawH, H - y);
  return clampRoi({ x: x / W, y: y / H, w: w / W, h: h / H });
}

/** 信息栏/气泡的固定宽度数值格式：x 0.050  y 0.820 … */
export function formatRoi(roi: RoiDto): string {
  const f = (v: number) => clamp01(v).toFixed(3);
  return `x ${f(roi.x)}  y ${f(roi.y)}  w ${f(roi.w)}  h ${f(roi.h)}`;
}

/**
 * ROI 的直观描述（相对画面高度/宽度），替代裸小数：
 * 「距底部 4% · 高度 9%」；非全宽时再补充「距左 5% · 宽度 60%」。
 * 精确 x/y/w/h 仍由 Tooltip 的 formatRoi 展示。
 */
export function describeRoi(roi: RoiDto): string {
  const r = clampRoi(roi);
  if (!hasRoi(r)) return "未框选";
  const bottom = Math.round((1 - (r.y + r.h)) * 100);
  const height = Math.max(1, Math.round(r.h * 100));
  const parts = [`距底部 ${bottom}%`, `高度 ${height}%`];
  const fullWidth = r.x <= 0.1 && r.w >= 0.8;
  if (!fullWidth) {
    parts.push(`距左 ${Math.round(r.x * 100)}%`, `宽度 ${Math.round(r.w * 100)}%`);
  }
  return parts.join(" · ");
}
