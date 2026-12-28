import type {
  RegionAnchorLineDto,
  RoiDto,
  SubtitleAlignment,
  SubtitleAnchorLineDto,
  SubtitleWrap,
} from "../ipc/types";
import { clampRoi, hasRoi, MIN_ROI } from "./roi";
import { EMPTY_SUBTITLE_WRAP, normalizeSubtitleWrap } from "./subtitleWrap";

/** 同屏最多字幕框数量（自动框选默认最多 4 条）。 */
export const MAX_REGIONS = 6;
export const DEFAULT_AUTO_MAX_REGIONS = 4;

/** 区域视觉样式筛选规则的长度上限（按 Unicode 标量值计数）。 */
export const MAX_STYLE_RULE_CHARS = 500;

/** 区域自定义显示名称长度上限（按 Unicode 标量值计数）。 */
export const MAX_REGION_NAME_CHARS = 32;

/** 与 Rust `is_forbidden_style_rule_char` 对齐：仅允许 `\n` 作为控制字符。 */
function isForbiddenStyleRuleChar(cp: number): boolean {
  return (
    (cp !== 0x0a && (cp <= 0x1f || (cp >= 0x7f && cp <= 0x9f))) ||
    cp === 0x061c ||
    cp === 0x200b ||
    cp === 0x200e ||
    cp === 0x200f ||
    (cp >= 0x202a && cp <= 0x202e) ||
    cp === 0x2060 ||
    (cp >= 0x2066 && cp <= 0x2069) ||
    cp === 0xfeff
  );
}

/**
 * 唯一规范化入口（严格对齐 Rust `ocr_core::normalize_style_rule`）：
 * 1. `null`/`undefined` 返回 `{ value: undefined }`；
 * 2. 统一 `\r\n` 与 `\r` 为 `\n`；
 * 3. 在 trim 之前拒绝控制字符、零宽/BOM 及双向控制符；
 * 4. 清理每行行尾空白并整体 trim，保留内部空格与换行；
 * 5. 空串返回 `{ value: undefined }`；
 * 6. 按 Unicode 标量值校验不超过 {@link MAX_STYLE_RULE_CHARS}。
 */
export function normalizeStyleRule(
  raw?: string | null,
): { value?: string; error?: string } {
  if (raw == null) return { value: undefined };
  const unified = raw.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  for (const ch of unified) {
    const cp = ch.codePointAt(0)!;
    if (cp >= 0xd800 && cp <= 0xdfff) {
      const hex = cp.toString(16).toUpperCase().padStart(4, "0");
      return {
        error: `style_rule 含有孤立 UTF-16 代理项 U+${hex}，无法作为 Unicode 标量值`,
      };
    }
    if (isForbiddenStyleRuleChar(cp)) {
      const hex = cp.toString(16).toUpperCase().padStart(4, "0");
      return {
        error: `style_rule 含有非法控制字符 U+${hex}，仅允许换行与可见字符`,
      };
    }
  }
  const cleaned = unified
    .split("\n")
    .map((line) => line.trimEnd())
    .join("\n");
  const normalized = cleaned.trim();
  if (normalized.length === 0) return { value: undefined };
  const count = Array.from(normalized).length;
  if (count > MAX_STYLE_RULE_CHARS) {
    return {
      error: `style_rule 过长：${count} 个 Unicode 字符，上限为 ${MAX_STYLE_RULE_CHARS}`,
    };
  }
  return { value: normalized };
}

/**
 * 区域字段归一化：合法规则返回规范化文本，纯空白归一为 `undefined`；
 * 非法规则保留原值以免静默丢失用户输入（与后端 `SubtitleRegionDto::from_config` 一致）。
 */
function normalizeRegionStyleRule(raw: unknown): string | undefined {
  if (typeof raw !== "string") return undefined;
  const result = normalizeStyleRule(raw);
  return result.error ? raw : result.value;
}

/** 槽位从 1 开始，决定颜色与「框N」名称，删除后不重排。 */
export type RegionSlot = 1 | 2 | 3 | 4 | 5 | 6;

