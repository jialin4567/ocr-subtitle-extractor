import { create } from "zustand";

import * as ipc from "../ipc/commands";
import {
  clampPreviewComparisonFontSize,
  clampReviewBatchSize,
  clampReviewConcurrency,
  validateRun,
} from "../lib/settings";
import type {
  ApiSettings,
  Currency,
  ExportSettings,
  McpBindMode,
  McpSettings,
  PreOcrFilterSettings,
  ProviderProfileDto,
  RunSettings,
  Settings,
  VadSettings,
} from "../ipc/types";

/** OCR 前静音帧双向过滤默认配置（与 Rust `PreOcrFilterConfig::default()` 对齐）。 */
export const DEFAULT_PRE_OCR_FILTER: PreOcrFilterSettings = {
  mode: "observe",
  box_visual_gate: "off",
  weak_speech_prob_thresh: 0.1,
  audio_window_margin_ms: 150,
  min_speech_coverage: 0.02,
  strong_det_conf: 0.6,
  neg_det_conf_max: 0.42,
  neg_max_prob_max: 0.5,
  max_neg_valid_det_frames: 1,
  neg_horizontal_coverage_max: 0.15,
};

/** MCP 服务默认配置（与 Rust `McpSettings::default()` 对齐，不含 Token）。 */
export const DEFAULT_MCP_SETTINGS: McpSettings = {
  enabled: false,
  bind_mode: { kind: "local_only" },
  port: 37421,
  access_mode: "read_only",
};

export const DEFAULT_SETTINGS: Settings = {
  api: {
    base_url: "",
    api_key: "",
    model: "",
    concurrency: 12,
    timeout_secs: 120,
    json_object: true,
    disable_thinking: true,
    proxy_url: "",
    proxy_enabled: false,
  },
  run: {
    fps: 2,
    dedup_mode: "iou",
    iou_threshold: 0.8,
    mad_threshold: 0.02,
    stitch_width: 1024,
    batch_size: 8,
    mode: "auto",
    target_language: undefined,
    text_det_dedup: true,
    pixel_diff_thresh: 25,
    min_duration_ms: 100,
    end_time_mode: "next_frame",
    min_gap_ms: 1,
    anchor_expand_x: 0.1,
    anchor_expand_y: 0,
    vad: {
      enabled: true,
      threshold: 0.35,
      hysteresis: 0.12,
      min_speech_ms: 64,
      min_silence_ms: 100,
      pad_ms: 100,
    },
    pre_ocr_filter: { ...DEFAULT_PRE_OCR_FILTER },
  },
  export: {
    mode: "bilingual",
    encoding: "utf8",
  },
  appearance: "system",
  output_policy: "video_dir",
  auto_clean_frames: false,
  profiles: [],
  currency: "CNY",
  review_concurrency: 6,
  review_batch_size: 20,
  preview_comparison_font_size: 20,
  mcp: DEFAULT_MCP_SETTINGS,
};

interface SettingsState {
  settings: Settings;
  loaded: boolean;
  loadFailed: boolean;
  saving: boolean;
  error?: string;
  load: () => Promise<void>;
  /** 读取失败后由用户手动确认重置为默认设置（后端会自动先备份损坏文件）。 */
  resetToDefaultsAfterLoadFailure: () => Promise<void>;
  save: (next?: Settings) => Promise<void>;
  /** 立即清空防抖并等待最新设置落盘；开始/继续/关闭抽屉前调用。 */
  flushSave: () => Promise<void>;
  setApi: (patch: Partial<ApiSettings>) => void;
  setRun: (patch: RunSettingsPatch) => void;
  /** 仅更新 VAD 嵌套配置，缺省字段沿用当前值。 */
  setVad: (patch: Partial<VadSettings>) => void;
  /** 仅更新 OCR 前置过滤嵌套配置，缺省字段沿用当前值。 */
  setPreOcrFilter: (patch: Partial<PreOcrFilterSettings>) => void;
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
  /** 输入/输出分项单价（每百万 token）；同步当前活跃配置档。 */
  setInputCost: (price?: number) => void;
  setOutputCost: (price?: number) => void;
  setCurrency: (currency: Currency) => void;
  /** 新建配置档并切换为当前 OCR 档；返回新 id。 */
  addProfile: (name?: string) => string;
  renameProfile: (id: string, name: string) => void;
  removeProfile: (id: string) => void;
  /** 切换当前 OCR 配置档，并同步顶层 API / 计价字段。 */
  setActiveOcrProfileId: (id?: string) => void;
  /** AI 审阅默认档（当前仅持久化，供后续工作台复用）。 */
  setActiveReviewProfileId: (id?: string) => void;
  /** AI 审阅并发请求数（1~32）。 */
  setReviewConcurrency: (value: number) => void;
  /** AI 审阅默认每批条数（5~200）。 */
  setReviewBatchSize: (value: number) => void;
  /** 预览画面「字幕对照」字号（12~40px）。 */
  setPreviewComparisonFontSize: (size: number) => void;
  resetRun: () => void;
}

