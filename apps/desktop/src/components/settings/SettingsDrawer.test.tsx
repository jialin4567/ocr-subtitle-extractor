import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../../ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ipc/commands")>();
  return {
    ...actual,
    getCacheDirInfo: vi.fn().mockResolvedValue({
      path: "/home/user/.cache/ocr/tasks",
      is_portable: true,
      is_custom: false,
      size_bytes: 5 * 1024 * 1024,
      task_count: 3,
    }),
    saveSettings: vi.fn(async (settings) => settings),
    getMcpStatus: vi.fn().mockResolvedValue({
      state: "disabled",
      desired_config: {
        enabled: false,
        bind_mode: { kind: "local_only" },
        port: 37421,
        access_mode: "read_only",
      },
      effective_config: null,
      effective_listen_addr: null,
      access_mode: "read_only",
      last_error: null,
      token_configured: true,
    }),
    applyMcpConfig: vi.fn(),
    getMcpToken: vi.fn().mockResolvedValue({ token: "test-mcp-token" }),
    rotateMcpToken: vi.fn().mockResolvedValue({ token: "rotated-token" }),
    listNetworkInterfaces: vi.fn().mockResolvedValue([]),
  };
});

vi.mock("../../ipc/events", () => ({
  subscribeMcpStatus: vi.fn().mockResolvedValue(() => {}),
}));

import { saveSettings } from "../../ipc/commands";
import { DEFAULT_SETTINGS, useSettings } from "../../store/useSettings";
import { useToastStore } from "../../store/useToast";
import { SettingsDrawer } from "./SettingsDrawer";

function setSettings(patch: Partial<typeof DEFAULT_SETTINGS>) {
  useSettings.setState({
    settings: { ...DEFAULT_SETTINGS, ...patch },
    loaded: false,
    saving: false,
    error: undefined,
  });
}