/** 框体语言；`auto` 表示由自动框选/后端检测决定。 */
export type RegionLanguage = "auto" | "zh" | "zh-tw" | "en" | "ja" | "ko";

export type RegionOrigin = "manual" | "auto" | "preset" | "legacy";

/** 区域语义角色：决定 VAD / 纯视觉门控策略及导出展示标签。 */
export type RegionRole = "general" | "dialogue" | "note" | "ost";

/** 同画布混合区域类型：锚点行区域或自由框区域。 */
export type SubtitleRegionKind = "anchor" | "box";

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
  /** 工字锚点行区域携带的锚点行；自由框区域缺省。 */
  anchor?: RegionAnchorLineDto;
  /** 区域级视觉样式筛选规则；缺省不做样式筛选。 */
  styleRule?: string;
  /** 区域语义角色；旧数据缺省按通用处理。 */
  role?: RegionRole;
  /** 区域自定义显示名称；缺省为空。 */
  name?: string;
}

const REGION_LANGUAGES: RegionLanguage[] = ["auto", "zh", "zh-tw", "en", "ja", "ko"];
const MAX_ANCHOR_ID = 0xffffffff;
/** 与 Rust `Roi::validate` 的 `1.0 + f32::EPSILON` 上限保持一致。 */
const RUST_ROI_MAX_END = Math.fround(1 + 2 ** -23);

