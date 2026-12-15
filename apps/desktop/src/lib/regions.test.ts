import { describe, expect, it } from "vitest";

import {
  DEFAULT_AUTO_MAX_REGIONS,
  DEFAULT_REGION_ROI,
  MAX_REGIONS,
  REGION_PALETTE,
  alignmentForRoi,
  canAddRegion,
  copyRegions,
  createRegion,
  defaultRegionRoi,
  newRegionId,
  nextFreeSlot,
  normalizeRegions,
  regionColor,
  regionLabel,
  regionPalette,
  regionsFromLegacy,
  regionsToLegacy,
  roiOverlapRatio,
  sortRegions,
  type SubtitleRegion,
} from "./regions";

function make(slot: 1 | 2 | 3 | 4 | 5 | 6, y = 0.8): SubtitleRegion {
  return createRegion({ slot, roi: { x: 0.05, y, w: 0.9, h: 0.1 } });
}

describe("regions 常量与调色板", () => {
  it("最多 6 个框，自动框选默认最多 4 条字幕带", () => {
    expect(MAX_REGIONS).toBe(6);
    expect(DEFAULT_AUTO_MAX_REGIONS).toBe(4);
  });

  it("6 色高对比调色板覆盖全部槽位且颜色互不重复", () => {
    expect(REGION_PALETTE).toHaveLength(6);
    expect(new Set(REGION_PALETTE.map((entry) => entry.color)).size).toBe(6);
    expect(REGION_PALETTE.map((entry) => entry.slot)).toEqual([1, 2, 3, 4, 5, 6]);
    expect(regionColor(2)).toBe(REGION_PALETTE[1].color);
    expect(regionPalette(6).slot).toBe(6);
    expect(regionLabel(3)).toBe("框3");
    // 未命中槽位回退到第一色，避免 undefined 透传到样式。
    expect(regionPalette(99 as never).slot).toBe(1);
  });
});

describe("regions 槽位分配", () => {
  it("删掉框2后新建优先复用空缺的最小槽位 2", () => {
    let regions = [make(1), make(2), make(3)];
    expect(nextFreeSlot(regions)).toBe(4);

    regions = regions.filter((region) => region.slot !== 2);
    expect(nextFreeSlot(regions)).toBe(2);

    const reused = make(2);
    regions = sortRegions([...regions, reused]);
    expect(regions.map((region) => region.slot)).toEqual([1, 2, 3]);
    expect(regions[1].id).toBe(reused.id);
  });

  it("排满 6 个槽位后不能再添加", () => {
    const regions = [make(1), make(2), make(3), make(4), make(5)];
    expect(canAddRegion(regions)).toBe(true);
    expect(nextFreeSlot(regions)).toBe(6);

    const full = [...regions, make(6)];
    expect(canAddRegion(full)).toBe(false);
    expect(nextFreeSlot(full)).toBeUndefined();
  });

  it("排序只按槽位，颜色与名称跟着槽位走而不随列表顺序变化", () => {
    const sorted = sortRegions([make(3), make(1), make(2)]);
    expect(sorted.map((region) => region.slot)).toEqual([1, 2, 3]);
    expect(sorted.map((region) => regionLabel(region.slot))).toEqual(["框1", "框2", "框3"]);
  });
});

describe("regions 新框默认位置", () => {
  it("没有框时沿用旧版主框位置", () => {
    expect(defaultRegionRoi([])).toEqual(DEFAULT_REGION_ROI);
  });

  it("依次避让底部、顶部、中部已占用的位置", () => {
    const bottom = createRegion({ slot: 1, roi: { x: 0.1, y: 0.86, w: 0.8, h: 0.1 } });
    expect(roiOverlapRatio(bottom.roi, defaultRegionRoi([bottom]))).toBeLessThan(0.1);

    const top = createRegion({ slot: 2, roi: { x: 0.05, y: 0.04, w: 0.9, h: 0.1 } });
    const third = defaultRegionRoi([bottom, top]);
    expect(roiOverlapRatio(third, bottom.roi)).toBeLessThan(0.1);
    expect(roiOverlapRatio(third, top.roi)).toBeLessThan(0.1);
    expect(third.y).toBeGreaterThan(0.3);
  });

  it("默认对齐按框中心 y 分区：上 an8、下 an2、中 an5", () => {
    expect(alignmentForRoi({ x: 0, y: 0.05, w: 1, h: 0.1 })).toBe("an8");
    expect(alignmentForRoi({ x: 0, y: 0.45, w: 1, h: 0.1 })).toBe("an5");
    expect(alignmentForRoi({ x: 0, y: 0.85, w: 1, h: 0.1 })).toBe("an2");
  });

  it("id 唯一，复制到其他视频时重新生成", () => {
    const regions = [make(1), make(2)];
    expect(newRegionId()).not.toBe(newRegionId());
    const copies = copyRegions(regions);
    expect(copies.map((region) => region.id)).not.toEqual(regions.map((region) => region.id));
    expect(copies.map((region) => region.slot)).toEqual([1, 2]);
  });
});

