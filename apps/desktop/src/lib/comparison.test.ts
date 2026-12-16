import { describe, expect, it } from "vitest";

import type { SubtitleAlignment, SubtitleCueDto } from "../ipc/types";
import {
  CMP_GAP,
  alignmentToTextAlign,
  computeOverlayPlacement,
  estimateComparisonHeight,
  estimateComparisonWidth,
  findActiveCues,
  layoutComparisons,
  parseAssAlignment,
  routeCuesToRegions,
  stripAssTags,
  type ComparisonItem,
} from "./comparison";
import { createRegion, type SubtitleRegion } from "./regions";

function cue(index: number, start: number, end: number, text: string): SubtitleCueDto {
  return { index, start_ms: start, end_ms: end, text };
}

function region(slot: 1 | 2 | 3, y: number, alignment: SubtitleAlignment): SubtitleRegion {
  return createRegion({ slot, roi: { x: 0.1, y, w: 0.8, h: 0.1 }, alignment });
}

describe("findActiveCues", () => {
  it("返回当前时间点命中的全部字幕，不再只取第一条", () => {
    const cues = [
      cue(1, 0, 1000, "第一条"),
      cue(2, 500, 2000, "第二条"),
      cue(3, 2000, 3000, "第三条"),
    ];
    expect(findActiveCues(cues, 600).map((item) => item.text)).toEqual(["第一条", "第二条"]);
    // 端点视为命中，便于拖到边界时仍能看到对照。
    expect(findActiveCues(cues, 2000).map((item) => item.text)).toEqual(["第二条", "第三条"]);
    expect(findActiveCues(cues, 4000)).toEqual([]);
    expect(findActiveCues([], 0)).toEqual([]);
    expect(findActiveCues(cues, Number.NaN)).toEqual([]);
  });
});

describe("ASS 标签解析", () => {
  it("剥离覆盖标签与硬换行，保留正文", () => {
    expect(stripAssTags("{\\an2}你好\\N世界")).toBe("你好\n世界");
    expect(stripAssTags("{\\pos(10,20)}普通文本")).toBe("普通文本");
    expect(stripAssTags("")).toBe("");
  });

  it("解析 {\\anN} 为九宫格对齐；无标签返回 undefined", () => {
    expect(parseAssAlignment("{\\an8}顶部字幕")).toBe("an8");
    expect(parseAssAlignment("{\\AN3}右下")).toBe("an3");
    expect(parseAssAlignment("没有标签")).toBeUndefined();
    expect(parseAssAlignment("")).toBeUndefined();
  });

  it("对齐方式映射到对照条文字对齐", () => {
    expect(alignmentToTextAlign("an1")).toBe("left");
    expect(alignmentToTextAlign("an4")).toBe("left");
    expect(alignmentToTextAlign("an7")).toBe("left");
    expect(alignmentToTextAlign("an3")).toBe("right");
    expect(alignmentToTextAlign("an9")).toBe("right");
    expect(alignmentToTextAlign("an2")).toBe("center");
    expect(alignmentToTextAlign("an5")).toBe("center");
  });
});

describe("routeCuesToRegions", () => {
  const bottom = region(1, 0.8, "an2");
  const top = region(2, 0.04, "an8");

  it("按 {\\anN} 与框体 alignment 精确匹配", () => {
    const routed = routeCuesToRegions(
      [cue(1, 0, 1000, "{\\an2}底部对白"), cue(2, 0, 1000, "{\\an8}顶部标题")],
      [bottom, top],
    );
    expect(routed).toHaveLength(2);
    expect(routed.find((item) => item.slot === 1)?.text).toBe("底部对白");
    expect(routed.find((item) => item.slot === 2)?.text).toBe("顶部标题");
    expect(routed.find((item) => item.slot === 2)?.label).toBe("框2");
  });

  it("同一 alignment 的多个框按垂直位置（上→下）依次对应", () => {
    const upper = region(2, 0.45, "an2");
    const lower = region(1, 0.8, "an2");
    const routed = routeCuesToRegions(
      [cue(1, 0, 1000, "{\\an2}上一行"), cue(2, 0, 1000, "{\\an2}下一行")],
      [lower, upper],
    );
    expect(routed.find((item) => item.slot === 2)?.text).toBe("上一行");
    expect(routed.find((item) => item.slot === 1)?.text).toBe("下一行");
  });

  it("无标签字幕只有一条时给主框（槽位最小的框）", () => {
    const mainTop = region(1, 0.04, "an8");
    const other = region(2, 0.8, "an2");
    const routed = routeCuesToRegions([cue(1, 0, 1000, "SRT 无标签")], [other, mainTop]);
    expect(routed).toHaveLength(1);
    expect(routed[0].slot).toBe(1);
    expect(routed[0].text).toBe("SRT 无标签");
  });

  it("无标签多条按垂直顺序分配，超出部分合并到最后一个框", () => {
    const routed = routeCuesToRegions(
      [
        cue(1, 0, 1000, "第一行"),
        cue(2, 0, 1000, "第二行"),
        cue(3, 0, 1000, "第三行"),
      ],
      [bottom, top],
    );
    expect(routed).toHaveLength(2);
    expect(routed.find((item) => item.slot === 2)?.text).toBe("第一行");
    expect(routed.find((item) => item.slot === 1)?.text).toBe("第二行\n第三行");
  });

  it("没有命中字幕或没有框时返回空数组", () => {
    expect(routeCuesToRegions([], [bottom])).toEqual([]);
    expect(routeCuesToRegions([cue(1, 0, 1000, "x")], [])).toEqual([]);
  });
});

