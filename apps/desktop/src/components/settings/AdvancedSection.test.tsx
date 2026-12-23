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

describe("AdvancedSection OCR 前静音双向过滤", () => {
  afterEach(() => {
    cleanup();
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: false, error: undefined });
  });

  it("默认渲染 observe 模式与说明文案", () => {
    render(<AdvancedSection />);

    expect(
      screen.getByRole("radiogroup", { name: "OCR 前静音双向过滤模式" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: /^观察记录/ })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(screen.getByRole("radio", { name: /^启用拦截/ })).toHaveAttribute(
      "aria-checked",
      "false",
    );
    expect(screen.getByRole("radio", { name: /^关闭$/ })).toHaveAttribute(
      "aria-checked",
      "false",
    );
    expect(screen.getByText(/pre_ocr_decisions\.jsonl/)).toBeInTheDocument();
    expect(screen.getByText(/仅对字幕行（Anchor）生效/)).toBeInTheDocument();
    expect(screen.getByText(/区域框（Box）无声文字与弱人声始终豁免/)).toBeInTheDocument();
    expect(screen.queryByText(/当前已关闭 VAD 语音检测/)).not.toBeInTheDocument();
  });

  it("切换到 enforce 和 off 正确更新 pre_ocr_filter.mode", () => {
    render(<AdvancedSection />);

    const enforce = screen.getByRole("radio", { name: /^启用拦截/ });
    fireEvent.click(enforce);
    expect(useSettings.getState().settings.run.pre_ocr_filter.mode).toBe("enforce");
    expect(useSettings.getState().settings.run.pre_ocr_filter.strong_det_conf).toBe(0.6);
    expect(enforce).toHaveAttribute("aria-checked", "true");
    expect(screen.getByRole("radio", { name: /^观察记录/ })).toHaveAttribute(
      "aria-checked",
      "false",
    );

    const off = screen.getByRole("radio", { name: /^关闭$/ });
    fireEvent.click(off);
    expect(useSettings.getState().settings.run.pre_ocr_filter.mode).toBe("off");
    expect(off).toHaveAttribute("aria-checked", "true");
    expect(enforce).toHaveAttribute("aria-checked", "false");
  });

  it("VAD 关闭时提示自动降级放行，仍可查看并预设模式", () => {
    seed({ vad: { ...DEFAULT_SETTINGS.run.vad, enabled: false } });
    render(<AdvancedSection />);

    expect(
      screen.getByText(/当前已关闭 VAD 语音检测，静音双向过滤会自动降级放行（不生效）/),
    ).toBeInTheDocument();
    const enforce = screen.getByRole("radio", { name: /^启用拦截/ });
    expect(enforce).not.toBeDisabled();
    fireEvent.click(enforce);
    expect(useSettings.getState().settings.run.pre_ocr_filter.mode).toBe("enforce");
  });

  it("展示 errors.pre_ocr_filter 校验错误", () => {
    seed({
      pre_ocr_filter: {
        ...DEFAULT_SETTINGS.run.pre_ocr_filter,
        neg_det_conf_max: 0.9,
        strong_det_conf: 0.6,
      },
    });
    render(<AdvancedSection />);

    const alert = screen.getByRole("alert");
    expect(alert).toHaveTextContent(
      "pre_ocr_filter.neg_det_conf_max (0.9) 不得大于 strong_det_conf (0.6)",
    );
  });
});
