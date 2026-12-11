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
    expect(screen.getByRole("radio", { name: "提取" })).toHaveAttribute("aria-checked", "true");
    fireEvent.click(screen.getByRole("radio", { name: "字幕校对" }));
    expect(onViewChange).toHaveBeenCalledWith("proof");
  });
});
