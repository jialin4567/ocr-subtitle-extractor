import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { TopBar } from "./TopBar";

afterEach(cleanup);

describe("TopBar 视图切换", () => {
  it("品牌名右侧提供提取 / 字幕校对分段切换", () => {
    const onViewChange = vi.fn();
    render(
      <TopBar
        appearance="system"
        onCycleAppearance={vi.fn()}
        onAdd={vi.fn()}
        onOpenLogs={vi.fn()}
        onOpenSettings={vi.fn()}
        onStart={vi.fn()}
        canStart={false}
        view="extract"
        onViewChange={onViewChange}
      />,
    );

    expect(screen.getByText("OCR 字幕")).toBeInTheDocument();
    const icon = document.querySelector('img[src="/app-icon.svg"]');
    expect(icon).toBeInTheDocument();
    expect(icon).toHaveAttribute("width", "22");
    expect(screen.getByRole("radio", { name: "提取" })).toHaveAttribute("aria-checked", "true");
    fireEvent.click(screen.getByRole("radio", { name: "字幕校对" }));
    expect(onViewChange).toHaveBeenCalledWith("proof");
  });

  it("右上角环境检测 / 日志 / 设置图标均有明确 Tooltip 与无歧义标签", () => {
    render(
      <TopBar
        appearance="dark"
        onCycleAppearance={vi.fn()}
        onAdd={vi.fn()}
        onOpenLogs={vi.fn()}
        onOpenSettings={vi.fn()}
        onStart={vi.fn()}
        canStart
        view="extract"
        onViewChange={vi.fn()}
        onCheckEnvironment={vi.fn()}
        environmentLabel="环境/硬件检测：FFmpeg 就绪 · CUDA 可用"
      />,
    );

    expect(screen.getByRole("button", { name: "环境与硬件检测" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "打开日志" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "打开设置" })).toBeInTheDocument();

    // Tooltip 在 hover 时渲染完整说明，避免仅有图标无文字。
    fireEvent.pointerEnter(screen.getByRole("button", { name: "打开日志" }).parentElement!);
    expect(screen.getByRole("tooltip")).toHaveTextContent("日志");
  });

  it("开始提取左侧展示预估成本药丸，悬停可查看估算依据", () => {
    render(
      <TopBar
        appearance="system"
        onCycleAppearance={vi.fn()}
        onAdd={vi.fn()}
        onOpenLogs={vi.fn()}
        onOpenSettings={vi.fn()}
        onStart={vi.fn()}
        canStart
        view="extract"
        onViewChange={vi.fn()}
        costLabel="本集预计约 50 批 · 约 ¥0.24"
        costDetail="按 10:00、2 fps 采样、每批 18 行、单框区与当前单价估算（输入 ¥2.00/M · 输出 ¥8.00/M），实际以任务统计为准"
      />,
    );

    const pill = screen.getByText(/本集预计约 50 批/);
    expect(pill).toBeInTheDocument();
    fireEvent.pointerEnter(pill.parentElement!);
    expect(screen.getByRole("tooltip")).toHaveTextContent("2 fps 采样");
    expect(screen.getByRole("tooltip")).toHaveTextContent("单框区");
  });

  it("成本药丸及其外层支持收缩省略，开始提取按钮保持不可收缩", () => {
    render(
      <TopBar
        appearance="system"
        onCycleAppearance={vi.fn()}
        onAdd={vi.fn()}
        onOpenLogs={vi.fn()}
        onOpenSettings={vi.fn()}
        onStart={vi.fn()}
        canStart
        view="extract"
        onViewChange={vi.fn()}
        costLabel="本集预计约 50 批 · 约 ¥0.24"
      />,
    );

    const note = screen.getByRole("note");
    expect(note.className).toMatch(/costPill/);
    expect(note.parentElement?.className).toMatch(/costWrap/);

    const startBtn = screen.getByRole("button", { name: "开始提取" });
    expect(startBtn.className).toMatch(/startBtn/);
    expect(startBtn.parentElement?.className).toMatch(/startWrap/);
  });
});
