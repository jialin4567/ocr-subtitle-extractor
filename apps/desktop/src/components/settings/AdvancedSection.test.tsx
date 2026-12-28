import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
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

    const modeGroup = screen.getByRole("radiogroup", { name: "OCR 前静音双向过滤模式" });
    expect(modeGroup).toBeInTheDocument();
    expect(within(modeGroup).getByRole("radio", { name: /^观察记录/ })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(within(modeGroup).getByRole("radio", { name: /^启用拦截/ })).toHaveAttribute(
      "aria-checked",
      "false",
    );
    expect(within(modeGroup).getByRole("radio", { name: /^关闭$/ })).toHaveAttribute(
      "aria-checked",
      "false",
    );
    expect(screen.getByText(/pre_ocr_decisions\.jsonl/)).toBeInTheDocument();
    expect(
      screen.getByText(/主字幕（Anchor）的静音 \+ 视觉过滤与上方模式联动/),
    ).toBeInTheDocument();
    expect(
      screen.getByText(/非主字幕区域框（Box）纯视觉门控默认关闭（保护传统单框主字幕）/),
    ).toBeInTheDocument();
    expect(screen.getByText(/完全不依赖 VAD 音频/)).toBeInTheDocument();
    expect(screen.queryByText(/当前已关闭 VAD 语音检测/)).not.toBeInTheDocument();
    expect(screen.queryByText(/Box 门控暂不生效/)).not.toBeInTheDocument();
  });

  it("过滤模式按钮使用精简标签并通过 title 提供完整说明", () => {
    render(<AdvancedSection />);

    const modeGroup = screen.getByRole("radiogroup", { name: "OCR 前静音双向过滤模式" });
    const observe = within(modeGroup).getByRole("radio", { name: "观察记录（默认）" });
    const enforce = within(modeGroup).getByRole("radio", { name: "启用拦截" });
    const off = within(modeGroup).getByRole("radio", { name: "关闭" });
    expect(observe).toHaveAttribute("title", "观察记录（默认 · 仅诊断不拦截）");
    expect(enforce).toHaveAttribute(
      "title",
      "启用拦截（仅静音且视觉可信无字字幕行 / Box 视觉门控）",
    );
    expect(off).toHaveAttribute("title", "关闭前置过滤");
  });

  it("切换到 enforce 和 off 正确更新 pre_ocr_filter.mode", () => {
    render(<AdvancedSection />);

    const modeGroup = screen.getByRole("radiogroup", { name: "OCR 前静音双向过滤模式" });
    const enforce = within(modeGroup).getByRole("radio", { name: /^启用拦截/ });
    fireEvent.click(enforce);
    expect(useSettings.getState().settings.run.pre_ocr_filter.mode).toBe("enforce");
    expect(useSettings.getState().settings.run.pre_ocr_filter.strong_det_conf).toBe(0.6);
    expect(enforce).toHaveAttribute("aria-checked", "true");
    expect(within(modeGroup).getByRole("radio", { name: /^观察记录/ })).toHaveAttribute(
      "aria-checked",
      "false",
    );

    const off = within(modeGroup).getByRole("radio", { name: /^关闭$/ });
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

  it("Box 门控渲染 4 个档位且默认关闭", () => {
    render(<AdvancedSection />);

    const boxGroup = screen.getByRole("radiogroup", { name: "非主字幕空帧门控（Box）" });
    expect(within(boxGroup).getAllByRole("radio")).toHaveLength(4);
    for (const label of ["关闭", "保守", "平衡", "严格"]) {
      expect(within(boxGroup).getByRole("radio", { name: label })).toBeInTheDocument();
    }
    expect(within(boxGroup).getByRole("radio", { name: "关闭" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(useSettings.getState().settings.run.pre_ocr_filter.box_visual_gate).toBe("off");
  });

  it("选择 Box 档位只更新 box_visual_gate，不改动 mode", () => {
    seed({ pre_ocr_filter: { ...DEFAULT_SETTINGS.run.pre_ocr_filter, mode: "enforce" } });
    render(<AdvancedSection />);

    const boxGroup = screen.getByRole("radiogroup", { name: "非主字幕空帧门控（Box）" });
    fireEvent.click(within(boxGroup).getByRole("radio", { name: "保守" }));
    expect(useSettings.getState().settings.run.pre_ocr_filter.box_visual_gate).toBe(
      "conservative",
    );
    expect(useSettings.getState().settings.run.pre_ocr_filter.mode).toBe("enforce");
    expect(within(boxGroup).getByRole("radio", { name: "保守" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(within(boxGroup).getByRole("radio", { name: "关闭" })).toHaveAttribute(
      "aria-checked",
      "false",
    );
  });

  it("全局模式关闭且 Box 门控开启时提示暂不生效", () => {
    seed({
      pre_ocr_filter: {
        ...DEFAULT_SETTINGS.run.pre_ocr_filter,
        mode: "off",
        box_visual_gate: "conservative",
      },
    });
    render(<AdvancedSection />);

    expect(
      screen.getByText(/当前全局 OCR 前过滤模式为「关闭」，Box 门控暂不生效/),
    ).toBeInTheDocument();
  });

  it("展示 errors.pre_ocr_filter 中 box_visual_gate 的校验错误", () => {
    seed({
      pre_ocr_filter: {
        ...DEFAULT_SETTINGS.run.pre_ocr_filter,
        box_visual_gate: "invalid" as unknown as "off",
      },
    });
    render(<AdvancedSection />);

    const alert = screen.getByRole("alert");
    expect(alert).toHaveTextContent(
      "pre_ocr_filter.box_visual_gate 必须为 off / conservative / balanced / strict",
    );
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
