import { create } from "zustand";

import * as ipc from "../ipc/commands";
import { validateRun } from "../lib/settings";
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
  /** 立即清空防抖并等待最新设置落盘；开始/继续/关闭抽屉前调用。 */
  flushSave: () => Promise<void>;
  setApi: (patch: Partial<ApiSettings>) => void;
  setRun: (patch: Partial<RunSettings>) => void;
  setExport: (patch: Partial<ExportSettings>) => void;
  setAppearance: (appearance: Settings["appearance"]) => void;
  setOutputPolicy: (policy: Settings["output_policy"]) => void;
  setFfmpegPaths: (paths: { ffmpeg_path?: string; ffprobe_path?: string }) => void;
  resetRun: () => void;
}

const SAVE_DEBOUNCE_MS = 300;

function signature(settings: Settings): string {
  return JSON.stringify(settings);
}

function hasRunErrors(settings: Settings): boolean {
  return Object.keys(validateRun(settings.run)).length > 0;
}

export const useSettings = create<SettingsState>((set, get) => {
  let debounceTimer: ReturnType<typeof setTimeout> | undefined;
  let saveChain: Promise<void> = Promise.resolve();
  let saveSeq = 0;
  let lastSaved = "";

  const clearDebounce = () => {
    if (debounceTimer !== undefined) {
      clearTimeout(debounceTimer);
      debounceTimer = undefined;
    }
  };

  const enqueueSave = (snapshot: Settings): Promise<void> => {
    const seq = ++saveSeq;
    saveChain = saveChain.then(async () => {
      set({ saving: true });
      try {
        const saved = await ipc.saveSettings(snapshot);
        // 仅最新一次请求允许回写，避免旧响应覆盖用户后续输入。
        if (seq === saveSeq) {
          const current = get().settings;
          if (signature(current) === signature(snapshot)) {
            set({ settings: saved, saving: false, error: undefined });
          } else {
            set({ saving: false, error: undefined });
          }
          lastSaved = signature(snapshot);
        }
      } catch (err) {
        if (seq === saveSeq) {
          set({ saving: false, error: String((err as { message?: string })?.message ?? err) });
        }
      }
    });
    return saveChain;
  };

  const scheduleSave = () => {
    if (!get().loaded) return;
    const current = get().settings;
    if (hasRunErrors(current)) return;
    if (signature(current) === lastSaved) return;
    clearDebounce();
    debounceTimer = setTimeout(() => {
      debounceTimer = undefined;
      const snapshot = get().settings;
      if (hasRunErrors(snapshot) || signature(snapshot) === lastSaved) return;
      void enqueueSave(snapshot);
    }, SAVE_DEBOUNCE_MS);
  };

  return {
    settings: DEFAULT_SETTINGS,
    loaded: false,
    saving: false,
    load: async () => {
      try {
        const settings = await ipc.loadSettings();
        lastSaved = signature(settings);
        set({ settings, loaded: true, error: undefined });
      } catch (err) {
        set({ loaded: true, error: String((err as { message?: string })?.message ?? err) });
      }
    },
    save: async (next) => {
      clearDebounce();
      const snapshot = next ?? get().settings;
      await enqueueSave(snapshot);
    },
    flushSave: async () => {
      clearDebounce();
      const snapshot = get().settings;
      if (!get().loaded || hasRunErrors(snapshot) || signature(snapshot) === lastSaved) {
        await saveChain;
        return;
      }
      await enqueueSave(snapshot);
    },
    setApi: (patch) => {
      set((s) => ({ settings: { ...s.settings, api: { ...s.settings.api, ...patch } } }));
      scheduleSave();
    },
    setRun: (patch) => {
      set((s) => ({ settings: { ...s.settings, run: { ...s.settings.run, ...patch } } }));
      scheduleSave();
    },
    setExport: (patch) => {
      set((s) => ({ settings: { ...s.settings, export: { ...s.settings.export, ...patch } } }));
      scheduleSave();
    },
    setAppearance: (appearance) => {
      set((s) => ({ settings: { ...s.settings, appearance } }));
      scheduleSave();
    },
    setOutputPolicy: (output_policy) => {
      set((s) => ({ settings: { ...s.settings, output_policy } }));
      scheduleSave();
    },
    setFfmpegPaths: (paths) => {
      set((s) => ({ settings: { ...s.settings, ...paths } }));
      scheduleSave();
    },
    resetRun: () => {
      set((s) => ({ settings: { ...s.settings, run: { ...DEFAULT_SETTINGS.run } } }));
      scheduleSave();
    },
  };
});
