import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { RoiDto } from "../../ipc/types";
import { RoiLayer } from "./RoiLayer";

const ROI: RoiDto = { x: 0.1, y: 0.7, w: 0.8, h: 0.15 };

afterEach(cleanup);

describe("RoiLayer 框外标签与控制点", () => {
  it("框标签位于框外左上角，并渲染 8 个可键盘微调的控制点", () => {
    const onChange = vi.fn();
    render(<RoiLayer roi={ROI} onChange={onChange} />);

    const label = screen.getByText("框1");
    // 标签默认贴在框外上沿（CSS: bottom: 100%），不与框内字幕重叠。
    expect(label).toHaveAttribute("data-placement", "above");
    expect(label).toHaveAttribute("aria-hidden", "true");

    expect(screen.getAllByRole("slider")).toHaveLength(8);
    expect(screen.getByRole("slider", { name: "框1左上角" })).toBeInTheDocument();

    // 方向键微调左侧中点：只移动左边，宽度随之变化。
    fireEvent.keyDown(screen.getByRole("slider", { name: "框1左边中点" }), {
      key: "ArrowLeft",
    });
    const next = onChange.mock.calls[0]?.[0] as RoiDto;
    expect(next.x).toBeCloseTo(0.095);
    expect(next.y).toBeCloseTo(ROI.y);
    expect(next.w).toBeCloseTo(0.805);
    expect(next.h).toBeCloseTo(ROI.h);
  });

  it("ROI 靠近画布顶部时标签自动翻到框外左下角，避免被裁切", () => {
    render(<RoiLayer roi={{ ...ROI, y: 0.02 }} onChange={vi.fn()} />);

    expect(screen.getByText("框1")).toHaveAttribute("data-placement", "below");
  });

  it("双框区同时渲染框1/框2 标签与两套控制点", () => {
    render(
      <RoiLayer
        roi={ROI}
        onChange={vi.fn()}
        secondaryRoi={{ x: 0.05, y: 0.3, w: 0.9, h: 0.1 }}
        onSecondaryChange={vi.fn()}
      />,
    );

    expect(screen.getByText("框1")).toHaveAttribute("data-placement", "above");
    expect(screen.getByText("框2")).toHaveAttribute("data-placement", "above");
    expect(screen.getAllByRole("slider")).toHaveLength(16);
    expect(screen.getByRole("slider", { name: "框2右下角" })).toBeInTheDocument();
  });

  it("尚未框选时只展示拖拽提示，不渲染控制点", () => {
    render(<RoiLayer roi={{ x: 0, y: 0, w: 0, h: 0 }} onChange={vi.fn()} />);

    expect(screen.getByText("在画面上拖拽，框选字幕区域")).toBeInTheDocument();
    expect(screen.queryAllByRole("slider")).toHaveLength(0);
  });
});
