import { create } from "zustand";

import * as ipc from "../ipc/commands";
import type {
  AspectWarningDto,
  DetectFfmpegRequest,
  DetectFfmpegResult,
  FrameAnchorProbeItemDto,
  PrepareVideoPlaybackResponse,
  PreviewFrameDto,
  RegionAnchorLineDto,
  RoiDto,
  SubtitleAlignment,
  SubtitleAnchorLineDto,
  SubtitleWrap,
  VideoMetaDto,
} from "../ipc/types";
import {
  MAX_REGIONS,
  alignmentForRoi,
  anchorToBandRoi,
  canAddRegion,
  copyRegions,
  createAnchorRegion,
  createRegion,
  defaultRegionRoi,
  getRegionKind,
  isAnchorRegion,
  isValidRegionAnchor,
  isValidRegionName,
  migrateLegacySelectionToMixedRegions,
  nextFreeSlot,
  normalizeRegionName,
  normalizeRegionRole,
  normalizeRegions,
  normalizeSlot,
  regionsFromLegacy,
  sortRegions,
  type DetectedBox,
  type MigrateLegacySelectionInput,
  type RegionLanguage,
  type RegionRole,
  type SubtitleRegion,
} from "../lib/regions";
import { clampRoi, hasRoi } from "../lib/roi";
import { EMPTY_SUBTITLE_WRAP, normalizeSubtitleWrap } from "../lib/subtitleWrap";

/** 副框区默认位置：画面上方一行（双层字幕常见布局）。 */
export const DEFAULT_SECONDARY_ROI: RoiDto = { x: 0.05, y: 0.04, w: 0.9, h: 0.1 };
export const DEFAULT_PRIMARY_ALIGNMENT: SubtitleAlignment = "an2";
export const DEFAULT_SECONDARY_ALIGNMENT: SubtitleAlignment = "an8";
/** 默认不对识别正文做首尾包装。 */
export const DEFAULT_PRIMARY_WRAP: SubtitleWrap = { ...EMPTY_SUBTITLE_WRAP };
export const DEFAULT_SECONDARY_WRAP: SubtitleWrap = { ...EMPTY_SUBTITLE_WRAP };

/** 旧版字段的初值：仅在没有任何框时作为兜底。 */
const DEFAULT_PRIMARY_ROI: RoiDto = { x: 0.05, y: 0.8, w: 0.9, h: 0.12 };

/** 编辑模式：存量自由矩形框 / 工字字幕锚点行。 */
export type SelectionMode = "box" | "anchor";

const MIN_PLAYBACK_RATE = 0.25;
const MAX_PLAYBACK_RATE = 4;
const MAX_ANCHOR_EXPAND_RATIO = 5;
const MAX_SUBTITLE_REGIONS = MAX_REGIONS;
const MAX_ANCHOR_ID = 0xffffffff;
const MIN_ANCHOR_HEIGHT = 0.01;
const DEFAULT_ANCHOR_CX = 0.5;
const DEFAULT_ANCHOR_CY = 0.9;
const DEFAULT_ANCHOR_HEIGHT = 0.06;
const DEFAULT_ANCHOR_EXPAND_X = 0.10;
const DEFAULT_ANCHOR_EXPAND_Y = 0.0;
/** 新增加的锚点行按此步长上移，避免完全重叠。 */
const ANCHOR_VERTICAL_STEP = 0.10;

/** 后端锚点 ID 为正 u32。 */
function isValidAnchorId(id: number): boolean {
  return Number.isInteger(id) && id >= 1 && id <= MAX_ANCHOR_ID;
}

/** 仅接受有限数值并夹紧到 [min, max]；非有限值保留 fallback。 */
function clampFinite(
  value: number | undefined,
  fallback: number,
  min: number,
  max: number,
): number {
  if (typeof value !== "number" || !Number.isFinite(value)) return fallback;
  return Math.min(max, Math.max(min, value));
}

/**
 * 校验并裁剪安全宽带 ROI 到画布 [0, 1]。
 * 非有限分量或裁剪后退化的矩形返回 null。
 */
function sanitizeSafeRoi(roi: RoiDto | null | undefined): RoiDto | null {
  if (!roi) return null;
  const { x, y, w, h } = roi;
  if (![x, y, w, h].every((value) => typeof value === "number" && Number.isFinite(value))) {
    return null;
  }
  if (x >= 0 && y >= 0 && x + w <= 1 && y + h <= 1) {
    if (w <= 0 || h <= 0) return null;
    return { x, y, w, h };
  }
  const clamp = (value: number) => Math.min(1, Math.max(0, value));
  const x0 = clamp(x);
  const y0 = clamp(y);
  const x1 = clamp(x + w);
  const y1 = clamp(y + h);
  const width = x1 - x0;
  const height = y1 - y0;
  if (width <= 0 || height <= 0) return null;
  return { x: x0, y: y0, w: width, h: height };
}

/**
 * 解析局部补丁中的 vlm_safe_roi：
 * undefined 保留旧值；null 显式清除；非法/退化输入不覆盖旧合法值。
 */
function applySafeRoi(
  current: RoiDto | null | undefined,
  patch: RoiDto | null | undefined,
): RoiDto | null | undefined {
  if (patch === undefined) return current;
  if (patch === null) return null;
  const sanitized = sanitizeSafeRoi(patch);
  return sanitized ?? current;
}

/** 锚点行高契约 `(0, 1]`：合法小行高原样保留，显式非正值回退最小高度。 */
function clampAnchorHeight(value: unknown, fallback: number): number {
  if (typeof value !== "number" || !Number.isFinite(value)) return fallback;
  if (value <= 0) return MIN_ANCHOR_HEIGHT;
  return Math.min(1, value);
}

/** 合并局部补丁：数值做边界夹紧、忽略非有限数；不可变字段忽略。 */
function patchAnchorLine(
  line: SubtitleAnchorLineDto,
  patch: Partial<Omit<SubtitleAnchorLineDto, "id">>,
): SubtitleAnchorLineDto {
  const next: SubtitleAnchorLineDto = {
    id: line.id,
    cx: clampFinite(patch.cx, line.cx, 0, 1),
    cy: clampFinite(patch.cy, line.cy, 0, 1),
    height: clampAnchorHeight(patch.height, line.height),
    dedup_expand_x: clampFinite(
      patch.dedup_expand_x,
      line.dedup_expand_x,
      0,
      MAX_ANCHOR_EXPAND_RATIO,
    ),
    dedup_expand_y: clampFinite(
      patch.dedup_expand_y,
      line.dedup_expand_y,
      0,
      MAX_ANCHOR_EXPAND_RATIO,
    ),
  };
  const language = patch.language !== undefined ? patch.language : line.language;
  if (language !== undefined) next.language = language;
  const safeRoi = applySafeRoi(line.vlm_safe_roi, patch.vlm_safe_roi);
  if (safeRoi !== undefined) next.vlm_safe_roi = safeRoi;
  return next;
}

/** 规范化外部传入的锚点行：非有限数值回退合法默认值，越界值夹紧。 */
function sanitizeAnchorLine(input: SubtitleAnchorLineDto): SubtitleAnchorLineDto {
  const base: SubtitleAnchorLineDto = {
    id: input.id,
    cx: DEFAULT_ANCHOR_CX,
    cy: DEFAULT_ANCHOR_CY,
    height: DEFAULT_ANCHOR_HEIGHT,
    dedup_expand_x: DEFAULT_ANCHOR_EXPAND_X,
    dedup_expand_y: DEFAULT_ANCHOR_EXPAND_Y,
  };
  return patchAnchorLine(base, {
    cx: input.cx,
    cy: input.cy,
    height: input.height,
    language: input.language,
    dedup_expand_x: input.dedup_expand_x,
    dedup_expand_y: input.dedup_expand_y,
    vlm_safe_roi: input.vlm_safe_roi,
  });
}

function safeRoiEqual(
  a: RoiDto | null | undefined,
  b: RoiDto | null | undefined,
): boolean {
  const left = a ?? null;
  const right = b ?? null;
  if (left === null || right === null) return left === right;
  return left.x === right.x && left.y === right.y && left.w === right.w && left.h === right.h;
}

/** 判断影响当前帧探测结果的参数是否变化（语种不影响探测框）。 */
function probeParamsEqual(a: SubtitleAnchorLineDto, b: SubtitleAnchorLineDto): boolean {
  return (
    a.cx === b.cx &&
    a.cy === b.cy &&
    a.height === b.height &&
    a.dedup_expand_x === b.dedup_expand_x &&
    a.dedup_expand_y === b.dedup_expand_y &&
    safeRoiEqual(a.vlm_safe_roi, b.vlm_safe_roi)
  );
}

/** 混合区域锚点几何指纹：用于判断探测缓存是否失效。 */
function anchorProbeGeometryKey(anchor: RegionAnchorLineDto): string {
  const safe = anchor.vlm_safe_roi
    ? [
        anchor.vlm_safe_roi.x,
        anchor.vlm_safe_roi.y,
        anchor.vlm_safe_roi.w,
        anchor.vlm_safe_roi.h,
      ]
    : null;
  return JSON.stringify([
    anchor.cx,
    anchor.cy,
    anchor.height,
    anchor.dedup_expand_x,
    anchor.dedup_expand_y,
    safe,
  ]);
}