type RunSettingsPatch = Partial<Omit<RunSettings, "vad" | "pre_ocr_filter">> & {
  vad?: Partial<VadSettings>;
  pre_ocr_filter?: Partial<PreOcrFilterSettings>;
};

const SAVE_DEBOUNCE_MS = 300;

function signature(settings: Settings): string {
  return JSON.stringify(settings);
}

/** 过滤 undefined 字段，避免旧配置/测试 mock 的空值覆盖默认值；空对象/空值安全返回空 patch。 */
function definedFields<T extends object>(value: T | null | undefined): Partial<T> {
  if (!value || typeof value !== "object") return {};
  return Object.fromEntries(
    Object.entries(value).filter(([, v]) => v !== undefined),
  ) as Partial<T>;
}

function hasRunErrors(settings: Settings): boolean {
  return Object.keys(validateRun(settings.run)).length > 0;
}

function validCost(value: number | undefined): number | undefined {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : undefined;
}

function normalizeCurrency(value: string | undefined): Currency {
  return value === "USD" ? "USD" : "CNY";
}

/** 空串/纯空白目标语言归一为 undefined（“仅外文（自动）”）。 */
function normalizeTargetLanguage(value: string | undefined): string | undefined {
  const trimmed = value?.trim();
  return trimmed ? trimmed : undefined;
}

/** 旧配置缺省 `proxy_enabled` 时按已填写的代理地址自动迁移。 */
function normalizeProxyEnabled(
  raw: { proxy_enabled?: boolean; proxy_url?: string } | undefined,
  merged: ApiSettings,
): ApiSettings {
  if (typeof raw?.proxy_enabled === "boolean") return merged;
  return { ...merged, proxy_enabled: !!merged.proxy_url?.trim() };
}

function normalizeProfiles(profiles: ProviderProfileDto[] | undefined): ProviderProfileDto[] {
  if (!Array.isArray(profiles)) return [];
  return profiles.map((profile) => ({
    ...profile,
    api: normalizeProxyEnabled(profile.api, {
      ...DEFAULT_SETTINGS.api,
      ...definedFields(profile.api ?? {}),
    }),
    currency: normalizeCurrency(profile.currency),
    input_cost_per_million: validCost(profile.input_cost_per_million),
    output_cost_per_million: validCost(profile.output_cost_per_million),
  }));
}

/** 旧配置缺失 `mcp` 或局部字段时安全深度合并默认值；仅保留白名单字段，不携带任何 Token。 */
function normalizeMcpSettings(raw: Partial<McpSettings> | null | undefined): McpSettings {
  const value = raw && typeof raw === "object" ? raw : undefined;
  const bind = value?.bind_mode;
  const bind_mode: McpBindMode =
    bind && typeof bind === "object" && bind.kind === "interface_ip"
      ? { kind: "interface_ip", ip: typeof bind.ip === "string" ? bind.ip : "" }
      : { ...DEFAULT_MCP_SETTINGS.bind_mode };
  return {
    enabled:
      typeof value?.enabled === "boolean" ? value.enabled : DEFAULT_MCP_SETTINGS.enabled,
    bind_mode,
    port:
      typeof value?.port === "number" && Number.isFinite(value.port)
        ? value.port
        : DEFAULT_MCP_SETTINGS.port,
    access_mode:
      value?.access_mode === "read_write" || value?.access_mode === "read_only"
        ? value.access_mode
        : DEFAULT_MCP_SETTINGS.access_mode,
  };
}

