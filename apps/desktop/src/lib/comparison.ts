import type { SubtitleAlignment, SubtitleCueDto } from "../ipc/types";
import { regionLabel, sortRegions, type RegionSlot, type SubtitleRegion } from "./regions";

/** 当前时间点命中的全部字幕（不再只取第一条）。 */
export function findActiveCues(cues: SubtitleCueDto[], timeMs: number): SubtitleCueDto[] {
  if (!Array.isArray(cues) || cues.length === 0) return [];
  if (!Number.isFinite(timeMs)) return [];
  return cues.filter(
    (cue) =>
      Number.isFinite(cue.start_ms) &&
      Number.isFinite(cue.end_ms) &&
      timeMs >= cue.start_ms &&
      timeMs <= cue.end_ms,
  );
}

/** 剥离 ASS 覆盖标签（`{\an8}`、`{\pos(…)}` 等）与硬换行，得到干净展示文本。 */
export function stripAssTags(text: string): string {
  if (!text) return "";
  return text.replace(/\{[^}]*\}/g, "").replace(/\\N/gi, "\n").replace(/\\h/gi, " ");
}

const ASS_ALIGNMENT = /\\an([1-9])/i;

/** 从原始文本（未剥离）解析 `{\anN}`；无标签返回 undefined。 */
export function parseAssAlignment(text: string): SubtitleAlignment | undefined {
  if (!text) return undefined;
  const match = ASS_ALIGNMENT.exec(text);
  if (!match) return undefined;
  return `an${match[1]}` as SubtitleAlignment;
}

/** 对齐方式 → 对照条文字对齐：1/4/7 左，3/6/9 右，其余居中。 */
export function alignmentToTextAlign(alignment: SubtitleAlignment): "left" | "center" | "right" {
  const n = Number(alignment.slice(2));
  if (n % 3 === 1) return "left";
  if (n % 3 === 0) return "right";
  return "center";
}

export interface RegionComparison {
  regionId: string;
  slot: RegionSlot;
  /** 「框N」，便于对照条无障碍标签与调试。 */
  label: string;
  alignment: SubtitleAlignment;
  text: string;
}

function byTopThenSlot(a: SubtitleRegion, b: SubtitleRegion): number {
  return a.roi.y - b.roi.y || a.slot - b.slot;
}

/**
 * 把当前时间命中的每条字幕路由到对应框体：
 * 1. `{\anN}` 与框体 `alignment` 完全匹配；
 * 2. 同一 alignment 有多个框时按垂直位置（上→下）依次对应；
 * 3. 无标签字幕只有一条时给主框（槽位最小的框）；
 * 4. 无标签且多条时按顺序分配到各框；比框多的条目合并到最后一框；
 * 5. 同一框收到多条字幕时合并成一个对照条，用换行分隔。
 */
export function routeCuesToRegions(
  activeCues: SubtitleCueDto[],
  regions: SubtitleRegion[],
): RegionComparison[] {
  if (activeCues.length === 0 || regions.length === 0) return [];

  const sorted = sortRegions(regions);
  const main = sorted[0];
  const topDown = [...sorted].sort(byTopThenSlot);
  const lines = new Map<string, string[]>();

  const append = (region: SubtitleRegion, text: string): void => {
    const clean = stripAssTags(text).trim();
    if (!clean) return;
    const list = lines.get(region.id) ?? [];
    list.push(clean);
    lines.set(region.id, list);
  };

  const tagged = new Map<SubtitleAlignment, SubtitleCueDto[]>();
  const plain: SubtitleCueDto[] = [];
  for (const cue of activeCues) {
    const alignment = parseAssAlignment(cue.text);
    if (alignment) {
      const list = tagged.get(alignment) ?? [];
      list.push(cue);
      tagged.set(alignment, list);
    } else {
      plain.push(cue);
    }
  }

  for (const [alignment, cues] of tagged) {
    const candidates = topDown.filter((region) => region.alignment === alignment);
    if (candidates.length === 0) {
      for (const cue of cues) append(main, cue.text);
      continue;
    }
    cues.forEach((cue, index) => {
      append(candidates[Math.min(index, candidates.length - 1)], cue.text);
    });
  }

  if (plain.length === 1) {
    append(main, plain[0].text);
  } else if (plain.length > 1) {
    plain.forEach((cue, index) => {
      append(topDown[Math.min(index, topDown.length - 1)], cue.text);
    });
  }

  return sorted
    .filter((region) => (lines.get(region.id)?.length ?? 0) > 0)
    .map((region) => ({
      regionId: region.id,
      slot: region.slot,
      label: regionLabel(region.slot),
      alignment: region.alignment,
      text: (lines.get(region.id) ?? []).join("\n"),
    }));
}