function collectAnchorProbeState(regions: SubtitleRegion[]): {
  signatures: string[];
  geometryById: Map<number, string>;
} {
  const signatures: string[] = [];
  const geometryById = new Map<number, string>();
  for (const region of regions) {
    if (!isValidRegionAnchor(region.anchor)) continue;
    const geometry = anchorProbeGeometryKey(region.anchor);
    geometryById.set(region.anchor.id, geometry);
    signatures.push(JSON.stringify([region.anchor.id, geometry]));
  }
  signatures.sort();
  return { signatures, geometryById };
}

const REGION_LANGUAGES: RegionLanguage[] = ["auto", "zh", "zh-tw", "en", "ja", "ko"];

function normalizeRegionLanguage(value: string | null | undefined): RegionLanguage {
  if (!value) return "auto";
  const normalized = value.trim().toLowerCase();
  return (REGION_LANGUAGES as string[]).includes(normalized)
    ? (normalized as RegionLanguage)
    : "auto";
}

/** 有效混合区域：合法 anchor 区域不看 ROI 最小尺寸，自由框区域按 hasRoi 判定（排除 0×0 占位框）。 */
function isEffectiveRegion(region: SubtitleRegion): boolean {
  if (isAnchorRegion(region)) return isValidRegionAnchor(region.anchor);
  return hasRoi(region.roi);
}

/** 区域深拷贝：ROI、wrap 与合法 anchor（含 vlm_safe_roi）均不共享引用。 */
function cloneRegion(region: SubtitleRegion): SubtitleRegion {
  const copy: SubtitleRegion = {
    ...region,
    roi: { ...region.roi },
    wrap: { ...region.wrap },
  };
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
  if (region.anchor && isValidRegionAnchor(region.anchor)) {
    const anchor: RegionAnchorLineDto = { ...region.anchor };
    if (anchor.vlm_safe_roi) anchor.vlm_safe_roi = { ...anchor.vlm_safe_roi };
    copy.anchor = anchor;
  } else {
    delete copy.anchor;
  }
  return copy;
}

function cloneRegions(regions: SubtitleRegion[]): SubtitleRegion[] {
  return regions.map(cloneRegion);
}

function uniqueRegionId(preferred: string, used: Set<string>): string {
  if (!used.has(preferred)) return preferred;
  let suffix = 2;
  let candidate = `${preferred}-${suffix}`;
  while (used.has(candidate)) {
    suffix += 1;
    candidate = `${preferred}-${suffix}`;
  }
  return candidate;
}

/**
 * 规范化外部传入的锚点行列表：过滤非法 ID、夹紧数值并限制上限。
 * 重复 ID 不在此丢弃：由 `replaceAnchorRegions` 经 `normalizeRegions` 为冲突项重分配。
 */
function sanitizeRegionAnchorLines(lines: SubtitleAnchorLineDto[]): SubtitleAnchorLineDto[] {
  const out: SubtitleAnchorLineDto[] = [];
  for (const raw of lines) {
    if (!raw || !isValidAnchorId(raw.id)) continue;
    const line = sanitizeAnchorLine(raw);
    if (!isValidRegionAnchor(line)) continue;
    out.push(line);
    if (out.length >= MAX_SUBTITLE_REGIONS) break;
  }
  return out;
}

export interface ImportFailure {
  path: string;
  message: string;
}

export interface ImportResult {
  added: VideoMetaDto[];
  failed: ImportFailure[];
}

/** 「应用到其他任务」的结果：供撤销与提示使用。 */
export interface ApplyRegionsResult {
  /** 成功复制的视频数量。 */
  count: number;
  /** 目标视频路径（成功复制的顺序）。 */
  applied: string[];
  /** 宽高比偏差 > 5% 的目标视频。 */
  aspectWarnings: string[];
  /** 不在项目里的路径。 */
  missing: string[];
  /** 撤销快照：目标视频原来的框组。 */
  previousMap: Record<string, SubtitleRegion[]>;
}

/** 旧版单/双框字段快照，由当前视频的 `regions` 派生。 */
interface LegacySnapshot {
  roi: RoiDto;
  dualRoi: boolean;
  secondaryRoi: RoiDto;
  primaryAlignment: SubtitleAlignment;
  secondaryAlignment: SubtitleAlignment;
  primaryWrap: SubtitleWrap;
  secondaryWrap: SubtitleWrap;
}

