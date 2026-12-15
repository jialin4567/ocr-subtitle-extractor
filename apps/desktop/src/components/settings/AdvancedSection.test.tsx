import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { DEFAULT_SETTINGS, useSettings } from "../../store/useSettings";
import { AdvancedSection } from "./AdvancedSection";

function seed(run: Partial<typeof DEFAULT_SETTINGS.run> = {}) {
  useSettings.setState({
    settings: { ...DEFAULT_SETTINGS, run: { ...DEFAULT_SETTINGS.run, ...run } },
    loaded: false,
    saving: false,
    error: undefined,
  });
}

describe("AdvancedSection 本地模型辅助去重", () => {
  afterEach(() => {
    cleanup();
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: false, error: undefined });
  });

  it("默认开启，旧配置缺省 text_det_dedup 时视为 true", () => {
    seed({ text_det_dedup: undefined });
    render(<AdvancedSection />);

    const toggle = screen.getByRole("switch", { name: "本地模型辅助去重" });
    expect(toggle).toHaveAttribute("aria-checked", "true");
    expect(
      screen.getByText(/先用内置小模型过滤无字幕帧并在文字区局部去重/),
    ).toBeInTheDocument();
  });

  it("切换开关写入 run.text_det_dedup", () => {
    render(<AdvancedSection />);

    const toggle = screen.getByRole("switch", { name: "本地模型辅助去重" });
    fireEvent.click(toggle);
    expect(useSettings.getState().settings.run.text_det_dedup).toBe(false);
    expect(toggle).toHaveAttribute("aria-checked", "false");

    fireEvent.click(toggle);
    expect(useSettings.getState().settings.run.text_det_dedup).toBe(true);
    expect(toggle).toHaveAttribute("aria-checked", "true");
  });
});
