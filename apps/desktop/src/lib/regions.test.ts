import { describe, expect, it } from "vitest";

import type { SubtitleAnchorLineDto } from "../ipc/types";
import {
  DEFAULT_AUTO_MAX_REGIONS,
  DEFAULT_REGION_ROI,
  MAX_REGIONS,
  REGION_OVERLAP_IOU_THRESHOLD,
  REGION_PALETTE,
  alignmentForRoi,
  anchorToBandRoi,
  canAddRegion,
  computeRoiIoU,
  copyRegions,
  createAnchorRegion,
  createRegion,
  defaultRegionRoi,
  findOverlappingRegions,
  getRegionKind,
  isAnchorRegion,
  isBoxRegion,
  isValidRegionAnchor,
  migrateLegacySelectionToMixedRegions,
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

function makeAnchor(
  id = 1,
  patch: Partial<SubtitleAnchorLineDto> = {},
): SubtitleAnchorLineDto {
  return {
    id,
    cx: 0.5,
    cy: 0.9,
    height: 0.1,
    dedup_expand_x: 0.3,
    dedup_expand_y: 0.4,
    ...patch,
  };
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

describe("regions 同画布混合区域类型", () => {
  it("按 anchor 是否存在判定 anchor / box，并保留 box 行为", () => {
    const anchor = makeAnchor(1, {
      language: " ZH ",
      vlm_safe_roi: { x: 0.05, y: 0.8, w: 0.9, h: 0.12 },
    });
    const anchorRegion = createAnchorRegion(anchor, 1);
    expect(isAnchorRegion(anchorRegion)).toBe(true);
    expect(isBoxRegion(anchorRegion)).toBe(false);
    expect(getRegionKind(anchorRegion)).toBe("anchor");
    expect(anchorRegion.id).toBe("anchor-1");
    expect(anchorRegion.origin).toBe("auto");
    expect(anchorRegion.language).toBe("zh");
    expect(anchorRegion.roi).toEqual({ x: 0.05, y: 0.8, w: 0.9, h: 0.12 });

    const boxRegion = make(2);
    expect(isAnchorRegion(boxRegion)).toBe(false);
    expect(isBoxRegion(boxRegion)).toBe(true);
    expect(getRegionKind(boxRegion)).toBe("box");
    expect(getRegionKind({ anchor: anchor })).toBe("anchor");
    expect(getRegionKind({ anchor: null as never })).toBe("box");

    const overridden = createAnchorRegion(anchor, 3, {
      id: "custom-anchor",
      language: "ja",
      alignment: "an5",
      wrap: { prefix: "(", suffix: ")" },
      origin: "manual",
    });
    expect(overridden.id).toBe("custom-anchor");
    expect(overridden.slot).toBe(3);
    expect(overridden.language).toBe("ja");
    expect(overridden.alignment).toBe("an5");
    expect(overridden.wrap).toEqual({ prefix: "(", suffix: ")" });
    expect(overridden.origin).toBe("manual");
  });

  it("anchorToBandRoi 优先合法安全宽带，退化时按行高构造全宽带并保证 MIN_ROI", () => {
    const safe = anchorToBandRoi(
      makeAnchor(1, { vlm_safe_roi: { x: 0.05, y: 0.8, w: 0.9, h: 0.12 } }),
    );
    expect(safe).toEqual({ x: 0.05, y: 0.8, w: 0.9, h: 0.12 });

    const degenerate = anchorToBandRoi(
      makeAnchor(1, { cy: 0.5, height: 0.1, vlm_safe_roi: { x: 0, y: 0, w: 0, h: 0 } }),
    );
    expect(degenerate.x).toBe(0);
    expect(degenerate.w).toBe(1);
    expect(degenerate.y).toBeCloseTo(0.435);
    expect(degenerate.h).toBeCloseTo(0.13);

    const outOfBoundsSafe = anchorToBandRoi(
      makeAnchor(1, { vlm_safe_roi: { x: 0.9, y: 0.7, w: 0.5, h: 0.2 } }),
    );
    expect(outOfBoundsSafe.x).toBe(0);
    expect(outOfBoundsSafe.w).toBe(1);
    expect(outOfBoundsSafe.y).toBeCloseTo(0.835);
    expect(outOfBoundsSafe.h).toBeCloseTo(0.13);

    const edgeSafe = anchorToBandRoi(
      makeAnchor(1, { vlm_safe_roi: { x: 0.5, y: 0.8, w: 0.5, h: 0.1 } }),
    );
    expect(edgeSafe).toEqual({ x: 0.5, y: 0.8, w: 0.5, h: 0.1 });

    const tiny = anchorToBandRoi(makeAnchor(1, { cy: 0.2, height: 0.01 }));
    expect(tiny.x).toBe(0);
    expect(tiny.w).toBe(1);
    expect(tiny.h).toBeCloseTo(0.02);
    expect(tiny.y).toBeCloseTo(0.19);

    const fallback = anchorToBandRoi(makeAnchor(1, { cy: Number.NaN, height: Infinity }));
    expect(fallback.y).toBeCloseTo(0.861);
    expect(fallback.h).toBeCloseTo(0.078);
  });

  it("normalizeRegions / copyRegions 深拷贝残留 anchor 与 vlm_safe_roi", () => {
    const anchor = makeAnchor(1, {
      vlm_safe_roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 },
    });
    const region = createAnchorRegion(anchor, 1);
    expect(region.anchor).not.toBe(anchor);
    expect(region.anchor!.vlm_safe_roi).not.toBe(anchor.vlm_safe_roi);

    anchor.vlm_safe_roi!.x = 0.5;
    expect(region.anchor!.vlm_safe_roi!.x).toBe(0.1);

    const normalized = normalizeRegions([region]);
    expect(normalized[0].anchor).not.toBe(region.anchor);
    expect(normalized[0].anchor!.vlm_safe_roi).not.toBe(region.anchor!.vlm_safe_roi);
    expect(normalized[0].anchor).toEqual(region.anchor);
    normalized[0].anchor!.vlm_safe_roi!.x = 0.9;
    expect(region.anchor!.vlm_safe_roi!.x).toBe(0.1);

    const copies = copyRegions([region]);
    expect(copies[0].anchor).not.toBe(region.anchor);
    expect(copies[0].anchor!.vlm_safe_roi).not.toBe(region.anchor!.vlm_safe_roi);
    expect(copies[0].anchor).toEqual(region.anchor);
    copies[0].anchor!.vlm_safe_roi!.h = 0.5;
    expect(region.anchor!.vlm_safe_roi!.h).toBe(0.1);
  });
});

describe("regions 旧工程/旧状态无损迁移", () => {
  it("selectionMode=anchor：anchorLines 无损映射为锚点区域并截断至 6 个", () => {
    const lines = Array.from({ length: 8 }, (_, index) =>
      makeAnchor(index + 1, { cy: 0.1 + index * 0.1, height: 0.05 }),
    );
    const migrated = migrateLegacySelectionToMixedRegions({
      selectionMode: "anchor",
      anchorLines: lines,
    });
    expect(migrated).toHaveLength(MAX_REGIONS);
    expect(migrated.map((region) => region.slot)).toEqual([1, 2, 3, 4, 5, 6]);
    expect(migrated.every(isAnchorRegion)).toBe(true);
    expect(migrated.map((region) => region.id)).toEqual([
      "anchor-1",
      "anchor-2",
      "anchor-3",
      "anchor-4",
      "anchor-5",
      "anchor-6",
    ]);
    expect(migrated[1].anchor!.id).toBe(2);
    expect(migrated[1].anchor!.cy).toBeCloseTo(0.2);
  });

  it("selectionMode=box：保留纯 box 区域并清除残留 anchor 字段", () => {
    const anchorRegion = createAnchorRegion(makeAnchor(1), 1);
    const boxRegion = createRegion({
      id: "box-2",
      slot: 2,
      roi: { x: 0.1, y: 0.7, w: 0.8, h: 0.1 },
    });
    const migrated = migrateLegacySelectionToMixedRegions({
      selectionMode: "box",
      regions: [anchorRegion, boxRegion],
    });
    expect(migrated).toHaveLength(2);
    expect(migrated.map((region) => region.slot)).toEqual([1, 2]);
    expect(migrated.every(isBoxRegion)).toBe(true);
    expect(migrated.every((region) => !("anchor" in region))).toBe(true);
    expect(anchorRegion.anchor).toBeDefined();
  });

  it("未指定模式且已有混合区域：保留 anchor/box 并规范化槽位上限", () => {
    const boxRegion = createRegion({
      id: "box-1",
      slot: 1,
      roi: { x: 0.1, y: 0.7, w: 0.8, h: 0.1 },
    });
    const anchorRegion = createAnchorRegion(makeAnchor(2), 2);
    const duplicate = createRegion({ id: "dup", slot: 2, roi: DEFAULT_REGION_ROI });
    const migrated = migrateLegacySelectionToMixedRegions({
      regions: [anchorRegion, duplicate, boxRegion],
    });
    expect(migrated).toHaveLength(2);
    expect(migrated.map((region) => region.id)).toEqual(["box-1", "anchor-2"]);
    expect(migrated.map(getRegionKind)).toEqual(["box", "anchor"]);
    expect(migrated[1].anchor).toEqual(anchorRegion.anchor);
    expect(migrated[1].anchor).not.toBe(anchorRegion.anchor);
  });

  it("未指定模式且重复 ID 的 anchorLines 与 box 合并：保留全部 3 项且 region.id / anchor.id 唯一", () => {
    const box = createRegion({
      id: "box-1",
      slot: 1,
      roi: { x: 0.1, y: 0.7, w: 0.8, h: 0.1 },
    });
    const migrated = migrateLegacySelectionToMixedRegions({
      regions: [box],
      anchorLines: [
        makeAnchor(1, { cy: 0.2, height: 0.08 }),
        makeAnchor(1, { cy: 0.8, height: 0.08 }),
      ],
    });
    expect(migrated).toHaveLength(3);
    expect(migrated.map((region) => region.slot)).toEqual([1, 2, 3]);
    expect(new Set(migrated.map((region) => region.id)).size).toBe(3);
    const anchors = migrated.filter(isAnchorRegion);
    expect(anchors).toHaveLength(2);
    expect(new Set(anchors.map((region) => region.anchor!.id)).size).toBe(2);
  });

  it("未指定模式且同时存在 anchorLines 与 regions：重复 id 锚点行不跳过并重分配唯一 id，总上限 6", () => {
    const box = createRegion({ id: "box-1", slot: 1, roi: DEFAULT_REGION_ROI });
    const existingAnchor = createAnchorRegion(makeAnchor(1), 2);
    const lines = [makeAnchor(1), makeAnchor(2), makeAnchor(3), makeAnchor(4), makeAnchor(5)];
    const migrated = migrateLegacySelectionToMixedRegions({
      regions: [existingAnchor, box],
      anchorLines: lines,
    });
    expect(migrated).toHaveLength(MAX_REGIONS);
    expect(migrated.map((region) => region.slot)).toEqual([1, 2, 3, 4, 5, 6]);
    expect(migrated.map(getRegionKind)).toEqual(["box", "anchor", "anchor", "anchor", "anchor", "anchor"]);
    expect(new Set(migrated.map((region) => region.id)).size).toBe(MAX_REGIONS);
    const anchorIds = migrated
      .filter(isAnchorRegion)
      .map((region) => region.anchor!.id);
    expect(new Set(anchorIds).size).toBe(5);
    expect(migrated[0].id).toBe("box-1");
    expect(migrated[1].id).toBe("anchor-1");
    expect(migrated[2].id).toBe("anchor-1-2");

    const onlyAnchors = migrateLegacySelectionToMixedRegions({ anchorLines: [makeAnchor(7)] });
    expect(onlyAnchors).toHaveLength(1);
    expect(getRegionKind(onlyAnchors[0])).toBe("anchor");
    expect(migrateLegacySelectionToMixedRegions({})).toEqual([]);
  });

  it("重复 id 的锚点/区域迁移后产出 id 仍唯一", () => {
    const duplicateAnchors = migrateLegacySelectionToMixedRegions({
      selectionMode: "anchor",
      anchorLines: [makeAnchor(1), makeAnchor(1), makeAnchor(2)],
    });
    expect(duplicateAnchors).toHaveLength(3);
    expect(new Set(duplicateAnchors.map((region) => region.id)).size).toBe(3);

    const duplicateRegions = migrateLegacySelectionToMixedRegions({
      regions: [
        createRegion({ id: "same", slot: 1, roi: DEFAULT_REGION_ROI }),
        createRegion({ id: "same", slot: 2, roi: DEFAULT_REGION_ROI }),
      ],
    });
    expect(duplicateRegions).toHaveLength(2);
    expect(new Set(duplicateRegions.map((region) => region.id)).size).toBe(2);
  });

  it("重复 anchor.id 的旧锚点迁移保留两行且 anchor.id 互不重复", () => {
    const migrated = migrateLegacySelectionToMixedRegions({
      anchorLines: [
        {
          id: 1,
          cx: 0.5,
          cy: 0.2,
          height: 0.08,
          dedup_expand_x: 0.1,
          dedup_expand_y: 0,
        },
        {
          id: 1,
          cx: 0.5,
          cy: 0.8,
          height: 0.08,
          dedup_expand_x: 0.1,
          dedup_expand_y: 0,
        },
      ],
    });
    expect(migrated).toHaveLength(2);
    expect(migrated.every(isAnchorRegion)).toBe(true);
    expect(new Set(migrated.map((region) => region.id)).size).toBe(2);
    const anchorIds = migrated.map((region) => region.anchor!.id);
    expect(new Set(anchorIds).size).toBe(2);
    for (const anchorId of anchorIds) {
      expect(Number.isInteger(anchorId)).toBe(true);
      expect(anchorId).toBeGreaterThanOrEqual(1);
      expect(anchorId).toBeLessThanOrEqual(0xffffffff);
    }
    expect([...anchorIds].sort((a, b) => a - b)).toEqual([1, 2]);
  });

  it("未指定模式合并时过滤非法旧锚点，不占槽也不静默变成幽灵 box", () => {
    const boxes = [1, 2, 3, 4, 5].map((slot) =>
      createRegion({
        id: `box-${slot}`,
        slot: slot as 1 | 2 | 3 | 4 | 5,
        roi: { x: 0.05 + slot * 0.01, y: 0.2, w: 0.5, h: 0.1 },
      }),
    );

    const firstLines = [makeAnchor(0, { cy: 0.8 }), makeAnchor(7, { cy: 0.6 })];
    const firstInput = structuredClone(firstLines);
    const first = migrateLegacySelectionToMixedRegions({
      regions: boxes,
      anchorLines: firstLines,
    });
    expect(first).toHaveLength(MAX_REGIONS);
    expect(
      first.filter((region) => !isAnchorRegion(region)).map((region) => region.id),
    ).toEqual(boxes.map((region) => region.id));
    const firstAnchors = first.filter(isAnchorRegion);
    expect(firstAnchors).toHaveLength(1);
    expect(firstAnchors[0].anchor!.id).toBe(7);
    expect(firstAnchors[0].slot).toBe(6);
    expect(
      first.every(
        (region) =>
          region.anchor === undefined || isValidRegionAnchor(region.anchor),
      ),
    ).toBe(true);
    expect(firstLines).toEqual(firstInput);

    const fourBoxes = boxes.slice(0, 4);
    const secondLines = [
      makeAnchor(6, { cy: 0.5, height: 0 }),
      makeAnchor(7, { cy: 0.2, height: 0.08 }),
      makeAnchor(7, { cy: 0.8, height: 0.08 }),
    ];
    const secondInput = structuredClone(secondLines);
    const second = migrateLegacySelectionToMixedRegions({
      regions: fourBoxes,
      anchorLines: secondLines,
    });
    expect(second).toHaveLength(MAX_REGIONS);
    expect(
      second.filter((region) => !isAnchorRegion(region)).map((region) => region.id),
    ).toEqual(fourBoxes.map((region) => region.id));
    const secondAnchors = second.filter(isAnchorRegion);
    expect(secondAnchors).toHaveLength(2);
    expect(new Set(second.map((region) => region.id)).size).toBe(MAX_REGIONS);
    expect(new Set(secondAnchors.map((region) => region.anchor!.id)).size).toBe(2);
    const anchorIds = secondAnchors.map((region) => region.anchor!.id);
    expect(anchorIds).toContain(7);
    for (const anchorId of anchorIds) {
      expect(Number.isInteger(anchorId)).toBe(true);
      expect(anchorId).toBeGreaterThanOrEqual(1);
      expect(anchorId).toBeLessThanOrEqual(0xffffffff);
    }
    expect(secondLines).toEqual(secondInput);
  });

  it("normalizeRegions 规范化重复 anchor.id 的混合区域并保留两行", () => {
    const normalized = normalizeRegions([
      createAnchorRegion(makeAnchor(1, { cy: 0.2, height: 0.08 }), 1, { id: "row-1" }),
      createAnchorRegion(makeAnchor(1, { cy: 0.8, height: 0.08 }), 2, { id: "row-2" }),
    ]);
    expect(normalized).toHaveLength(2);
    expect(normalized.every(isAnchorRegion)).toBe(true);
    expect(new Set(normalized.map((region) => region.id)).size).toBe(2);
    const anchorIds = normalized.map((region) => region.anchor!.id);
    expect(new Set(anchorIds).size).toBe(2);
    for (const anchorId of anchorIds) {
      expect(Number.isInteger(anchorId)).toBe(true);
      expect(anchorId).toBeGreaterThanOrEqual(1);
      expect(anchorId).toBeLessThanOrEqual(0xffffffff);
    }
    expect([...anchorIds].sort((a, b) => a - b)).toEqual([1, 2]);
  });
});

describe("regions 锚点严格运行时守卫", () => {
  it("normalizeRegions / copyRegions / getRegionKind 清除非法 anchor 并判为 box", () => {
    const validBox = createRegion({
      id: "box-1",
      slot: 1,
      roi: { x: 0.1, y: 0.7, w: 0.8, h: 0.1 },
    });
    const invalidAnchors: unknown[] = [
      "bad",
      null,
      {},
      { id: 1, cx: 0.5, cy: 0.9 },
      { id: 1, cx: 0.5, cy: Number.NaN, height: 0.1 },
      { id: Number.POSITIVE_INFINITY, cx: 0.5, cy: 0.9, height: 0.1 },
      { id: 1, cx: 0.5, cy: 0.9, height: 0 },
      { id: 1, cx: 0.5, cy: 0.9, height: 0.1, vlm_safe_roi: "bad" },
    ];
    for (const badAnchor of invalidAnchors) {
      const region = { ...validBox, anchor: badAnchor } as unknown as SubtitleRegion;
      const normalized = normalizeRegions([region]);
      expect(normalized).toHaveLength(1);
      expect(normalized[0].anchor).toBeUndefined();
      expect(getRegionKind(normalized[0])).toBe("box");
      expect(getRegionKind(region)).toBe("box");

      const copies = copyRegions([region]);
      expect(copies[0].anchor).toBeUndefined();
      expect(getRegionKind(copies[0])).toBe("box");
    }
  });

  it("id 超出 0xffffffff 或 vlm_safe_roi 越界时拒绝，边界值仍合法", () => {
    const base = { ...makeAnchor(1, { cy: 0.9, height: 0.1 }) };
    const overMaxId = { ...base, id: 4294967296 };
    const maxId = { ...base, id: 4294967295 };
    expect(isValidRegionAnchor(overMaxId)).toBe(false);
    expect(isValidRegionAnchor(maxId)).toBe(true);
    expect(getRegionKind({ anchor: overMaxId })).toBe("box");

    const overIdRegion = { ...make(1), anchor: overMaxId } as SubtitleRegion;
    const normalizedOverId = normalizeRegions([overIdRegion]);
    expect(normalizedOverId[0].anchor).toBeUndefined();
    expect(getRegionKind(normalizedOverId[0])).toBe("box");
    expect(copyRegions([overIdRegion])[0].anchor).toBeUndefined();
    const createdOverId = createAnchorRegion(overMaxId, 1);
    expect(createdOverId.anchor).toBeUndefined();
    expect(getRegionKind(createdOverId)).toBe("box");

    const validMaxId = createAnchorRegion(maxId, 1);
    expect(validMaxId.anchor).toEqual(maxId);
    expect(getRegionKind(validMaxId)).toBe("anchor");

    const outSafe = { ...base, vlm_safe_roi: { x: 0.9, y: 0.8, w: 0.5, h: 0.1 } };
    const edgeSafe = { ...base, vlm_safe_roi: { x: 0.5, y: 0.8, w: 0.5, h: 0.1 } };
    expect(isValidRegionAnchor(outSafe)).toBe(false);
    expect(isValidRegionAnchor(edgeSafe)).toBe(true);
    expect(getRegionKind({ anchor: outSafe })).toBe("box");

    const outSafeRegion = { ...make(1), anchor: outSafe } as SubtitleRegion;
    const normalizedOutSafe = normalizeRegions([outSafeRegion]);
    expect(normalizedOutSafe[0].anchor).toBeUndefined();
    expect(getRegionKind(normalizedOutSafe[0])).toBe("box");
    expect(copyRegions([outSafeRegion])[0].anchor).toBeUndefined();
    const createdOutSafe = createAnchorRegion(outSafe, 1);
    expect(createdOutSafe.anchor).toBeUndefined();
    expect(getRegionKind(createdOutSafe)).toBe("box");

    const createdEdgeSafe = createAnchorRegion(edgeSafe, 1);
    expect(createdEdgeSafe.anchor).toEqual(edgeSafe);
    expect(createdEdgeSafe.anchor!.vlm_safe_roi).not.toBe(edgeSafe.vlm_safe_roi);
    expect(getRegionKind(createdEdgeSafe)).toBe("anchor");
    expect(anchorToBandRoi(edgeSafe)).toEqual({ x: 0.5, y: 0.8, w: 0.5, h: 0.1 });

    const fallbackOutSafe = anchorToBandRoi(outSafe);
    expect(fallbackOutSafe.x).toBe(0);
    expect(fallbackOutSafe.w).toBe(1);
    expect(fallbackOutSafe.y).toBeCloseTo(0.835);
    expect(fallbackOutSafe.h).toBeCloseTo(0.13);
  });

  it("合法 anchor 在规范化和复制后保持 anchor 类型与深拷贝", () => {
    const anchor = makeAnchor(1, {
      cy: 0.2,
      height: 0.01,
      vlm_safe_roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 },
    });
    const region = { ...make(1), anchor };
    const normalized = normalizeRegions([region]);
    expect(normalized[0].anchor).toEqual(anchor);
    expect(getRegionKind(normalized[0])).toBe("anchor");
    expect(normalized[0].anchor).not.toBe(anchor);
  });

  it("anchors 字段为严格类型，禁止赋入字符串或缺少必填字段的对象", () => {
    const compileCheck = (region: SubtitleRegion) => {
      // @ts-expect-error anchor 不接受字符串
      region.anchor = "bad";
      // @ts-expect-error 缺少必填锚点字段
      region.anchor = { id: 1, cx: 0.5, cy: 0.9 };
    };
    expect(typeof compileCheck).toBe("function");
  });
});

