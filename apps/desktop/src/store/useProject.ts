import { create } from "zustand";

import * as ipc from "../ipc/commands";
import type { DetectFfmpegResult, PreviewFrameDto, RoiDto, VideoMetaDto } from "../ipc/types";

interface ProjectState {
  video?: VideoMetaDto;
  preview?: PreviewFrameDto;
  previewLoading: boolean;
  previewError?: string;
  roi: RoiDto;
  timeMs: number;
  ffmpeg?: DetectFfmpegResult;
  detecting: boolean;
  /** 预览请求序号：丢弃过期响应。 */
  requestId: number;
  detect: () => Promise<void>;
  openVideo: (path: string) => Promise<void>;
  seek: (timeMs: number, debounce?: boolean) => Promise<void>;
  setRoi: (roi: RoiDto) => void;
  clear: () => void;
}

let pending: number | undefined;

export const useProject = create<ProjectState>((set, get) => ({
  previewLoading: false,
  roi: { x: 0.05, y: 0.8, w: 0.9, h: 0.12 },
  timeMs: 0,
  detecting: false,
  requestId: 0,
  detect: async () => {
    set({ detecting: true });
    try {
      const result = await ipc.detectFfmpeg();
      set({ ffmpeg: result, detecting: false });
    } catch (err) {
      set({
        detecting: false,
        ffmpeg: { ok: false, source: "missing", version: String((err as Error)?.message ?? err) },
      });
    }
  },
  openVideo: async (path) => {
    try {
      const video = await ipc.probeVideo({ path });
      set({ video, timeMs: Math.floor(video.duration_ms * 0.1), previewError: undefined });
      await get().seek(Math.floor(video.duration_ms * 0.1));
    } catch (err) {
      set({ previewError: String((err as { message?: string })?.message ?? err) });
    }
  },
  seek: async (timeMs) => {
    const video = get().video;
    if (!video) return;
    const requestId = get().requestId + 1;
    set({ timeMs, requestId });
    if (pending !== undefined) window.clearTimeout(pending);
    const run = async () => {
      set({ previewLoading: true });
      try {
        const preview = await ipc.extractPreview({
          path: video.path,
          time_ms: timeMs,
          max_width: 1280,
        });
        // 过期响应直接丢弃。
        if (get().requestId === requestId) {
          set({ preview, previewLoading: false, previewError: undefined });
        }
      } catch (err) {
        if (get().requestId === requestId) {
          set({
            previewLoading: false,
            previewError: String((err as { message?: string })?.message ?? err),
          });
        }
      }
    };
    pending = window.setTimeout(run, 150);
  },
  setRoi: (roi) => set({ roi }),
  clear: () => set({ video: undefined, preview: undefined, previewError: undefined, timeMs: 0 }),
}));