export interface Rect {
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface Size {
  width: number;
  height: number;
}

/** 对照条与框体的间距。 */
export const CMP_GAP = 6;
/** 同组对照条之间的间距。 */
export const CMP_STACK_GAP = 4;
/** 与画面边缘的最小安全距离。 */
export const CMP_MARGIN = 4;

export type OverlaySide = "below" | "above";

export interface OverlayPlacement {
  /** 相对画布顶部的像素偏移。 */
  top: number;
  /** 对照条中心 x（消费端用 translateX(-50%) 居中）。 */
  centerX: number;
  side: OverlaySide;
  /** true 表示因下方空间不足翻到了框体上方。 */
  flipped: boolean;
}

function clamp(value: number, min: number, max: number): number {
  if (max < min) return min;
  return Math.min(max, Math.max(min, value));
}

/**
 * 单个对照条的定位：优先贴在框体正下方；下方剩余空间不足时翻到正上方；
 * 两边都放不下时选空间大的一侧并夹紧到画面内（允许压住画面，但不超出边界）。
 */
export function computeOverlayPlacement(
  regionRect: Rect,
  canvas: Size,
  overlayHeight: number,
  gap = CMP_GAP,
): OverlayPlacement {
  const centerX = regionRect.x + regionRect.w / 2;
  const height = Math.max(0, overlayHeight);
  const width = canvas?.width ?? 0;
  const total = canvas?.height ?? 0;
  if (width <= 0 || total <= 0 || height <= 0) {
    return { top: 0, centerX, side: "below", flipped: false };
  }

  const maxTop = Math.max(CMP_MARGIN, total - CMP_MARGIN - height);
  const belowTop = regionRect.y + regionRect.h + gap;
  if (belowTop + height <= total - CMP_MARGIN) {
    return { top: belowTop, centerX, side: "below", flipped: false };
  }

  const aboveTop = regionRect.y - gap - height;
  if (aboveTop >= CMP_MARGIN) {
    return { top: aboveTop, centerX, side: "above", flipped: true };
  }

  const spaceBelow = total - (regionRect.y + regionRect.h) - gap - CMP_MARGIN;
  const spaceAbove = regionRect.y - gap - CMP_MARGIN;
  if (spaceBelow >= spaceAbove) {
    return { top: clamp(belowTop, CMP_MARGIN, maxTop), centerX, side: "below", flipped: false };
  }
  return { top: clamp(aboveTop, CMP_MARGIN, maxTop), centerX, side: "above", flipped: true };
}

/** 估算换行行数：按每行 28 个全角字符粗排，保证预留高度不会明显偏小。 */
export function estimateComparisonLines(text: string, charsPerLine = 28): number {
  if (!text) return 1;
  return text
    .split("\n")
    .reduce((total, line) => total + Math.max(1, Math.ceil(line.length / charsPerLine)), 0);
}

/** 估算对照条高度（含 0.25em 上下内边距），用于纯函数定位。 */
export function estimateComparisonHeight(text: string, fontSize: number): number {
  const size = Number.isFinite(fontSize) && fontSize > 0 ? fontSize : 20;
  return estimateComparisonLines(text) * size * 1.35 + size * 0.5;
}

/** 估算对照条单行内容所需宽度（px），用于在窄框体下也能按文本自适应扩展且不越界。 */
export function estimateComparisonWidth(text: string, fontSize: number): number {
  const size = Number.isFinite(fontSize) && fontSize > 0 ? fontSize : 20;
  if (!text) return size * 2;
  const maxLineUnits = text.split("\n").reduce((max, line) => {
    let units = 0;
    for (const ch of line) {
      units += (ch.codePointAt(0) ?? 0) <= 0xff ? 0.65 : 1.1;
    }
    return Math.max(max, units);
  }, 0);
  // 水平内边距 0.6em * 2 + 左侧色条与字距冗余。
  return maxLineUnits * size + size * 1.5 + 8;
}

export interface ComparisonItem {
  id: string;
  /** 对应框体的像素矩形。 */
  regionRect: Rect;
  /** 对照条实测/估算高度。 */
  height: number;
  /** 对照条宽度估算（缺省取框宽）。 */
  width?: number;
}

export interface ComparisonPlacement extends OverlayPlacement {
  id: string;
}

function horizontalOverlap(a: { centerX: number; width: number }, b: { centerX: number; width: number }): boolean {
  return Math.abs(a.centerX - b.centerX) < (a.width + b.width) / 2;
}

/**
 * 多条对照条定位：先各自就近放置，再解决相邻对照条的垂直重叠
 * （沿当前方向推开，必要时夹紧到画面内），保证互不遮挡。
 */
export function layoutComparisons(
  items: ComparisonItem[],
  canvas: Size,
  gap = CMP_GAP,
): ComparisonPlacement[] {
  const total = canvas?.height ?? 0;
  const width = canvas?.width ?? 0;
  const ordered = items
    .map((item, index) => ({ item, index }))
    .sort((a, b) => a.item.regionRect.y - b.item.regionRect.y || a.index - b.index);

  const placed: Array<ComparisonPlacement & { width: number; height: number }> = [];

  for (const { item } of ordered) {
    const height = Math.max(0, item.height);
    const placement = computeOverlayPlacement(item.regionRect, canvas, height, gap);
    const barWidth = Math.min(
      Math.max(item.width ?? item.regionRect.w, width * 0.4),
      width * 0.92,
    );
    const maxTop = Math.max(CMP_MARGIN, total - CMP_MARGIN - height);
    let top = clamp(placement.top, CMP_MARGIN, maxTop);

    for (let guard = 0; guard <= items.length; guard += 1) {
      const conflict = placed.find(
        (other) =>
          top < other.top + other.height + CMP_STACK_GAP / 2 &&
          other.top < top + height + CMP_STACK_GAP / 2 &&
          horizontalOverlap(
            { centerX: placement.centerX, width: barWidth },
            { centerX: other.centerX, width: other.width },
          ),
      );
      if (!conflict) break;
      top =
        placement.side === "above"
          ? conflict.top - CMP_STACK_GAP - height
          : conflict.top + conflict.height + CMP_STACK_GAP;
      top = clamp(top, CMP_MARGIN, maxTop);
    }

    placed.push({ ...placement, top, id: item.id, width: barWidth, height });
  }

  // 按输入顺序返回，渲染顺序稳定。
  return items.map((item) => {
    const found = placed.find((entry) => entry.id === item.id);
    const fallback = computeOverlayPlacement(item.regionRect, canvas, item.height, gap);
    return found ?? { ...fallback, id: item.id };
  });
}
