import type { RoiDto } from "../ipc/types";

export function clampRoi(roi: RoiDto): RoiDto {
  const clamp = (v: number) => Math.min(1, Math.max(0, v));
  const x = clamp(roi.x);
  const y = clamp(roi.y);
  const w = Math.min(clamp(roi.w), 1 - x);
  const h = Math.min(clamp(roi.h), 1 - y);
  return { x, y, w, h };
}

/** 相对比例 → 画布像素（不依赖 canvas 内部缩放）。 */
export function roiToPixels(roi: RoiDto, width: number, height: number) {
  const r = clampRoi(roi);
  return {
    x: Math.round(r.x * width),
    y: Math.round(r.y * height),
    w: Math.round(r.w * width),
    h: Math.round(r.h * height),
  };
}
