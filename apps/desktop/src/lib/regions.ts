import type { RoiDto, SubtitleAlignment, SubtitleWrap } from "../ipc/types";
import { clampRoi, hasRoi } from "./roi";
import { EMPTY_SUBTITLE_WRAP, normalizeSubtitleWrap } from "./subtitleWrap";

/** 同屏最多字幕框数量（自动框选默认最多 4 条）。 */
export const MAX_REGIONS = 6;
export const DEFAULT_AUTO_MAX_REGIONS = 4;

/** 槽位从 1 开始，决定颜色与「框N」名称，删除后不重排。 */
export type RegionSlot = 1 | 2 | 3 | 4 | 5 | 6;

/** 框体语言；`auto` 表示由自动框选/后端检测决定。 */
export type RegionLanguage = "auto" | "zh" | "zh-tw" | "en" | "ja" | "ko";

export type RegionOrigin = "manual" | "auto" | "preset" | "legacy";

export interface SubtitleRegion {
  id: string;
  slot: RegionSlot;
  roi: RoiDto;
  language: RegionLanguage;
  /** 自动框选检测到的语言；用户手动改过 language 后仅作记录。 */
  detectedLanguage?: RegionLanguage;
  alignment: SubtitleAlignment;
  wrap: SubtitleWrap;
  origin?: RegionOrigin;
}

/** 检测叠加层预留类型（P1-c 使用）。 */
export interface DetectedBox {
  /** 归一化坐标 0..1。 */
  x: number;
  y: number;
  w: number;
  h: number;
  confidence: number;
  /** 命中的字幕框槽位；未命中为 undefined。 */
  slot?: RegionSlot;
  /** 所属字幕带序号。 */
  bandIndex?: number;
}

export interface RegionPaletteEntry {
  slot: RegionSlot;
  name: string;
  /** 画布边框、角标、对照条色条共用。 */
  color: string;
  /** 行底色 / 检测框填充。 */
  weak: string;
  /** 色块里的数字颜色。 */
  on: string;
}

/** 6 色高对比调色板：与 tokens.css 的 --region-N 系列一一对应。 */
export const REGION_PALETTE: RegionPaletteEntry[] = [
  { slot: 1, name: "蓝", color: "#0a84ff", weak: "rgba(10, 132, 255, 0.14)", on: "#ffffff" },
  { slot: 2, name: "橙", color: "#ff9f0a", weak: "rgba(255, 159, 10, 0.16)", on: "#1d1d1f" },
  { slot: 3, name: "绿", color: "#30d158", weak: "rgba(48, 209, 88, 0.16)", on: "#1d1d1f" },
  { slot: 4, name: "紫", color: "#bf5af2", weak: "rgba(191, 90, 242, 0.16)", on: "#ffffff" },
  { slot: 5, name: "红", color: "#ff453a", weak: "rgba(255, 69, 58, 0.16)", on: "#ffffff" },
  { slot: 6, name: "青", color: "#64d2ff", weak: "rgba(100, 210, 255, 0.18)", on: "#1d1d1f" },
];

export function regionPalette(slot: RegionSlot): RegionPaletteEntry {
  return REGION_PALETTE.find((entry) => entry.slot === slot) ?? REGION_PALETTE[0];
}

export function regionColor(slot: RegionSlot): string {
  return regionPalette(slot).color;
}

/** 画布角标与列表用的固定名称：跟槽位走，不随列表顺序变化。 */
export function regionLabel(slot: RegionSlot): string {
  return `框${slot}`;
}

/** 第一个字幕框（无框时）沿用旧版主框位置。 */
export const DEFAULT_REGION_ROI: RoiDto = { x: 0.05, y: 0.8, w: 0.9, h: 0.12 };

/** 新框默认位置候选：底部 → 顶部 → 中部 → 中下。 */
const DEFAULT_REGION_CANDIDATES: RoiDto[] = [
  { x: 0.1, y: 0.86, w: 0.8, h: 0.1 },
  { x: 0.05, y: 0.04, w: 0.9, h: 0.1 },
  { x: 0.1, y: 0.45, w: 0.8, h: 0.1 },
  { x: 0.1, y: 0.72, w: 0.8, h: 0.1 },
];

