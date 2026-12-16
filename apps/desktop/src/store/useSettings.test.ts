import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../ipc/commands", () => ({
  loadSettings: vi.fn(),
  saveSettings: vi.fn(),
}));

import * as ipc from "../ipc/commands";
import type { Settings } from "../ipc/types";
import { DEFAULT_SETTINGS, useSettings } from "./useSettings";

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

  it("新默认参数贴合并发 12 / 每批 12 / 拼图 1024 / 自动识别", () => {
    expect(DEFAULT_SETTINGS.api.concurrency).toBe(12);
    expect(DEFAULT_SETTINGS.api.proxy_url).toBe("");
    expect(DEFAULT_SETTINGS.run.batch_size).toBe(12);
    expect(DEFAULT_SETTINGS.run.text_det_dedup).toBe(true);
    expect(DEFAULT_SETTINGS.run.stitch_width).toBe(1024);
    expect(DEFAULT_SETTINGS.run.mode).toBe("auto");
    expect(DEFAULT_SETTINGS.run.target_language).toBeUndefined();
    expect(DEFAULT_SETTINGS.review_concurrency).toBe(6);
    expect(DEFAULT_SETTINGS.review_batch_size).toBe(20);
    expect(DEFAULT_SETTINGS.preview_comparison_font_size).toBe(20);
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
});
