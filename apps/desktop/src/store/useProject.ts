import { create } from "zustand";

import * as ipc from "../ipc/commands";
import type {
  AspectWarningDto,
  DetectFfmpegRequest,
  DetectFfmpegResult,
  PreviewFrameDto,
  RoiDto,
  VideoMetaDto,
} from "../ipc/types";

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
  timeMs: number;
  ffmpeg?: DetectFfmpegResult;
  detecting: boolean;
  /** 预览请求序号：丢弃过期响应。 */
  requestId: number;
  detect: (overrides?: DetectFfmpegRequest) => Promise<DetectFfmpegResult | undefined>;
  addVideos: (paths: string[]) => Promise<ImportResult>;
  openVideo: (path: string) => Promise<void>;
  selectVideo: (path: string) => Promise<void>;
  seek: (timeMs: number) => Promise<void>;
  retryPreview: () => Promise<void>;
  setRoi: (roi: RoiDto) => void;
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
    set({ video, timeMs, preview: undefined, previewError: undefined, requestId: get().requestId + 1 });
    if (pending !== undefined) window.clearTimeout(pending);
    await requestPreview(video, timeMs);
  };

  return {
    videos: [],
    previewLoading: false,
    importing: false,
    aspectWarnings: [],
    roi: { x: 0.05, y: 0.8, w: 0.9, h: 0.12 },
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
      if (paths.length === 0) return { added: [], failed: [] };
      set({ importing: true });
      const added: VideoMetaDto[] = [];
      const failed: ImportFailure[] = [];
      for (const path of paths) {
        try {
          const meta = await ipc.probeVideo({ path });
          if (!get().videos.some((v) => v.path === meta.path)) added.push(meta);
        } catch (err) {
          failed.push({ path, message: errorText(err) });
        }
      }
      set((s) => ({
        importing: false,
        videos: [...s.videos, ...added.filter((a) => !s.videos.some((v) => v.path === a.path))],
      }));
      if (added.length > 1) {
        // 批量导入时自动比较宽高比；只提示、不弹窗、不阻止开始提取。
        try {
          const warnings = await ipc.checkAspectRatios({
            reference: added[0],
            batch: added.slice(1),
          });
          set((s) => {
            const merged = new Map(s.aspectWarnings.map((w) => [w.path, w]));
            for (const warning of warnings) merged.set(warning.path, warning);
            return { aspectWarnings: [...merged.values()] };
          });
        } catch {
          // 宽高比检查失败不影响导入。
        }
      }
      if (added.length > 0) await loadVideo(added[0]);
      return { added, failed };
    },
    openVideo: async (path) => {
      const result = await get().addVideos([path]);
      if (result.failed.length > 0) {
        set({ previewError: result.failed[0].message });
      }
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
    clear: () => set({ video: undefined, preview: undefined, previewError: undefined, timeMs: 0 }),
  };
});