interface ProjectState extends LegacySnapshot {
  videos: VideoMetaDto[];
  video?: VideoMetaDto;
  preview?: PreviewFrameDto;
  previewLoading: boolean;
  previewError?: string;
  importing: boolean;
  /** 批量导入时的宽高比偏差（>5% 才返回），不阻断流程。 */
  aspectWarnings: AspectWarningDto[];
  /** 当前视频的字幕框组（按槽位升序）。 */
  regions: SubtitleRegion[];
  /** 没有自己配置的视频显示这份项目默认框组。 */
  defaultRegions: SubtitleRegion[];
  /** 按视频保存的框组。 */
  regionsByVideo: Record<string, SubtitleRegion[]>;
  activeRegionId?: string;
  /** 副框（槽位 2）不在时的兜底设置，关闭双框区后重新开启仍能恢复。 */
  secondaryDefaults: { roi: RoiDto; alignment: SubtitleAlignment; wrap: SubtitleWrap };
  /** 自动框选检测结果（预留）。 */
  detectedBoxesByVideo: Record<string, DetectedBox[]>;
  hideDetections: boolean;
  /** 辅助框（自由矩形框）叠加层全局显隐；默认关闭。 */
  showAuxiliaryBoxes: boolean;
  /** 仅 UI 层：被隐藏的单个区域叠加层 ID 集合（不修改后端 OCR 区域数据）。 */
  hiddenRegionIds: Record<string, true>;
  /** 仅 UI 层：是否隐藏全部区域叠加层。 */
  hideAllRegionOverlays: boolean;
  /** @deprecated 旧版编辑模式，待 Step 5 统一移除；请以混合区域 `regions` 为单一真源。 */
  selectionMode: SelectionMode;
  /** @deprecated 旧版多行工字字幕锚点（最多 MAX_REGIONS 条），待 Step 5 统一移除。 */
  anchorLines: SubtitleAnchorLineDto[];
  /** @deprecated 旧版按视频路径隔离的锚点快照，待 Step 5 统一移除。 */
  anchorLinesByVideo: Record<string, SubtitleAnchorLineDto[]>;
  /** @deprecated 旧版当前选中的锚点 ID；无选中为 null，待 Step 5 统一移除。 */
  activeAnchorId: number | null;
  /** 当前帧多锚点实时探测框。 */
  frameAnchorProbes: FrameAnchorProbeItemDto[];
  /** 探测请求代次：切帧/锚点变化时递增，用于拒绝过期响应。 */
  anchorProbeGeneration: number;
  /** 播放时间往返代次：仅时间实际变化时递增，用于拒绝同时间返程的旧探测响应。 */
  playbackFrameEpoch: number;
  /** 当前帧实时紧贴行框（逐帧探测白框数据源）。 */
  frameDetectedBoxes: RoiDto[];
  /** 单帧探测代次：切帧/切视频/清空时递增，用于拒绝旧帧响应。 */
  frameDetectionGeneration: number;
  /** 区域实例戳分配单调计数（只增不减）。 */
  regionInstanceEpoch: number;
  /** 「视频路径\\0区域 ID」→ 实例戳；缺失时由界面使用负值兼容兜底。 */
  regionInstanceTokens: Record<string, number>;
  /** 是否隐藏当前帧锚点检测框叠加。 */
  hideAnchorDetections: boolean;
  timeMs: number;
  isPlaying: boolean;
  playbackRate: number;
  volume: number;
  muted: boolean;
  playbackSession: PrepareVideoPlaybackResponse | null;
  playbackLoading: boolean;
  playbackError: string | null;
  /** 每次激活/重选/清空视频时递增，用于识别同路径重选与卸载后的旧请求。 */
  videoActivationId: number;
  ffmpeg?: DetectFfmpegResult;
  detecting: boolean;
  /** 预览请求序号：丢弃过期响应。 */
  requestId: number;
  detect: (overrides?: DetectFfmpegRequest) => Promise<DetectFfmpegResult | undefined>;
  addVideos: (
    paths: string[],
    options?: { activate?: boolean },
  ) => Promise<ImportResult>;
  /** 从待开始列表移除视频；删除当前预览视频时自动切到下一个，空列表则清空预览。 */
  removeVideos: (paths: string[]) => Promise<void>;
  openVideo: (path: string) => Promise<void>;
  selectVideo: (path: string) => Promise<void>;
  seek: (timeMs: number) => Promise<void>;
  retryPreview: () => Promise<void>;
  setPlaying: (playing: boolean) => void;
  /** 仅更新时间指针，不触发抽帧、不递增探测代次、不清空框组。 */
  setPlaybackTimeMs: (timeMs: number) => void;
  setPlaybackRate: (rate: number) => void;
  setVolume: (volume: number) => void;
  setMuted: (muted: boolean) => void;
  setPlaybackSession: (session: PrepareVideoPlaybackResponse | null) => void;
  setPlaybackLoading: (loading: boolean) => void;
  setPlaybackError: (error: string | null) => void;
  /** 重置播放会话状态，保留速率/音量/静音偏好。 */
  resetPlayback: () => void;
  setRoi: (roi: RoiDto) => void;
  setDualRoi: (enabled: boolean) => void;
  setSecondaryRoi: (roi: RoiDto) => void;
  setPrimaryAlignment: (alignment: SubtitleAlignment) => void;
  setSecondaryAlignment: (alignment: SubtitleAlignment) => void;
  /** 归一化缺省/空值后写入；前后缀都为空即「无」。 */
  setPrimaryWrap: (wrap: SubtitleWrap) => void;
  setSecondaryWrap: (wrap: SubtitleWrap) => void;
  /** 选中框；传 undefined 取消选中。 */
  selectRegion: (id?: string) => void;
  /** 新建框，占最小空闲槽位；满 6 个返回 undefined。 */
  addRegion: (roi?: RoiDto, options?: { language?: RegionLanguage }) => string | undefined;
  updateRegion: (id: string, patch: Partial<Omit<SubtitleRegion, "id" | "slot">>) => void;
  removeRegion: (id: string) => void;
  /** 整组替换（自动框选 / 预设 / 撤销恢复）。 */
  replaceRegions: (regions: SubtitleRegion[]) => void;
  /** 一键清空全部字幕框：只保留槽位 1 的 0×0 空白占位框。 */
  resetRegions: () => void;
  /**
   * 新增一条工字字幕锚点区域（混合 `regions` 真源）；满 6 个返回 null。
   * 自动分配最小空闲槽位与未占用的正整数锚点 ID，默认几何与 `addAnchorLine` 一致。
   */
  addAnchorRegion: (
    input?: Partial<
      Pick<
        RegionAnchorLineDto,
        | "cx"
        | "cy"
        | "height"
        | "language"
        | "dedup_expand_x"
        | "dedup_expand_y"
        | "vlm_safe_roi"
      >
    > & {
      alignment?: SubtitleAlignment;
      wrap?: SubtitleWrap;
      origin?: SubtitleRegion["origin"];
      role?: RegionRole;
      name?: string;
    },
  ) => SubtitleRegion | null;
  /** 局部更新混合列表中的锚点区域；非法合并结果拒绝写回并返回 false。 */
  updateAnchorRegion: (
    regionId: string,
    patch: Partial<
      Pick<
        RegionAnchorLineDto,
        | "cx"
        | "cy"
        | "height"
        | "language"
        | "dedup_expand_x"
        | "dedup_expand_y"
        | "vlm_safe_roi"
      >
    >,
  ) => boolean;
  /** 新增一个无 anchor 的标准矩形区域框；满 6 个返回 null。 */
  addBoxRegion: (
    roi?: RoiDto,
    overrides?: Partial<
      Pick<SubtitleRegion, "language" | "alignment" | "wrap" | "origin" | "role" | "name">
    >,
  ) => SubtitleRegion | null;
  /**
   * 用新的锚点行列表替换（分析字幕落盘）；默认保留已有自由框区域，
   * 新锚点优先占槽位，总上限 6，槽位与 id 唯一。
   * `preferExistingBoxes` 为 true 时改为优先保留既有有效 box，仅用剩余槽位接纳锚点。
   */
  replaceAnchorRegions: (
    anchors: SubtitleAnchorLineDto[],
    options?: {
      preserveBoxRegions?: boolean;
      preferExistingBoxes?: boolean;
      videoPath?: string;
    },
  ) => SubtitleRegion[];
  /** 旧版选择状态迁移为混合区域列表并写入目标视频。 */
  migrateLegacySelection: (
    input: MigrateLegacySelectionInput,
    videoPath?: string,
    options?: { silent?: boolean },
  ) => SubtitleRegion[];
  /** 把当前视频的框组复制到指定视频，返回复制数量、比例告警与撤销快照。 */
  applyRegionsToVideos: (targetVideoPaths: string[]) => ApplyRegionsResult;
  setDetectedBoxes: (path: string, boxes: DetectedBox[]) => void;
  setHideDetections: (hidden: boolean) => void;
  /** 设置辅助框叠加层显隐。 */
  setShowAuxiliaryBoxes: (show: boolean) => void;
  /** 切换辅助框叠加层显隐。 */
  toggleAuxiliaryBoxes: () => void;
  /** 设置单个区域叠加层显隐（仅 UI 状态）。 */
  setRegionHidden: (id: string, hidden: boolean) => void;
  /** 切换单个区域叠加层显隐（仅 UI 状态）。 */
  toggleRegionHidden: (id: string) => void;
  /** 设置全部区域叠加层显隐（仅 UI 状态）。 */
  setHideAllRegionOverlays: (hidden: boolean) => void;
  /** 切换全部区域叠加层显隐（仅 UI 状态）。 */
  toggleHideAllRegionOverlays: () => void;
  /** @deprecated 旧版编辑模式切换，待 Step 5 统一移除。 */
  setSelectionMode: (mode: SelectionMode) => void;
  /** @deprecated 旧版整组替换锚点行，待 Step 5 统一移除；请使用 `replaceAnchorRegions`。 */
  replaceAnchorLines: (lines: SubtitleAnchorLineDto[]) => void;
  /** @deprecated 旧版新增锚点行，待 Step 5 统一移除；请使用 `addAnchorRegion`。 */
  addAnchorLine: (partial?: Partial<Omit<SubtitleAnchorLineDto, "id">>) => number | null;
  /** @deprecated 旧版局部更新锚点行，待 Step 5 统一移除。 */
  updateAnchorLine: (id: number, patch: Partial<Omit<SubtitleAnchorLineDto, "id">>) => void;
  /** @deprecated 旧版删除指定锚点行，待 Step 5 统一移除。 */
  removeAnchorLine: (id: number) => void;
  /** @deprecated 旧版选中锚点行，待 Step 5 统一移除。 */
  selectAnchorLine: (id: number | null) => void;
  setFrameAnchorProbes: (
    probes: FrameAnchorProbeItemDto[],
    expectedGeneration: number,
  ) => void;
  setFrameDetectedBoxes: (boxes: RoiDto[]) => void;
  setHideAnchorDetections: (hide: boolean) => void;
  clear: () => void;
}

let pending: number | undefined;

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string };
  if (e?.hint) return `${e.message ?? "操作失败"}（${e.hint}）`;
  return String(e?.message ?? err);
}

const INITIAL_REGIONS = regionsFromLegacy({
  roi: DEFAULT_PRIMARY_ROI,
  dualRoi: false,
  secondaryRoi: DEFAULT_SECONDARY_ROI,
  primaryAlignment: DEFAULT_PRIMARY_ALIGNMENT,
  secondaryAlignment: DEFAULT_SECONDARY_ALIGNMENT,
  primaryWrap: DEFAULT_PRIMARY_WRAP,
  secondaryWrap: DEFAULT_SECONDARY_WRAP,
});

/**
 * 由框组派生旧版字段：`regions[0]` 对应主框、`regions[1]` 对应副框；
 * 某槽位不存在时保留上一次的值，保证双框区关闭再开启不丢设置。
 */
function legacyOf(regions: SubtitleRegion[], base: LegacySnapshot): LegacySnapshot {
  const sorted = sortRegions(regions);
  const primary = sorted[0];
  const secondary = sorted[1];
  return {
    roi: primary?.roi ?? base.roi,
    dualRoi: sorted.length >= 2,
    secondaryRoi: secondary?.roi ?? base.secondaryRoi,
    primaryAlignment: primary?.alignment ?? base.primaryAlignment,
    secondaryAlignment: secondary?.alignment ?? base.secondaryAlignment,
    primaryWrap: primary?.wrap ?? base.primaryWrap,
    secondaryWrap: secondary?.wrap ?? base.secondaryWrap,
  };
}

function legacyOfState(state: LegacySnapshot): LegacySnapshot {
  return {
    roi: state.roi,
    dualRoi: state.dualRoi,
    secondaryRoi: state.secondaryRoi,
    primaryAlignment: state.primaryAlignment,
    secondaryAlignment: state.secondaryAlignment,
    primaryWrap: state.primaryWrap,
    secondaryWrap: state.secondaryWrap,
  };
}

interface RegionTokenState {
  regionInstanceEpoch: number;
  regionInstanceTokens: Record<string, number>;
}

type FreshRegionInstances = boolean | ReadonlySet<string>;

function shouldRefreshRegionInstance(
  fresh: FreshRegionInstances | undefined,
  id: string,
): boolean {
  if (fresh === true) return true;
  if (fresh === undefined || fresh === false) return false;
  return fresh.has(id);
}

