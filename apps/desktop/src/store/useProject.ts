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
import { EMPTY_SUBTITLE_WRAP, normalizeSubtitleWrap } from "../lib/subtitleWrap";

/** 副框区默认位置：画面上方一行（双层字幕常见布局）。 */
export const DEFAULT_SECONDARY_ROI: RoiDto = { x: 0.05, y: 0.04, w: 0.9, h: 0.1 };
export const DEFAULT_PRIMARY_ALIGNMENT: SubtitleAlignment = "an2";
export const DEFAULT_SECONDARY_ALIGNMENT: SubtitleAlignment = "an8";
/** 默认不对识别正文做首尾包装。 */
export const DEFAULT_PRIMARY_WRAP: SubtitleWrap = { ...EMPTY_SUBTITLE_WRAP };
export const DEFAULT_SECONDARY_WRAP: SubtitleWrap = { ...EMPTY_SUBTITLE_WRAP };

export interface ImportFailure {
  path: string;
  message: string;
}

export interface ImportResult {
  added: VideoMetaDto[];
  failed: ImportFailure[];
}

interface ProjectState {
  videos: VideoMetaDto[];
  video?: VideoMetaDto;
  preview?: PreviewFrameDto;
  previewLoading: boolean;
  previewError?: string;
  importing: boolean;
  /** 批量导入时的宽高比偏差（>5% 才返回），不阻断流程。 */
  aspectWarnings: AspectWarningDto[];
  roi: RoiDto;
  /** 双框区（主字幕 + 副字幕）开关；默认关闭。 */
  dualRoi: boolean;
  secondaryRoi: RoiDto;
  primaryAlignment: SubtitleAlignment;
  secondaryAlignment: SubtitleAlignment;
  /** 主框区字幕首尾包装；默认「无」。 */
  primaryWrap: SubtitleWrap;
  /** 副框区字幕首尾包装；仅双框区入队/试识别时生效。 */
  secondaryWrap: SubtitleWrap;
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
  clear: () => void;
}

let pending: number | undefined;

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string };
  if (e?.hint) return `${e.message ?? "操作失败"}（${e.hint}）`;
  return String(e?.message ?? err);
}

export const useProject = create<ProjectState>((set, get) => {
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
    set({ video, timeMs, preview: undefined, previewError: undefined, requestId: get().requestId + 1 });
    await requestPreview(video, timeMs);
  };

  return {
    videos: [],
    previewLoading: false,
    importing: false,
    aspectWarnings: [],
    roi: { x: 0.05, y: 0.8, w: 0.9, h: 0.12 },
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
      set({ importing: true });
      const existing = get().videos;
      const added: VideoMetaDto[] = [];
      const failed: ImportFailure[] = [];
      for (const path of unique) {
        try {
          const meta = await ipc.probeVideo({ path });
          if (
            !existing.some((v) => v.path === meta.path) &&
            !added.some((v) => v.path === meta.path)
          ) {
            added.push(meta);
          }
        } catch (err) {
          failed.push({ path, message: errorText(err) });
        }
      }
      const newOnes = added.filter((a) => !existing.some((v) => v.path === a.path));
      set({ importing: false, videos: [...existing, ...newOnes] });
      // 分批导入也必须以队列中第一个（基准）视频比较；只提示、不阻断。
      const reference = existing[0] ?? newOnes[0];
      const batch = (existing.length > 0 ? newOnes : newOnes.slice(1)).filter(
        (v) => v.path !== reference?.path,
      );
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
      if (newOnes.length > 0) await loadVideo(newOnes[0]);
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
      const current = state.video;
      if (!current || !removing.has(current.path)) {
        set({ videos: remaining, aspectWarnings });
        return;
      }
      // 删除当前预览视频：优先选原顺序中的下一个，末尾删除则回到剩余第一项。
      const index = state.videos.findIndex((v) => v.path === current.path);
      const next =
        state.videos.slice(index + 1).find((v) => !removing.has(v.path)) ?? remaining[0];
      set({ videos: remaining, aspectWarnings });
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
    setRoi: (roi) => set({ roi }),
    setDualRoi: (dualRoi) => set({ dualRoi }),
    setSecondaryRoi: (secondaryRoi) => set({ secondaryRoi }),
    setPrimaryAlignment: (primaryAlignment) => set({ primaryAlignment }),
    setSecondaryAlignment: (secondaryAlignment) => set({ secondaryAlignment }),
    setPrimaryWrap: (primaryWrap) => set({ primaryWrap: normalizeSubtitleWrap(primaryWrap) }),
    setSecondaryWrap: (secondaryWrap) =>
      set({ secondaryWrap: normalizeSubtitleWrap(secondaryWrap) }),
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
      }));
    },
  };
});