describe("computeOverlayPlacement", () => {
  const canvas = { width: 1000, height: 1000 };
  const overlay = 40;

  it("顶部/中部框优先贴在框体正下方（留 6px 间距）", () => {
    const top = computeOverlayPlacement(
      { x: 100, y: 100, w: 800, h: 80 },
      canvas,
      overlay,
    );
    expect(top.side).toBe("below");
    expect(top.flipped).toBe(false);
    expect(top.top).toBe(100 + 80 + CMP_GAP);
    expect(top.centerX).toBe(500);

    const middle = computeOverlayPlacement(
      { x: 100, y: 500, w: 800, h: 80 },
      canvas,
      overlay,
    );
    expect(middle.side).toBe("below");
    expect(middle.top).toBe(500 + 80 + CMP_GAP);
  });

  it("贴近底边、下方放不下时自动翻到框体正上方", () => {
    const bottom = computeOverlayPlacement(
      { x: 100, y: 900, w: 800, h: 80 },
      canvas,
      overlay,
    );
    expect(bottom.side).toBe("above");
    expect(bottom.flipped).toBe(true);
    expect(bottom.top).toBe(900 - CMP_GAP - overlay);
  });

  it("两侧都放不下时选空间大的一侧并夹紧在画面内", () => {
    const huge = computeOverlayPlacement(
      { x: 0, y: 200, w: 1000, h: 600 },
      canvas,
      400,
    );
    expect(huge.top).toBeGreaterThanOrEqual(4);
    expect(huge.top + 400).toBeLessThanOrEqual(996);
  });

  it("画布尺寸无效时退化为顶部起点，避免 NaN", () => {
    const degenerate = computeOverlayPlacement(
      { x: 0, y: 0, w: 100, h: 100 },
      { width: 0, height: 0 },
      30,
    );
    expect(degenerate.top).toBe(0);
    expect(Number.isNaN(degenerate.centerX)).toBe(false);
  });
});

describe("layoutComparisons", () => {
  const canvas = { width: 1000, height: 1000 };

  it("相邻对照条垂直重叠时自动错开，互不遮挡", () => {
    const rect = { x: 100, y: 100, w: 800, h: 80 };
    const items: ComparisonItem[] = [
      { id: "a", regionRect: rect, height: 40 },
      { id: "b", regionRect: { ...rect }, height: 40 },
    ];
    const layout = layoutComparisons(items, canvas);
    expect(layout).toHaveLength(2);
    const [first, second] = layout.sort((x, y) => x.top - y.top);
    expect(second.top).toBeGreaterThanOrEqual(first.top + 40);
  });

  it("底部相邻双框的对照条都夹在画面内且互不遮挡", () => {
    const upperBox = { x: 100, y: 820, w: 800, h: 70 };
    const lowerBox = { x: 100, y: 900, w: 800, h: 80 };
    const layout = layoutComparisons(
      [
        { id: "upper", regionRect: upperBox, height: 40 },
        { id: "lower", regionRect: lowerBox, height: 40 },
      ],
      canvas,
    );
    const upper = layout.find((item) => item.id === "upper")!;
    const lower = layout.find((item) => item.id === "lower")!;
    // 贴底的框下方放不下，翻到上方；两条对照条都在画面内。
    expect(lower.side).toBe("above");
    expect(lower.top).toBeGreaterThanOrEqual(4);
    expect(upper.top + 40).toBeLessThanOrEqual(canvas.height - 4);
    // 垂直方向互不重叠。
    const [first, second] = [upper, lower].sort((a, b) => a.top - b.top);
    expect(second.top).toBeGreaterThanOrEqual(first.top + 40);
  });

  it("按输入顺序返回，渲染顺序稳定", () => {
    const layout = layoutComparisons(
      [
        { id: "bottom", regionRect: { x: 100, y: 880, w: 800, h: 80 }, height: 40 },
        { id: "top", regionRect: { x: 100, y: 40, w: 800, h: 80 }, height: 40 },
      ],
      canvas,
    );
    expect(layout.map((item) => item.id)).toEqual(["bottom", "top"]);
  });
});

describe("estimateComparisonHeight", () => {
  it("字号越大、行数越多，预留高度越高", () => {
    expect(estimateComparisonHeight("单行", 20)).toBeLessThan(
      estimateComparisonHeight("单行", 32),
    );
    expect(estimateComparisonHeight("第一行\n第二行", 20)).toBeGreaterThan(
      estimateComparisonHeight("第一行", 20),
    );
    // 非法字号回退 20px，不会产生 NaN。
    expect(Number.isNaN(estimateComparisonHeight("文本", Number.NaN))).toBe(false);
  });
});

describe("estimateComparisonWidth", () => {
  it("字号越大、单行字符越长，估算宽度越大，多行按最长行计算", () => {
    const line16 = "这是一条十六个汉字长度的测试字幕";
    expect(estimateComparisonWidth(line16, 22)).toBeGreaterThan(
      estimateComparisonWidth(line16, 18),
    );
    expect(estimateComparisonWidth(`${line16}\n短`, 22)).toBe(
      estimateComparisonWidth(line16, 22),
    );
    // 非法字号与空串回退安全值，不会产生 NaN。
    expect(Number.isNaN(estimateComparisonWidth("", Number.NaN))).toBe(false);
    expect(estimateComparisonWidth("", 20)).toBeGreaterThan(0);
  });
});