/** 删除被移除视频路径下的全部区域实例戳，保持单调计数不复用旧戳。 */
function pruneRegionTokens(
  state: RegionTokenState,
  removedPaths: ReadonlySet<string>,
): RegionTokenState {
  if (removedPaths.size === 0) {
    return {
      regionInstanceEpoch: state.regionInstanceEpoch,
      regionInstanceTokens: state.regionInstanceTokens,
    };
  }
  const tokens = { ...state.regionInstanceTokens };
  let changed = false;
  for (const key of Object.keys(tokens)) {
    const separator = key.indexOf("\u0000");
    const path = separator >= 0 ? key.slice(0, separator) : key;
    if (removedPaths.has(path)) {
      delete tokens[key];
      changed = true;
    }
  }
  return {
    regionInstanceEpoch: state.regionInstanceEpoch,
    regionInstanceTokens: changed ? tokens : state.regionInstanceTokens,
  };
}

/**
 * 同步某一视频路径的区域实例戳：
 * - 清理已不在框组中的旧 region ID；
 * - `freshInstances` 指定或本次新增的 region ID 分配新戳；
 * - 其余既有 region ID 保留原戳（缺失时不补造，交给界面负值兼容兜底）。
 */
function syncRegionInstanceTokens(
  state: RegionTokenState,
  path: string | undefined,
  regions: SubtitleRegion[],
  options?: {
    freshInstances?: FreshRegionInstances;
    previousRegionIds?: ReadonlySet<string>;
  },
): RegionTokenState {
  if (!path) {
    return {
      regionInstanceEpoch: state.regionInstanceEpoch,
      regionInstanceTokens: state.regionInstanceTokens,
    };
  }
  const tokens = { ...state.regionInstanceTokens };
  let epoch = state.regionInstanceEpoch;
  let changed = false;
  const prefix = `${path}\u0000`;
  const liveIds = new Set(regions.map((region) => region.id));
  for (const key of Object.keys(tokens)) {
    if (!key.startsWith(prefix)) continue;
    const id = key.slice(prefix.length);
    if (!liveIds.has(id)) {
      delete tokens[key];
      changed = true;
    }
  }
  for (const region of regions) {
    const key = `${prefix}${region.id}`;
    const isFresh = shouldRefreshRegionInstance(
      options?.freshInstances,
      region.id,
    );
    const isNewRegion = options?.previousRegionIds
      ? !options.previousRegionIds.has(region.id)
      : false;
    if (isFresh || isNewRegion) {
      epoch += 1;
      tokens[key] = epoch;
      changed = true;
    }
  }
  return {
    regionInstanceEpoch: epoch,
    regionInstanceTokens: changed ? tokens : state.regionInstanceTokens,
  };
}

function nextPlaybackFrameEpoch(
  currentEpoch: number,
  currentTimeMs: number,
  targetTimeMs: number,
): number {
  return currentTimeMs === targetTimeMs ? currentEpoch : currentEpoch + 1;
}

/**
 * 提交新的框组：同步当前视频的 `regions`、按视频的存档，以及旧版派生字段。
 * 没有视频时写入项目默认框组（首次导入视频前的编辑）。
 */
function commitRegions(
  state: ProjectState,
  next: SubtitleRegion[],
  activeRegionId?: string,
  options?: { freshInstances?: FreshRegionInstances },
): Partial<ProjectState> {
  const normalized = normalizeRegions(next);
  const sorted = sortRegions(normalized);
  const committed = cloneRegions(sorted);
  const path = state.video?.path;
  const tokenPatch = syncRegionInstanceTokens(state, path, committed, {
    freshInstances: options?.freshInstances,
    previousRegionIds: new Set(state.regions.map((region) => region.id)),
  });
  const active = activeRegionId ?? state.activeRegionId;
  const liveRegionIds = new Set(committed.map((region) => region.id));
  const hiddenRegionIds: Record<string, true> = {};
  let hiddenChanged = false;
  for (const id of Object.keys(state.hiddenRegionIds)) {
    if (liveRegionIds.has(id)) {
      hiddenRegionIds[id] = true;
    } else {
      hiddenChanged = true;
    }
  }
  const hiddenPatch: Partial<ProjectState> = hiddenChanged
    ? { hiddenRegionIds }
    : {};
  const secondary = committed[1];
  const beforeAnchors = collectAnchorProbeState(state.regions);
  const afterAnchors = collectAnchorProbeState(committed);
  const anchorsChanged =
    beforeAnchors.signatures.length !== afterAnchors.signatures.length ||
    beforeAnchors.signatures.some(
      (signature, index) => signature !== afterAnchors.signatures[index],
    );
  const probePatch: Partial<ProjectState> = {};
  if (anchorsChanged) {
    const retainedIds = new Set<number>();
    for (const [id, geometry] of afterAnchors.geometryById) {
      if (beforeAnchors.geometryById.get(id) === geometry) retainedIds.add(id);
    }
    probePatch.frameAnchorProbes =
      afterAnchors.geometryById.size === 0
        ? []
        : state.frameAnchorProbes.filter((probe) => retainedIds.has(probe.anchor_id));
    probePatch.anchorProbeGeneration = state.anchorProbeGeneration + 1;
  }
  return {
    ...tokenPatch,
    regions: committed,
    defaultRegions: cloneRegions(committed),
    regionsByVideo: path
      ? { ...state.regionsByVideo, [path]: cloneRegions(committed) }
      : state.regionsByVideo,
    activeRegionId: committed.some((region) => region.id === active) ? active : undefined,
    secondaryDefaults: secondary
      ? { roi: { ...secondary.roi }, alignment: secondary.alignment, wrap: { ...secondary.wrap } }
      : state.secondaryDefaults,
    ...legacyOf(committed, legacyOfState(state)),
    ...probePatch,
    ...hiddenPatch,
  };
}

/** 槽位 2 不存在时改写副框兜底设置，保证旧 setter 不丢值、也不凭空建框。 */
function updateSecondaryDefaults(
  state: ProjectState,
  patch: Partial<ProjectState["secondaryDefaults"]>,
): Partial<ProjectState> {
  const secondaryDefaults = { ...state.secondaryDefaults, ...patch };
  const base = legacyOfState(state);
  return {
    secondaryDefaults,
    ...legacyOf(state.regions, {
      ...base,
      secondaryRoi: secondaryDefaults.roi,
      secondaryAlignment: secondaryDefaults.alignment,
      secondaryWrap: secondaryDefaults.wrap,
    }),
  };
}

/** 切换视频时重新装载它的框组与锚点快照（没配置过则回到项目默认/空锚点）。 */
function activateRegions(state: ProjectState, path: string): Partial<ProjectState> {
  const regions = cloneRegions(state.regionsByVideo[path] ?? state.defaultRegions);
  const anchorLines = path ? (state.anchorLinesByVideo[path] ?? []) : [];
  return {
    regions,
    // 切换/清空视频时清理按裸 ID 记录的隐藏状态，避免同名区域跨视频继承隐藏。
    hiddenRegionIds: {},
    activeRegionId: undefined,
    anchorLines,
    activeAnchorId: null,
    // 切换/清空视频时丢弃上一视频的实时探测框，避免跨视频串帧。
    frameAnchorProbes: [],
    anchorProbeGeneration: state.anchorProbeGeneration + 1,
    frameDetectedBoxes: [],
    frameDetectionGeneration: state.frameDetectionGeneration + 1,
    ...legacyOf(regions, legacyOfState(state)),
  };
}