const ALL_SLOTS: RegionSlot[] = [1, 2, 3, 4, 5, 6];

let regionSeq = 0;

/** 进程内唯一 id：作为 React key、选中标识；复制到其他视频时重新生成。 */
export function newRegionId(): string {
  regionSeq += 1;
  return `region-${regionSeq.toString(36)}`;
}

export function normalizeSlot(value: unknown): RegionSlot | undefined {
  const n = typeof value === "number" ? value : Number(value);
  return ALL_SLOTS.includes(n as RegionSlot) ? (n as RegionSlot) : undefined;
}

/** 按槽位升序；槽位决定颜色与名称，列表顺序稳定。 */
export function sortRegions(regions: SubtitleRegion[]): SubtitleRegion[] {
  return [...regions].sort((a, b) => a.slot - b.slot);
}

/** 最小的空闲槽位：删掉框2 后新建优先复用 2。 */
export function nextFreeSlot(regions: SubtitleRegion[]): RegionSlot | undefined {
  const used = new Set(regions.map((region) => region.slot));
  return ALL_SLOTS.find((slot) => !used.has(slot));
}

export function canAddRegion(regions: SubtitleRegion[]): boolean {
  return regions.length < MAX_REGIONS && nextFreeSlot(regions) !== undefined;
}

/** 交并比，用于默认位置避让与「可能重复识别」提示。 */
export function roiOverlapRatio(a: RoiDto, b: RoiDto): number {
  const left = Math.max(a.x, b.x);
  const top = Math.max(a.y, b.y);
  const right = Math.min(a.x + a.w, b.x + b.w);
  const bottom = Math.min(a.y + a.h, b.y + b.h);
  const interW = Math.max(0, right - left);
  const interH = Math.max(0, bottom - top);
  const intersection = interW * interH;
  const union = a.w * a.h + b.w * b.h - intersection;
  if (union <= 0) return 0;
  return intersection / union;
}

/** 默认对齐：按框中心 y 落在画面上/中/下三区。 */
export function alignmentForRoi(roi: RoiDto): SubtitleAlignment {
  const center = roi.y + roi.h / 2;
  if (center < 0.33) return "an8";
  if (center > 0.66) return "an2";
  return "an5";
}

/**
 * 新框默认位置：按候选顺序找第一个与现有框 IoU < 0.1 的位置。
 * 都被占用时取中部再逐级错开。
 */
export function defaultRegionRoi(regions: SubtitleRegion[]): RoiDto {
  if (regions.length === 0) return { ...DEFAULT_REGION_ROI };
  for (const candidate of DEFAULT_REGION_CANDIDATES) {
    if (regions.every((region) => roiOverlapRatio(region.roi, candidate) < 0.1)) {
      return { ...candidate };
    }
  }
  const base = DEFAULT_REGION_CANDIDATES[2];
  for (let step = 1; step <= 8; step += 1) {
    const candidate = clampRoi({ ...base, y: base.y + step * 0.03 });
    if (regions.every((region) => roiOverlapRatio(region.roi, candidate) < 0.1)) {
      return candidate;
    }
  }
  return clampRoi({ ...base });
}

export interface CreateRegionInput {
  slot: RegionSlot;
  roi: RoiDto;
  language?: RegionLanguage;
  detectedLanguage?: RegionLanguage;
  alignment?: SubtitleAlignment;
  wrap?: SubtitleWrap;
  origin?: RegionOrigin;
  id?: string;
}

export function createRegion(input: CreateRegionInput): SubtitleRegion {
  const roi = clampRoi(input.roi);
  const region: SubtitleRegion = {
    id: input.id ?? newRegionId(),
    slot: input.slot,
    roi,
    language: input.language ?? "auto",
    alignment: input.alignment ?? alignmentForRoi(roi),
    wrap: normalizeSubtitleWrap(input.wrap ?? EMPTY_SUBTITLE_WRAP),
    origin: input.origin ?? "manual",
  };
  if (input.detectedLanguage) region.detectedLanguage = input.detectedLanguage;
  return region;
}