describe("regions 编辑期重叠检测（IoU > 0.5）", () => {
  it("computeRoiIoU 覆盖包含、分离、边缘相切、恰好 0.5 与非法 ROI", () => {
    expect(
      computeRoiIoU(
        { x: 0, y: 0, w: 0.5, h: 0.5 },
        { x: 0, y: 0, w: 0.5, h: 0.5 },
      ),
    ).toBe(1);
    expect(
      computeRoiIoU(
        { x: 0, y: 0, w: 0.5, h: 0.5 },
        { x: 0.5, y: 0, w: 0.5, h: 0.5 },
      ),
    ).toBe(0);
    expect(
      computeRoiIoU(
        { x: 0, y: 0, w: 0.5, h: 0.5 },
        { x: 0.6, y: 0, w: 0.4, h: 0.5 },
      ),
    ).toBe(0);
    expect(
      computeRoiIoU(
        { x: 0, y: 0, w: 1, h: 1 },
        { x: 0, y: 0.5, w: 1, h: 0.5 },
      ),
    ).toBe(0.5);
    expect(
      computeRoiIoU(
        { x: 0, y: 0, w: 0, h: 0.5 },
        { x: 0, y: 0, w: 0.5, h: 0.5 },
      ),
    ).toBe(0);
  });

  it("仅 IoU 严格大于阈值才告警：恰好 0.5 不告警，>0.5 告警", () => {
    expect(REGION_OVERLAP_IOU_THRESHOLD).toBe(0.5);
    const exact = [
      createRegion({ id: "a", slot: 1, roi: { x: 0, y: 0, w: 1, h: 1 } }),
      createRegion({ id: "b", slot: 2, roi: { x: 0, y: 0.5, w: 1, h: 0.5 } }),
    ];
    expect(findOverlappingRegions(exact)).toEqual([]);
    const belowThreshold = findOverlappingRegions(exact, 0.49);
    expect(belowThreshold).toHaveLength(1);
    expect(belowThreshold[0].iou).toBe(0.5);

    const overlap = [
      createRegion({ id: "a", slot: 1, roi: { x: 0, y: 0, w: 1, h: 1 } }),
      createRegion({ id: "b", slot: 2, roi: { x: 0, y: 0.25, w: 1, h: 0.75 } }),
    ];
    const warnings = findOverlappingRegions(overlap);
    expect(warnings).toEqual([
      { regionAId: "a", regionBId: "b", slotA: 1, slotB: 2, iou: 0.75 },
    ]);
  });

  it("probeRoisById 有效时覆盖区域 ROI，无效时回退 region.roi", () => {
    const regions = [
      createRegion({ id: "bottom", slot: 1, roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 } }),
      createRegion({ id: "top", slot: 2, roi: { x: 0.1, y: 0.05, w: 0.8, h: 0.1 } }),
    ];
    expect(findOverlappingRegions(regions)).toEqual([]);

    const withProbe = findOverlappingRegions(regions, undefined, {
      bottom: { x: 0.1, y: 0.05, w: 0.8, h: 0.1 },
    });
    expect(withProbe).toHaveLength(1);
    expect(withProbe[0]).toMatchObject({
      regionAId: "bottom",
      regionBId: "top",
      slotA: 1,
      slotB: 2,
    });
    expect(withProbe[0].iou).toBe(1);

    const invalidProbe = findOverlappingRegions(regions, undefined, {
      top: { x: 0, y: 0, w: 0, h: 0 },
    });
    expect(invalidProbe).toEqual([]);

    const overlapping = [
      createRegion({ id: "a", slot: 1, roi: { x: 0, y: 0, w: 1, h: 1 } }),
      createRegion({ id: "b", slot: 2, roi: { x: 0, y: 0, w: 1, h: 1 } }),
    ];
    expect(
      findOverlappingRegions(overlapping, undefined, {
        a: { x: 0, y: 0, w: 0, h: 0 },
      }),
    ).toHaveLength(1);
  });

  it("跳过无效宽度/高度 ROI，并按 (slotA, slotB) 稳定排序", () => {
    const regions = [
      createRegion({ id: "s3", slot: 3, roi: { x: 0, y: 0, w: 1, h: 1 } }),
      createRegion({ id: "zero", slot: 4, roi: { x: 0, y: 0, w: 0, h: 0.5 } }),
      createRegion({ id: "s1", slot: 1, roi: { x: 0, y: 0, w: 1, h: 1 } }),
      createRegion({ id: "s2", slot: 2, roi: { x: 0, y: 0, w: 1, h: 1 } }),
    ];
    const warnings = findOverlappingRegions(regions);
    expect(warnings.map((warning) => [warning.slotA, warning.slotB])).toEqual([
      [1, 2],
      [1, 3],
      [2, 3],
    ]);
    expect(warnings.map((warning) => warning.regionAId)).toEqual(["s1", "s1", "s2"]);
    expect(warnings.every((warning) => warning.iou === 1)).toBe(true);
  });
});