function newProfileId(): string {
  const cryptoApi = globalThis.crypto as Crypto | undefined;
  if (cryptoApi?.randomUUID) return cryptoApi.randomUUID();
  return `profile-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
}

/** 用配置档数据覆盖顶层 API / 计价字段，保持与后端保存时一致。 */
function applyProfile(settings: Settings, profile: ProviderProfileDto): Settings {
  return {
    ...settings,
    api: { ...profile.api },
    input_cost_per_million: validCost(profile.input_cost_per_million),
    output_cost_per_million: validCost(profile.output_cost_per_million),
    currency: normalizeCurrency(profile.currency),
  };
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
    if (!get().loaded) return saveChain;
    if (hasRunErrors(snapshot)) return saveChain;
    const seq = ++saveSeq;
    saveChain = saveChain.then(async () => {
      if (!get().loaded) return;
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
      if (!get().loaded) return;
      const snapshot = get().settings;
      if (hasRunErrors(snapshot) || signature(snapshot) === lastSaved) return;
      void enqueueSave(snapshot);
    }, SAVE_DEBOUNCE_MS);
  };

  return {
    settings: DEFAULT_SETTINGS,
    loaded: false,
    loadFailed: false,
    saving: false,
    load: async () => {
      try {
        const loaded = await ipc.loadSettings();
        // 旧版本配置缺省新字段时用默认值补齐（如 disable_thinking 默认开启）。
        const base: Settings = {
          ...DEFAULT_SETTINGS,
          ...definedFields(loaded),
          api: normalizeProxyEnabled(loaded.api, {
            ...DEFAULT_SETTINGS.api,
            ...definedFields(loaded.api),
          }),
          run: {
            ...DEFAULT_SETTINGS.run,
            ...definedFields(loaded.run),
            // 嵌套 vad 同样对旧配置/局部字段做深度合并。
            vad: {
              ...DEFAULT_SETTINGS.run.vad,
              ...definedFields(loaded.run?.vad),
            },
            // OCR 前置过滤旧配置缺省/局部字段同样深度合并。
            pre_ocr_filter: {
              ...DEFAULT_SETTINGS.run.pre_ocr_filter,
              ...definedFields(loaded.run?.pre_ocr_filter),
            },
          },
          export: { ...DEFAULT_SETTINGS.export, ...definedFields(loaded.export) },
          // 旧配置缺失 mcp 或局部字段时深度合并默认值（禁止携带 Token）。
          mcp: normalizeMcpSettings(loaded.mcp),
        };
        base.run = {
          ...base.run,
          target_language: normalizeTargetLanguage(base.run.target_language),
        };
        const active = base.active_ocr_profile_id?.trim();
        const review = base.active_review_profile_id?.trim();
        const settings: Settings = {
          ...base,
          cost_per_million_tokens: validCost(base.cost_per_million_tokens),
          input_cost_per_million: validCost(base.input_cost_per_million),
          output_cost_per_million: validCost(base.output_cost_per_million),
          currency: normalizeCurrency(base.currency),
          review_concurrency: clampReviewConcurrency(base.review_concurrency),
          review_batch_size: clampReviewBatchSize(base.review_batch_size),
          preview_comparison_font_size: clampPreviewComparisonFontSize(
            base.preview_comparison_font_size,
          ),
          profiles: normalizeProfiles(base.profiles),
          active_ocr_profile_id: active || undefined,
          active_review_profile_id: review || undefined,
        };
        // 活跃档存在时以其 API/计价为准（与后端 load_settings 的同步行为一致）。
        const activeProfile = settings.profiles.find(
          (p) => p.id === settings.active_ocr_profile_id,
        );
        const finalSettings = activeProfile ? applyProfile(settings, activeProfile) : settings;
        lastSaved = signature(finalSettings);
        set({ settings: finalSettings, loaded: true, loadFailed: false, error: undefined });
      } catch (err) {
        set({
          loaded: false,
          loadFailed: true,
          error: String((err as { message?: string })?.message ?? err),
        });
      }
    },
    resetToDefaultsAfterLoadFailure: async () => {
      clearDebounce();
      const seq = ++saveSeq;
      saveChain = saveChain.then(async () => {
        set({ saving: true });
        try {
          const saved = (await ipc.saveSettings(DEFAULT_SETTINGS)) ?? DEFAULT_SETTINGS;
          if (seq === saveSeq) {
            lastSaved = signature(saved);
            set({
              settings: saved,
              loaded: true,
              loadFailed: false,
              saving: false,
              error: undefined,
            });
          }
        } catch (err) {
          if (seq === saveSeq) {
            set({
              saving: false,
              loaded: false,
              loadFailed: true,
              error: String((err as { message?: string })?.message ?? err),
            });
          }
        }
      });
      return saveChain;
    },
    save: async (next) => {
      clearDebounce();
      if (!get().loaded) {
        await saveChain;
        return;
      }
      const snapshot = next ?? get().settings;
      if (hasRunErrors(snapshot)) {
        await saveChain;
        return;
      }
      await enqueueSave(snapshot);
    },
    flushSave: async () => {
      clearDebounce();
      if (!get().loaded) {
        await saveChain;
        return;
      }
      const snapshot = get().settings;
      if (hasRunErrors(snapshot) || signature(snapshot) === lastSaved) {
        await saveChain;
        return;
      }
      await enqueueSave(snapshot);
    },
    setApi: (patch) => {
      set((s) => {
        const api = { ...s.settings.api, ...patch };
        // 活跃配置档与顶层 API 保持同步，避免编辑后测试连通仍读到旧档位。
        const profiles = s.settings.profiles.map((p) =>
          p.id === s.settings.active_ocr_profile_id ? { ...p, api } : p,
        );
        return { settings: { ...s.settings, api, profiles } };
      });
      scheduleSave();
    },
    setRun: (patch) => {
      const source = patch ?? {};
      const { vad: vadPatch, pre_ocr_filter: preOcrPatch, ...rest } = source;
      const definedVad = definedFields(vadPatch);
      const definedPreOcr = definedFields(preOcrPatch);
      // 顶层必填字段跳过 undefined；仅保留 target_language: undefined 的清空语义。
      const definedRest = Object.fromEntries(
        Object.entries(rest).filter(
          ([key, value]) => value !== undefined || key === "target_language",
        ),
      ) as Partial<Omit<RunSettings, "vad" | "pre_ocr_filter">>;
      const hasVadPatch = Object.keys(definedVad).length > 0;
      const hasPreOcrPatch = Object.keys(definedPreOcr).length > 0;
      const hasRestPatch = Object.keys(definedRest).length > 0;
      if (!hasVadPatch && !hasPreOcrPatch && !hasRestPatch) return;
      set((s) => {
        const vad = hasVadPatch ? { ...s.settings.run.vad, ...definedVad } : s.settings.run.vad;
        const pre_ocr_filter = hasPreOcrPatch
          ? { ...s.settings.run.pre_ocr_filter, ...definedPreOcr }
          : s.settings.run.pre_ocr_filter;
        return {
          settings: {
            ...s.settings,
            run: { ...s.settings.run, ...definedRest, vad, pre_ocr_filter },
          },
        };
      });
      scheduleSave();
    },
    setVad: (patch) => {
      const definedPatch = definedFields(patch);
      if (Object.keys(definedPatch).length === 0) return;
      set((s) => ({
        settings: {
          ...s.settings,
          run: {
            ...s.settings.run,
            vad: { ...s.settings.run.vad, ...definedPatch },
          },
        },
      }));
      scheduleSave();
    },
    setPreOcrFilter: (patch) => {
      const definedPatch = definedFields(patch);
      if (Object.keys(definedPatch).length === 0) return;
      set((s) => ({
        settings: {
          ...s.settings,
          run: {
            ...s.settings.run,
            pre_ocr_filter: { ...s.settings.run.pre_ocr_filter, ...definedPatch },
          },
        },
      }));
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
          cost_per_million_tokens: validCost(cost_per_million_tokens),
        },
      }));
      scheduleSave();
    },
    setInputCost: (price) => {
      set((s) => {
        const input = validCost(price);
        const profiles = s.settings.profiles.map((p) =>
          p.id === s.settings.active_ocr_profile_id ? { ...p, input_cost_per_million: input } : p,
        );
        return {
          settings: { ...s.settings, input_cost_per_million: input, profiles },
        };
      });
      scheduleSave();
    },
    setOutputCost: (price) => {
      set((s) => {
        const output = validCost(price);
        const profiles = s.settings.profiles.map((p) =>
          p.id === s.settings.active_ocr_profile_id ? { ...p, output_cost_per_million: output } : p,
        );
        return {
          settings: { ...s.settings, output_cost_per_million: output, profiles },
        };
      });
      scheduleSave();
    },
    setCurrency: (currency) => {
      set((s) => {
        const next = normalizeCurrency(currency);
        const profiles = s.settings.profiles.map((p) =>
          p.id === s.settings.active_ocr_profile_id ? { ...p, currency: next } : p,
        );
        return { settings: { ...s.settings, currency: next, profiles } };
      });
      scheduleSave();
    },
    addProfile: (name) => {
      const state = get().settings;
      const id = newProfileId();
      const profile: ProviderProfileDto = {
        id,
        name: name?.trim() || `配置档 ${state.profiles.length + 1}`,
        api: { ...state.api },
        input_cost_per_million: validCost(state.input_cost_per_million),
        output_cost_per_million: validCost(state.output_cost_per_million),
        currency: normalizeCurrency(state.currency),
      };
      set((s) => ({
        settings: {
          ...s.settings,
          profiles: [...s.settings.profiles, profile],
          active_ocr_profile_id: id,
        },
      }));
      scheduleSave();
      return id;
    },
    renameProfile: (id, name) => {
      if (!name.trim()) return;
      set((s) => ({
        settings: {
          ...s.settings,
          profiles: s.settings.profiles.map((p) =>
            p.id === id ? { ...p, name } : p,
          ),
        },
      }));
      scheduleSave();
    },
    removeProfile: (id) => {
      set((s) => ({
        settings: {
          ...s.settings,
          profiles: s.settings.profiles.filter((p) => p.id !== id),
          active_ocr_profile_id:
            s.settings.active_ocr_profile_id === id
              ? undefined
              : s.settings.active_ocr_profile_id,
          active_review_profile_id:
            s.settings.active_review_profile_id === id
              ? undefined
              : s.settings.active_review_profile_id,
        },
      }));
      scheduleSave();
    },
    setActiveOcrProfileId: (id) => {
      set((s) => {
        const profile = id
          ? s.settings.profiles.find((p) => p.id === id)
          : undefined;
        const next = profile ? applyProfile(s.settings, profile) : s.settings;
        return {
          settings: {
            ...next,
            active_ocr_profile_id: profile ? profile.id : undefined,
          },
        };
      });
      scheduleSave();
    },
    setActiveReviewProfileId: (id) => {
      set((s) => ({
        settings: {
          ...s.settings,
          active_review_profile_id: id || undefined,
        },
      }));
      scheduleSave();
    },
    setReviewConcurrency: (value) => {
      set((s) => ({
        settings: {
          ...s.settings,
          review_concurrency: clampReviewConcurrency(value),
        },
      }));
      scheduleSave();
    },
    setReviewBatchSize: (value) => {
      set((s) => ({
        settings: {
          ...s.settings,
          review_batch_size: clampReviewBatchSize(value),
        },
      }));
      scheduleSave();
    },
    setPreviewComparisonFontSize: (size) => {
      set((s) => ({
        settings: {
          ...s.settings,
          preview_comparison_font_size: clampPreviewComparisonFontSize(size),
        },
      }));
      scheduleSave();
    },
    resetRun: () => {
      set((s) => ({
        settings: {
          ...s.settings,
          run: {
            ...DEFAULT_SETTINGS.run,
            vad: { ...DEFAULT_SETTINGS.run.vad },
            pre_ocr_filter: { ...DEFAULT_SETTINGS.run.pre_ocr_filter },
          },
        },
      }));
      scheduleSave();
    },
  };
});
