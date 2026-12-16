import { create } from "zustand";

import * as ipc from "../ipc/commands";
import type {
  AspectWarningDto,
  DetectFfmpegRequest,
  DetectFfmpegResult,
  PreviewFrameDto,
  RoiDto,
  SubtitleAlignment,
  SubtitleWrap,
  VideoMetaDto,
} from "../ipc/types";
import {
  MAX_REGIONS,
  alignmentForRoi,
  canAddRegion,
  copyRegions,
  createRegion,
  defaultRegionRoi,
  nextFreeSlot,
  normalizeRegions,
  regionsFromLegacy,
  sortRegions,
  type DetectedBox,
  type RegionLanguage,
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
  timeMs: number;
  ffmpeg?: DetectFfmpegResult;
  detecting: boolean;
  /** 预览请求序号：丢弃过期响应。 */
  requestId: number;
  detect: (overrides?: DetectFfmpegRequest) => Promise<DetectFfmpegResult | undefined>;
  addVideos: (paths: string[]) => Promise<ImportResult>;
  /** 从待开始列表移除视频；删除当前预览视频时自动切到下一个，空列表则清空预览。 */
  removeVideos: (paths: string[]) => Promise<void>;
  openVideo: (path: string) => Promise<void>;
  selectVideo: (path: string) => Promise<void>;
  seek: (timeMs: number) => Promise<void>;
  retryPreview: () => Promise<void>;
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
  /** 把当前视频的框组复制到指定视频，返回复制数量、比例告警与撤销快照。 */
  applyRegionsToVideos: (targetVideoPaths: string[]) => ApplyRegionsResult;
  setDetectedBoxes: (path: string, boxes: DetectedBox[]) => void;
  setHideDetections: (hidden: boolean) => void;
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

/**
 * 提交新的框组：同步当前视频的 `regions`、按视频的存档，以及旧版派生字段。
 * 没有视频时写入项目默认框组（首次导入视频前的编辑）。
 */
function commitRegions(
  state: ProjectState,
  next: SubtitleRegion[],
  activeRegionId?: string,
): Partial<ProjectState> {
  const sorted = sortRegions(next);
  const path = state.video?.path;
  const active = activeRegionId ?? state.activeRegionId;
  const secondary = sorted[1];
  return {
    regions: sorted,
    defaultRegions: sorted,
    regionsByVideo: path ? { ...state.regionsByVideo, [path]: sorted } : state.regionsByVideo,
    activeRegionId: sorted.some((region) => region.id === active) ? active : undefined,
    secondaryDefaults: secondary
      ? { roi: secondary.roi, alignment: secondary.alignment, wrap: secondary.wrap }
      : state.secondaryDefaults,
    ...legacyOf(sorted, legacyOfState(state)),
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

/** 切换视频时重新装载它的框组（没配置过则回到项目默认）。 */
function activateRegions(state: ProjectState, path: string): Partial<ProjectState> {
  const regions = state.regionsByVideo[path] ?? state.defaultRegions;
  return {
    regions,
    activeRegionId: undefined,
    ...legacyOf(regions, legacyOfState(state)),
  };
}

export const useProject = create<ProjectState>((set, get) => {
  let activeImports = 0;

  const requestPreview = async (video: VideoMetaDto, timeMs: number): Promise<void> => {
    const requestId = get().requestId + 1;
    set({ timeMs, requestId, previewLoading: true });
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
    set({
      video,
      timeMs,
      preview: undefined,
      previewError: undefined,
      requestId: get().requestId + 1,
      ...activateRegions(get(), video.path),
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
    roi: { ...DEFAULT_PRIMARY_ROI },
    dualRoi: false,
    secondaryRoi: { ...DEFAULT_SECONDARY_ROI },
    primaryAlignment: DEFAULT_PRIMARY_ALIGNMENT,
    secondaryAlignment: DEFAULT_SECONDARY_ALIGNMENT,
    primaryWrap: { ...DEFAULT_PRIMARY_WRAP },
    secondaryWrap: { ...DEFAULT_SECONDARY_WRAP },
    timeMs: 0,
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
    addVideos: async (paths) => {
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
      if (newOnes.length > 0 && get().videos.some((v) => v.path === newOnes[0].path)) {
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
      const current = state.video;
      if (!current || !removing.has(current.path)) {
        set({ videos: remaining, aspectWarnings, regionsByVideo, detectedBoxesByVideo });
        return;
      }
      // 删除当前预览视频：优先选原顺序中的下一个，末尾删除则回到剩余第一项。
      const index = state.videos.findIndex((v) => v.path === current.path);
      const next =
        state.videos.slice(index + 1).find((v) => !removing.has(v.path)) ?? remaining[0];
      set({ videos: remaining, aspectWarnings, regionsByVideo, detectedBoxesByVideo });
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
          requestId: s.requestId + 1,
          ...activateRegions({ ...s, regionsByVideo }, ""),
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
      if (!video) return;
      const target = Math.max(0, Math.min(video.duration_ms, Math.round(timeMs)));
      const requestId = get().requestId + 1;
      set({ timeMs: target, requestId });
      if (pending !== undefined) window.clearTimeout(pending);
      // 150ms 防抖；真正的请求在防抖结束后发出，过期响应由 requestId 丢弃。
      pending = window.setTimeout(() => {
        pending = undefined;
        if (get().requestId === requestId) {
          void requestPreview(video, target);
        }
      }, 150);
    },
    retryPreview: async () => {
      const video = get().video;
      if (!video) return;
      await requestPreview(video, get().timeMs);
    },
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
          return {
            ...merged,
            roi: clampRoi(merged.roi),
            wrap: normalizeSubtitleWrap(merged.wrap),
          };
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
        return commitRegions(s, next, s.activeRegionId);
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
        return commitRegions(s, [blank], blank.id);
      }),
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
        result.previousMap[path] = next[path] ?? state.defaultRegions;
        next[path] = copyRegions(source);
        result.applied.push(path);
        result.count += 1;
        if (sourceAspect && meta.width > 0 && meta.height > 0) {
          const targetAspect = meta.width / meta.height;
          const deviation = Math.abs(targetAspect / sourceAspect - 1);
          if (deviation > 0.05) result.aspectWarnings.push(path);
        }
      }

      if (result.count > 0) set({ regionsByVideo: next });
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
        requestId: s.requestId + 1,
        ...activateRegions(s, ""),
      }));
    },
  };
});
