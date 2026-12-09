import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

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
    vi.restoreAllMocks();
  });

  it("API Key 默认脱敏，切换后显示明文", () => {
    setSettings({
      api: { ...DEFAULT_SETTINGS.api, api_key: "sk-1234567890abcdef" },
    });
    render(<SettingsDrawer open onClose={() => {}} />);

    const masked = screen.getByLabelText("API Key") as HTMLInputElement;
    expect(masked.value).toBe("sk-1***cdef");
    expect(masked).toHaveAttribute("readonly");

    fireEvent.click(screen.getByRole("button", { name: "显示 API Key" }));
    const plain = screen.getByLabelText("API Key") as HTMLInputElement;
    expect(plain.value).toBe("sk-1234567890abcdef");
    expect(plain).not.toHaveAttribute("readonly");
  });

  it("关闭后重新打开重置 API Key 明文态", () => {
    setSettings({
      api: { ...DEFAULT_SETTINGS.api, api_key: "sk-1234567890abcdef" },
    });
    const { rerender } = render(<SettingsDrawer open onClose={() => {}} />);
    expect(screen.getByRole("button", { name: "关闭设置" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "显示 API Key" }));
    expect((screen.getByLabelText("API Key") as HTMLInputElement).value).toBe(
      "sk-1234567890abcdef",
    );

    rerender(<SettingsDrawer open={false} onClose={() => {}} />);
    rerender(<SettingsDrawer open onClose={() => {}} />);
    const masked = screen.getByLabelText("API Key") as HTMLInputElement;
    expect(masked.value).toBe("sk-1***cdef");
    expect(masked).toHaveAttribute("readonly");
  });

  it("高级参数越界时显示字段级错误", () => {
    setSettings({ run: { ...DEFAULT_SETTINGS.run, fps: 9 } });
    render(<SettingsDrawer open onClose={() => {}} />);

    fireEvent.click(screen.getByRole("button", { name: "高级" }));
    expect(screen.getByText("fps 应在 1~5")).toBeInTheDocument();
  });
});
