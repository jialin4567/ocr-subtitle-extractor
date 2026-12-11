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
    disable_thinking: true,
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
  auto_clean_frames: false,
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
  /** 自定义任务缓存根目录；传 undefined/空字符串回退便携或系统目录。 */
  setCustomCacheDir: (dir?: string) => void;
  /** 任务成功后是否自动清理 frames/。 */
  setAutoCleanFrames: (enabled: boolean) => void;
  /** 每百万 token 价格（元）；传 undefined 隐藏预估费用。 */
  setCostPerMillionTokens: (price?: number) => void;
  resetRun: () => void;
}

const SAVE_DEBOUNCE_MS = 300;

function signature(settings: Settings): string {
  return JSON.stringify(settings);
}

/** 过滤 undefined 字段，避免旧配置/测试 mock 的空值覆盖默认值。 */
function definedFields<T extends object>(value: T): Partial<T> {
  return Object.fromEntries(
    Object.entries(value).filter(([, v]) => v !== undefined),
  ) as Partial<T>;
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
        const loaded = await ipc.loadSettings();
        // 旧版本配置缺省新字段时用默认值补齐（如 disable_thinking 默认开启）。
        const settings: Settings = {
          ...DEFAULT_SETTINGS,
          ...definedFields(loaded),
          api: { ...DEFAULT_SETTINGS.api, ...definedFields(loaded.api) },
          run: { ...DEFAULT_SETTINGS.run, ...definedFields(loaded.run) },
          export: { ...DEFAULT_SETTINGS.export, ...definedFields(loaded.export) },
        };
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
    setCustomCacheDir: (custom_cache_dir) => {
      set((s) => ({
        settings: {
          ...s.settings,
          custom_cache_dir: custom_cache_dir?.trim() ? custom_cache_dir : undefined,
        },
      }));
      scheduleSave();
    },
    setAutoCleanFrames: (auto_clean_frames) => {
      set((s) => ({ settings: { ...s.settings, auto_clean_frames } }));
      scheduleSave();
    },
    setCostPerMillionTokens: (cost_per_million_tokens) => {
      set((s) => ({
        settings: {
          ...s.settings,
          cost_per_million_tokens:
            cost_per_million_tokens !== undefined && Number.isFinite(cost_per_million_tokens)
              ? cost_per_million_tokens
              : undefined,
        },
      }));
      scheduleSave();
    },
    resetRun: () => {
      set((s) => ({ settings: { ...s.settings, run: { ...DEFAULT_SETTINGS.run } } }));
      scheduleSave();
    },
  };
});