describe("SettingsDrawer", () => {
  afterEach(() => {
    cleanup();
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: false, error: undefined });
    useToastStore.setState({ items: [] });
    // 只清理调用记录，保留 getCacheDirInfo / saveSettings 的 mock 实现。
    vi.clearAllMocks();
  });

  it("API Key 默认密码框保护，切换后显示明文", async () => {
    setSettings({
      api: { ...DEFAULT_SETTINGS.api, api_key: "sk-1234567890abcdef" },
    });
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");

    const masked = screen.getByLabelText("API Key") as HTMLInputElement;
    expect(masked).toHaveAttribute("type", "password");
    expect(masked.value).toBe("sk-1234567890abcdef");

    fireEvent.focus(masked);
    expect(masked).toHaveAttribute("type", "password");

    fireEvent.click(screen.getByRole("button", { name: "显示 API Key" }));
    const plain = screen.getByLabelText("API Key") as HTMLInputElement;
    expect(plain).toHaveAttribute("type", "text");
    expect(plain.value).toBe("sk-1234567890abcdef");
  });

  it("关闭后重新打开重置 API Key 明文态", async () => {
    setSettings({
      api: { ...DEFAULT_SETTINGS.api, api_key: "sk-1234567890abcdef" },
    });
    const { rerender } = render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");
    expect(screen.getByRole("button", { name: "关闭设置" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "显示 API Key" }));
    expect(screen.getByLabelText("API Key")).toHaveAttribute("type", "text");

    rerender(<SettingsDrawer open={false} onClose={() => {}} />);
    rerender(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");
    const masked = screen.getByLabelText("API Key") as HTMLInputElement;
    expect(masked).toHaveAttribute("type", "password");
  });

  it("高级参数越界时显示字段级错误", async () => {
    setSettings({ run: { ...DEFAULT_SETTINGS.run, fps: 11 } });
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");

    fireEvent.click(screen.getByRole("button", { name: "高级" }));
    expect(screen.getByText("fps 应在 1~10")).toBeInTheDocument();
  });

  it("清空数值输入不写入 0，失焦恢复原值，显式 0 仍可保存", async () => {
    setSettings({ run: { ...DEFAULT_SETTINGS.run, pixel_diff_thresh: 25 } });
    useSettings.setState({ loaded: true });
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");
    fireEvent.click(screen.getByRole("button", { name: "高级" }));

    const input = screen.getByLabelText("一级像素差预筛阈值") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "" } });
    expect(input.value).toBe("");
    expect(useSettings.getState().settings.run.pixel_diff_thresh).toBe(25);

    fireEvent.blur(input);
    expect(input.value).toBe("25");
    expect(useSettings.getState().settings.run.pixel_diff_thresh).toBe(25);
    await new Promise((resolve) => setTimeout(resolve, 350));
    expect(vi.mocked(saveSettings)).not.toHaveBeenCalled();
    expect(useSettings.getState().settings.run.pixel_diff_thresh).toBe(25);

    fireEvent.change(input, { target: { value: "0" } });
    expect(useSettings.getState().settings.run.pixel_diff_thresh).toBe(0);
    useSettings.setState({ loaded: false });
    await useSettings.getState().flushSave();
  });

  it("清空 VAD 阈值不写入 0，随后非法值展示错误清空可回显", async () => {
    setSettings({});
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");
    fireEvent.click(screen.getByRole("button", { name: "高级" }));

    const input = screen.getByLabelText("人声阈值") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "" } });
    expect(input.value).toBe("");
    expect(useSettings.getState().settings.run.vad.threshold).toBe(0.35);
    expect(screen.queryByText(/VAD threshold 必须在/)).not.toBeInTheDocument();

    fireEvent.change(input, { target: { value: "0.01" } });
    expect(useSettings.getState().settings.run.vad.threshold).toBe(0.01);
    expect(
      screen.getByText(/VAD threshold 必须在 \[0\.05, 1\.0\] 范围内/),
    ).toBeInTheDocument();

    fireEvent.change(input, { target: { value: "" } });
    fireEvent.blur(input);
    expect(input.value).toBe("0.01");
    expect(useSettings.getState().settings.run.vad.threshold).toBe(0.01);
  });

  it("高级页精确帧率输入支持合法小数 fps 且不回写已有值", async () => {
    setSettings({ run: { ...DEFAULT_SETTINGS.run, fps: 7.5 } });
    const before = useSettings.getState().settings;
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");
    fireEvent.click(screen.getByRole("button", { name: "高级" }));

    const exact = screen.getByLabelText("抽帧帧率 fps") as HTMLInputElement;
    expect(exact).toHaveAttribute("type", "number");
    expect(exact).toHaveAttribute("step", "any");
    expect(exact.value).toBe("7.5");
    expect(screen.getByText("7.5")).toBeInTheDocument();
    expect(useSettings.getState().settings).toBe(before);
    expect(useSettings.getState().settings.run.fps).toBe(7.5);

    fireEvent.click(screen.getByRole("radio", { name: "5 fps" }));
    expect(useSettings.getState().settings.run.fps).toBe(5);
    expect(exact.value).toBe("5");

    fireEvent.change(exact, { target: { value: "7.5" } });
    expect(useSettings.getState().settings.run.fps).toBe(7.5);
    expect(exact.value).toBe("7.5");
    expect(screen.queryByText("fps 应在 1~10")).not.toBeInTheDocument();
  });

  it("非法 fps 11 点击 10 fps 后错误消失且 10 fps 为唯一选中项", async () => {
    setSettings({ run: { ...DEFAULT_SETTINGS.run, fps: 11 } });
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");
    fireEvent.click(screen.getByRole("button", { name: "高级" }));

    expect(screen.getByText("fps 应在 1~10")).toBeInTheDocument();
    const exact = screen.getByLabelText("抽帧帧率 fps") as HTMLInputElement;
    expect(exact.value).toBe("11");

    fireEvent.click(screen.getByRole("radio", { name: "10 fps" }));
    expect(useSettings.getState().settings.run.fps).toBe(10);
    expect(screen.queryByText("fps 应在 1~10")).not.toBeInTheDocument();
    expect(exact.value).toBe("10");

    const fpsRadios = screen
      .getAllByRole("radio")
      .filter((el) => /^\d+(\.\d+)? fps$/.test(el.textContent?.trim() ?? ""));
    const checked = fpsRadios.filter((el) => el.getAttribute("aria-checked") === "true");
    expect(checked).toHaveLength(1);
    expect(checked[0]).toHaveTextContent("10 fps");
  });

  it("支持 10 fps 高帧率快捷档位与结束时间判定切换", async () => {
    setSettings({});
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");

    fireEvent.click(screen.getByRole("radio", { name: "10 fps" }));
    expect(useSettings.getState().settings.run.fps).toBe(10);

    fireEvent.click(screen.getByRole("button", { name: "高级" }));
    const fpsInput = screen.getByLabelText("抽帧帧率 fps") as HTMLInputElement;
    expect(fpsInput).toHaveAttribute("type", "number");
    expect(fpsInput.max).toBe("10");
    expect(fpsInput.value).toBe("10");
    const fpsSlider = screen.getByLabelText("抽帧帧率滑块") as HTMLInputElement;
    expect(fpsSlider.max).toBe("10");
    expect(fpsSlider.value).toBe("10");

    fireEvent.click(screen.getByRole("radio", { name: "末帧时间" }));
    expect(useSettings.getState().settings.run.end_time_mode).toBe("last_frame");
    fireEvent.click(screen.getByRole("radio", { name: "下一帧时间" }));
    expect(useSettings.getState().settings.run.end_time_mode).toBe("next_frame");
  });

  it("修改时间轴、像素预筛与锚点拓展参数写入设置", async () => {
    setSettings({});
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");
    fireEvent.click(screen.getByRole("button", { name: "高级" }));

    fireEvent.change(screen.getByLabelText("最短持续时间（ms）"), {
      target: { value: "250" },
    });
    fireEvent.change(screen.getByLabelText("连续字幕最小间隔（ms）"), {
      target: { value: "5" },
    });
    fireEvent.change(screen.getByLabelText("一级像素差预筛阈值"), {
      target: { value: "30" },
    });
    fireEvent.change(screen.getByLabelText("横向拓展系数"), {
      target: { value: "0.25" },
    });
    fireEvent.change(screen.getByLabelText("纵向拓展系数"), {
      target: { value: "0.15" },
    });

    const run = useSettings.getState().settings.run;
    expect(run.min_duration_ms).toBe(250);
    expect(run.min_gap_ms).toBe(5);
    expect(run.pixel_diff_thresh).toBe(30);
    expect(run.anchor_expand_x).toBe(0.25);
    expect(run.anchor_expand_y).toBe(0.15);

    fireEvent.change(screen.getByLabelText("最短持续时间（ms）"), {
      target: { value: "12.5" },
    });
    expect(useSettings.getState().settings.run.min_duration_ms).toBe(12.5);
    expect(screen.getByText("最短字幕时长应在 0~10000 ms")).toBeInTheDocument();
  });

  it("VAD 默认开启并展示新默认参数，关闭再开启后修改 5 项参数写入设置", async () => {
    setSettings({});
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");
    fireEvent.click(screen.getByRole("button", { name: "高级" }));

    const toggle = screen.getByRole("switch", { name: "任务开始前自动进行人声检测" });
    expect(toggle).toHaveAttribute("aria-checked", "true");
    expect(useSettings.getState().settings.run.vad.enabled).toBe(true);
    expect((screen.getByLabelText("人声阈值") as HTMLInputElement).value).toBe("0.35");
    expect((screen.getByLabelText("迟滞阈值") as HTMLInputElement).value).toBe("0.12");
    expect((screen.getByLabelText("最短人声（ms）") as HTMLInputElement).value).toBe("64");
    expect((screen.getByLabelText("最短静音（ms）") as HTMLInputElement).value).toBe("100");
    expect((screen.getByLabelText("前后留白（ms）") as HTMLInputElement).value).toBe("100");
    expect(screen.getByText("范围 0.05~1.0，默认 0.35")).toBeInTheDocument();
    expect(screen.getByText("范围 0~1.0，默认 0.12")).toBeInTheDocument();
    expect(screen.getByText("范围 0~60000 ms，默认 64")).toBeInTheDocument();
    expect(screen.getByText("范围 0~60000 ms，默认 100")).toBeInTheDocument();
    expect(screen.getByText("范围 0~10000 ms，默认 100")).toBeInTheDocument();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-checked", "false");
    expect(useSettings.getState().settings.run.vad.enabled).toBe(false);
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-checked", "true");
    expect(useSettings.getState().settings.run.vad.enabled).toBe(true);

    fireEvent.change(screen.getByLabelText("人声阈值"), { target: { value: "0.6" } });
    fireEvent.change(screen.getByLabelText("迟滞阈值"), { target: { value: "0.2" } });
    fireEvent.change(screen.getByLabelText("最短人声（ms）"), { target: { value: "400" } });
    fireEvent.change(screen.getByLabelText("最短静音（ms）"), { target: { value: "150" } });
    fireEvent.change(screen.getByLabelText("前后留白（ms）"), { target: { value: "50" } });

    expect(useSettings.getState().settings.run.vad).toEqual({
      enabled: true,
      threshold: 0.6,
      hysteresis: 0.2,
      min_speech_ms: 400,
      min_silence_ms: 150,
      pad_ms: 50,
    });
  });

  it("时间轴与 VAD 非法参数展示对应错误文案", async () => {
    setSettings({});
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");
    fireEvent.click(screen.getByRole("button", { name: "高级" }));

    fireEvent.change(screen.getByLabelText("最短持续时间（ms）"), {
      target: { value: "20000" },
    });
    expect(screen.getByText("最短字幕时长应在 0~10000 ms")).toBeInTheDocument();

    // VAD 默认开启时，非法阈值同样需要展示错误并保持可调整。
    fireEvent.change(screen.getByLabelText("人声阈值"), { target: { value: "0.01" } });
    expect(screen.getByText(/VAD threshold 必须在 \[0\.05, 1\.0\] 范围内/)).toBeInTheDocument();
  });

  it("VAD 5 个数值输入框默认值通过原生步进校验，恢复默认后迟滞值合法", async () => {
    setSettings({});
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");
    fireEvent.click(screen.getByRole("button", { name: "高级" }));

    const defaultFields = [
      ["人声阈值", "0.35"],
      ["迟滞阈值", "0.12"],
      ["最短人声（ms）", "64"],
      ["最短静音（ms）", "100"],
      ["前后留白（ms）", "100"],
    ] as const;
    for (const [label, expected] of defaultFields) {
      const input = screen.getByLabelText(label) as HTMLInputElement;
      expect(input.value).toBe(expected);
      expect(input.validity.stepMismatch).toBe(false);
      expect(input.checkValidity()).toBe(true);
    }

    // 区间内任意合法小数/整数输入也不得触发原生步进不匹配。
    const threshold = screen.getByLabelText("人声阈值") as HTMLInputElement;
    const hysteresis = screen.getByLabelText("迟滞阈值") as HTMLInputElement;
    fireEvent.change(threshold, { target: { value: "0.37" } });
    fireEvent.change(hysteresis, { target: { value: "0.123" } });
    expect(threshold.validity.stepMismatch).toBe(false);
    expect(threshold.checkValidity()).toBe(true);
    expect(hysteresis.validity.stepMismatch).toBe(false);
    expect(hysteresis.checkValidity()).toBe(true);

    fireEvent.change(hysteresis, { target: { value: "0.2" } });
    expect(hysteresis.value).toBe("0.2");
    expect(hysteresis.validity.stepMismatch).toBe(false);
    expect(hysteresis.checkValidity()).toBe(true);

    const advancedGroup = screen.getByRole("button", { name: "高级" }).closest("section") as HTMLElement;
    fireEvent.click(within(advancedGroup).getByRole("button", { name: "恢复默认" }));
    expect(hysteresis.value).toBe("0.12");
    expect(hysteresis.validity.stepMismatch).toBe(false);
    expect(hysteresis.checkValidity()).toBe(true);
  });

  it("恢复默认重置所有新字段与 VAD 参数", async () => {
    setSettings({
      run: {
        ...DEFAULT_SETTINGS.run,
        fps: 10,
        pixel_diff_thresh: 80,
        min_duration_ms: 500,
        end_time_mode: "last_frame",
        min_gap_ms: 30,
        anchor_expand_x: 0.5,
        anchor_expand_y: 0.2,
        vad: {
          ...DEFAULT_SETTINGS.run.vad,
          enabled: true,
          threshold: 0.7,
          hysteresis: 0.3,
          min_speech_ms: 500,
          min_silence_ms: 200,
          pad_ms: 100,
        },
      },
    });
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");
    const advancedSummary = screen.getByRole("button", { name: "高级" });
    fireEvent.click(advancedSummary);
    const advancedGroup = advancedSummary.closest("section") as HTMLElement;

    fireEvent.click(within(advancedGroup).getByRole("button", { name: "恢复默认" }));
    expect(useSettings.getState().settings.run).toEqual(DEFAULT_SETTINGS.run);
    expect(useSettings.getState().settings.api.concurrency).toBe(12);
    expect(useSettings.getState().settings.api.timeout_secs).toBe(120);
  });

  it("打开抽屉时展示缓存目录模式、任务数与占用", async () => {
    setSettings({});
    render(<SettingsDrawer open onClose={() => {}} />);

    expect(await screen.findByText("便携模式")).toBeInTheDocument();
    expect(screen.getByText("/home/user/.cache/ocr/tasks")).toBeInTheDocument();
    expect(screen.getByText("3 个任务目录 · 占用 5.0 MB")).toBeInTheDocument();
  });

  it("extra_body 非法 JSON 失焦提示，合法对象写入设置", async () => {
    setSettings({});
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");

    const input = screen.getByLabelText("自定义额外参数（extra_body JSON）");
    fireEvent.change(input, { target: { value: "{oops" } });
    fireEvent.blur(input);
    expect(screen.getByText(/JSON 解析失败/)).toBeInTheDocument();

    fireEvent.change(input, { target: { value: '{"enable_thinking": false}' } });
    fireEvent.blur(input);
    expect(screen.queryByText(/JSON 解析失败/)).not.toBeInTheDocument();
    expect(useSettings.getState().settings.api.extra_body).toEqual({
      enable_thinking: false,
    });
  });

  it("渲染 MCP 服务分组，点击后展开并加载 MCP 状态", async () => {
    setSettings({});
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");

    const summary = screen.getByRole("button", { name: "MCP 服务" });
    expect(summary).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByRole("switch", { name: "启用 MCP 服务" })).not.toBeInTheDocument();

    fireEvent.click(summary);
    expect(summary).toHaveAttribute("aria-expanded", "true");
    expect(await screen.findByRole("switch", { name: "启用 MCP 服务" })).toBeInTheDocument();
    expect(await screen.findByText("已停用（disabled）")).toBeInTheDocument();
  });

  it("focusSection=mcp 时自动展开 MCP 服务分组并滚动到该分组", async () => {
    setSettings({});
    const scrollIntoView = vi.fn();
    Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
      configurable: true,
      value: scrollIntoView,
    });
    try {
      render(<SettingsDrawer open onClose={() => {}} focusSection="mcp" />);
      await screen.findByText("便携模式");

      const summary = screen.getByRole("button", { name: "MCP 服务" });
      await waitFor(() => expect(summary).toHaveAttribute("aria-expanded", "true"));
      expect(await screen.findByRole("switch", { name: "启用 MCP 服务" })).toBeInTheDocument();
      await waitFor(() =>
        expect(scrollIntoView).toHaveBeenCalledWith({ block: "nearest" }),
      );
    } finally {
      delete (HTMLElement.prototype as { scrollIntoView?: unknown }).scrollIntoView;
    }
  });
});
