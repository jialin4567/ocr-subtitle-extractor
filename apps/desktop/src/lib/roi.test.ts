import { describe, expect, it } from "vitest";

import { applyRoiDrag, describeRoi, formatRoi, hasRoi, roiFromPixels, roiFromPoints } from "./roi";

const start = { x: 0.1, y: 0.1, w: 0.3, h: 0.3 };

describe("ROI 拖拽几何", () => {
  it("右下角拖拽并夹紧到画布内", () => {
    const roi = applyRoiDrag(start, "se", 0.9, 0.9);
    expect(roi.x).toBeCloseTo(0.1);
    expect(roi.y).toBeCloseTo(0.1);
    expect(roi.w).toBeCloseTo(0.9);
    expect(roi.h).toBeCloseTo(0.9);
  });

  it("整体平移不会越界", () => {
    const roi = applyRoiDrag({ x: 0.8, y: 0.8, w: 0.3, h: 0.3 }, "move", 0.5, 0.5);
    expect(roi.x).toBeCloseTo(0.7);
    expect(roi.y).toBeCloseTo(0.7);
    expect(roi.w).toBeCloseTo(0.3);
  });

  it("拖过对边时自动交换边并保持最小尺寸", () => {
    const flipped = applyRoiDrag({ x: 0.2, y: 0.2, w: 0.2, h: 0.2 }, "w", 0.4, 0);
    expect(flipped.x).toBeCloseTo(0.4);
    expect(flipped.w).toBeCloseTo(0.2);

    const min = applyRoiDrag({ x: 0.5, y: 0.5, w: 0.02, h: 0.02 }, "e", -0.03, 0);
    expect(min.x).toBeCloseTo(0.49);
    expect(min.w).toBeCloseTo(0.02);
  });

  it("从空白处新建 ROI 与可提交性判断", () => {
    const roi = roiFromPoints(0.8, 0.8, 0.2, 0.6);
    expect(roi.x).toBeCloseTo(0.2);
    expect(roi.y).toBeCloseTo(0.6);
    expect(roi.w).toBeCloseTo(0.6);
    expect(roi.h).toBeCloseTo(0.2);
    expect(hasRoi(roi)).toBe(true);
    expect(hasRoi({ x: 0, y: 0, w: 0, h: 0 })).toBe(false);
  });

  it("信息栏固定三位小数", () => {
    expect(formatRoi({ x: 0.05, y: 0.82, w: 0.9, h: 0.14 })).toBe(
      "x 0.050  y 0.820  w 0.900  h 0.140",
    );
  });

  it("直观描述以底部距离/高度为主，非全宽再补充左右信息", () => {
    expect(describeRoi({ x: 0.049, y: 0.867, w: 0.9, h: 0.092 })).toBe(
      "距底部 4% · 高度 9%",
    );
    expect(describeRoi({ x: 0.2, y: 0.5, w: 0.5, h: 0.2 })).toBe(
      "距底部 30% · 高度 20% · 距左 20% · 宽度 50%",
    );
    expect(describeRoi({ x: 0, y: 0, w: 0, h: 0 })).toBe("未框选");
  });
});

describe("像素微调换算", () => {
  it("像素 → 归一化 ROI 精确换算", () => {
    const roi = roiFromPixels({ x: 192, y: 540, w: 960, h: 108 }, 1920, 1080);
    expect(roi.x).toBeCloseTo(0.1, 6);
    expect(roi.y).toBeCloseTo(0.5, 6);
    expect(roi.w).toBeCloseTo(0.5, 6);
    expect(roi.h).toBeCloseTo(0.1, 6);
  });

  it("越界输入夹紧到画布内，并保证最小尺寸", () => {
    // x 超过右边界 → 夹到 width - w；y 为负 → 0。
    const clamped = roiFromPixels({ x: 5000, y: -40, w: 960, h: 108 }, 1920, 1080);
    expect(clamped.x).toBeCloseTo(0.5, 6);
    expect(clamped.y).toBeCloseTo(0, 6);
    expect(clamped.w).toBeCloseTo(0.5, 6);
    expect(clamped.h).toBeCloseTo(0.1, 6);

    // 宽高给 0 → 至少 MIN_ROI（2%）。
    const min = roiFromPixels({ x: 0, y: 0, w: 0, h: 0 }, 1920, 1080);
    expect(min.w).toBeGreaterThanOrEqual(0.02);
    expect(min.h).toBeGreaterThanOrEqual(0.02);
    expect(hasRoi(min)).toBe(true);
  });

  it("无效画布尺寸返回空 ROI", () => {
    expect(roiFromPixels({ x: 1, y: 2, w: 3, h: 4 }, 0, 1080)).toEqual({
      x: 0,
      y: 0,
      w: 0,
      h: 0,
    });
    expect(roiFromPixels({ x: 1, y: 2, w: 3, h: 4 }, Number.NaN, 1080)).toEqual({
      x: 0,
      y: 0,
      w: 0,
      h: 0,
    });
    expect(roiFromPixels({ x: 1, y: 2, w: 3, h: 4 }, 1920, Number.POSITIVE_INFINITY)).toEqual({
      x: 0,
      y: 0,
      w: 0,
      h: 0,
    });
  });

  it("非有限像素输入（NaN/Infinity）安全回退，绝不返回 NaN ROI", () => {
    const fromNan = roiFromPixels(
      { x: Number.NaN, y: Number.NaN, w: Number.NaN, h: Number.NaN },
      1920,
      1080,
    );
    expect(Number.isFinite(fromNan.x)).toBe(true);
    expect(Number.isFinite(fromNan.y)).toBe(true);
    expect(Number.isFinite(fromNan.w)).toBe(true);
    expect(Number.isFinite(fromNan.h)).toBe(true);
    expect(fromNan.x).toBe(0);
    expect(fromNan.y).toBe(0);
    expect(fromNan.w).toBeGreaterThanOrEqual(0.02);
    expect(fromNan.h).toBeGreaterThanOrEqual(0.02);

    const fromInf = roiFromPixels(
      {
        x: Number.POSITIVE_INFINITY,
        y: Number.NEGATIVE_INFINITY,
        w: Number.POSITIVE_INFINITY,
        h: Number.NEGATIVE_INFINITY,
      },
      1920,
      1080,
    );
    expect(Number.isFinite(fromInf.x)).toBe(true);
    expect(Number.isFinite(fromInf.y)).toBe(true);
    expect(Number.isFinite(fromInf.w)).toBe(true);
    expect(Number.isFinite(fromInf.h)).toBe(true);
    expect(hasRoi(fromInf)).toBe(true);
  });
});
