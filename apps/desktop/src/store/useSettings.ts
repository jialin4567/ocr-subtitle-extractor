import { create } from "zustand";

import * as ipc from "../ipc/commands";
import type { ApiSettings, ExportSettings, RunSettings, Settings } from "../ipc/types";

export const DEFAULT_SETTINGS: Settings = {
  api: {
    base_url: "",
    api_key: "",
    model: "",
    concurrency: 4,
    timeout_secs: 120,
    json_object: true,
  },
  run: {
    fps: 2,
    dedup_mode: "iou",
    iou_threshold: 0.8,
    mad_threshold: 0.02,
    stitch_width: 1280,
    batch_size: 18,
    mode: "bilingual",
  },
  export: {
    mode: "bilingual",
    encoding: "utf8",
  },
  appearance: "system",
  output_policy: "video_dir",
};

interface SettingsState {
  settings: Settings;
  loaded: boolean;
  saving: boolean;
  error?: string;
  load: () => Promise<void>;
  save: (next?: Settings) => Promise<void>;
  setApi: (patch: Partial<ApiSettings>) => void;
  setRun: (patch: Partial<RunSettings>) => void;
  setExport: (patch: Partial<ExportSettings>) => void;
  setAppearance: (appearance: Settings["appearance"]) => void;
  setOutputPolicy: (policy: Settings["output_policy"]) => void;
  setFfmpegPaths: (paths: { ffmpeg_path?: string; ffprobe_path?: string }) => void;
  resetRun: () => void;
}

export const useSettings = create<SettingsState>((set, get) => ({
  settings: DEFAULT_SETTINGS,
  loaded: false,
  saving: false,
  load: async () => {
    try {
      const settings = await ipc.loadSettings();
      set({ settings, loaded: true, error: undefined });
    } catch (err) {
      set({ loaded: true, error: String((err as { message?: string })?.message ?? err) });
    }
  },
  save: async (next) => {
    const settings = next ?? get().settings;
    set({ saving: true });
    try {
      const saved = await ipc.saveSettings(settings);
      set({ settings: saved, saving: false, error: undefined });
    } catch (err) {
      set({ saving: false, error: String((err as { message?: string })?.message ?? err) });
    }
  },
  setApi: (patch) =>
    set((s) => ({ settings: { ...s.settings, api: { ...s.settings.api, ...patch } } })),
  setRun: (patch) =>
    set((s) => ({ settings: { ...s.settings, run: { ...s.settings.run, ...patch } } })),
  setExport: (patch) =>
    set((s) => ({ settings: { ...s.settings, export: { ...s.settings.export, ...patch } } })),
  setAppearance: (appearance) => set((s) => ({ settings: { ...s.settings, appearance } })),
  setOutputPolicy: (output_policy) => set((s) => ({ settings: { ...s.settings, output_policy } })),
  setFfmpegPaths: (paths) => set((s) => ({ settings: { ...s.settings, ...paths } })),
  resetRun: () => set((s) => ({ settings: { ...s.settings, run: { ...DEFAULT_SETTINGS.run } } })),
}));
