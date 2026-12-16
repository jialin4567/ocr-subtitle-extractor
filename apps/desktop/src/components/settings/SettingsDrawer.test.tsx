import { cleanup, fireEvent, render, screen } from "@testing-library/react";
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
  };
});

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
    setSettings({ run: { ...DEFAULT_SETTINGS.run, fps: 9 } });
    render(<SettingsDrawer open onClose={() => {}} />);
    await screen.findByText("便携模式");

    fireEvent.click(screen.getByRole("button", { name: "高级" }));
    expect(screen.getByText("fps 应在 1~5")).toBeInTheDocument();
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
});