function withRegion(region: SubtitleRegion, patch: Partial<SubtitleRegion>): SubtitleRegion {
  const merged = { ...region, ...patch, id: region.id, slot: region.slot };
  return {
    ...merged,
    roi: clampRoi(merged.roi),
    language: merged.language ?? "auto",
    alignment: merged.alignment ?? alignmentForRoi(merged.roi),
    wrap: normalizeSubtitleWrap(merged.wrap),
  };
}

/**
 * 规范化一整个框组：过滤非法槽位/重复槽位、夹紧 ROI、补齐缺省字段、按槽位排序、上限 6。
 * 供 `replaceRegions`（自动框选 / 预设 / 撤销恢复）使用。
 */
export function normalizeRegions(regions: SubtitleRegion[]): SubtitleRegion[] {
  const seen = new Set<RegionSlot>();
  const out: SubtitleRegion[] = [];
  for (const raw of regions) {
    const slot = normalizeSlot(raw?.slot);
    if (slot === undefined || seen.has(slot)) continue;
    seen.add(slot);
    out.push(withRegion(raw, { slot }));
    if (out.length >= MAX_REGIONS) break;
  }
  return sortRegions(out);
}

/** 复制一框组并为每个框生成新 id（跨视频应用）。 */
export function copyRegions(regions: SubtitleRegion[]): SubtitleRegion[] {
  return sortRegions(regions).map((region) => ({ ...region, id: newRegionId(), roi: { ...region.roi } }));
}

/** 旧版单/双框字段：`useProject` 与 `TaskDto` 的兼容入口。 */
export interface LegacyRegionFields {
  roi: RoiDto;
  dualRoi: boolean;
  secondaryRoi?: RoiDto;
  primaryAlignment: SubtitleAlignment;
  secondaryAlignment: SubtitleAlignment;
  primaryWrap?: SubtitleWrap;
  secondaryWrap?: SubtitleWrap;
}

export interface LegacyRegionSnapshot {
  roi?: RoiDto;
  secondaryRoi?: RoiDto;
  dualRoi: boolean;
  primaryAlignment?: SubtitleAlignment;
  secondaryAlignment?: SubtitleAlignment;
  primaryWrap?: SubtitleWrap;
  secondaryWrap?: SubtitleWrap;
}

/** 旧字段 → 框组：主框占槽位 1，开启双框区时副框占槽位 2。 */
export function regionsFromLegacy(fields: LegacyRegionFields): SubtitleRegion[] {
  const regions: SubtitleRegion[] = [];
  if (hasRoi(fields.roi)) {
    regions.push(
      createRegion({
        slot: 1,
        roi: fields.roi,
        alignment: fields.primaryAlignment,
        wrap: fields.primaryWrap,
        origin: "legacy",
      }),
    );
  }
  if (fields.dualRoi && fields.secondaryRoi && hasRoi(fields.secondaryRoi)) {
    regions.push(
      createRegion({
        slot: 2,
        roi: fields.secondaryRoi,
        alignment: fields.secondaryAlignment,
        wrap: fields.secondaryWrap,
        origin: "legacy",
      }),
    );
  }
  return sortRegions(regions);
}

/** 框组 → 旧字段：`regions[0]` 为主框，`regions[1]` 为副框。 */
export function regionsToLegacy(regions: SubtitleRegion[]): LegacyRegionSnapshot {
  const sorted = sortRegions(regions);
  const primary = sorted[0];
  const secondary = sorted[1];
  return {
    roi: primary?.roi,
    dualRoi: sorted.length >= 2,
    secondaryRoi: secondary?.roi,
    primaryAlignment: primary?.alignment,
    secondaryAlignment: secondary?.alignment,
    primaryWrap: primary?.wrap,
    secondaryWrap: secondary?.wrap,
  };
}