export const useProject = create<ProjectState>((set, get) => {
  let activeImports = 0;

  const requestPreview = async (video: VideoMetaDto, timeMs: number): Promise<void> => {
    const before = get();
    const requestId = before.requestId + 1;
    set({
      timeMs,
      playbackFrameEpoch: nextPlaybackFrameEpoch(
        before.playbackFrameEpoch,
        before.timeMs,
        timeMs,
      ),
      requestId,
      previewLoading: true,
    });
    try {
      const preview = await ipc.extractPreview({
        path: video.path,
        time_ms: timeMs,
        max_width: 1280,
      });
      if (get().requestId === requestId) {
        set({ preview, previewLoading: false, previewError: undefined });
      }
    } catch (err) {
      if (get().requestId === requestId) {
        set({ previewLoading: false, previewError: errorText(err) });
      }
    }
  };

  const loadVideo = async (video: VideoMetaDto): Promise<void> => {
    const timeMs = Math.min(video.duration_ms, Math.floor(video.duration_ms * 0.1));
    if (pending !== undefined) {
      window.clearTimeout(pending);
      pending = undefined;
    }
    const current = get();
    set({
      video,
      timeMs,
      playbackFrameEpoch: nextPlaybackFrameEpoch(
        current.playbackFrameEpoch,
        current.timeMs,
        timeMs,
      ),
      preview: undefined,
      previewError: undefined,
      isPlaying: false,
      playbackSession: null,
      playbackLoading: false,
      playbackError: null,
      videoActivationId: current.videoActivationId + 1,
      requestId: current.requestId + 1,
      ...activateRegions(current, video.path),
    });
    await requestPreview(video, timeMs);
  };

  return {
    videos: [],
    previewLoading: false,
    importing: false,
    aspectWarnings: [],
    regions: INITIAL_REGIONS,
    defaultRegions: INITIAL_REGIONS,
    regionsByVideo: {},
    secondaryDefaults: {
      roi: { ...DEFAULT_SECONDARY_ROI },
      alignment: DEFAULT_SECONDARY_ALIGNMENT,
      wrap: { ...DEFAULT_SECONDARY_WRAP },
    },
    detectedBoxesByVideo: {},
    hideDetections: false,
    showAuxiliaryBoxes: false,
    hiddenRegionIds: {},
    hideAllRegionOverlays: false,
    selectionMode: "anchor",
    anchorLines: [],
    anchorLinesByVideo: {},
    activeAnchorId: null,
    frameAnchorProbes: [],
    anchorProbeGeneration: 0,
    playbackFrameEpoch: 0,
    frameDetectedBoxes: [],
    frameDetectionGeneration: 0,
    regionInstanceEpoch: 0,
    regionInstanceTokens: {},
    hideAnchorDetections: false,
    roi: { ...DEFAULT_PRIMARY_ROI },
    dualRoi: false,
    secondaryRoi: { ...DEFAULT_SECONDARY_ROI },
    primaryAlignment: DEFAULT_PRIMARY_ALIGNMENT,
    secondaryAlignment: DEFAULT_SECONDARY_ALIGNMENT,
    primaryWrap: { ...DEFAULT_PRIMARY_WRAP },
    secondaryWrap: { ...DEFAULT_SECONDARY_WRAP },
    timeMs: 0,
    isPlaying: false,
    playbackRate: 1,
    volume: 1,
    muted: false,
    playbackSession: null,
    playbackLoading: false,
    playbackError: null,
    videoActivationId: 0,
    detecting: false,
    requestId: 0,
    detect: async (overrides) => {
      set({ detecting: true });
      try {
        const result = await ipc.detectFfmpeg(overrides ?? {});
        set({ ffmpeg: result, detecting: false });
        return result;
      } catch (err) {
        const message = errorText(err);
        set({
          detecting: false,
          ffmpeg: { ok: false, source: "missing", version: message },
        });
        return undefined;
      }
    },
    addVideos: async (paths, options) => {
      const activate = options?.activate !== false;
      // 同一次导入内的重复路径先按原顺序去重。
      const unique = [...new Set(paths)];
      if (unique.length === 0) return { added: [], failed: [] };
      activeImports += 1;
      set({ importing: true });
      const added: VideoMetaDto[] = [];
      const failed: ImportFailure[] = [];
      try {
        for (const path of unique) {
          try {
            const meta = await ipc.probeVideo({ path });
            if (!added.some((v) => v.path === meta.path)) {
              added.push(meta);
            }
          } catch (err) {
            failed.push({ path, message: errorText(err) });
          }
        }
      } finally {
        activeImports = Math.max(0, activeImports - 1);
      }
      let newOnes: VideoMetaDto[] = [];
      let reference: VideoMetaDto | undefined;
      // 基于最新 state 函数式合并去重，防止并发 addVideos 互相覆盖。
      set((s) => {
        const seen = new Set(s.videos.map((v) => v.path));
        newOnes = added.filter((a) => {
          if (seen.has(a.path)) return false;
          seen.add(a.path);
          return true;
        });
        const videos = [...s.videos, ...newOnes];
        reference = videos[0];
        return { importing: activeImports > 0, videos };
      });
      // 分批导入也必须以队列中第一个（基准）视频比较；只提示、不阻断。
      const batch = newOnes.filter((v) => v.path !== reference?.path);
      if (reference && batch.length > 0) {
        try {
          const warnings = await ipc.checkAspectRatios({ reference, batch });
          set((s) => {
            const merged = new Map(s.aspectWarnings.map((w) => [w.path, w]));
            for (const warning of warnings) merged.set(warning.path, warning);
            return { aspectWarnings: [...merged.values()] };
          });
        } catch {
          // 宽高比检查失败不影响导入。
        }
      }
      if (
        activate &&
        newOnes.length > 0 &&
        get().videos.some((v) => v.path === newOnes[0].path)
      ) {
        await loadVideo(newOnes[0]);
      }
      return { added: newOnes, failed };
    },
    openVideo: async (path) => {
      const result = await get().addVideos([path]);
      if (result.failed.length > 0) {
        set({ previewError: result.failed[0].message });
      }
    },
    removeVideos: async (paths) => {
      const removing = new Set(paths);
      if (removing.size === 0) return;
      const state = get();
      const remaining = state.videos.filter((v) => !removing.has(v.path));
      const aspectWarnings = state.aspectWarnings.filter((w) => !removing.has(w.path));
      const regionsByVideo: Record<string, SubtitleRegion[]> = {};
      for (const [path, regions] of Object.entries(state.regionsByVideo)) {
        if (!removing.has(path)) regionsByVideo[path] = regions;
      }
      const detectedBoxesByVideo: Record<string, DetectedBox[]> = {};
      for (const [path, boxes] of Object.entries(state.detectedBoxesByVideo)) {
        if (!removing.has(path)) detectedBoxesByVideo[path] = boxes;
      }
      const anchorLinesByVideo: Record<string, SubtitleAnchorLineDto[]> = {};
      for (const [path, lines] of Object.entries(state.anchorLinesByVideo)) {
        if (!removing.has(path)) anchorLinesByVideo[path] = lines;
      }
      const tokenPatch = pruneRegionTokens(state, removing);
      const current = state.video;
      if (!current || !removing.has(current.path)) {
        set({
          videos: remaining,
          aspectWarnings,
          regionsByVideo,
          detectedBoxesByVideo,
          anchorLinesByVideo,
          ...tokenPatch,
        });
        return;
      }
      // 删除当前预览视频：优先选原顺序中的下一个，末尾删除则回到剩余第一项。
      const index = state.videos.findIndex((v) => v.path === current.path);
      const next =
        state.videos.slice(index + 1).find((v) => !removing.has(v.path)) ?? remaining[0];
      set({
        videos: remaining,
        aspectWarnings,
        regionsByVideo,
        detectedBoxesByVideo,
        anchorLinesByVideo,
        ...tokenPatch,
      });
      if (!next) {
        if (pending !== undefined) {
          window.clearTimeout(pending);
          pending = undefined;
        }
        set((s) => ({
          video: undefined,
          preview: undefined,
          previewError: undefined,
          previewLoading: false,
          timeMs: 0,
          playbackFrameEpoch:
            s.timeMs === 0 ? s.playbackFrameEpoch : s.playbackFrameEpoch + 1,
          isPlaying: false,
          playbackSession: null,
          playbackLoading: false,
          playbackError: null,
          videoActivationId: s.videoActivationId + 1,
          requestId: s.requestId + 1,
          ...activateRegions({ ...s, regionsByVideo, anchorLinesByVideo }, ""),
        }));
        return;
      }
      await loadVideo(next);
    },
    selectVideo: async (path) => {
      const existing = get().videos.find((v) => v.path === path);
      await loadVideo(existing ?? (await ipc.probeVideo({ path })));
    },
    seek: async (timeMs) => {
      const video = get().video;
      if (!video || get().isPlaying) return;
      const target = Math.max(0, Math.min(video.duration_ms, Math.round(timeMs)));
      const requestId = get().requestId + 1;
      set((s) => ({
        timeMs: target,
        requestId,
        ...(s.timeMs !== target
          ? {
              playbackFrameEpoch: s.playbackFrameEpoch + 1,
              frameAnchorProbes: [],
              anchorProbeGeneration: s.anchorProbeGeneration + 1,
              frameDetectedBoxes: [],
              frameDetectionGeneration: s.frameDetectionGeneration + 1,
            }
          : {}),
      }));
      if (pending !== undefined) window.clearTimeout(pending);
      // 150ms 防抖；真正的请求在防抖结束后发出，过期响应由 requestId 丢弃。
      pending = window.setTimeout(() => {
        pending = undefined;
        if (get().isPlaying) return;
        if (get().requestId === requestId) {
          void requestPreview(video, target);
        }
      }, 150);
    },
    retryPreview: async () => {
      if (get().isPlaying) return;
      const video = get().video;
      if (!video) return;
      await requestPreview(video, get().timeMs);
    },
    setPlaying: (isPlaying) => {
      if (isPlaying && pending !== undefined) {
        window.clearTimeout(pending);
        pending = undefined;
      }
      set({ isPlaying });
    },
    setPlaybackTimeMs: (timeMs) => {
      const video = get().video;
      const duration = video ? Math.max(0, Math.round(video.duration_ms)) : 0;
      const raw = Number.isFinite(timeMs) ? Math.round(timeMs) : 0;
      const target = Math.max(0, Math.min(duration, raw));
      if (get().timeMs === target) return;
      // 时间跳变后清空当前帧实时探测框显示；代次保持兼容既有播放控制契约。
      set((s) => ({
        timeMs: target,
        playbackFrameEpoch: s.timeMs === target ? s.playbackFrameEpoch : s.playbackFrameEpoch + 1,
        ...(s.frameAnchorProbes.length > 0 ? { frameAnchorProbes: [] } : {}),
      }));
    },
    setPlaybackRate: (rate) => {
      if (!Number.isFinite(rate)) return;
      set({
        playbackRate: Math.min(MAX_PLAYBACK_RATE, Math.max(MIN_PLAYBACK_RATE, rate)),
      });
    },
    setVolume: (volume) => {
      if (!Number.isFinite(volume)) return;
      set({ volume: Math.min(1, Math.max(0, volume)) });
    },
    setMuted: (muted) => set({ muted }),
    setPlaybackSession: (playbackSession) => set({ playbackSession }),
    setPlaybackLoading: (playbackLoading) => set({ playbackLoading }),
    setPlaybackError: (playbackError) => set({ playbackError }),
    resetPlayback: () =>
      set({
        isPlaying: false,
        playbackSession: null,
        playbackLoading: false,
        playbackError: null,
      }),
    setRoi: (roi) =>
      set((s) => {
        const sorted = sortRegions(s.regions);
        const primary = sorted[0];
        const nextRoi = clampRoi(roi);
        const next = primary
          ? sorted.map((region) => (region.id === primary.id ? { ...region, roi: nextRoi } : region))
          : [
              createRegion({
                slot: 1,
                roi: nextRoi,
                alignment: s.primaryAlignment,
                wrap: s.primaryWrap,
                origin: "manual",
              }),
            ];
        return commitRegions(s, next, primary?.id);
      }),
    setDualRoi: (enabled) =>
      set((s) => {
        const sorted = sortRegions(s.regions);
        if (enabled) {
          if (sorted.length >= 2) return {};
          const slot = nextFreeSlot(sorted) ?? 1;
          const region = createRegion({
            slot,
            roi: s.secondaryDefaults.roi,
            alignment: s.secondaryDefaults.alignment,
            wrap: s.secondaryDefaults.wrap,
            origin: "manual",
          });
          return commitRegions(s, [...sorted, region], region.id);
        }
        // 关闭双框区：只有 1~2 个框时隐藏副框；多框管理下不再用旧开关裁剪框组。
        if (sorted.length > 2) return {};
        const primary = sorted[0];
        return commitRegions(s, primary ? [primary] : [], primary?.id);
      }),
    setSecondaryRoi: (roi) =>
      set((s) => {
        const sorted = sortRegions(s.regions);
        const secondary = sorted[1];
        if (!secondary) return updateSecondaryDefaults(s, { roi: clampRoi(roi) });
        return commitRegions(
          s,
          sorted.map((region) =>
            region.id === secondary.id ? { ...region, roi: clampRoi(roi) } : region,
          ),
          s.activeRegionId,
        );
      }),
    setPrimaryAlignment: (alignment) =>
      set((s) => {
        const sorted = sortRegions(s.regions);
        const primary = sorted[0];
        if (!primary) {
          const region = createRegion({
            slot: 1,
            roi: s.roi,
            alignment,
            wrap: s.primaryWrap,
            origin: "manual",
          });
          return commitRegions(s, [region], region.id);
        }
        return commitRegions(
          s,
          sorted.map((region) =>
            region.id === primary.id ? { ...region, alignment } : region,
          ),
          s.activeRegionId,
        );
      }),
    setSecondaryAlignment: (alignment) =>
      set((s) => {
        const sorted = sortRegions(s.regions);
        const secondary = sorted[1];
        if (!secondary) return updateSecondaryDefaults(s, { alignment });
        return commitRegions(
          s,
          sorted.map((region) =>
            region.id === secondary.id ? { ...region, alignment } : region,
          ),
          s.activeRegionId,
        );
      }),
    setPrimaryWrap: (wrap) =>
      set((s) => {
        const nextWrap = normalizeSubtitleWrap(wrap);
        const sorted = sortRegions(s.regions);
        const primary = sorted[0];
        if (!primary) {
          const region = createRegion({
            slot: 1,
            roi: s.roi,
            alignment: s.primaryAlignment,
            wrap: nextWrap,
            origin: "manual",
          });
          return commitRegions(s, [region], region.id);
        }
        return commitRegions(
          s,
          sorted.map((region) => (region.id === primary.id ? { ...region, wrap: nextWrap } : region)),
          s.activeRegionId,
        );
      }),
    setSecondaryWrap: (wrap) =>
      set((s) => {
        const nextWrap = normalizeSubtitleWrap(wrap);
        const sorted = sortRegions(s.regions);
        const secondary = sorted[1];
        if (!secondary) return updateSecondaryDefaults(s, { wrap: nextWrap });
        return commitRegions(
          s,
          sorted.map((region) =>
            region.id === secondary.id ? { ...region, wrap: nextWrap } : region,
          ),
          s.activeRegionId,
        );
      }),
    selectRegion: (id) =>
      set((s) => ({
        activeRegionId: id && s.regions.some((region) => region.id === id) ? id : undefined,
      })),
    addRegion: (roi, options) => {
      const s = get();
      // 清理 0×0 等无效空占位框，避免新增框落到槽位 2 而槽位 1 幽灵残留。
      const validRegions = s.regions.filter((region) => hasRoi(region.roi));
      if (!canAddRegion(validRegions)) return undefined;
      const slot = nextFreeSlot(validRegions);
      if (slot === undefined) return undefined;
      const nextRoi = clampRoi(roi ?? defaultRegionRoi(validRegions));
      const region = createRegion({
        slot,
        roi: nextRoi,
        language: options?.language ?? "auto",
        alignment: alignmentForRoi(nextRoi),
        wrap: EMPTY_SUBTITLE_WRAP,
        origin: "manual",
      });
      set(commitRegions(s, [...validRegions, region], region.id));
      return region.id;
    },
    updateRegion: (id, patch) =>
      set((s) => {
        const next = s.regions.map((region) => {
          if (region.id !== id) return region;
          const merged = { ...region, ...patch, id: region.id, slot: region.slot };
          const nextRegion: SubtitleRegion = {
            ...merged,
            roi: clampRoi(merged.roi),
            wrap: normalizeSubtitleWrap(merged.wrap),
          };
          if ("role" in patch) {
            if (patch.role === undefined) {
              delete nextRegion.role;
            } else {
              nextRegion.role = normalizeRegionRole(patch.role);
            }
          }
          if ("name" in patch) {
            const name = normalizeRegionName(patch.name);
            if (name === undefined) {
              delete nextRegion.name;
            } else if (isValidRegionName(name)) {
              nextRegion.name = name;
            } else if (region.name !== undefined) {
              nextRegion.name = region.name;
            } else {
              delete nextRegion.name;
            }
          }
          // box patch 显式清空/携带非法 anchor 时不保留脏锚点，避免自由框残留锚点数据。
          if (!isValidRegionAnchor(nextRegion.anchor)) {
            delete nextRegion.anchor;
          }
          return nextRegion;
        });
        return commitRegions(s, next, s.activeRegionId);
      }),
    removeRegion: (id) =>
      set((s) => {
        const next = s.regions.filter((region) => region.id !== id);
        const active = s.activeRegionId === id ? undefined : s.activeRegionId;
        return commitRegions(s, next, active);
      }),
    replaceRegions: (regions) =>
      set((s) => {
        const next = normalizeRegions(regions).slice(0, MAX_REGIONS);
        return {
          ...commitRegions(s, next, s.activeRegionId, { freshInstances: true }),
          hiddenRegionIds: {},
        };
      }),
    resetRegions: () =>
      set((s) => {
        const blank = createRegion({
          slot: 1,
          roi: { x: 0, y: 0, w: 0, h: 0 },
          alignment: s.primaryAlignment,
          wrap: s.primaryWrap,
          origin: "manual",
        });
        return {
          ...commitRegions(s, [blank], blank.id, { freshInstances: true }),
          hiddenRegionIds: {},
        };
      }),
    addAnchorRegion: (input) => {
      const s = get();
      const effectiveRegions = s.regions.filter(isEffectiveRegion);
      if (effectiveRegions.length >= MAX_SUBTITLE_REGIONS) return null;
      const slot = nextFreeSlot(effectiveRegions);
      if (slot === undefined) return null;
      const anchorRegions: SubtitleRegion[] = [];
      const used = new Set<number>();
      let maxUsed = 0;
      for (const region of effectiveRegions) {
        if (getRegionKind(region) !== "anchor" || !region.anchor) continue;
        anchorRegions.push(region);
        used.add(region.anchor.id);
        if (region.anchor.id > maxUsed) maxUsed = region.anchor.id;
      }
      let anchorId: number;
      if (maxUsed < MAX_ANCHOR_ID) {
        anchorId = maxUsed + 1;
      } else {
        anchorId = 1;
        while (used.has(anchorId) && anchorId <= MAX_ANCHOR_ID) anchorId += 1;
      }
      if (!isValidAnchorId(anchorId)) return null;
      const index = anchorRegions.length;
      const base: SubtitleAnchorLineDto = {
        id: anchorId,
        cx: DEFAULT_ANCHOR_CX,
        cy: clampFinite(0.9 - index * ANCHOR_VERTICAL_STEP, DEFAULT_ANCHOR_CY, 0, 1),
        height: DEFAULT_ANCHOR_HEIGHT,
        dedup_expand_x: DEFAULT_ANCHOR_EXPAND_X,
        dedup_expand_y: DEFAULT_ANCHOR_EXPAND_Y,
      };
      const line = patchAnchorLine(base, {
        cx: input?.cx,
        cy: input?.cy,
        height: input?.height,
        language: input?.language,
        dedup_expand_x: input?.dedup_expand_x,
        dedup_expand_y: input?.dedup_expand_y,
        vlm_safe_roi: input?.vlm_safe_roi,
      });
      if (!isValidRegionAnchor(line)) return null;
      const usedRegionIds = new Set(effectiveRegions.map((region) => region.id));
      const regionId = uniqueRegionId(`anchor-${anchorId}`, usedRegionIds);
      const region = createAnchorRegion(line, slot, {
        id: regionId,
        alignment: input?.alignment,
        wrap: input?.wrap,
        origin: input?.origin ?? "manual",
        role: input?.role ?? "dialogue",
        name: input?.name,
      });
      set(commitRegions(s, [...effectiveRegions, region], region.id));
      return region;
    },
    updateAnchorRegion: (regionId, patch) => {
      const s = get();
      const target = s.regions.find((region) => region.id === regionId);
      if (!target || getRegionKind(target) !== "anchor" || !target.anchor) return false;
      const current = target.anchor;
      const nextAnchor: RegionAnchorLineDto = { ...current, ...patch, id: current.id };
      const geometryChanged =
        nextAnchor.cy !== current.cy || nextAnchor.height !== current.height;
      if (geometryChanged && patch.vlm_safe_roi === undefined) {
        nextAnchor.vlm_safe_roi = undefined;
      }
      if (nextAnchor.vlm_safe_roi) {
        nextAnchor.vlm_safe_roi = { ...nextAnchor.vlm_safe_roi };
      }
      if (!isValidRegionAnchor(nextAnchor)) return false;
      const nextRegion: SubtitleRegion = {
        ...target,
        anchor: nextAnchor,
        roi: anchorToBandRoi(nextAnchor),
      };
      if (patch.language !== undefined) {
        nextRegion.language = normalizeRegionLanguage(patch.language);
      }
      set(
        commitRegions(
          s,
          s.regions.map((region) => (region.id === regionId ? nextRegion : region)),
          s.activeRegionId,
        ),
      );
      return true;
    },
    addBoxRegion: (roi, overrides) => {
      const s = get();
      // 与 `addRegion` 一致：清理 0×0 空白占位框，避免新框落到槽位 2 而槽位 1 幽灵残留；
      // 合法窄锚点区域按 `isEffectiveRegion` 保留，不得因 ROI 小于 hasRoi 阈值被误删。
      const effectiveRegions = s.regions.filter(isEffectiveRegion);
      if (effectiveRegions.length >= MAX_SUBTITLE_REGIONS) return null;
      const slot = nextFreeSlot(effectiveRegions);
      if (slot === undefined) return null;
      const nextRoi = clampRoi(roi ?? defaultRegionRoi(effectiveRegions));
      const region = createRegion({
        slot,
        roi: nextRoi,
        language: overrides?.language,
        alignment: overrides?.alignment,
        wrap: overrides?.wrap,
        origin: overrides?.origin ?? "manual",
        role: overrides?.role ?? "general",
        name: overrides?.name,
      });
      set(commitRegions(s, [...effectiveRegions, region], region.id));
      return region;
    },
    replaceAnchorRegions: (anchors, options) => {
      const s = get();
      const preserve = options?.preserveBoxRegions ?? true;
      const preferBoxes = preserve && options?.preferExistingBoxes === true;
      const path = options?.videoPath ?? s.video?.path;
      const isActive = !path || path === s.video?.path;
      const existing = path
        ? isActive
          ? s.regions
          : (s.regionsByVideo[path] ?? s.defaultRegions)
        : s.regions;
      const result: SubtitleRegion[] = [];
      const usedIds = new Set<string>();
      const existingAnchorCounts = new Map<number, number>();
      const existingAnchorMeta = new Map<number, { role?: RegionRole; name?: string }>();
      for (const region of existing) {
        if (!isValidRegionAnchor(region.anchor)) continue;
        const anchorId = region.anchor.id;
        existingAnchorCounts.set(anchorId, (existingAnchorCounts.get(anchorId) ?? 0) + 1);
        existingAnchorMeta.set(anchorId, { role: region.role, name: region.name });
      }

      const pushBoxes = (preserveBoxSlots: boolean) => {
        const boxes = existing.filter(
          (region) => getRegionKind(region) === "box" && isEffectiveRegion(region),
        );
        for (const box of boxes) {
          if (result.length >= MAX_SUBTITLE_REGIONS) break;
          const usedSlots = new Set(result.map((region) => region.slot));
          const preferredSlot = preserveBoxSlots ? normalizeSlot(box.slot) : undefined;
          const slot =
            preferredSlot !== undefined && !usedSlots.has(preferredSlot)
              ? preferredSlot
              : nextFreeSlot(result);
          if (slot === undefined) break;
          const id = uniqueRegionId(box.id, usedIds);
          usedIds.add(id);
          const copy = cloneRegion(box);
          copy.id = id;
          copy.slot = slot;
          copy.roi = clampRoi(copy.roi);
          copy.language = copy.language ?? "auto";
          copy.wrap = normalizeSubtitleWrap(copy.wrap);
          delete copy.anchor;
          result.push(copy);
        }
      };

      const pushAnchors = (source: SubtitleAnchorLineDto[], strictValidity: boolean) => {
        const validAnchors = strictValidity
          ? source.filter((line) => isValidRegionAnchor(line))
          : source;
        const sanitized = sanitizeRegionAnchorLines(validAnchors);
        const targetAnchorCounts = new Map<number, number>();
        for (const anchor of sanitized) {
          targetAnchorCounts.set(anchor.id, (targetAnchorCounts.get(anchor.id) ?? 0) + 1);
        }
        for (const anchor of sanitized) {
          if (result.length >= MAX_SUBTITLE_REGIONS) break;
          const slot = nextFreeSlot(result);
          if (slot === undefined) break;
          const id = uniqueRegionId(`anchor-${anchor.id}`, usedIds);
          usedIds.add(id);
          const matched =
            existingAnchorCounts.get(anchor.id) === 1 &&
            targetAnchorCounts.get(anchor.id) === 1
              ? existingAnchorMeta.get(anchor.id)
              : undefined;
          result.push(
            createAnchorRegion(anchor, slot, {
              id,
              role: matched !== undefined ? (matched.role ?? "general") : "dialogue",
              name: matched?.name,
            }),
          );
        }
      };

      if (preferBoxes) {
        pushBoxes(true);
        pushAnchors(anchors, true);
      } else {
        pushAnchors(anchors, false);
        if (preserve) pushBoxes(false);
      }
      const sorted = normalizeRegions(result);
      if (isActive) {
        const activeId = sorted.some((region) => region.id === s.activeRegionId)
          ? s.activeRegionId
          : sorted[0]?.id;
        set(commitRegions(s, sorted, activeId, { freshInstances: true }));
      } else if (path) {
        set((current) => ({
          ...syncRegionInstanceTokens(current, path, sorted, {
            freshInstances: true,
          }),
          regionsByVideo: {
            ...current.regionsByVideo,
            [path]: cloneRegions(sorted),
          },
        }));
      }
      return sorted;
    },
    migrateLegacySelection: (input, videoPath, options) => {
      const regions = migrateLegacySelectionToMixedRegions(input);
      const path = videoPath ?? get().video?.path;
      if (options?.silent) {
        if (!path) return regions;
        set((current) => ({
          ...syncRegionInstanceTokens(current, path, regions, {
            freshInstances: true,
          }),
          regionsByVideo: {
            ...current.regionsByVideo,
            [path]: cloneRegions(regions),
          },
        }));
        return regions;
      }
      const s = get();
      if (!path || path === s.video?.path) {
        const activeId = regions.some((region) => region.id === s.activeRegionId)
          ? s.activeRegionId
          : regions[0]?.id;
        set(commitRegions(s, regions, activeId, { freshInstances: true }));
      } else {
        set((current) => ({
          ...syncRegionInstanceTokens(current, path, regions, {
            freshInstances: true,
          }),
          regionsByVideo: {
            ...current.regionsByVideo,
            [path]: cloneRegions(regions),
          },
        }));
      }
      return regions;
    },
    applyRegionsToVideos: (targetVideoPaths) => {
      const state = get();
      const source = state.regions;
      const sourceMeta = state.video;
      const result: ApplyRegionsResult = {
        count: 0,
        applied: [],
        aspectWarnings: [],
        missing: [],
        previousMap: {},
      };
      if (source.length === 0) return result;

      const next = { ...state.regionsByVideo };
      let tokenState: RegionTokenState = {
        regionInstanceEpoch: state.regionInstanceEpoch,
        regionInstanceTokens: state.regionInstanceTokens,
      };
      const sourceAspect =
        sourceMeta && sourceMeta.width > 0 && sourceMeta.height > 0
          ? sourceMeta.width / sourceMeta.height
          : undefined;

      for (const path of targetVideoPaths) {
        if (sourceMeta && path === sourceMeta.path) continue;
        const meta = state.videos.find((video) => video.path === path);
        if (!meta) {
          result.missing.push(path);
          continue;
        }
        result.previousMap[path] = cloneRegions(next[path] ?? state.defaultRegions);
        next[path] = cloneRegions(copyRegions(source));
        tokenState = syncRegionInstanceTokens(tokenState, path, next[path], {
          freshInstances: true,
        });
        result.applied.push(path);
        result.count += 1;
        if (sourceAspect && meta.width > 0 && meta.height > 0) {
          const targetAspect = meta.width / meta.height;
          const deviation = Math.abs(targetAspect / sourceAspect - 1);
          if (deviation > 0.05) result.aspectWarnings.push(path);
        }
      }

      if (result.count > 0) set({ regionsByVideo: next, ...tokenState });
      return result;
    },
    setDetectedBoxes: (path, boxes) =>
      set((s) => ({
        detectedBoxesByVideo: {
          ...s.detectedBoxesByVideo,
          [path]: boxes,
        },
      })),
    setHideDetections: (hideDetections) => set({ hideDetections }),
    setShowAuxiliaryBoxes: (showAuxiliaryBoxes) => set({ showAuxiliaryBoxes }),
    toggleAuxiliaryBoxes: () =>
      set((s) => ({ showAuxiliaryBoxes: !s.showAuxiliaryBoxes })),
    setRegionHidden: (id, hidden) =>
      set((s) => {
        if (hidden) {
          if (s.hiddenRegionIds[id]) return {};
          return { hiddenRegionIds: { ...s.hiddenRegionIds, [id]: true } };
        }
        if (!s.hiddenRegionIds[id]) return {};
        const hiddenRegionIds = { ...s.hiddenRegionIds };
        delete hiddenRegionIds[id];
        return { hiddenRegionIds };
      }),
    toggleRegionHidden: (id) =>
      set((s) => {
        const hiddenRegionIds = { ...s.hiddenRegionIds };
        if (hiddenRegionIds[id]) {
          delete hiddenRegionIds[id];
        } else {
          hiddenRegionIds[id] = true;
        }
        return { hiddenRegionIds };
      }),
    setHideAllRegionOverlays: (hideAllRegionOverlays) => set({ hideAllRegionOverlays }),
    toggleHideAllRegionOverlays: () =>
      set((s) => ({ hideAllRegionOverlays: !s.hideAllRegionOverlays })),
    setSelectionMode: (selectionMode) =>
      set((s) => ({
        selectionMode,
        ...(selectionMode === "box"
          ? {
              frameDetectedBoxes: [],
              frameDetectionGeneration: s.frameDetectionGeneration + 1,
            }
          : {}),
      })),
    replaceAnchorLines: (lines) =>
      set((s) => {
        const seen = new Set<number>();
        const next: SubtitleAnchorLineDto[] = [];
        for (const line of lines) {
          if (!isValidAnchorId(line.id) || seen.has(line.id)) continue;
          seen.add(line.id);
          next.push(sanitizeAnchorLine(line));
          if (next.length >= MAX_REGIONS) break;
        }
        const ids = new Set(next.map((line) => line.id));
        const activeAnchorId =
          s.activeAnchorId !== null && ids.has(s.activeAnchorId)
            ? s.activeAnchorId
            : (next[0]?.id ?? null);
        const path = s.video?.path;
        return {
          anchorLines: next,
          anchorLinesByVideo: path
            ? { ...s.anchorLinesByVideo, [path]: next }
            : s.anchorLinesByVideo,
          activeAnchorId,
          frameAnchorProbes: [],
          anchorProbeGeneration: s.anchorProbeGeneration + 1,
        };
      }),
    addAnchorLine: (partial) => {
      const s = get();
      if (s.anchorLines.length >= MAX_REGIONS) return null;
      const used = new Set<number>();
      let maxUsed = 0;
      for (const line of s.anchorLines) {
        if (!isValidAnchorId(line.id)) continue;
        used.add(line.id);
        if (line.id > maxUsed) maxUsed = line.id;
      }
      let id: number;
      if (maxUsed < MAX_ANCHOR_ID) {
        id = maxUsed + 1;
      } else {
        id = 1;
        while (used.has(id)) id += 1;
      }
      const index = s.anchorLines.length;
      const base: SubtitleAnchorLineDto = {
        id,
        cx: DEFAULT_ANCHOR_CX,
        cy: clampFinite(
          0.9 - index * ANCHOR_VERTICAL_STEP,
          DEFAULT_ANCHOR_CY,
          0,
          1,
        ),
        height: DEFAULT_ANCHOR_HEIGHT,
        dedup_expand_x: DEFAULT_ANCHOR_EXPAND_X,
        dedup_expand_y: DEFAULT_ANCHOR_EXPAND_Y,
      };
      const line = patchAnchorLine(base, partial ?? {});
      const anchorLines = [...s.anchorLines, line];
      const path = s.video?.path;
      set({
        anchorLines,
        anchorLinesByVideo: path
          ? { ...s.anchorLinesByVideo, [path]: anchorLines }
          : s.anchorLinesByVideo,
        activeAnchorId: id,
        anchorProbeGeneration: s.anchorProbeGeneration + 1,
      });
      return id;
    },
    updateAnchorLine: (id, patch) =>
      set((s) => {
        let matched = false;
        let probeParamsChanged = false;
        const anchorLines = s.anchorLines.map((line) => {
          if (line.id !== id) return line;
          matched = true;
          const next = patchAnchorLine(line, patch);
          if (!probeParamsEqual(line, next)) probeParamsChanged = true;
          return next;
        });
        if (!matched) return {};
        const path = s.video?.path;
        return {
          anchorLines,
          anchorLinesByVideo: path
            ? { ...s.anchorLinesByVideo, [path]: anchorLines }
            : s.anchorLinesByVideo,
          ...(probeParamsChanged
            ? {
                frameAnchorProbes: s.frameAnchorProbes.filter(
                  (probe) => probe.anchor_id !== id,
                ),
                anchorProbeGeneration: s.anchorProbeGeneration + 1,
              }
            : {}),
        };
      }),
    removeAnchorLine: (id) =>
      set((s) => {
        const anchorLines = s.anchorLines.filter((line) => line.id !== id);
        if (anchorLines.length === s.anchorLines.length) return {};
        const path = s.video?.path;
        return {
          anchorLines,
          anchorLinesByVideo: path
            ? { ...s.anchorLinesByVideo, [path]: anchorLines }
            : s.anchorLinesByVideo,
          activeAnchorId:
            s.activeAnchorId === id ? (anchorLines[0]?.id ?? null) : s.activeAnchorId,
          frameAnchorProbes: s.frameAnchorProbes.filter((probe) => probe.anchor_id !== id),
          anchorProbeGeneration: s.anchorProbeGeneration + 1,
        };
      }),
    selectAnchorLine: (id) =>
      set((s) => {
        if (id === null) return { activeAnchorId: null };
        if (!s.anchorLines.some((line) => line.id === id)) return {};
        return { activeAnchorId: id };
      }),
    setFrameAnchorProbes: (probes, expectedGeneration) =>
      set((s) => {
        if (
          typeof expectedGeneration !== "number" ||
          expectedGeneration !== s.anchorProbeGeneration
        ) {
          return {};
        }
        const validIds = new Set<number>();
        for (const region of s.regions) {
          if (isValidRegionAnchor(region.anchor)) validIds.add(region.anchor.id);
        }
        for (const line of s.anchorLines) {
          if (isValidRegionAnchor(line)) validIds.add(line.id);
        }
        return {
          frameAnchorProbes: probes.filter((probe) => validIds.has(probe.anchor_id)),
        };
      }),
    setFrameDetectedBoxes: (frameDetectedBoxes) => set({ frameDetectedBoxes }),
    setHideAnchorDetections: (hide) => set({ hideAnchorDetections: hide }),
    clear: () => {
      if (pending !== undefined) {
        window.clearTimeout(pending);
        pending = undefined;
      }
      set((s) => ({
        video: undefined,
        preview: undefined,
        previewError: undefined,
        previewLoading: false,
        timeMs: 0,
        playbackFrameEpoch: 0,
        isPlaying: false,
        playbackSession: null,
        playbackLoading: false,
        playbackError: null,
        videoActivationId: s.videoActivationId + 1,
        requestId: s.requestId + 1,
        regionInstanceTokens: {},
        ...activateRegions(s, ""),
        // 重置项目时恢复初始锚点状态，避免跨视频串帧。
        selectionMode: "anchor",
        anchorLines: [],
        anchorLinesByVideo: {},
        activeAnchorId: null,
        frameAnchorProbes: [],
        hideAnchorDetections: false,
        showAuxiliaryBoxes: false,
        hiddenRegionIds: {},
        hideAllRegionOverlays: false,
      }));
    },
  };
});
