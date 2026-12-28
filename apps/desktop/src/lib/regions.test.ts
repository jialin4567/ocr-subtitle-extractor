import { describe, expect, it } from "vitest";

import type { SubtitleAnchorLineDto } from "../ipc/types";
import {
  DEFAULT_AUTO_MAX_REGIONS,
  DEFAULT_REGION_ROI,
  MAX_REGION_NAME_CHARS,
  MAX_REGIONS,
  MAX_STYLE_RULE_CHARS,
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
  isValidRegionName,
  migrateLegacySelectionToMixedRegions,
  newRegionId,
  nextFreeSlot,
  normalizeRegionName,
  normalizeRegionRole,
  normalizeRegions,
  normalizeStyleRule,
  regionCanvasBadgeLabel,
  regionColor,
  regionLabel,
  regionPalette,
  regionRoleLabel,
  regionRoleShortLabel,
  regionsFromLegacy,
  regionsToLegacy,
  roiOverlapRatio,
  sortRegions,
  type RegionRole,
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

describe("regions 角色与自定义名称", () => {
  const ROI = { x: 0.05, y: 0.8, w: 0.9, h: 0.1 };

  it("合法角色原样返回，其余归一为 general，标签映射对齐后端", () => {
    expect(MAX_REGION_NAME_CHARS).toBe(32);
    for (const role of ["general", "dialogue", "note", "ost"] as const) {
      expect(normalizeRegionRole(role)).toBe(role);
    }
    for (const bad of [undefined, null, "", "unknown", "DIALOGUE", 1, {}]) {
      expect(normalizeRegionRole(bad)).toBe("general");
    }

    expect(regionRoleLabel("general")).toBe("通用");
    expect(regionRoleLabel(undefined)).toBe("通用");
    expect(regionRoleLabel("dialogue")).toBe("主对白");
    expect(regionRoleLabel("note")).toBe("注释字幕");
    expect(regionRoleLabel("ost")).toBe("OST 歌词");

    expect(regionRoleShortLabel("general")).toBeUndefined();
    expect(regionRoleShortLabel(undefined)).toBeUndefined();
    expect(regionRoleShortLabel("dialogue")).toBe("主对白");
    expect(regionRoleShortLabel("note")).toBe("注释");
    expect(regionRoleShortLabel("ost")).toBe("OST");
  });

  it("normalizeRegionName 去首尾空白，空串与纯空白归一为 undefined", () => {
    expect(normalizeRegionName("  场景注释  ")).toBe("场景注释");
    expect(normalizeRegionName("  \r\n\t ")).toBeUndefined();
    expect(normalizeRegionName("")).toBeUndefined();
    expect(normalizeRegionName(undefined)).toBeUndefined();
  });

  it("normalizeRegionName 按 Unicode White_Space 裁剪并保留 U+FEFF，isValidRegionName 校验 32 标量值上限", () => {
    expect(normalizeRegionName("\u0085场景\u0085")).toBe("场景");
    expect(normalizeRegionName("\uFEFF")).toBe("\uFEFF");
    expect(normalizeRegionName("\u00A0\u3000场景\u202F\u2028")).toBe("场景");
    expect(normalizeRegionName("\uFEFF 场景 \uFEFF")).toBe("\uFEFF 场景 \uFEFF");

    expect(isValidRegionName(undefined)).toBe(true);
    expect(isValidRegionName("   ")).toBe(true);
    expect(isValidRegionName("字".repeat(MAX_REGION_NAME_CHARS))).toBe(true);
    expect(isValidRegionName("😀".repeat(MAX_REGION_NAME_CHARS))).toBe(true);
    expect(isValidRegionName(`  ${"😀".repeat(MAX_REGION_NAME_CHARS)}  `)).toBe(true);
    expect(isValidRegionName("字".repeat(MAX_REGION_NAME_CHARS + 1))).toBe(false);
    expect(isValidRegionName("😀".repeat(MAX_REGION_NAME_CHARS + 1))).toBe(false);
    expect(isValidRegionName(`  ${"😀".repeat(MAX_REGION_NAME_CHARS + 1)}  `)).toBe(false);
  });

  it("regionCanvasBadgeLabel 优先级：自定义名称 > 角色短标签 > 槽位", () => {
    expect(regionCanvasBadgeLabel({ slot: 1, role: undefined, name: undefined })).toBe("框1");
    expect(regionCanvasBadgeLabel({ slot: 2, role: "general", name: "   " })).toBe("框2");
    expect(regionCanvasBadgeLabel({ slot: 3, role: "dialogue" })).toBe("框3 · 主对白");
    expect(regionCanvasBadgeLabel({ slot: 4, role: "note", name: "" })).toBe("框4 · 注释");
    expect(regionCanvasBadgeLabel({ slot: 5, role: "ost", name: null as never })).toBe(
      "框5 · OST",
    );
    expect(regionCanvasBadgeLabel({ slot: 6, role: "note", name: "  场景  " })).toBe(
      "框6 · 场景",
    );
    expect(regionCanvasBadgeLabel({ slot: 1, role: "general", name: "通用框" })).toBe(
      "框1 · 通用框",
    );
  });

  it("createRegion 规范化 role/name，createAnchorRegion 默认主对白且允许显式覆盖", () => {
    const box = createRegion({ slot: 1, roi: ROI });
    expect(box.role).toBeUndefined();
    expect(box.name).toBeUndefined();

    const named = createRegion({
      slot: 2,
      roi: ROI,
      role: "note",
      name: "  场景注释  ",
    });
    expect(named.role).toBe("note");
    expect(named.name).toBe("场景注释");

    const blank = createRegion({ slot: 3, roi: ROI, name: "  \r\n " });
    expect(blank.name).toBeUndefined();
    expect("name" in blank).toBe(false);

    const invalidRole = createRegion({ slot: 4, roi: ROI, role: "bad" as RegionRole });
    expect(invalidRole.role).toBe("general");

    const anchor = createAnchorRegion(makeAnchor(1), 1);
    expect(anchor.role).toBe("dialogue");
    expect(anchor.name).toBeUndefined();

    const generalAnchor = createAnchorRegion(makeAnchor(2), 2, {
      role: "general",
      name: "  通用锚点  ",
    });
    expect(generalAnchor.role).toBe("general");
    expect(generalAnchor.name).toBe("通用锚点");
  });

  it("normalizeRegions / copyRegions 归一化并保留 role 与 name，包括 resumed general 锚点", () => {
    const resumed = createAnchorRegion(makeAnchor(1), 1, {
      role: "general",
      name: "  保留我  ",
    });
    const normalized = normalizeRegions([resumed]);
    expect(normalized[0].role).toBe("general");
    expect(normalized[0].name).toBe("保留我");

    const raw = {
      ...createRegion({ slot: 2, roi: ROI }),
      role: "ost" as const,
      name: "  OST 名称 ",
    };
    const copied = copyRegions([resumed, raw]);
    const copiedAnchor = copied.find((region) => region.slot === 1)!;
    const copiedBox = copied.find((region) => region.slot === 2)!;
    expect(copiedAnchor.role).toBe("general");
    expect(copiedAnchor.name).toBe("保留我");
    expect(copiedBox.role).toBe("ost");
    expect(copiedBox.name).toBe("OST 名称");

    const cleared = normalizeRegions([{ ...raw, name: "   " }]);
    expect(cleared[0].name).toBeUndefined();
    expect("name" in cleared[0]).toBe(false);
    expect(cleared[0].role).toBe("ost");

    const invalid = normalizeRegions([{ ...raw, role: "bad" as RegionRole }]);
    expect(invalid[0].role).toBe("general");
  });
});

describe("regions 样式规则规范化（对齐 Rust normalize_style_rule）", () => {
  it("空值与纯空白归一为 undefined", () => {
    expect(MAX_STYLE_RULE_CHARS).toBe(500);
    expect(normalizeStyleRule(undefined)).toEqual({ value: undefined });
    expect(normalizeStyleRule(null)).toEqual({ value: undefined });
    expect(normalizeStyleRule("")).toEqual({ value: undefined });
    expect(normalizeStyleRule("   \r\n  ")).toEqual({ value: undefined });
  });

  it("统一 CRLF/CR，清理每行行尾空白并整体 trim，保留内部空格与换行", () => {
    const raw = "  第一行  \r\n第二  行   \r第三行\n\n";
    expect(normalizeStyleRule(raw)).toEqual({
      value: "第一行\n第二  行\n第三行",
    });

    expect(normalizeStyleRule(' 花体 "连笔" \n 阴影 ')).toEqual({
      value: '花体 "连笔"\n 阴影',
    });
  });

  it("trim 前拒绝控制字符与双向控制符", () => {
    for (const bad of [
      "\0abc",
      "abc\0",
      " \0 ",
      " \t ",
      "a\tb",
      "a\u0007b",
      "a\u007fb",
      "前缀'\u202E反转",
      "a\u2066b",
      "\u061Cabc",
      "abc\u200E",
      "abc\u200F",
      "\u2069abc",
      "\u2060abc",
      "行一\r\n第\u202A二行",
    ]) {
      const result = normalizeStyleRule(bad);
      expect(result.value).toBeUndefined();
      expect(result.error).toContain("控制字符");
    }
  });

  it("拒绝零宽空格与 BOM，但不误拦 ZWNJ/ZWJ", () => {
    const zwsp = normalizeStyleRule(" \u200B\r\n ");
    expect(zwsp.value).toBeUndefined();
    expect(zwsp.error).toContain("U+200B");

    const bom = normalizeStyleRule("白色字芯\uFEFF、黑色描边");
    expect(bom.value).toBeUndefined();
    expect(bom.error).toContain("U+FEFF");

    const joined = "白色字芯\u200C\u200D描边";
    expect(normalizeStyleRule(joined)).toEqual({ value: joined });
  });

  it("拒绝孤立 UTF-16 代理项，配对补充平面字符按标量值通过", () => {
    for (const bad of ["\uD800", "\uDC00", "  \uD800  ", "a\uDFFFb"]) {
      const result = normalizeStyleRule(bad);
      expect(result.value).toBeUndefined();
      expect(result.error).toBeTruthy();
    }
    const high = normalizeStyleRule("\uD800");
    expect(high.error).toContain("U+D800");
    const low = normalizeStyleRule("\uDC00");
    expect(low.error).toContain("U+DC00");

    const okEmoji = "😀".repeat(MAX_STYLE_RULE_CHARS);
    expect(normalizeStyleRule(okEmoji)).toEqual({ value: okEmoji });
    const tooLongEmoji = normalizeStyleRule("😀".repeat(MAX_STYLE_RULE_CHARS + 1));
    expect(tooLongEmoji.value).toBeUndefined();
    expect(tooLongEmoji.error).toContain("501");
  });

  it("按 Unicode 标量值校验 500/501 边界（汉字与 Emoji）", () => {
    const okHan = "字".repeat(MAX_STYLE_RULE_CHARS);
    expect(normalizeStyleRule(okHan)).toEqual({ value: okHan });
    expect(normalizeStyleRule(` ${okHan} `)).toEqual({ value: okHan });

    const tooLongHan = normalizeStyleRule("字".repeat(MAX_STYLE_RULE_CHARS + 1));
    expect(tooLongHan.value).toBeUndefined();
    expect(tooLongHan.error).toContain("500");
    expect(tooLongHan.error).toContain("501");

    // Emoji 在 JS 中占 2 个 UTF-16 code unit，但只计 1 个 Unicode 标量值。
    const okEmoji = "😀".repeat(MAX_STYLE_RULE_CHARS);
    expect(normalizeStyleRule(okEmoji)).toEqual({ value: okEmoji });
    const tooLongEmoji = normalizeStyleRule("😀".repeat(MAX_STYLE_RULE_CHARS + 1));
    expect(tooLongEmoji.value).toBeUndefined();
    expect(tooLongEmoji.error).toContain("501");
  });
});

describe("regions 区域 styleRule 透传与保留", () => {
  const ROI = { x: 0.05, y: 0.8, w: 0.9, h: 0.1 };

  it("createRegion 保留并规范化 styleRule，空白归一为 undefined", () => {
    const withRule = createRegion({ slot: 1, roi: ROI, styleRule: "  忽略花体  " });
    expect(withRule.styleRule).toBe("忽略花体");

    const blank = createRegion({ slot: 2, roi: ROI, styleRule: "  \r\n  " });
    expect(blank.styleRule).toBeUndefined();
    expect("styleRule" in blank).toBe(false);

    const none = createRegion({ slot: 3, roi: ROI });
    expect(none.styleRule).toBeUndefined();
  });

  it("createAnchorRegion 通过 overrides 透传 styleRule", () => {
    const withRule = createAnchorRegion(makeAnchor(1), 1, {
      styleRule: "  仅保留手写花体\n",
    });
    expect(withRule.styleRule).toBe("仅保留手写花体");

    const blank = createAnchorRegion(makeAnchor(2), 2, { styleRule: "   " });
    expect(blank.styleRule).toBeUndefined();
  });

  it("normalizeRegions 完整保留 styleRule，并归一化空白/CRLF", () => {
    const region = createRegion({ slot: 1, roi: ROI });
    const normalized = normalizeRegions([
      { ...region, styleRule: "  第一行  \r\n第二行  " },
    ]);
    expect(normalized[0].styleRule).toBe("第一行\n第二行");

    const blank = normalizeRegions([{ ...region, styleRule: " \r\n " }]);
    expect(blank[0].styleRule).toBeUndefined();
  });

  it("copyRegions 完整保留 styleRule，复制体与源对象互不影响", () => {
    const source = createRegion({
      id: "src",
      slot: 1,
      roi: ROI,
      styleRule: "排除连笔花体",
    });
    const copies = copyRegions([source]);
    expect(copies[0].styleRule).toBe("排除连笔花体");
    copies[0].styleRule = "改后的规则";
    expect(source.styleRule).toBe("排除连笔花体");
  });

  it("migrateLegacySelectionToMixedRegions 保留既有区域的 styleRule", () => {
    const box = createRegion({
      id: "box-1",
      slot: 1,
      roi: ROI,
      styleRule: "  仅保留印刷体  ",
    });
    const anchorRegion = createAnchorRegion(makeAnchor(2), 2, {
      id: "anchor-2",
      styleRule: "排除手写花体",
    });

    const boxOnly = migrateLegacySelectionToMixedRegions({
      selectionMode: "box",
      regions: [box],
    });
    expect(boxOnly[0].styleRule).toBe("仅保留印刷体");

    const mixed = migrateLegacySelectionToMixedRegions({
      regions: [box, anchorRegion],
    });
    expect(mixed.map((region) => region.styleRule)).toEqual([
      "仅保留印刷体",
      "排除手写花体",
    ]);
  });

  it("非法 styleRule 原样保留，不静默降级为无规则", () => {
    const invalid = "花体\u0000";
    const created = createRegion({ slot: 1, roi: ROI, styleRule: invalid });
    expect(created.styleRule).toBe(invalid);

    const normalized = normalizeRegions([{ ...created, id: "r1" }]);
    expect(normalized[0].styleRule).toBe(invalid);

    const copied = copyRegions([{ ...created, id: "r1" }]);
    expect(copied[0].styleRule).toBe(invalid);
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

  it("regionsFromLegacy 仅将 styleRule 传给槽位 1，副框不继承", () => {
    const primaryOnly = regionsFromLegacy({
      roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.12 },
      dualRoi: false,
      primaryAlignment: "an2",
      secondaryAlignment: "an8",
      styleRule: "  排除花体\r\n ",
    });
    expect(primaryOnly).toHaveLength(1);
    expect(primaryOnly[0].slot).toBe(1);
    expect(primaryOnly[0].styleRule).toBe("排除花体");

    const dual = regionsFromLegacy({
      roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.12 },
      dualRoi: true,
      secondaryRoi: { x: 0.05, y: 0.04, w: 0.9, h: 0.1 },
      primaryAlignment: "an2",
      secondaryAlignment: "an8",
      styleRule: "排除花体",
    });
    expect(dual).toHaveLength(2);
    expect(dual[0].styleRule).toBe("排除花体");
    expect(dual[1].styleRule).toBeUndefined();

    const invalid = regionsFromLegacy({
      roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.12 },
      dualRoi: false,
      primaryAlignment: "an2",
      secondaryAlignment: "an8",
      styleRule: "花体\u0000",
    });
    expect(invalid[0].styleRule).toBe("花体\u0000");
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

  it("selectionMode=anchor：按唯一 anchor.id 继承已有锚点的 styleRule", () => {
    const existing = createAnchorRegion(makeAnchor(7, { cy: 0.2, height: 0.04 }), 1, {
      id: "old-anchor-7",
      styleRule: "  排除花体\r\n ",
    });
    const migrated = migrateLegacySelectionToMixedRegions({
      selectionMode: "anchor",
      anchorLines: [makeAnchor(7, { cy: 0.85, height: 0.08 })],
      regions: [existing],
    });
    expect(migrated).toHaveLength(1);
    expect(migrated[0].id).toBe("anchor-7");
    expect(migrated[0].anchor?.id).toBe(7);
    expect(migrated[0].anchor?.cy).toBeCloseTo(0.85);
    expect(migrated[0].styleRule).toBe("排除花体");

    const unrelated = migrateLegacySelectionToMixedRegions({
      selectionMode: "anchor",
      anchorLines: [makeAnchor(8)],
      regions: [existing],
    });
    expect(unrelated).toHaveLength(1);
    expect(unrelated[0].anchor?.id).toBe(8);
    expect(unrelated[0].styleRule).toBeUndefined();

    const duplicateMatch = migrateLegacySelectionToMixedRegions({
      selectionMode: "anchor",
      anchorLines: [makeAnchor(7)],
      regions: [
        createAnchorRegion(makeAnchor(7), 1, { id: "dup-a", styleRule: "规则A" }),
        createAnchorRegion(makeAnchor(7), 2, { id: "dup-b", styleRule: "规则B" }),
      ],
    });
    expect(duplicateMatch).toHaveLength(1);
    expect(duplicateMatch[0].anchor?.id).toBe(7);
    expect(duplicateMatch[0].styleRule).toBeUndefined();
  });

  it("selectionMode=anchor：目标 anchorLines 重复 id 时两侧均不继承规则", () => {
    const existing = createAnchorRegion(makeAnchor(7, { cy: 0.2, height: 0.04 }), 1, {
      id: "old-anchor-7",
      styleRule: "排除花体",
    });

    const duplicatedTarget = migrateLegacySelectionToMixedRegions({
      selectionMode: "anchor",
      anchorLines: [
        makeAnchor(7, { cy: 0.2, height: 0.04 }),
        makeAnchor(7, { cy: 0.85, height: 0.08 }),
      ],
      regions: [existing],
    });
    expect(duplicatedTarget).toHaveLength(2);
    expect(duplicatedTarget.every(isAnchorRegion)).toBe(true);
    expect(new Set(duplicatedTarget.map((region) => region.anchor!.id)).size).toBe(2);
    expect(duplicatedTarget[0].anchor?.cy).toBeCloseTo(0.2);
    expect(duplicatedTarget[1].anchor?.cy).toBeCloseTo(0.85);
    expect(duplicatedTarget[0].slot).toBe(1);
    expect(duplicatedTarget[1].slot).toBe(2);
    expect(duplicatedTarget[0].id).toBe("anchor-7");
    expect(duplicatedTarget[1].id).toBe("anchor-7-2");
    expect(duplicatedTarget[0].styleRule).toBeUndefined();
    expect(duplicatedTarget[1].styleRule).toBeUndefined();

    const distinctTarget = migrateLegacySelectionToMixedRegions({
      selectionMode: "anchor",
      anchorLines: [
        makeAnchor(7, { cy: 0.2, height: 0.04 }),
        makeAnchor(8, { cy: 0.85, height: 0.08 }),
      ],
      regions: [existing],
    });
    expect(distinctTarget).toHaveLength(2);
    expect(distinctTarget[0].anchor?.id).toBe(7);
    expect(distinctTarget[0].styleRule).toBe("排除花体");
    expect(distinctTarget[1].anchor?.id).toBe(8);
    expect(distinctTarget[1].styleRule).toBeUndefined();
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
