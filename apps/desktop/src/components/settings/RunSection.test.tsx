import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { DEFAULT_SETTINGS, useSettings } from "../../store/useSettings";
import { ExportSection } from "./ExportSection";
import { RunSection } from "./RunSection";

function seed(run: Partial<typeof DEFAULT_SETTINGS.run> = {}) {
  useSettings.setState({
    settings: { ...DEFAULT_SETTINGS, run: { ...DEFAULT_SETTINGS.run, ...run } },
    loaded: false,
    saving: false,
    error: undefined,
  });
}

describe("RunSection 多语种识别模式", () => {
  beforeEach(() => seed());
  afterEach(() => {
    cleanup();
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: false, error: undefined });
  });

  it("识别模式提供自动识别 / 双语 / 仅中文 / 仅外文四项，默认自动识别", () => {
    render(<RunSection />);

    expect(screen.getByRole("radio", { name: "自动识别" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(screen.getByRole("radio", { name: "双语" })).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: "仅中文" })).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: "仅外文" })).toBeInTheDocument();
    expect(screen.queryByLabelText("目标语种")).not.toBeInTheDocument();
  });

  it("选择仅外文后展示目标语种，选择具体语种写入 target_language，自动外文归一为 undefined", () => {
    render(<RunSection />);

    fireEvent.click(screen.getByRole("radio", { name: "仅外文" }));
    expect(useSettings.getState().settings.run.mode).toBe("en");

    const select = screen.getByLabelText("目标语种") as HTMLSelectElement;
    expect(select.value).toBe("");
    expect(screen.getByRole("option", { name: "自动外文（不限）" })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: "韩语" })).toBeInTheDocument();

    fireEvent.change(select, { target: { value: "韩语" } });
    expect(useSettings.getState().settings.run.target_language).toBe("韩语");

    fireEvent.change(select, { target: { value: "" } });
    expect(useSettings.getState().settings.run.target_language).toBeUndefined();
  });
});

describe("ExportSection 导出语言文案", () => {
  afterEach(() => {
    cleanup();
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: false, error: undefined });
  });

  it("导出语言不再硬编码英文，使用原样/主语言/外文语义", () => {
    seed({ mode: "bilingual" });
    render(<ExportSection />);

    expect(screen.getByRole("radio", { name: "全部（原样/双语）" })).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: "仅主语言（中文）" })).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: "仅外文" })).toBeInTheDocument();
  });

  it("仅外文模式指定具体语种时在导出选项中提示对应语种", () => {
    seed({ mode: "en", target_language: "日语" });
    render(<ExportSection />);

    expect(screen.getByRole("radio", { name: "仅外文（日语）" })).toBeInTheDocument();
  });
});