function normalizeAnchorLanguage(language: string | null | undefined): RegionLanguage {
  if (!language) return "auto";
  const normalized = language.trim().toLowerCase();
  return (REGION_LANGUAGES as string[]).includes(normalized)
    ? (normalized as RegionLanguage)
    : "auto";
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

/** 与 App `validAnchorSafeRoi` 一致的锚点安全宽带归一化边界校验（含 f32 容差）。 */
function validAnchorSafeRoi(roi: unknown): RoiDto | undefined {
  if (!roi || typeof roi !== "object" || Array.isArray(roi)) return undefined;
  const { x, y, w, h } = roi as Record<string, unknown>;
  if (
    typeof x !== "number" ||
    typeof y !== "number" ||
    typeof w !== "number" ||
    typeof h !== "number"
  ) {
    return undefined;
  }
  const fx = Math.fround(x);
  const fy = Math.fround(y);
  const fw = Math.fround(w);
  const fh = Math.fround(h);
  if (![fx, fy, fw, fh].every(Number.isFinite)) return undefined;
  if (fx < 0 || fy < 0 || fw <= 0 || fh <= 0) return undefined;
  if (fx > 1 || fy > 1 || fw > 1 || fh > 1) return undefined;
  if (
    Math.fround(fx + fw) > RUST_ROI_MAX_END ||
    Math.fround(fy + fh) > RUST_ROI_MAX_END
  ) {
    return undefined;
  }
  return { x, y, w, h };
}

/** 运行时锚点结构守卫：拒绝字符串、缺必填字段、NaN 坐标或非法嵌套 ROI。 */
export function isValidRegionAnchor(value: unknown): value is RegionAnchorLineDto {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return false;
  const record = value as Record<string, unknown>;
  const { id, cx, cy, height } = record;
  if (
    !isFiniteNumber(id) ||
    !Number.isInteger(id) ||
    id < 1 ||
    id > MAX_ANCHOR_ID ||
    !isFiniteNumber(cx) ||
    cx < 0 ||
    cx > 1 ||
    !isFiniteNumber(cy) ||
    cy < 0 ||
    cy > 1 ||
    !isFiniteNumber(height) ||
    height <= 0 ||
    height > 1
  ) {
    return false;
  }
  if (
    record.language !== undefined &&
    record.language !== null &&
    typeof record.language !== "string"
  ) {
    return false;
  }
  if (
    record.dedup_expand_x !== undefined &&
    !isFiniteNumber(record.dedup_expand_x)
  ) {
    return false;
  }
  if (
    record.dedup_expand_y !== undefined &&
    !isFiniteNumber(record.dedup_expand_y)
  ) {
    return false;
  }
  if (
    record.vlm_safe_roi !== undefined &&
    record.vlm_safe_roi !== null &&
    validAnchorSafeRoi(record.vlm_safe_roi) === undefined
  ) {
    return false;
  }
  return true;
}

function cloneAnchorLine(anchor: RegionAnchorLineDto): RegionAnchorLineDto {
  const copy: RegionAnchorLineDto = { ...anchor };
  if (anchor.vlm_safe_roi) copy.vlm_safe_roi = { ...anchor.vlm_safe_roi };
  return copy;
}

export function getRegionKind(region: Pick<SubtitleRegion, "anchor">): SubtitleRegionKind {
  return isValidRegionAnchor(region.anchor) ? "anchor" : "box";
}

export function isAnchorRegion(region: Pick<SubtitleRegion, "anchor">): boolean {
  return getRegionKind(region) === "anchor";
}

export function isBoxRegion(region: Pick<SubtitleRegion, "anchor">): boolean {
  return getRegionKind(region) === "box";
}

/**
 * 锚点行 → 兼容提取区域 ROI：优先使用合法的安全宽带，
 * 缺失/退化时按锚点纵坐标与行高构造全宽安全水平带（与 App 现有一致）。
 */
export function anchorToBandRoi(
  anchor: Pick<SubtitleAnchorLineDto, "cx" | "cy" | "height" | "vlm_safe_roi">,
): RoiDto {
  const safe = validAnchorSafeRoi(anchor.vlm_safe_roi);
  if (safe) return safe;

  const cy = Number.isFinite(anchor.cy) ? Math.min(1, Math.max(0, anchor.cy)) : 0.9;
  const height = Number.isFinite(anchor.height)
    ? Math.min(1, Math.max(0.01, anchor.height))
    : 0.06;
  const half = height * 0.65;
  const y0 = Math.min(1, Math.max(0, cy - half));
  const y1 = Math.min(1, Math.max(0, cy + half));
  if (y1 - y0 < MIN_ROI) {
    const top = Math.min(1 - MIN_ROI, Math.max(0, cy - MIN_ROI / 2));
    return { x: 0, y: top, w: 1, h: MIN_ROI };
  }
  return { x: 0, y: y0, w: 1, h: y1 - y0 };
}

export function createAnchorRegion(
  anchor: SubtitleAnchorLineDto,
  slot: number,
  overrides?: Partial<
    Pick<
      SubtitleRegion,
      "id" | "alignment" | "wrap" | "origin" | "language" | "styleRule" | "role" | "name"
    >
  >,
): SubtitleRegion {
  const region = createRegion({
    id: overrides?.id ?? `anchor-${anchor.id}`,
    slot: normalizeSlot(slot) ?? 1,
    roi: anchorToBandRoi(anchor),
    language: overrides?.language ?? normalizeAnchorLanguage(anchor.language),
    alignment: overrides?.alignment,
    wrap: overrides?.wrap,
    origin: overrides?.origin ?? "auto",
    styleRule: overrides?.styleRule,
    role: overrides?.role ?? "dialogue",
    name: overrides?.name,
  });
  if (isValidRegionAnchor(anchor)) region.anchor = cloneAnchorLine(anchor);
  return region;
}

export interface MigrateLegacySelectionInput {
  selectionMode?: "anchor" | "box";
  anchorLines?: SubtitleAnchorLineDto[];
  regions?: SubtitleRegion[];
}

/**
 * 旧工程/旧状态 → 混合区域数组：
 * - 显式锚点模式优先由 anchorLines 生成锚点区域；
 * - 显式自由框模式保留纯 box 区域并清除残留 anchor；
 * - 未指定模式时保留既有混合区域，同时存在 anchorLines 与 regions 时按 id 去重合并；
 * - 统一规范化槽位并限制在 MAX_REGIONS 以内。
 */
export function migrateLegacySelectionToMixedRegions(
  input: MigrateLegacySelectionInput,
): SubtitleRegion[] {
  const { selectionMode, anchorLines, regions } = input;
  const hasRegions = Array.isArray(regions) && regions.length > 0;
  const hasAnchors = Array.isArray(anchorLines) && anchorLines.length > 0;

  const fromAnchors = (
    lines: SubtitleAnchorLineDto[],
    inheritedStyleRules?: Map<number, string>,
  ): SubtitleRegion[] => {
    const validAnchors = lines.filter(isValidRegionAnchor).slice(0, MAX_REGIONS);
    const targetCounts = new Map<number, number>();
    for (const line of validAnchors) {
      targetCounts.set(line.id, (targetCounts.get(line.id) ?? 0) + 1);
    }
    return validAnchors.map((line, index) =>
      createAnchorRegion(line, index + 1, {
        // 仅当目标侧该 anchor.id 也唯一时，才继承源侧唯一匹配的规则。
        styleRule:
          targetCounts.get(line.id) === 1
            ? inheritedStyleRules?.get(line.id)
            : undefined,
      }),
    );
  };

  // 显式锚点模式迁移时，仅为 anchor.id 在既有 regions 中唯一匹配的锚点继承 styleRule。
  const collectInheritedStyleRules = (): Map<number, string> => {
    const counts = new Map<number, number>();
    const rules = new Map<number, string>();
    for (const region of regions ?? []) {
      if (!isValidRegionAnchor(region.anchor)) continue;
      const id = region.anchor.id;
      counts.set(id, (counts.get(id) ?? 0) + 1);
      if (typeof region.styleRule === "string") rules.set(id, region.styleRule);
    }
    const unique = new Map<number, string>();
    for (const [id, rule] of rules) {
      if (counts.get(id) === 1) unique.set(id, rule);
    }
    return unique;
  };

  const stripAnchor = (list: SubtitleRegion[]): SubtitleRegion[] =>
    list.map((region) => {
      const copy: SubtitleRegion = { ...region };
      delete copy.anchor;
      return copy;
    });

  const uniqueIds = (list: SubtitleRegion[]): SubtitleRegion[] => {
    const seen = new Set<string>();
    return list.map((region) => {
      if (!seen.has(region.id)) {
        seen.add(region.id);
        return region;
      }
      let suffix = 2;
      let id = `${region.id}-${suffix}`;
      while (seen.has(id)) {
        suffix += 1;
        id = `${region.id}-${suffix}`;
      }
      seen.add(id);
      return { ...region, id };
    });
  };

  if (selectionMode === "anchor") {
    if (hasAnchors) {
      const inherited = hasRegions ? collectInheritedStyleRules() : undefined;
      return uniqueIds(normalizeRegions(fromAnchors(anchorLines, inherited)));
    }
    if (hasRegions) return uniqueIds(normalizeRegions(regions));
    return [];
  }

  if (selectionMode === "box") {
    if (hasRegions) return uniqueIds(normalizeRegions(stripAnchor(regions)));
    return [];
  }

  if (hasRegions) {
    const normalized = normalizeRegions(regions);
    if (!hasAnchors) return uniqueIds(normalized);

    const merged = [...normalized];
    const usedSlots = new Set(merged.map((region) => region.slot));
    for (const line of anchorLines) {
      if (!isValidRegionAnchor(line)) continue;
      if (merged.length >= MAX_REGIONS) break;
      const id = `anchor-${line.id}`;
      const slot = ALL_SLOTS.find((candidate) => !usedSlots.has(candidate));
      if (slot === undefined) break;
      const created = createAnchorRegion(line, slot, { id });
      merged.push(created);
      usedSlots.add(created.slot);
    }
    return uniqueIds(normalizeRegions(merged));
  }

  if (hasAnchors) return uniqueIds(normalizeRegions(fromAnchors(anchorLines)));
  return [];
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

/** 合法角色原样返回，其余一律归一为通用。 */
export function normalizeRegionRole(role: unknown): RegionRole {
  return role === "general" || role === "dialogue" || role === "note" || role === "ost"
    ? role
    : "general";
}

/** Unicode `White_Space`：与 Rust `str::trim()` 对齐，不包含 JS 会额外裁剪的 U+FEFF。 */
const REGION_NAME_LEADING_WS =
  /^[\t\n\v\f\r \u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000]+/;
const REGION_NAME_TRAILING_WS =
  /[\t\n\v\f\r \u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000]+$/;

/** 区域名称归一化：仅按 Unicode `White_Space` 去除首尾空白，空串视为未命名。 */
export function normalizeRegionName(name: string | undefined): string | undefined {
  if (typeof name !== "string") return undefined;
  const trimmed = name
    .replace(REGION_NAME_LEADING_WS, "")
    .replace(REGION_NAME_TRAILING_WS, "");
  return trimmed.length > 0 ? trimmed : undefined;
}

/** 区域名称长度校验：归一化后按 Unicode 标量值计数不超过上限；空名称合法。 */
export function isValidRegionName(raw: string | undefined): boolean {
  const normalized = normalizeRegionName(raw);
  if (normalized === undefined) return true;
  return Array.from(normalized).length <= MAX_REGION_NAME_CHARS;
}

/** 区域角色展示名：用于下拉、列表与提示。 */
export function regionRoleLabel(role?: RegionRole): string {
  switch (normalizeRegionRole(role)) {
    case "dialogue":
      return "主对白";
    case "note":
      return "注释字幕";
    case "ost":
      return "OST 歌词";
    default:
      return "通用";
  }
}

/** 区域角色短标签：通用角色无额外标签。 */
export function regionRoleShortLabel(role?: RegionRole): string | undefined {
  switch (normalizeRegionRole(role)) {
    case "dialogue":
      return "主对白";
    case "note":
      return "注释";
    case "ost":
      return "OST";
    default:
      return undefined;
  }
}

/** 画布角标展示：优先自定义名称，其次非通用角色短标签，否则仅显示槽位。 */
export function regionCanvasBadgeLabel(
  region: Pick<SubtitleRegion, "slot" | "role" | "name">,
): string {
  const base = regionLabel(region.slot);
  const name = normalizeRegionName(region.name);
  if (name !== undefined) return `${base} · ${name}`;
  const short = regionRoleShortLabel(region.role);
  if (short !== undefined) return `${base} · ${short}`;
  return base;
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
  styleRule?: string;
  role?: RegionRole;
  name?: string;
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
  const styleRule = normalizeRegionStyleRule(input.styleRule);
  if (styleRule !== undefined) region.styleRule = styleRule;
  if (input.role !== undefined) region.role = normalizeRegionRole(input.role);
  const name = normalizeRegionName(input.name);
  if (name !== undefined) region.name = name;
  return region;
}

function withRegion(region: SubtitleRegion, patch: Partial<SubtitleRegion>): SubtitleRegion {
  const merged = { ...region, ...patch, id: region.id, slot: region.slot };
  const next: SubtitleRegion = {
    ...merged,
    roi: clampRoi(merged.roi),
    language: merged.language ?? "auto",
    alignment: merged.alignment ?? alignmentForRoi(merged.roi),
    wrap: normalizeSubtitleWrap(merged.wrap),
  };
  if (merged.role !== undefined) {
    next.role = normalizeRegionRole(merged.role);
  } else {
    delete next.role;
  }
  const name = normalizeRegionName(merged.name);
  if (name !== undefined) {
    next.name = name;
  } else {
    delete next.name;
  }
  const styleRule = normalizeRegionStyleRule(merged.styleRule);
  if (styleRule !== undefined) {
    next.styleRule = styleRule;
  } else {
    delete next.styleRule;
  }
  if (isValidRegionAnchor(merged.anchor)) {
    next.anchor = cloneAnchorLine(merged.anchor);
  } else {
    delete next.anchor;
  }
  return next;
}

/**
 * 同一画布内所有合法 anchor 区域的数字 `anchor.id` 必须互不重复：
 * 保留每个 id 的首个出现项，其余冲突项分配最小未占用正整数（含保留的既有 id），
 * 不覆盖已有合法且不冲突的 id，且分配结果不超过 u32 上限。
 */
function ensureUniqueAnchorIds(regions: SubtitleRegion[]): void {
  const reserved = new Set<number>();
  for (const region of regions) {
    if (isValidRegionAnchor(region.anchor)) reserved.add(region.anchor.id);
  }
  const used = new Set<number>();
  for (const region of regions) {
    if (!isValidRegionAnchor(region.anchor)) continue;
    const anchor = region.anchor;
    if (!used.has(anchor.id)) {
      used.add(anchor.id);
      continue;
    }
    let candidate = 1;
    while (
      candidate <= MAX_ANCHOR_ID &&
      (reserved.has(candidate) || used.has(candidate))
    ) {
      candidate += 1;
    }
    if (candidate > MAX_ANCHOR_ID) continue;
    anchor.id = candidate;
    used.add(candidate);
  }
}

/**
 * 规范化一整个框组：过滤非法槽位/重复槽位、夹紧 ROI、补齐缺省字段、按槽位排序、上限 6，
 * 并保证同画布内合法锚点行的 `anchor.id` 严格唯一。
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
  ensureUniqueAnchorIds(out);
  return sortRegions(out);
}

/** 复制一框组并为每个框生成新 id（跨视频应用）。 */
export function copyRegions(regions: SubtitleRegion[]): SubtitleRegion[] {
  return sortRegions(regions).map((region) => {
    const copy: SubtitleRegion = { ...region, id: newRegionId(), roi: { ...region.roi } };
    if (region.role !== undefined) {
      copy.role = normalizeRegionRole(region.role);
    } else {
      delete copy.role;
    }
    const name = normalizeRegionName(region.name);
    if (name !== undefined) {
      copy.name = name;
    } else {
      delete copy.name;
    }
    const styleRule = normalizeRegionStyleRule(region.styleRule);
    if (styleRule !== undefined) {
      copy.styleRule = styleRule;
    } else {
      delete copy.styleRule;
    }
    if (isValidRegionAnchor(region.anchor)) {
      copy.anchor = cloneAnchorLine(region.anchor);
    } else {
      delete copy.anchor;
    }
    return copy;
  });
}

export const REGION_OVERLAP_IOU_THRESHOLD = 0.5;

export interface RegionOverlapWarning {
  regionAId: string;
  regionBId: string;
  slotA: number;
  slotB: number;
  iou: number;
}

function isValidOverlapRoi(roi: RoiDto | null | undefined): roi is RoiDto {
  if (!roi) return false;
  const { x, y, w, h } = roi;
  if (![x, y, w, h].every((value) => typeof value === "number" && Number.isFinite(value))) {
    return false;
  }
  return w > 0 && h > 0;
}

export function computeRoiIoU(a: RoiDto, b: RoiDto): number {
  if (!isValidOverlapRoi(a) || !isValidOverlapRoi(b)) return 0;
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

/**
 * 编辑期区域重叠检测：仅在 IoU 严格大于阈值时产出警告，
 * 支持外部传入的探测 ROI 覆盖（如拖拽中的临时框），结果按 (slotA, slotB) 稳定排序。
 */
export function findOverlappingRegions(
  regions: SubtitleRegion[],
  threshold = REGION_OVERLAP_IOU_THRESHOLD,
  probeRoisById?: Record<string, RoiDto | undefined>,
): RegionOverlapWarning[] {
  const items = sortRegions(regions)
    .map((region) => {
      const probe = probeRoisById?.[region.id];
      const roi = isValidOverlapRoi(probe)
        ? probe
        : isValidOverlapRoi(region.roi)
          ? region.roi
          : undefined;
      return roi ? { region, roi } : undefined;
    })
    .filter((item): item is { region: SubtitleRegion; roi: RoiDto } => item !== undefined);

  const warnings: RegionOverlapWarning[] = [];
  for (let i = 0; i < items.length; i += 1) {
    for (let j = i + 1; j < items.length; j += 1) {
      const a = items[i];
      const b = items[j];
      const iou = computeRoiIoU(a.roi, b.roi);
      if (iou > threshold + 1e-9) {
        warnings.push({
          regionAId: a.region.id,
          regionBId: b.region.id,
          slotA: a.region.slot,
          slotB: b.region.slot,
          iou,
        });
      }
    }
  }
  return warnings.sort((a, b) => a.slotA - b.slotA || a.slotB - b.slotB);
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
  /** 旧单框顶层视觉样式筛选规则；仅作用于槽位 1。 */
  styleRule?: string;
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
        styleRule: fields.styleRule,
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
