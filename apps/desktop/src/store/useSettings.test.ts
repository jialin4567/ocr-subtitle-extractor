import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../ipc/commands", () => ({
  loadSettings: vi.fn(),
  saveSettings: vi.fn(),
}));

import * as ipc from "../ipc/commands";
import type { Settings } from "../ipc/types";
import { validateRun } from "../lib/settings";
import { DEFAULT_MCP_SETTINGS, DEFAULT_SETTINGS, useSettings } from "./useSettings";

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

function withKey(api_key: string): Settings {
  return { ...DEFAULT_SETTINGS, api: { ...DEFAULT_SETTINGS.api, base_url: "https://x/v1", model: "m", api_key } };
}

describe("useSettings 防抖与 flush", () => {  beforeEach(async () => {
    vi.useFakeTimers();
    vi.clearAllMocks();
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: false, loadFailed: false, saving: false, error: undefined });
    vi.mocked(ipc.loadSettings).mockResolvedValue(DEFAULT_SETTINGS);
    await useSettings.getState().load();
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it("300ms 内连续输入只保存一次", async () => {
    vi.mocked(ipc.saveSettings).mockImplementation(async (s) => s);
    useSettings.getState().setApi({ api_key: "sk-aaaaaaaaaaaa" });
    useSettings.getState().setApi({ api_key: "sk-bbbbbbbbbbbb" });
    expect(ipc.saveSettings).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(299);
    expect(ipc.saveSettings).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(ipc.saveSettings).toHaveBeenCalledTimes(1);
    expect(vi.mocked(ipc.saveSettings).mock.calls[0][0].api.api_key).toBe("sk-bbbbbbbbbbbb");
  });

  it("flushSave 立即清空防抖并等待落盘", async () => {
    vi.mocked(ipc.saveSettings).mockImplementation(async (s) => s);
    useSettings.getState().setApi({ api_key: "sk-cccccccccccc" });

    await useSettings.getState().flushSave();
    expect(ipc.saveSettings).toHaveBeenCalledTimes(1);
    expect(vi.mocked(ipc.saveSettings).mock.calls[0][0].api.api_key).toBe("sk-cccccccccccc");

    // 已落盘的签名不会重复保存。
    await useSettings.getState().flushSave();
    expect(ipc.saveSettings).toHaveBeenCalledTimes(1);
  });

  it("旧版本配置缺省新字段时补默认值", async () => {
    const legacy = {
      ...DEFAULT_SETTINGS,
      api: { ...DEFAULT_SETTINGS.api, disable_thinking: undefined },
      auto_clean_frames: undefined,
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    const loaded = useSettings.getState().settings;
    expect(loaded.api.disable_thinking).toBe(true);
    expect(loaded.auto_clean_frames).toBe(false);
  });

  it("旧配置缺省配置档/币种时回退空数组与 CNY", async () => {
    const legacy = {
      ...DEFAULT_SETTINGS,
      profiles: undefined,
      currency: undefined,
      active_ocr_profile_id: undefined,
      active_review_profile_id: undefined,
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    const loaded = useSettings.getState().settings;
    expect(loaded.profiles).toEqual([]);
    expect(loaded.currency).toBe("CNY");
    expect(loaded.active_ocr_profile_id).toBeUndefined();
  });

  it("切换配置档时同步顶层 API 与分项单价", async () => {
    const configured: Settings = {
      ...DEFAULT_SETTINGS,
      api: { ...DEFAULT_SETTINGS.api, base_url: "https://legacy/v1", model: "legacy" },
      profiles: [
        {
          id: "p1",
          name: "主档",
          api: {
            ...DEFAULT_SETTINGS.api,
            base_url: "https://p1/v1",
            model: "p1-model",
            api_key: "sk-p1",
          },
          input_cost_per_million: 2,
          output_cost_per_million: 8,
          currency: "USD",
        },
      ],
      active_ocr_profile_id: undefined,
      currency: "CNY",
    };
    vi.mocked(ipc.loadSettings).mockResolvedValue(configured);
    await useSettings.getState().load();

    useSettings.getState().setActiveOcrProfileId("p1");
    const loaded = useSettings.getState().settings;
    expect(loaded.api.model).toBe("p1-model");
    expect(loaded.input_cost_per_million).toBe(2);
    expect(loaded.output_cost_per_million).toBe(8);
    expect(loaded.currency).toBe("USD");
  });

  it("旧保存响应不得回滚用户后续输入", async () => {
    const first = deferred<Settings>();
    const second = deferred<Settings>();
    vi.mocked(ipc.saveSettings)
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise);

    useSettings.getState().setApi({ api_key: "sk-AAAAAAAAAAAA" });
    const flushA = useSettings.getState().flushSave();
    useSettings.getState().setApi({ api_key: "sk-BBBBBBBBBBBB" });
    const flushB = useSettings.getState().flushSave();

    first.resolve(withKey("sk-AAAAAAAAAAAA"));
    await flushA;
    // 旧响应迟到时，内存仍保留用户最新的 B。
    expect(useSettings.getState().settings.api.api_key).toBe("sk-BBBBBBBBBBBB");

    second.resolve(withKey("sk-BBBBBBBBBBBB"));
    await flushB;
    expect(useSettings.getState().settings.api.api_key).toBe("sk-BBBBBBBBBBBB");
  });

  it("load() 抛错后保持 loaded=false、loadFailed=true，flushSave/save 绝不覆盖原配置", async () => {
    vi.mocked(ipc.loadSettings).mockRejectedValueOnce(new Error("JSON 语法错误"));
    vi.mocked(ipc.saveSettings).mockImplementation(async (s) => s);

    await useSettings.getState().load();
    const afterFail = useSettings.getState();
    expect(afterFail.loaded).toBe(false);
    expect(afterFail.loadFailed).toBe(true);
    expect(afterFail.error).toContain("JSON 语法错误");

    // 读取失败后修改设置并尝试防抖/flushSave/save，均不得调用 ipc.saveSettings。
    useSettings.getState().setApi({ api_key: "sk-new" });
    await vi.advanceTimersByTimeAsync(500);
    await useSettings.getState().flushSave();
    await useSettings.getState().save();
    expect(ipc.saveSettings).not.toHaveBeenCalled();

    // 显式确认重置后才将 loaded 置 true 并调用 saveSettings(DEFAULT_SETTINGS)。
    await useSettings.getState().resetToDefaultsAfterLoadFailure();
    const afterReset = useSettings.getState();
    expect(afterReset.loaded).toBe(true);
    expect(afterReset.loadFailed).toBe(false);
    expect(afterReset.error).toBeUndefined();
    expect(ipc.saveSettings).toHaveBeenCalledTimes(1);
    expect(ipc.saveSettings).toHaveBeenCalledWith(DEFAULT_SETTINGS);
  });
});

describe("useSettings 多语种自动识别默认值与兼容", () => {
  beforeEach(async () => {
    vi.clearAllMocks();
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: false, loadFailed: false, saving: false, error: undefined });
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it("新默认参数贴合并发 12 / 每批 8 / 拼图 1024 / 自动识别", () => {
    expect(DEFAULT_SETTINGS.api.concurrency).toBe(12);
    expect(DEFAULT_SETTINGS.api.proxy_url).toBe("");
    expect(DEFAULT_SETTINGS.run.batch_size).toBe(8);
    expect(DEFAULT_SETTINGS.run.text_det_dedup).toBe(true);
    expect(DEFAULT_SETTINGS.run.stitch_width).toBe(1024);
    expect(DEFAULT_SETTINGS.run.mode).toBe("auto");
    expect(DEFAULT_SETTINGS.run.target_language).toBeUndefined();
    expect(DEFAULT_SETTINGS.run.pixel_diff_thresh).toBe(25);
    expect(DEFAULT_SETTINGS.run.min_duration_ms).toBe(100);
    expect(DEFAULT_SETTINGS.run.end_time_mode).toBe("next_frame");
    expect(DEFAULT_SETTINGS.run.min_gap_ms).toBe(1);
    expect(DEFAULT_SETTINGS.run.anchor_expand_x).toBe(0.1);
    expect(DEFAULT_SETTINGS.run.anchor_expand_y).toBe(0);
    expect(DEFAULT_SETTINGS.run.vad).toEqual({
      enabled: true,
      threshold: 0.35,
      hysteresis: 0.12,
      min_speech_ms: 64,
      min_silence_ms: 100,
      pad_ms: 100,
    });
    expect(DEFAULT_SETTINGS.run.pre_ocr_filter).toEqual({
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
    });
    expect(DEFAULT_SETTINGS.review_concurrency).toBe(6);
    expect(DEFAULT_SETTINGS.review_batch_size).toBe(20);
    expect(DEFAULT_SETTINGS.preview_comparison_font_size).toBe(20);
  });

  it("旧 settings.json 缺少全部 Phase 3 字段时补齐默认值", async () => {
    const legacyRun = {
      fps: 2,
      dedup_mode: "iou",
      iou_threshold: 0.8,
      mad_threshold: 0.02,
      stitch_width: 1024,
      batch_size: 8,
      mode: "auto",
    };
    const legacy = {
      ...DEFAULT_SETTINGS,
      run: legacyRun,
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    const loaded = useSettings.getState().settings;
    expect(loaded.run).toEqual({
      ...DEFAULT_SETTINGS.run,
      ...legacyRun,
      target_language: undefined,
      vad: { ...DEFAULT_SETTINGS.run.vad },
    });
    expect(loaded.run.pre_ocr_filter).toEqual(DEFAULT_SETTINGS.run.pre_ocr_filter);
  });

  it("旧 settings.json 缺少 pre_ocr_filter 时回退 observe 与完整默认阈值", async () => {
    const legacyRun = {
      ...DEFAULT_SETTINGS.run,
      pre_ocr_filter: undefined,
    };
    const legacy = {
      ...DEFAULT_SETTINGS,
      run: legacyRun,
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    expect(useSettings.getState().settings.run.pre_ocr_filter).toEqual({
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
    });
  });

  it("旧 settings.json 仅含局部 pre_ocr_filter 字段时深度合并剩余默认值", async () => {
    const legacy = {
      ...DEFAULT_SETTINGS,
      run: {
        ...DEFAULT_SETTINGS.run,
        pre_ocr_filter: {
          mode: "enforce",
          strong_det_conf: 0.75,
          weak_speech_prob_thresh: undefined,
          audio_window_margin_ms: 0,
        },
      },
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    expect(useSettings.getState().settings.run.pre_ocr_filter).toEqual({
      ...DEFAULT_SETTINGS.run.pre_ocr_filter,
      mode: "enforce",
      strong_det_conf: 0.75,
      audio_window_margin_ms: 0,
    });
  });

  it("旧 settings.json 缺少 box_visual_gate 时回退 off，且修改它不影响 mode", async () => {
    const legacy = {
      ...DEFAULT_SETTINGS,
      run: {
        ...DEFAULT_SETTINGS.run,
        pre_ocr_filter: {
          ...DEFAULT_SETTINGS.run.pre_ocr_filter,
          mode: "enforce",
          box_visual_gate: undefined,
        },
      },
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    expect(useSettings.getState().settings.run.pre_ocr_filter).toEqual({
      ...DEFAULT_SETTINGS.run.pre_ocr_filter,
      mode: "enforce",
      box_visual_gate: "off",
    });

    useSettings.getState().setPreOcrFilter({ box_visual_gate: "conservative" });
    expect(useSettings.getState().settings.run.pre_ocr_filter.box_visual_gate).toBe(
      "conservative",
    );
    expect(useSettings.getState().settings.run.pre_ocr_filter.mode).toBe("enforce");
  });

  it("旧 settings.json 仅含局部 vad 字段时深度合并剩余默认值", async () => {
    const legacy = {
      ...DEFAULT_SETTINGS,
      run: {
        ...DEFAULT_SETTINGS.run,
        vad: { enabled: true, threshold: 0.7 },
      },
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    expect(useSettings.getState().settings.run.vad).toEqual({
      ...DEFAULT_SETTINGS.run.vad,
      enabled: true,
      threshold: 0.7,
    });
  });

  it("旧快照 vad 成员 undefined 回退默认值，显式 false/0 保留", async () => {
    const legacy = {
      ...DEFAULT_SETTINGS,
      run: {
        ...DEFAULT_SETTINGS.run,
        vad: { enabled: true, threshold: undefined, pad_ms: 0 },
      },
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    expect(useSettings.getState().settings.run.vad).toEqual({
      ...DEFAULT_SETTINGS.run.vad,
      enabled: true,
      pad_ms: 0,
    });
  });

  it("load() 保留后端 run.vad.enabled=false，不被默认 true 覆盖", async () => {
    const loaded: Settings = {
      ...DEFAULT_SETTINGS,
      run: {
        ...DEFAULT_SETTINGS.run,
        vad: { ...DEFAULT_SETTINGS.run.vad, enabled: false },
      },
    };
    vi.mocked(ipc.loadSettings).mockResolvedValue(loaded);

    await useSettings.getState().load();
    expect(useSettings.getState().settings.run.vad).toEqual({
      enabled: false,
      threshold: 0.35,
      hysteresis: 0.12,
      min_speech_ms: 64,
      min_silence_ms: 100,
      pad_ms: 100,
    });
  });

  it("setRun / setVad 更新局部 vad 时不丢失其他字段", async () => {
    vi.mocked(ipc.loadSettings).mockResolvedValue(DEFAULT_SETTINGS);
    await useSettings.getState().load();
    useSettings.getState().setRun({ vad: { enabled: false } });
    expect(useSettings.getState().settings.run.vad).toEqual({
      ...DEFAULT_SETTINGS.run.vad,
      enabled: false,
    });

    useSettings.getState().setVad({ threshold: 0.8, pad_ms: 50 });
    expect(useSettings.getState().settings.run.vad).toEqual({
      ...DEFAULT_SETTINGS.run.vad,
      enabled: false,
      threshold: 0.8,
      pad_ms: 50,
    });
  });

  it("setRun 忽略顶层 undefined 字段，不覆盖 fps 且正常落盘 VAD 变更", async () => {
    vi.mocked(ipc.loadSettings).mockResolvedValue(DEFAULT_SETTINGS);
    vi.mocked(ipc.saveSettings).mockImplementation(async (s) => s);
    await useSettings.getState().load();

    useSettings.getState().setRun({ fps: undefined, vad: { pad_ms: 0 } });
    expect(useSettings.getState().settings.run.fps).toBe(DEFAULT_SETTINGS.run.fps);
    expect(useSettings.getState().settings.run.vad.pad_ms).toBe(0);

    await useSettings.getState().flushSave();
    expect(ipc.saveSettings).toHaveBeenCalledTimes(1);
    const saved = vi.mocked(ipc.saveSettings).mock.calls[0][0];
    expect(saved.run.fps).toBe(DEFAULT_SETTINGS.run.fps);
    expect(saved.run.vad.pad_ms).toBe(0);
  });

  it("setRun 保留显式 target_language: undefined 的清空语义并在落盘快照中省略字段", async () => {
    const loaded: Settings = {
      ...DEFAULT_SETTINGS,
      run: { ...DEFAULT_SETTINGS.run, mode: "en", target_language: "韩语" },
    };
    vi.mocked(ipc.loadSettings).mockResolvedValue(loaded);
    vi.mocked(ipc.saveSettings).mockImplementation(async (s) => s);
    await useSettings.getState().load();

    useSettings.getState().setRun({ target_language: undefined });
    expect(useSettings.getState().settings.run.target_language).toBeUndefined();

    await useSettings.getState().flushSave();
    expect(ipc.saveSettings).toHaveBeenCalledTimes(1);
    const saved = vi.mocked(ipc.saveSettings).mock.calls[0][0];
    expect(saved.run.target_language).toBeUndefined();
    expect(JSON.stringify(saved)).not.toContain('"target_language"');
  });

  it("setVad 对空对象与 undefined 成员安全，显式成员 null 仍被校验拦截", async () => {
    vi.useFakeTimers();
    const loaded: Settings = {
      ...DEFAULT_SETTINGS,
      run: {
        ...DEFAULT_SETTINGS.run,
        vad: { ...DEFAULT_SETTINGS.run.vad, threshold: 0.8 },
      },
    };
    vi.mocked(ipc.loadSettings).mockResolvedValue(loaded);
    vi.mocked(ipc.saveSettings).mockImplementation(async (s) => s);
    await useSettings.getState().load();
    const before = useSettings.getState().settings;

    useSettings.getState().setVad(null as unknown as Partial<typeof DEFAULT_SETTINGS.run.vad>);
    expect(useSettings.getState().settings).toEqual(before);
    await vi.advanceTimersByTimeAsync(500);
    expect(ipc.saveSettings).not.toHaveBeenCalled();

    useSettings.getState().setVad(
      undefined as unknown as Partial<typeof DEFAULT_SETTINGS.run.vad>,
    );
    useSettings.getState().setRun({
      vad: null as unknown as Partial<typeof DEFAULT_SETTINGS.run.vad>,
    });
    useSettings.getState().setVad({ threshold: undefined });
    await vi.advanceTimersByTimeAsync(500);
    expect(ipc.saveSettings).not.toHaveBeenCalled();
    expect(useSettings.getState().settings.run.vad.threshold).toBe(0.8);

    useSettings.getState().setVad({ threshold: null as unknown as number });
    expect(validateRun(useSettings.getState().settings.run).vad).toBeTruthy();
    await vi.advanceTimersByTimeAsync(500);
    expect(ipc.saveSettings).not.toHaveBeenCalled();
  });

  it("setPreOcrFilter 与 setRun 局部更新 pre_ocr_filter 时不丢失其他字段", async () => {
    vi.mocked(ipc.loadSettings).mockResolvedValue(DEFAULT_SETTINGS);
    await useSettings.getState().load();

    useSettings.getState().setPreOcrFilter({
      mode: "enforce",
      weak_speech_prob_thresh: 0.2,
    });
    expect(useSettings.getState().settings.run.pre_ocr_filter).toEqual({
      ...DEFAULT_SETTINGS.run.pre_ocr_filter,
      mode: "enforce",
      weak_speech_prob_thresh: 0.2,
    });

    useSettings.getState().setRun({ pre_ocr_filter: { audio_window_margin_ms: 300 } });
    expect(useSettings.getState().settings.run.pre_ocr_filter).toEqual({
      ...DEFAULT_SETTINGS.run.pre_ocr_filter,
      mode: "enforce",
      weak_speech_prob_thresh: 0.2,
      audio_window_margin_ms: 300,
    });
  });

  it("setPreOcrFilter 对空对象与 undefined 成员安全，非法显式成员被校验拦截", async () => {
    vi.useFakeTimers();
    vi.mocked(ipc.loadSettings).mockResolvedValue(DEFAULT_SETTINGS);
    vi.mocked(ipc.saveSettings).mockImplementation(async (s) => s);
    await useSettings.getState().load();
    const before = useSettings.getState().settings;

    useSettings.getState().setPreOcrFilter(
      null as unknown as Partial<typeof DEFAULT_SETTINGS.run.pre_ocr_filter>,
    );
    useSettings.getState().setPreOcrFilter({ mode: undefined });
    expect(useSettings.getState().settings).toEqual(before);
    await vi.advanceTimersByTimeAsync(500);
    expect(ipc.saveSettings).not.toHaveBeenCalled();

    useSettings.getState().setPreOcrFilter({ mode: "invalid" as "observe" });
    expect(validateRun(useSettings.getState().settings.run).pre_ocr_filter).toBeTruthy();
    await vi.advanceTimersByTimeAsync(500);
    await useSettings.getState().flushSave();
    expect(ipc.saveSettings).not.toHaveBeenCalled();

    useSettings.getState().setPreOcrFilter({ mode: "enforce", audio_window_margin_ms: 200 });
    await useSettings.getState().flushSave();
    expect(ipc.saveSettings).toHaveBeenCalledTimes(1);
    const saved = vi.mocked(ipc.saveSettings).mock.calls[0][0];
    expect(saved.run.pre_ocr_filter.mode).toBe("enforce");
    expect(saved.run.pre_ocr_filter.audio_window_margin_ms).toBe(200);
  });

  it("max_neg_valid_det_frames 按 u32 上界校验并在合法时原值落盘", async () => {
    vi.useFakeTimers();
    vi.mocked(ipc.loadSettings).mockResolvedValue(DEFAULT_SETTINGS);
    vi.mocked(ipc.saveSettings).mockImplementation(async (s) => s);
    await useSettings.getState().load();

    expect(
      validateRun({
        ...useSettings.getState().settings.run,
        pre_ocr_filter: {
          ...useSettings.getState().settings.run.pre_ocr_filter,
          max_neg_valid_det_frames: 4294967295,
        },
      }),
    ).toEqual({});

    useSettings.getState().setPreOcrFilter({ max_neg_valid_det_frames: 4294967296 });
    expect(validateRun(useSettings.getState().settings.run).pre_ocr_filter).toBeTruthy();
    await useSettings.getState().flushSave();
    expect(ipc.saveSettings).not.toHaveBeenCalled();

    useSettings.getState().setPreOcrFilter({ max_neg_valid_det_frames: 4294967295 });
    await useSettings.getState().flushSave();
    expect(ipc.saveSettings).toHaveBeenCalledTimes(1);
    expect(
      vi.mocked(ipc.saveSettings).mock.calls[0][0].run.pre_ocr_filter.max_neg_valid_det_frames,
    ).toBe(4294967295);
  });

  it("resetRun 恢复默认 VAD 且创建独立对象", async () => {
    const loaded: Settings = {
      ...DEFAULT_SETTINGS,
      run: {
        ...DEFAULT_SETTINGS.run,
        vad: { ...DEFAULT_SETTINGS.run.vad, enabled: false, threshold: 0.8 },
        pre_ocr_filter: {
          ...DEFAULT_SETTINGS.run.pre_ocr_filter,
          mode: "enforce",
          strong_det_conf: 0.8,
        },
      },
    };
    vi.mocked(ipc.loadSettings).mockResolvedValue(loaded);
    await useSettings.getState().load();

    useSettings.getState().resetRun();
    expect(useSettings.getState().settings.run.vad).toEqual({
      enabled: true,
      threshold: 0.35,
      hysteresis: 0.12,
      min_speech_ms: 64,
      min_silence_ms: 100,
      pad_ms: 100,
    });
    expect(useSettings.getState().settings.run.vad).not.toBe(DEFAULT_SETTINGS.run.vad);
    expect(useSettings.getState().settings.run.pre_ocr_filter).toEqual(
      DEFAULT_SETTINGS.run.pre_ocr_filter,
    );
    expect(useSettings.getState().settings.run.pre_ocr_filter).not.toBe(
      DEFAULT_SETTINGS.run.pre_ocr_filter,
    );
  });

  it("防抖、flushSave 与 save 对非法 run 拒绝落盘，修正后恢复保存", async () => {
    vi.useFakeTimers();
    vi.mocked(ipc.loadSettings).mockResolvedValue(DEFAULT_SETTINGS);
    vi.mocked(ipc.saveSettings).mockImplementation(async (s) => s);
    await useSettings.getState().load();

    useSettings.getState().setRun({ fps: 3 });
    useSettings.getState().setVad({ threshold: 0.04 });
    await vi.advanceTimersByTimeAsync(300);
    await useSettings.getState().flushSave();
    await useSettings.getState().save();
    expect(ipc.saveSettings).not.toHaveBeenCalled();

    useSettings.getState().setVad({ threshold: 0.05 });
    await useSettings.getState().flushSave();
    expect(ipc.saveSettings).toHaveBeenCalledTimes(1);
  });

  it("save(next) 对显式非法快照拒绝调用 IPC", async () => {
    vi.mocked(ipc.loadSettings).mockResolvedValue(DEFAULT_SETTINGS);
    vi.mocked(ipc.saveSettings).mockImplementation(async (s) => s);
    await useSettings.getState().load();
    const current = useSettings.getState().settings;

    await useSettings.getState().save({
      ...current,
      run: { ...current.run, anchor_expand_y: Infinity },
    });
    expect(ipc.saveSettings).not.toHaveBeenCalled();
  });

  it("旧 settings.json 缺少 AI 审阅并发/每批条数时回退 6 / 20", async () => {
    const legacy = {
      ...DEFAULT_SETTINGS,
      review_concurrency: undefined,
      review_batch_size: undefined,
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    const loaded = useSettings.getState().settings;
    expect(loaded.review_concurrency).toBe(6);
    expect(loaded.review_batch_size).toBe(20);
  });

  it("旧 settings.json 缺少预览字幕字号时回退 20，越界值钳制到 12~40", async () => {
    const legacy = {
      ...DEFAULT_SETTINGS,
      preview_comparison_font_size: undefined,
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    expect(useSettings.getState().settings.preview_comparison_font_size).toBe(20);

    vi.mocked(ipc.loadSettings).mockResolvedValue({
      ...DEFAULT_SETTINGS,
      preview_comparison_font_size: 99,
    });
    await useSettings.getState().load();
    expect(useSettings.getState().settings.preview_comparison_font_size).toBe(40);

    useSettings.getState().setPreviewComparisonFontSize(3);
    expect(useSettings.getState().settings.preview_comparison_font_size).toBe(12);
    useSettings.getState().setPreviewComparisonFontSize(99);
    expect(useSettings.getState().settings.preview_comparison_font_size).toBe(40);
    useSettings.getState().setPreviewComparisonFontSize(28);
    expect(useSettings.getState().settings.preview_comparison_font_size).toBe(28);
  });

  it("AI 审阅并发与每批条数越界时钳制到合法范围", () => {
    useSettings.getState().setReviewConcurrency(0);
    expect(useSettings.getState().settings.review_concurrency).toBe(1);
    useSettings.getState().setReviewConcurrency(99);
    expect(useSettings.getState().settings.review_concurrency).toBe(32);
    useSettings.getState().setReviewBatchSize(1);
    expect(useSettings.getState().settings.review_batch_size).toBe(5);
    useSettings.getState().setReviewBatchSize(999);
    expect(useSettings.getState().settings.review_batch_size).toBe(200);
  });

  it("旧 settings.json 缺少 mode/target_language 时回退自动识别", async () => {
    const legacy = {
      ...DEFAULT_SETTINGS,
      run: {
        ...DEFAULT_SETTINGS.run,
        mode: undefined,
        target_language: "   ",
      },
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    const loaded = useSettings.getState().settings;
    expect(loaded.run.mode).toBe("auto");
    expect(loaded.run.target_language).toBeUndefined();
  });

  it("旧配置缺省 proxy_enabled 时按 proxy_url 是否填写自动迁移", async () => {
    expect(DEFAULT_SETTINGS.api.proxy_enabled).toBe(false);

    const withUrl = {
      ...DEFAULT_SETTINGS,
      api: { ...DEFAULT_SETTINGS.api, proxy_url: " http://127.0.0.1:7890 ", proxy_enabled: undefined },
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(withUrl);
    await useSettings.getState().load();
    expect(useSettings.getState().settings.api.proxy_enabled).toBe(true);

    const emptyUrl = {
      ...DEFAULT_SETTINGS,
      api: { ...DEFAULT_SETTINGS.api, proxy_url: "   ", proxy_enabled: undefined },
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(emptyUrl);
    await useSettings.getState().load();
    expect(useSettings.getState().settings.api.proxy_enabled).toBe(false);

    const explicitOff = {
      ...DEFAULT_SETTINGS,
      api: { ...DEFAULT_SETTINGS.api, proxy_url: "http://127.0.0.1:7890", proxy_enabled: false },
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(explicitOff);
    await useSettings.getState().load();
    expect(useSettings.getState().settings.api.proxy_enabled).toBe(false);
  });

  it("旧 settings.json 的既有 mode 与 target_language 原样保留", async () => {
    const legacy: Settings = {
      ...DEFAULT_SETTINGS,
      run: { ...DEFAULT_SETTINGS.run, mode: "en", target_language: "韩语" },
    };
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    const loaded = useSettings.getState().settings;
    expect(loaded.run.mode).toBe("en");
    expect(loaded.run.target_language).toBe("韩语");
  });

  it("旧 settings.json 缺少 mcp 字段时自动填充 DEFAULT_MCP_SETTINGS", async () => {
    const legacy = {
      ...DEFAULT_SETTINGS,
      mcp: undefined,
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    const loaded = useSettings.getState().settings;
    expect(loaded.mcp).toEqual(DEFAULT_MCP_SETTINGS);
    expect(loaded.mcp).not.toHaveProperty("token");
  });

  it("旧 settings.json 局部 mcp 字段安全深度合并默认值且不携带 Token", async () => {
    const legacy = {
      ...DEFAULT_SETTINGS,
      mcp: {
        enabled: true,
        bind_mode: { kind: "interface_ip", ip: "100.64.0.2" },
        port: undefined,
        access_mode: "read_write",
        token: "secret-token",
      },
    } as unknown as Settings;
    vi.mocked(ipc.loadSettings).mockResolvedValue(legacy);

    await useSettings.getState().load();
    const loaded = useSettings.getState().settings;
    expect(loaded.mcp).toEqual({
      enabled: true,
      bind_mode: { kind: "interface_ip", ip: "100.64.0.2" },
      port: DEFAULT_MCP_SETTINGS.port,
      access_mode: "read_write",
    });
    expect(loaded.mcp).not.toHaveProperty("token");
  });
});
