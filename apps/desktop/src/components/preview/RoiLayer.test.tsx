import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import type { RoiDto } from "../../ipc/types";
import { createRegion } from "../../lib/regions";
import { RoiLayer } from "./RoiLayer";

const ROI: RoiDto = { x: 0.1, y: 0.7, w: 0.8, h: 0.15 };

class TestPointerEvent extends MouseEvent {
  pointerId: number;

  constructor(type: string, init: PointerEventInit = {}) {
    super(type, init);
    this.pointerId = init.pointerId ?? 0;
  }
}

beforeAll(() => {
  // jsdom 未实现 PointerEvent，用 MouseEvent 扩展补上 clientX/clientY 与 pointerId。
  Object.defineProperty(window, "PointerEvent", {
    configurable: true,
    writable: true,
    value: TestPointerEvent,
  });
});

afterAll(() => {
  delete (window as unknown as { PointerEvent?: unknown }).PointerEvent;
});

afterEach(cleanup);

function mockRoiLayerRect(width = 1000, height = 500): HTMLElement {
  const layer = screen.getByRole("application", { name: "字幕区域选择" });
  layer.getBoundingClientRect = () =>
    ({
      left: 0,
      top: 0,
      width,
      height,
      right: width,
      bottom: height,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    }) as DOMRect;
  return layer;
}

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

  it("非统一模式省略 selectedRegionId 时回退首框高亮与遮罩，并响应画布 ArrowRight", () => {
    const region = createRegion({
      id: "box-first",
      slot: 1,
      roi: { x: 0.1, y: 0.1, w: 0.4, h: 0.1 },
    });
    const onRegionChange = vi.fn();
    render(<RoiLayer regions={[region]} onRegionChange={onRegionChange} />);

    const box = screen.getByLabelText("字幕区域（框1）");
    expect(box).toHaveAttribute("data-selected", "true");
    expect(box).toHaveAttribute("data-masked", "true");

    const layer = screen.getByRole("application", { name: "字幕区域选择" });
    fireEvent.keyDown(layer, { key: "ArrowRight" });
    expect(onRegionChange).toHaveBeenCalledTimes(1);
    const [id, next] = onRegionChange.mock.calls[0] as [string, RoiDto];
    expect(id).toBe("box-first");
    expect(next.x).toBeCloseTo(0.105);
    expect(next.w).toBeCloseTo(0.4);
  });

  it("非统一模式失配 selectedRegionId 且首框为空时从背景拖拽通过首框 ID 提交有效 ROI", () => {
    const region = createRegion({
      id: "box-empty",
      slot: 1,
      roi: { x: 0, y: 0, w: 0, h: 0 },
    });
    const onRegionChange = vi.fn();
    render(
      <RoiLayer
        regions={[region]}
        selectedRegionId="stale-id"
        onRegionChange={onRegionChange}
      />,
    );

    expect(screen.getByText("在画面上拖拽，框选字幕区域")).toBeInTheDocument();
    const layer = mockRoiLayerRect();
    fireEvent.pointerDown(layer, {
      button: 0,
      pointerId: 11,
      clientX: 100,
      clientY: 100,
    });
    fireEvent.pointerMove(layer, {
      pointerId: 11,
      clientX: 300,
      clientY: 200,
    });
    fireEvent.pointerUp(layer, {
      pointerId: 11,
      clientX: 300,
      clientY: 200,
    });

    expect(onRegionChange).toHaveBeenCalled();
    const [id, next] = onRegionChange.mock.calls[0] as [string, RoiDto];
    expect(id).toBe("box-empty");
    expect(next.x).toBeCloseTo(0.1);
    expect(next.y).toBeCloseTo(0.2);
    expect(next.w).toBeCloseTo(0.2);
    expect(next.h).toBeCloseTo(0.2);
  });

  it("strictSelection 选中非自由框 ID 时不高亮任何自由框也不投射遮罩", () => {
    const regions = [
      createRegion({
        id: "box-1",
        slot: 1,
        roi: { x: 0.1, y: 0.1, w: 0.4, h: 0.1 },
      }),
      createRegion({
        id: "box-2",
        slot: 2,
        roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      }),
    ];
    render(
      <RoiLayer
        regions={regions}
        selectedRegionId="anchor-1"
        strictSelection
        onSelectRegion={vi.fn()}
      />,
    );

    for (const label of ["字幕区域（框1）", "字幕区域（框2）"]) {
      const box = screen.getByLabelText(label);
      expect(box).not.toHaveAttribute("data-selected");
      expect(box).not.toHaveAttribute("data-masked");
    }
  });

  it("多框画布角标优先显示自定义名称，其次角色短标签，未命名通用框保持槽位名", () => {
    const regions = [
      createRegion({ id: "g", slot: 1, roi: { x: 0.1, y: 0.1, w: 0.4, h: 0.1 } }),
      createRegion({
        id: "n",
        slot: 2,
        roi: { x: 0.1, y: 0.3, w: 0.4, h: 0.1 },
        role: "note",
      }),
      createRegion({
        id: "o",
        slot: 3,
        roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
        role: "ost",
        name: "顶部注释",
      }),
      createRegion({
        id: "d",
        slot: 4,
        roi: { x: 0.1, y: 0.7, w: 0.4, h: 0.1 },
        role: "dialogue",
      }),
    ];
    render(<RoiLayer regions={regions} onRegionChange={vi.fn()} />);

    expect(screen.getByText("框1")).toBeInTheDocument();
    expect(screen.getByText("框2 · 注释")).toBeInTheDocument();
    expect(screen.getByText("框3 · 顶部注释")).toBeInTheDocument();
    expect(screen.getByText("框4 · 主对白")).toBeInTheDocument();
    expect(screen.getByLabelText("字幕区域（框2 · 注释）")).toBeInTheDocument();
  });

  it("隐藏选中的自由框会移除该框及 data-masked 遮罩，且不会回退遮罩未选中的框", () => {
    const regions = [
      createRegion({
        id: "box-1",
        slot: 1,
        roi: { x: 0.1, y: 0.1, w: 0.4, h: 0.1 },
      }),
      createRegion({
        id: "box-2",
        slot: 2,
        roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      }),
    ];
    render(
      <RoiLayer
        regions={regions}
        selectedRegionId="box-1"
        strictSelection
        hiddenRegionIds={{ "box-1": true }}
        onSelectRegion={vi.fn()}
      />,
    );

    expect(screen.queryByLabelText("字幕区域（框1）")).not.toBeInTheDocument();
    const sibling = screen.getByLabelText("字幕区域（框2）");
    expect(sibling).toBeInTheDocument();
    expect(sibling).not.toHaveAttribute("data-masked");
    expect(sibling).not.toHaveAttribute("data-selected");
    expect(document.querySelector('[data-masked="true"]')).toBeNull();
  });

  it("隐藏的选中框不响应画布方向键且不回退遮罩，取消隐藏后仅移动选中框", () => {
    const regions = [
      createRegion({
        id: "box-1",
        slot: 1,
        roi: { x: 0.1, y: 0.1, w: 0.4, h: 0.1 },
      }),
      createRegion({
        id: "box-2",
        slot: 2,
        roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      }),
    ];
    const onRegionChange = vi.fn();
    const baseProps = {
      regions,
      selectedRegionId: "box-1",
      strictSelection: true,
      onRegionChange,
    };
    const { rerender } = render(
      <RoiLayer {...baseProps} hiddenRegionIds={{ "box-1": true }} />,
    );

    const layer = screen.getByRole("application", { name: "字幕区域选择" });
    layer.focus();
    fireEvent.keyDown(layer, { key: "ArrowRight" });
    expect(onRegionChange).not.toHaveBeenCalled();
    const sibling = screen.getByLabelText("字幕区域（框2）");
    expect(sibling).not.toHaveAttribute("data-masked");
    expect(document.querySelector('[data-masked="true"]')).toBeNull();

    rerender(<RoiLayer {...baseProps} hiddenRegionIds={{}} />);
    const visibleLayer = screen.getByRole("application", { name: "字幕区域选择" });
    visibleLayer.focus();
    fireEvent.keyDown(visibleLayer, { key: "ArrowRight" });
    expect(onRegionChange).toHaveBeenCalledTimes(1);
    const [id, next] = onRegionChange.mock.calls[0] as [string, RoiDto];
    expect(id).toBe("box-1");
    expect(next.x).toBeCloseTo(0.105);
    expect(next.w).toBeCloseTo(0.4);
  });

  it("hideAllOverlays 为 true 时整层不渲染任何遮罩、框体或手柄", () => {
    const region = createRegion({
      id: "box-1",
      slot: 1,
      roi: { x: 0.1, y: 0.1, w: 0.4, h: 0.1 },
    });
    const { container } = render(
      <RoiLayer regions={[region]} hideAllOverlays onRegionChange={vi.fn()} />,
    );

    expect(container.firstChild).toBeNull();
    expect(
      screen.queryByRole("application", { name: "字幕区域选择" }),
    ).not.toBeInTheDocument();
    expect(screen.queryAllByRole("slider")).toHaveLength(0);
  });
});