describe("regions 新旧字段双向映射", () => {
  it("旧字段 → 框组：主框槽位 1，开启双框区时副框槽位 2", () => {
    const single = regionsFromLegacy({
      roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.12 },
      dualRoi: false,
      primaryAlignment: "an2",
      secondaryAlignment: "an8",
    });
    expect(single).toHaveLength(1);
    expect(single[0].slot).toBe(1);
    expect(single[0].alignment).toBe("an2");
    expect(single[0].origin).toBe("legacy");

    const dual = regionsFromLegacy({
      roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.12 },
      dualRoi: true,
      secondaryRoi: { x: 0.05, y: 0.04, w: 0.9, h: 0.1 },
      primaryAlignment: "an2",
      secondaryAlignment: "an8",
      primaryWrap: { prefix: "(", suffix: ")" },
    });
    expect(dual.map((region) => region.slot)).toEqual([1, 2]);
    expect(dual[1].roi).toEqual({ x: 0.05, y: 0.04, w: 0.9, h: 0.1 });
    expect(dual[1].alignment).toBe("an8");
    expect(dual[0].wrap).toEqual({ prefix: "(", suffix: ")" });
  });

  it("没有任何有效 ROI 时不生成框", () => {
    expect(
      regionsFromLegacy({
        roi: { x: 0, y: 0, w: 0, h: 0 },
        dualRoi: false,
        primaryAlignment: "an2",
        secondaryAlignment: "an8",
      }),
    ).toHaveLength(0);
  });

  it("框组 → 旧字段：regions[0] 为主框，regions[1] 为副框，2 个以上即 dualRoi", () => {
    const regions = [
      createRegion({ slot: 3, roi: { x: 0.1, y: 0.4, w: 0.8, h: 0.1 }, alignment: "an5" }),
      createRegion({ slot: 1, roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.12 }, alignment: "an2" }),
      createRegion({ slot: 2, roi: { x: 0.05, y: 0.04, w: 0.9, h: 0.1 }, alignment: "an8" }),
    ];
    const legacy = regionsToLegacy(regions);
    expect(legacy.roi).toEqual({ x: 0.1, y: 0.8, w: 0.8, h: 0.12 });
    expect(legacy.primaryAlignment).toBe("an2");
    expect(legacy.secondaryRoi).toEqual({ x: 0.05, y: 0.04, w: 0.9, h: 0.1 });
    expect(legacy.secondaryAlignment).toBe("an8");
    expect(legacy.dualRoi).toBe(true);

    const single = regionsToLegacy([regions[1]]);
    expect(single.dualRoi).toBe(false);
    expect(single.secondaryRoi).toBeUndefined();
  });

  it("normalizeRegions 过滤重复/非法槽位并夹紧 ROI、最多 6 个", () => {
    const duplicate = [make(2), { ...make(2), id: "dup" }, make(9 as never, 0.5)];
    const normalized = normalizeRegions(duplicate);
    expect(normalized).toHaveLength(1);
    expect(normalized[0].slot).toBe(2);

    const many = normalizeRegions(
      [1, 2, 3, 4, 5, 6, 7].map((slot) => make(slot as 1 | 2 | 3 | 4 | 5 | 6)),
    );
    expect(many).toHaveLength(MAX_REGIONS);

    const outOfBounds = normalizeRegions([
      createRegion({ slot: 1, roi: { x: 0.9, y: 0.9, w: 0.5, h: 0.5 } }),
    ]);
    expect(outOfBounds[0].roi.x + outOfBounds[0].roi.w).toBeLessThanOrEqual(1);
    expect(outOfBounds[0].roi.y + outOfBounds[0].roi.h).toBeLessThanOrEqual(1);
  });
});
