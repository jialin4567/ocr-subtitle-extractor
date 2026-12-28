import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import type {
  FrameAnchorProbeItemDto,
  SubtitleAnchorLineDto,
} from "../../ipc/types";
import { AnchorLayer, anchorLineColor } from "./AnchorLayer";
import { PreviewCanvas } from "./PreviewCanvas";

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
  // 保持测试间隔离。
  delete (window as unknown as { PointerEvent?: unknown }).PointerEvent;
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const anchors: SubtitleAnchorLineDto[] = [
  {
    id: 1,
    cx: 0.5,
    cy: 0.8,
    height: 0.12,
    dedup_expand_x: 0.1,
    dedup_expand_y: 0.1,
  },
  {
    id: 2,
    cx: 0.25,
    cy: 0.2,
    height: 0.08,
    dedup_expand_x: 0.1,
    dedup_expand_y: 0.1,
  },
];

const probes: FrameAnchorProbeItemDto[] = [
  {
    anchor_id: 1,
    matched: true,
    dedup_roi: { x: 0.1, y: 0.74, w: 0.8, h: 0.12 },
    ocr_roi: { x: 0.05, y: 0.72, w: 0.9, h: 0.16 },
    matched_boxes: [],
  },
  {
    anchor_id: 2,
    matched: true,
    dedup_roi: { x: 0.1, y: 0.16, w: 0.3, h: 0.08 },
    ocr_roi: { x: 0.08, y: 0.14, w: 0.34, h: 0.12 },
    matched_boxes: [],
  },
];

function mockLayerRect(width = 1000, height = 500): HTMLElement {
  const layer = screen.getByTestId("anchor-layer");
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

function lastPatch(spy: ReturnType<typeof vi.fn>): {
  cx?: number;
  cy?: number;
  height?: number;
} {
  const call = spy.mock.calls[spy.mock.calls.length - 1] as
    | [number, { cx?: number; cy?: number; height?: number }]
    | undefined;
  expect(call).toBeDefined();
  return call![1];
}

function parseTopPx(element: HTMLElement, canvasHeight: number): number {
  const raw = element.style.top.trim();
  const pxMatch = /^([-\d.]+)px$/.exec(raw);
  if (pxMatch) return parseFloat(pxMatch[1]);
  const calcMatch = /^calc\(([-\d.]+)% ([+-]) (\d+(?:\.\d+)?)px\)$/.exec(raw);
  if (calcMatch) {
    const base = (parseFloat(calcMatch[1]) / 100) * canvasHeight;
    const offset = parseFloat(calcMatch[3]);
    return calcMatch[2] === "+" ? base + offset : base - offset;
  }
  const pctMatch = /^([-\d.]+)%$/.exec(raw);
  if (pctMatch) return (parseFloat(pctMatch[1]) / 100) * canvasHeight;
  throw new Error(`无法解析 top: ${raw}`);
}

function parseLeftPx(element: HTMLElement, canvasWidth: number): number {
  const raw = element.style.left.trim();
  const pxMatch = /^([-\d.]+)px$/.exec(raw);
  if (pxMatch) return parseFloat(pxMatch[1]);
  const pctMatch = /^([-\d.]+)%$/.exec(raw);
  if (pctMatch) return (parseFloat(pctMatch[1]) / 100) * canvasWidth;
  throw new Error(`无法解析 left: ${raw}`);
}

function verticalInterval(
  element: HTMLElement,
  canvasHeight: number,
): { top: number; bottom: number } {
  const height = parseFloat(element.style.height);
  const y = parseTopPx(element, canvasHeight);
  const transformMatch = /translate\((-?[\d.]+)%,\s*(-?[\d.]+)%\)/.exec(
    element.style.transform,
  );
  if (!transformMatch) {
    throw new Error(`无法解析 transform: ${element.style.transform}`);
  }
  const shiftY = (parseFloat(transformMatch[2]) / 100) * height;
  return { top: y + shiftY, bottom: y + shiftY + height };
}

function horizontalInterval(
  element: HTMLElement,
  canvasWidth: number,
): { left: number; right: number } {
  const width = parseFloat(element.style.width);
  const x = parseLeftPx(element, canvasWidth);
  const transformMatch = /translate\((-?[\d.]+)%,\s*(-?[\d.]+)%\)/.exec(
    element.style.transform,
  );
  if (!transformMatch) {
    throw new Error(`无法解析 transform: ${element.style.transform}`);
  }
  const shiftX = (parseFloat(transformMatch[1]) / 100) * width;
  return { left: x + shiftX, right: x + shiftX + width };
}

/**
 * 模拟 .frame { overflow: hidden } 帧内裁剪与 DOM/z-index 堆叠命中检测：
 * 返回点 (x, y) 在 [0, frameWidth] x [0, frameHeight] 内命中的最上层可交互手柄。
 */
function hitTestFrameHandle(
  layer: HTMLElement,
  x: number,
  y: number,
  frameWidth: number,
  frameHeight: number,
): HTMLElement | null {
  if (x < 0 || x > frameWidth || y < 0 || y > frameHeight) return null;
  const anchorGroups = Array.from(
    layer.querySelectorAll<HTMLElement>("[data-testid^='anchor-']"),
  ).filter((el) => /^anchor-\d+$/.test(el.dataset.testid ?? ""));
  const orderedGroups = [
    ...anchorGroups.filter((el) => el.dataset.active !== "true"),
    ...anchorGroups.filter((el) => el.dataset.active === "true"),
  ];
  let hit: HTMLElement | null = null;
  for (const group of orderedGroups) {
    const buttons = Array.from(group.querySelectorAll<HTMLButtonElement>("button")).sort(
      (a, b) => {
        const za = Number.parseInt(a.style.zIndex || "0", 10);
        const zb = Number.parseInt(b.style.zIndex || "0", 10);
        return za - zb;
      },
    );
    for (const button of buttons) {
      if (button.style.pointerEvents === "none") continue;
      const hBox = horizontalInterval(button, frameWidth);
      const vBox = verticalInterval(button, frameHeight);
      const clippedLeft = Math.max(0, hBox.left);
      const clippedRight = Math.min(frameWidth, hBox.right);
      const clippedTop = Math.max(0, vBox.top);
      const clippedBottom = Math.min(frameHeight, vBox.bottom);
      if (
        clippedRight > clippedLeft &&
        clippedBottom > clippedTop &&
        x >= clippedLeft &&
        x <= clippedRight &&
        y >= clippedTop &&
        y <= clippedBottom
      ) {
        hit = button;
      }
    }
  }
  return hit;
}

function renderMeasuredLayer(
  testAnchors: SubtitleAnchorLineDto[],
  rect: { width: number; height: number },
  overrides: Partial<Parameters<typeof AnchorLayer>[0]> = {},
) {
  const originalGetRect = HTMLElement.prototype.getBoundingClientRect;
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
    this: HTMLElement,
  ) {
    if (this.dataset?.testid === "anchor-layer") {
      return {
        left: 0,
        top: 0,
        width: rect.width,
        height: rect.height,
        right: rect.width,
        bottom: rect.height,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      } as DOMRect;
    }
    return originalGetRect.call(this);
  });

  const onSelectAnchor = vi.fn();
  const onChangeAnchor = vi.fn();
  const onCommitAnchor = vi.fn();
  const view = render(
    <AnchorLayer
      anchors={testAnchors}
      activeAnchorId={testAnchors[0]?.id ?? null}
      onSelectAnchor={onSelectAnchor}
      onChangeAnchor={onChangeAnchor}
      onCommitAnchor={onCommitAnchor}
      {...overrides}
    />,
  );
  const layer = screen.getByTestId("anchor-layer");
  return {
    view,
    layer,
    onSelectAnchor,
    onChangeAnchor,
    onCommitAnchor,
  };
}

describe("AnchorLayer 配色与探测框", () => {
  it("anchorLineColor 按红蓝绿橙紫青循环兜底", () => {
    expect(anchorLineColor(0)).toBe("#ef4444");
    expect(anchorLineColor(1)).toBe("#2563eb");
    expect(anchorLineColor(2)).toBe("#16a34a");
    expect(anchorLineColor(3)).toBe("#ea580c");
    expect(anchorLineColor(4)).toBe("#9333ea");
    expect(anchorLineColor(5)).toBe("#0891b2");
    expect(anchorLineColor(6)).toBe("#ef4444");
  });

  it("渲染两条红/蓝工字锚点，以及对应的 dedup_roi 实线框与 ocr_roi 虚线框", () => {
    render(
      <AnchorLayer
        anchors={anchors}
        activeAnchorId={2}
        probes={probes}
        showAuxiliaryBoxes
        onSelectAnchor={vi.fn()}
        onChangeAnchor={vi.fn()}
      />,
    );

    const dedup1 = screen.getByTestId("anchor-dedup-box-1");
    expect(dedup1).toHaveStyle({
      left: "10%",
      top: "74%",
      width: "80%",
      height: "12%",
      border: "2px solid #ef4444",
      pointerEvents: "none",
    });
    expect(dedup1.style.getPropertyValue("--anchor-color")).toBe("#ef4444");

    const dedup2 = screen.getByTestId("anchor-dedup-box-2");
    expect(dedup2).toHaveStyle({
      left: "10%",
      top: "16%",
      width: "30%",
      height: "8%",
      border: "2px solid #2563eb",
    });
    expect(dedup2.style.getPropertyValue("--anchor-color")).toBe("#2563eb");

    const ocr1 = screen.getByTestId("anchor-ocr-box-1");
    expect(ocr1).toHaveStyle({
      left: "5%",
      top: "72%",
      width: "90%",
      height: "16%",
      border: "1px dashed #ef4444",
      opacity: "0.72",
    });
    expect(ocr1.style.getPropertyValue("--anchor-color")).toBe("#ef4444");

    const ocr2 = screen.getByTestId("anchor-ocr-box-2");
    expect(ocr2).toHaveStyle({
      border: "1px dashed #2563eb",
    });
    expect(ocr2.style.getPropertyValue("--anchor-color")).toBe("#2563eb");

    // 选中项高亮，另一项不标记 active。
    expect(screen.getByTestId("anchor-1")).not.toHaveAttribute("data-active");
    expect(screen.getByTestId("anchor-2")).toHaveAttribute("data-active", "true");

    // 工字锚点手柄齐全；热区分别外偏在真实边缘外侧，视觉条贴真实边缘。
    expect(screen.getByTestId("anchor-top-handle-1")).toHaveStyle({
      cursor: "ns-resize",
      left: "50%",
      top: "calc(74% - 6px)",
      width: "44px",
      height: "18px",
      transform: "translate(-50%, -100%)",
    });
    expect(screen.getByTestId("anchor-bottom-handle-1")).toHaveStyle({
      cursor: "ns-resize",
      left: "50%",
      top: "calc(86% + 6px)",
      width: "44px",
      height: "18px",
      transform: "translate(-50%, 0%)",
    });
    expect(screen.getByTestId("anchor-center-handle-1")).toHaveStyle({
      cursor: "move",
      left: "50%",
      top: "80%",
      width: "12px",
      height: "12px",
      transform: "translate(-50%, -50%)",
    });
  });

  it("未命中的探测项不渲染探测框", () => {
    render(
      <AnchorLayer
        anchors={anchors}
        activeAnchorId={null}
        probes={[
          {
            anchor_id: 1,
            matched: false,
            dedup_roi: { x: 0, y: 0, w: 1, h: 1 },
            ocr_roi: { x: 0, y: 0, w: 1, h: 1 },
            matched_boxes: [],
          },
        ]}
        onSelectAnchor={vi.fn()}
        onChangeAnchor={vi.fn()}
      />,
    );

    expect(screen.queryByTestId("anchor-dedup-box-1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-ocr-box-1")).not.toBeInTheDocument();
    expect(screen.getByTestId("anchor-1")).toBeInTheDocument();
  });

  it("hideDetections 为 true 时隐藏探测框但保留工字锚点", () => {
    render(
      <AnchorLayer
        anchors={anchors}
        activeAnchorId={1}
        probes={probes}
        hideDetections
        onSelectAnchor={vi.fn()}
        onChangeAnchor={vi.fn()}
      />,
    );

    expect(screen.queryByTestId("anchor-dedup-box-1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-ocr-box-1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-dedup-box-2")).not.toBeInTheDocument();
    expect(screen.getByTestId("anchor-top-handle-1")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-center-handle-2")).toBeInTheDocument();
  });
});

describe("AnchorLayer 外层辅助虚框按需淡显与穿透", () => {
  function renderAuxLayer(overrides: Partial<Parameters<typeof AnchorLayer>[0]> = {}) {
    render(
      <AnchorLayer
        anchors={anchors}
        activeAnchorId={null}
        probes={probes}
        onSelectAnchor={vi.fn()}
        onChangeAnchor={vi.fn()}
        {...overrides}
      />,
    );
  }

  it("默认隐藏外层辅助虚框，仅保留紧贴字幕的实线框", () => {
    renderAuxLayer();

    expect(screen.getByTestId("anchor-dedup-box-1")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-dedup-box-2")).toBeInTheDocument();
    expect(screen.queryByTestId("anchor-ocr-box-1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-ocr-box-2")).not.toBeInTheDocument();
  });

  it("选中字幕行时淡显该行外层辅助虚框并带 data-auxiliary-box 标记", () => {
    renderAuxLayer({ activeAnchorId: 1 });

    const ocr1 = screen.getByTestId("anchor-ocr-box-1");
    expect(ocr1).toHaveAttribute("data-auxiliary-box", "true");
    expect(ocr1).toHaveStyle({
      border: "1px dashed #ef4444",
      opacity: "0.72",
    });
    expect(screen.queryByTestId("anchor-ocr-box-2")).not.toBeInTheDocument();
  });

  it("鼠标悬停字幕行时淡显对应外层辅助虚框，移出后隐藏", () => {
    renderAuxLayer();
    const anchor2 = screen.getByTestId("anchor-2");

    fireEvent.pointerOver(anchor2, { relatedTarget: document.body });
    expect(screen.getByTestId("anchor-ocr-box-2")).toHaveAttribute(
      "data-auxiliary-box",
      "true",
    );
    expect(screen.queryByTestId("anchor-ocr-box-1")).not.toBeInTheDocument();

    fireEvent.pointerOut(anchor2, { relatedTarget: document.body });
    expect(screen.queryByTestId("anchor-ocr-box-2")).not.toBeInTheDocument();
  });

  it("删除悬停行且不派发 leave 后，新增同 id 不同位置的行不继承悬停", () => {
    const onSelectAnchor = vi.fn();
    const onChangeAnchor = vi.fn();
    const initialAnchors = [anchors[0]];
    const initialProbes = [probes[0]];
    const replacementAnchors: SubtitleAnchorLineDto[] = [
      {
        id: 1,
        cx: 0.25,
        cy: 0.3,
        height: 0.08,
        dedup_expand_x: 0.1,
        dedup_expand_y: 0.1,
      },
    ];
    const replacementProbes: FrameAnchorProbeItemDto[] = [
      {
        anchor_id: 1,
        matched: true,
        dedup_roi: { x: 0.1, y: 0.26, w: 0.3, h: 0.08 },
        ocr_roi: { x: 0.08, y: 0.24, w: 0.34, h: 0.12 },
        matched_boxes: [],
      },
    ];
    const { rerender } = render(
      <AnchorLayer
        anchors={initialAnchors}
        activeAnchorId={null}
        probes={initialProbes}
        onSelectAnchor={onSelectAnchor}
        onChangeAnchor={onChangeAnchor}
      />,
    );

    fireEvent.pointerOver(screen.getByTestId("anchor-1"), {
      relatedTarget: document.body,
    });
    expect(screen.getByTestId("anchor-ocr-box-1")).toHaveAttribute(
      "data-auxiliary-box",
      "true",
    );

    // 旧行被替换为同 id 的另一实例/坐标，期间不派发 pointerleave。
    rerender(
      <AnchorLayer
        anchors={replacementAnchors}
        activeAnchorId={null}
        probes={replacementProbes}
        onSelectAnchor={onSelectAnchor}
        onChangeAnchor={onChangeAnchor}
      />,
    );
    expect(screen.getByTestId("anchor-dedup-box-1")).toBeInTheDocument();
    expect(screen.queryByTestId("anchor-ocr-box-1")).not.toBeInTheDocument();

    // 只有新行真正收到悬停事件后才显示外层辅助虚框。
    fireEvent.pointerOver(screen.getByTestId("anchor-1"), {
      relatedTarget: document.body,
    });
    expect(screen.getByTestId("anchor-ocr-box-1")).toHaveAttribute(
      "data-auxiliary-box",
      "true",
    );
  });

  it("showAuxiliaryBoxes 为 true 时全局淡显全部外层辅助虚框", () => {
    renderAuxLayer({ showAuxiliaryBoxes: true });

    expect(screen.getByTestId("anchor-ocr-box-1")).toHaveAttribute(
      "data-auxiliary-box",
      "true",
    );
    expect(screen.getByTestId("anchor-ocr-box-2")).toHaveAttribute(
      "data-auxiliary-box",
      "true",
    );
  });

  it("hideDetections 为 true 时选中、悬停与全局开关都不显示任何探测框", () => {
    renderAuxLayer({
      activeAnchorId: 1,
      showAuxiliaryBoxes: true,
      hideDetections: true,
    });

    expect(screen.queryByTestId("anchor-dedup-box-1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-dedup-box-2")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-ocr-box-1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-ocr-box-2")).not.toBeInTheDocument();
  });

  it("passthroughOverlay 时容器穿透且仅手柄保留可交互", () => {
    renderAuxLayer({ passthroughOverlay: true });

    const layer = screen.getByTestId("anchor-layer");
    expect(layer).toHaveAttribute("data-passthrough-overlay", "true");
    expect(layer).toHaveStyle({ pointerEvents: "none" });
    expect(screen.getByTestId("anchor-center-handle-1")).toHaveStyle({
      pointerEvents: "auto",
    });
    expect(screen.getByTestId("anchor-top-handle-1")).toHaveStyle({
      pointerEvents: "auto",
    });
    expect(screen.getByTestId("anchor-bottom-handle-1")).toHaveStyle({
      pointerEvents: "auto",
    });
  });
});

describe("AnchorLayer 拖拽交互", () => {
  const single: SubtitleAnchorLineDto[] = [
    {
      id: 1,
      cx: 0.5,
      cy: 0.5,
      height: 0.2,
      dedup_expand_x: 0.1,
      dedup_expand_y: 0.1,
    },
  ];

  function renderLayer(
    overrides: Partial<Parameters<typeof AnchorLayer>[0]> = {},
    rect: { width: number; height: number } = { width: 1000, height: 500 },
  ) {
    const onSelectAnchor = vi.fn();
    const onChangeAnchor = vi.fn();
    const onCommitAnchor = vi.fn();
    const view = render(
      <AnchorLayer
        anchors={single}
        activeAnchorId={1}
        onSelectAnchor={onSelectAnchor}
        onChangeAnchor={onChangeAnchor}
        onCommitAnchor={onCommitAnchor}
        {...overrides}
      />,
    );
    const layer = mockLayerRect(rect.width, rect.height);
    return {
      layer,
      onSelectAnchor,
      onChangeAnchor,
      onCommitAnchor,
      unmount: view.unmount,
      rerender: view.rerender,
    };
  }

  it("拖拽中心圆点更新 cx/cy 并按半高夹紧，松手触发 onCommitAnchor", () => {
    const { layer, onSelectAnchor, onChangeAnchor, onCommitAnchor } = renderLayer();
    const center = screen.getByTestId("anchor-center-handle-1");

    fireEvent.pointerDown(center, {
      button: 0,
      pointerId: 7,
      clientX: 500,
      clientY: 250,
    });
    expect(onSelectAnchor).toHaveBeenCalledWith(1);

    fireEvent.pointerMove(layer, {
      pointerId: 7,
      clientX: 600,
      clientY: 300,
    });
    expect(onChangeAnchor).toHaveBeenLastCalledWith(1, {
      cx: 0.6,
      cy: 0.6,
    });
    // 整体移动不改高度。
    expect(lastPatch(onChangeAnchor)).not.toHaveProperty("height");

    // 向下越界：cy 夹紧到 1 - halfH = 0.9，合并补丁后边缘为 [0.8, 1]。
    fireEvent.pointerMove(layer, {
      pointerId: 7,
      clientX: 400,
      clientY: 2000,
    });
    let patch = lastPatch(onChangeAnchor);
    expect(patch.cx).toBeCloseTo(0.4);
    expect(patch.cy).toBeCloseTo(0.9, 6);
    expect(patch).not.toHaveProperty("height");
    const downHeight = single[0].height;
    expect(patch.cy! - downHeight / 2).toBeCloseTo(0.8, 6);
    expect(patch.cy! + downHeight / 2).toBeCloseTo(1, 6);

    // 向上越界：cy 夹紧到 halfH = 0.1，合并补丁后边缘为 [0, 0.2]。
    fireEvent.pointerMove(layer, {
      pointerId: 7,
      clientX: -2000,
      clientY: -2000,
    });
    patch = lastPatch(onChangeAnchor);
    expect(patch.cx).toBe(0);
    expect(patch.cy).toBeCloseTo(0.1, 6);
    expect(patch).not.toHaveProperty("height");
    expect(patch.cy! - downHeight / 2).toBeCloseTo(0, 6);
    expect(patch.cy! + downHeight / 2).toBeCloseTo(0.2, 6);

    fireEvent.pointerUp(layer, {
      pointerId: 7,
      clientX: -2000,
      clientY: -2000,
    });
    expect(onCommitAnchor).toHaveBeenCalledTimes(1);
    expect(onCommitAnchor).toHaveBeenCalledWith(1);

    // 松手后的移动不再生效。
    onChangeAnchor.mockClear();
    fireEvent.pointerMove(layer, { pointerId: 7, clientX: 500, clientY: 250 });
    expect(onChangeAnchor).not.toHaveBeenCalled();

    // pointercancel 同样释放拖拽并提交。
    fireEvent.pointerDown(center, {
      button: 0,
      pointerId: 8,
      clientX: 500,
      clientY: 250,
    });
    fireEvent.pointerMove(layer, { pointerId: 8, clientX: 550, clientY: 250 });
    fireEvent.pointerCancel(layer, { pointerId: 8 });
    expect(onCommitAnchor).toHaveBeenCalledTimes(2);
  });

  it("拖拽上横杠仅移动上边缘，保持下边缘固定并遵守最小高度与画布边界", () => {
    const { layer, onChangeAnchor, onCommitAnchor } = renderLayer();
    const topHandle = screen.getByTestId("anchor-top-handle-1");

    fireEvent.pointerDown(topHandle, {
      button: 0,
      pointerId: 1,
      clientX: 500,
      clientY: 200,
    });
    // 上移 25px = 0.05：上沿 0.4 -> 0.35，下沿固定 0.6。
    fireEvent.pointerMove(layer, { pointerId: 1, clientX: 500, clientY: 175 });
    let patch = lastPatch(onChangeAnchor);
    expect(patch.cy).toBeCloseTo(0.475, 6);
    expect(patch.height).toBeCloseTo(0.25, 6);
    expect(patch).not.toHaveProperty("cx");
    expect(patch.cy! + patch.height! / 2).toBeCloseTo(0.6, 6);

    // 向下拖动越过下沿：最小高度夹紧到 0.01，下沿仍固定。
    fireEvent.pointerMove(layer, { pointerId: 1, clientX: 500, clientY: 450 });
    patch = lastPatch(onChangeAnchor);
    expect(patch.height).toBeGreaterThanOrEqual(0.01);
    expect(patch.height).toBeCloseTo(0.01, 6);
    expect(patch.cy! + patch.height! / 2).toBeCloseTo(0.6, 6);

    // 向上拖动越过画布顶部：上沿夹紧到 0。
    fireEvent.pointerMove(layer, { pointerId: 1, clientX: 500, clientY: -50 });
    patch = lastPatch(onChangeAnchor);
    expect(patch.cy).toBeCloseTo(0.3, 6);
    expect(patch.height).toBeCloseTo(0.6, 6);
    expect(patch.cy! - patch.height! / 2).toBeCloseTo(0, 6);

    fireEvent.pointerUp(layer, { pointerId: 1 });
    expect(onCommitAnchor).toHaveBeenCalledWith(1);
  });

  it("拖拽下横杠仅移动下边缘，保持上边缘固定并满足边界/最小高度", () => {
    const { layer, onChangeAnchor } = renderLayer();
    const bottomHandle = screen.getByTestId("anchor-bottom-handle-1");

    fireEvent.pointerDown(bottomHandle, {
      button: 0,
      pointerId: 2,
      clientX: 500,
      clientY: 300,
    });
    // 下移 50px = 0.1：下沿 0.6 -> 0.7，上沿固定 0.4。
    fireEvent.pointerMove(layer, { pointerId: 2, clientX: 500, clientY: 350 });
    let patch = lastPatch(onChangeAnchor);
    expect(patch.cy).toBeCloseTo(0.55, 6);
    expect(patch.height).toBeCloseTo(0.3, 6);
    expect(patch.cy! - patch.height! / 2).toBeCloseTo(0.4, 6);
    expect(patch).not.toHaveProperty("cx");

    // 向下越过画布底部：下沿夹紧到 1。
    fireEvent.pointerMove(layer, { pointerId: 2, clientX: 500, clientY: 800 });
    patch = lastPatch(onChangeAnchor);
    expect(patch.cy).toBeCloseTo(0.7, 6);
    expect(patch.height).toBeCloseTo(0.6, 6);
    expect(patch.cy! + patch.height! / 2).toBeCloseTo(1, 6);

    // 向上越过上沿：最小高度夹紧到 0.01，上沿仍固定。
    fireEvent.pointerMove(layer, { pointerId: 2, clientX: 500, clientY: 0 });
    patch = lastPatch(onChangeAnchor);
    expect(patch.height).toBeGreaterThanOrEqual(0.01);
    expect(patch.height).toBeCloseTo(0.01, 6);
    expect(patch.cy! - patch.height! / 2).toBeCloseTo(0.4, 6);

    fireEvent.pointerUp(layer, { pointerId: 2 });
  });

  it("disabled 为 true 时忽略拖拽且不触发更新/提交", () => {
    const { layer, onSelectAnchor, onChangeAnchor, onCommitAnchor } = renderLayer({
      disabled: true,
    });

    fireEvent.pointerDown(screen.getByTestId("anchor-center-handle-1"), {
      button: 0,
      pointerId: 3,
      clientX: 500,
      clientY: 250,
    });
    fireEvent.pointerMove(layer, { pointerId: 3, clientX: 700, clientY: 400 });
    fireEvent.pointerUp(layer, { pointerId: 3, clientX: 700, clientY: 400 });

    expect(onSelectAnchor).toHaveBeenCalledWith(1);
    expect(onChangeAnchor).not.toHaveBeenCalled();
    expect(onCommitAnchor).not.toHaveBeenCalled();
  });

  it("非主键按下不启动拖拽", () => {
    const { layer, onChangeAnchor, onCommitAnchor } = renderLayer();

    fireEvent.pointerDown(screen.getByTestId("anchor-center-handle-1"), {
      button: 2,
      pointerId: 4,
      clientX: 500,
      clientY: 250,
    });
    fireEvent.pointerMove(layer, { pointerId: 4, clientX: 600, clientY: 300 });
    fireEvent.pointerUp(layer, { pointerId: 4 });

    expect(onChangeAnchor).not.toHaveBeenCalled();
    expect(onCommitAnchor).not.toHaveBeenCalled();
  });

  it("活动拖拽期间拒绝第二指针抢占，且外来的 lostpointercapture 不结束当前会话", () => {
    const twoAnchors: SubtitleAnchorLineDto[] = [
      single[0],
      {
        id: 2,
        cx: 0.25,
        cy: 0.5,
        height: 0.2,
        dedup_expand_x: 0.1,
        dedup_expand_y: 0.1,
      },
    ];
    const { layer, onSelectAnchor, onChangeAnchor, onCommitAnchor } = renderLayer({
      anchors: twoAnchors,
    });
    const first = screen.getByTestId("anchor-center-handle-1");
    const second = screen.getByTestId("anchor-center-handle-2");

    fireEvent.pointerDown(first, {
      button: 0,
      pointerId: 7,
      clientX: 500,
      clientY: 250,
    });
    expect(onSelectAnchor).toHaveBeenCalledWith(1);

    // 指针 8 在锚点 2 按下：拒绝选中、拒绝覆盖当前会话。
    fireEvent.pointerDown(second, {
      button: 0,
      pointerId: 8,
      clientX: 250,
      clientY: 250,
    });
    expect(onSelectAnchor).toHaveBeenCalledTimes(1);
    expect(onSelectAnchor).not.toHaveBeenCalledWith(2);

    // 指针 8 的移动被忽略，不更新锚点 2。
    fireEvent.pointerMove(layer, { pointerId: 8, clientX: 350, clientY: 300 });
    expect(onChangeAnchor).not.toHaveBeenCalled();

    // 指针 7 仍可更新锚点 1。
    fireEvent.pointerMove(layer, { pointerId: 7, clientX: 600, clientY: 250 });
    expect(onChangeAnchor).toHaveBeenLastCalledWith(1, { cx: 0.6, cy: 0.5 });

    // 指针 8 的 lostpointercapture 是外来事件：不得提交或释放指针 7 的会话。
    fireEvent(
      layer,
      new TestPointerEvent("lostpointercapture", { bubbles: true, pointerId: 8 }),
    );
    expect(onCommitAnchor).not.toHaveBeenCalled();

    fireEvent.pointerMove(layer, { pointerId: 7, clientX: 700, clientY: 250 });
    expect(lastPatch(onChangeAnchor).cx).toBeCloseTo(0.7, 6);

    fireEvent.pointerUp(layer, { pointerId: 7 });
    expect(onCommitAnchor).toHaveBeenCalledTimes(1);
    expect(onCommitAnchor).toHaveBeenCalledWith(1);
  });

  it("纯点选与零位移移动不触发更新或提交", () => {
    const { layer, onSelectAnchor, onChangeAnchor, onCommitAnchor } = renderLayer();
    const center = screen.getByTestId("anchor-center-handle-1");

    // down -> up：仅选中。
    fireEvent.pointerDown(center, {
      button: 0,
      pointerId: 11,
      clientX: 500,
      clientY: 250,
    });
    fireEvent.pointerUp(layer, { pointerId: 11, clientX: 500, clientY: 250 });
    expect(onSelectAnchor).toHaveBeenCalledWith(1);
    expect(onChangeAnchor).not.toHaveBeenCalled();
    expect(onCommitAnchor).not.toHaveBeenCalled();

    // down -> 同坐标 move -> cancel：仍无几何变化。
    fireEvent.pointerDown(center, {
      button: 0,
      pointerId: 12,
      clientX: 500,
      clientY: 250,
    });
    fireEvent.pointerMove(layer, { pointerId: 12, clientX: 500, clientY: 250 });
    fireEvent.pointerCancel(layer, { pointerId: 12 });
    expect(onChangeAnchor).not.toHaveBeenCalled();
    expect(onCommitAnchor).not.toHaveBeenCalled();
  });

  it("拖拽中切换 disabled 会释放捕获且不提交，之后旧指针事件被忽略", () => {
    const onSelectAnchor = vi.fn();
    const onChangeAnchor = vi.fn();
    const onCommitAnchor = vi.fn();
    const props = {
      anchors: single,
      activeAnchorId: 1,
      onSelectAnchor,
      onChangeAnchor,
      onCommitAnchor,
    };
    const { rerender } = render(<AnchorLayer {...props} disabled={false} />);
    const layer = mockLayerRect();
    const center = screen.getByTestId("anchor-center-handle-1");
    const setPointerCapture = vi.fn();
    const releasePointerCapture = vi.fn();
    center.setPointerCapture = setPointerCapture;
    center.releasePointerCapture = releasePointerCapture;

    fireEvent.pointerDown(center, {
      button: 0,
      pointerId: 7,
      clientX: 500,
      clientY: 250,
    });
    expect(setPointerCapture).toHaveBeenCalledWith(7);
    fireEvent.pointerMove(layer, { pointerId: 7, clientX: 600, clientY: 300 });
    expect(onChangeAnchor).toHaveBeenCalledTimes(1);

    rerender(<AnchorLayer {...props} disabled />);
    expect(releasePointerCapture).toHaveBeenCalledWith(7);
    expect(onCommitAnchor).not.toHaveBeenCalled();

    rerender(<AnchorLayer {...props} disabled={false} />);
    onChangeAnchor.mockClear();
    fireEvent.pointerMove(layer, { pointerId: 7, clientX: 800, clientY: 400 });
    fireEvent.pointerUp(layer, { pointerId: 7 });
    expect(onChangeAnchor).not.toHaveBeenCalled();
    expect(onCommitAnchor).not.toHaveBeenCalled();
  });

  it("组件卸载时释放活动拖拽捕获且不提交", () => {
    const onSelectAnchor = vi.fn();
    const onChangeAnchor = vi.fn();
    const onCommitAnchor = vi.fn();
    const { unmount } = render(
      <AnchorLayer
        anchors={single}
        activeAnchorId={1}
        onSelectAnchor={onSelectAnchor}
        onChangeAnchor={onChangeAnchor}
        onCommitAnchor={onCommitAnchor}
      />,
    );
    const layer = mockLayerRect();
    const center = screen.getByTestId("anchor-center-handle-1");
    const releasePointerCapture = vi.fn();
    center.releasePointerCapture = releasePointerCapture;

    fireEvent.pointerDown(center, {
      button: 0,
      pointerId: 9,
      clientX: 500,
      clientY: 250,
    });
    fireEvent.pointerMove(layer, { pointerId: 9, clientX: 600, clientY: 300 });
    expect(onChangeAnchor).toHaveBeenCalledTimes(1);

    unmount();
    expect(releasePointerCapture).toHaveBeenCalledWith(9);
    expect(onCommitAnchor).not.toHaveBeenCalled();
  });
});

describe("AnchorLayer 极短高度手柄布局与拖拽", () => {
  const minimalAnchors: SubtitleAnchorLineDto[] = [
    {
      id: 1,
      cx: 0.5,
      cy: 0.5,
      height: 0.01,
      dedup_expand_x: 0.1,
      dedup_expand_y: 0.1,
    },
  ];

  function renderMinimalLayer(canvasHeight: number) {
    const onSelectAnchor = vi.fn();
    const onChangeAnchor = vi.fn();
    const onCommitAnchor = vi.fn();
    const view = render(
      <AnchorLayer
        anchors={minimalAnchors}
        activeAnchorId={1}
        onSelectAnchor={onSelectAnchor}
        onChangeAnchor={onChangeAnchor}
        onCommitAnchor={onCommitAnchor}
      />,
    );
    const layer = mockLayerRect(1000, canvasHeight);
    return {
      view,
      layer,
      onSelectAnchor,
      onChangeAnchor,
      onCommitAnchor,
    };
  }

  it.each([500, 100])(
    "height=0.01 时在 %ipx 画布上三手柄热区互不重叠且各自中心可命中",
    (canvasHeight) => {
      renderMinimalLayer(canvasHeight);
      const topHandle = screen.getByTestId("anchor-top-handle-1");
      const bottomHandle = screen.getByTestId("anchor-bottom-handle-1");
      const centerHandle = screen.getByTestId("anchor-center-handle-1");

      const topInterval = verticalInterval(topHandle, canvasHeight);
      const centerInterval = verticalInterval(centerHandle, canvasHeight);
      const bottomInterval = verticalInterval(bottomHandle, canvasHeight);

      // 中心 12px 热区 [cy-6, cy+6]。
      expect(centerInterval.top).toBeCloseTo(canvasHeight * 0.5 - 6, 6);
      expect(centerInterval.bottom).toBeCloseTo(canvasHeight * 0.5 + 6, 6);
      expect(centerInterval.bottom - centerInterval.top).toBeCloseTo(12, 6);

      // 上横杠热区在真实 top 上方 [top-24, top-6]；下横杠在 bottom 下方 [bottom+6, bottom+24]。
      expect(topInterval.bottom).toBeCloseTo(canvasHeight * 0.495 - 6, 6);
      expect(topInterval.top).toBeCloseTo(canvasHeight * 0.495 - 24, 6);
      expect(topInterval.bottom - topInterval.top).toBeCloseTo(18, 6);
      expect(bottomInterval.top).toBeCloseTo(canvasHeight * 0.505 + 6, 6);
      expect(bottomInterval.bottom).toBeCloseTo(canvasHeight * 0.505 + 24, 6);
      expect(bottomInterval.bottom - bottomInterval.top).toBeCloseTo(18, 6);

      // 即便上下沿仅差 1px（100px 画布）也零重叠。
      expect(topInterval.bottom).toBeLessThanOrEqual(centerInterval.top);
      expect(centerInterval.bottom).toBeLessThanOrEqual(bottomInterval.top);

      // 每个按钮中心操作点都落在自身的独立热区内。
      const topMid = (topInterval.top + topInterval.bottom) / 2;
      const centerMid = (centerInterval.top + centerInterval.bottom) / 2;
      const bottomMid = (bottomInterval.top + bottomInterval.bottom) / 2;
      expect(topMid).toBeGreaterThanOrEqual(topInterval.top);
      expect(topMid).toBeLessThanOrEqual(topInterval.bottom);
      expect(topMid).toBeLessThan(centerInterval.top);
      expect(centerMid).toBeGreaterThanOrEqual(centerInterval.top);
      expect(centerMid).toBeLessThanOrEqual(centerInterval.bottom);
      expect(centerMid).toBeGreaterThan(topInterval.bottom);
      expect(centerMid).toBeLessThan(bottomInterval.top);
      expect(bottomMid).toBeGreaterThanOrEqual(bottomInterval.top);
      expect(bottomMid).toBeLessThanOrEqual(bottomInterval.bottom);
      expect(bottomMid).toBeGreaterThan(centerInterval.bottom);
    },
  );

  it.each([500, 100])(
    "height=0.01 时在 %ipx 画布向外拖横杠增高、固定对侧，拖中心不改高且按下无跳变",
    (canvasHeight) => {
      const deltaPx = canvasHeight * 0.05;

      // 上横杠向上外拖：下沿固定 0.505，高度增至 0.06。
      const topCase = renderMinimalLayer(canvasHeight);
      const topHandle = screen.getByTestId("anchor-top-handle-1");
      const topStyleBefore = topHandle.style.top;
      fireEvent.pointerDown(topHandle, {
        button: 0,
        pointerId: 1,
        clientX: 500,
        clientY: canvasHeight / 2,
      });
      expect(topHandle.style.top).toBe(topStyleBefore);
      fireEvent.pointerMove(topCase.layer, {
        pointerId: 1,
        clientX: 500,
        clientY: canvasHeight / 2 - deltaPx,
      });
      const topPatch = lastPatch(topCase.onChangeAnchor);
      expect(topPatch.cy).toBeCloseTo(0.475, 6);
      expect(topPatch.height).toBeCloseTo(0.06, 6);
      expect(topPatch.cy! - topPatch.height! / 2).toBeCloseTo(0.445, 6);
      expect(topPatch.cy! + topPatch.height! / 2).toBeCloseTo(0.505, 6);
      expect(topPatch).not.toHaveProperty("cx");
      fireEvent.pointerUp(topCase.layer, { pointerId: 1 });
      expect(topCase.onCommitAnchor).toHaveBeenCalledWith(1);
      topCase.view.unmount();

      // 下横杠向下外拖：上沿固定 0.495，高度增至 0.06。
      const bottomCase = renderMinimalLayer(canvasHeight);
      const bottomHandle = screen.getByTestId("anchor-bottom-handle-1");
      const bottomStyleBefore = bottomHandle.style.top;
      fireEvent.pointerDown(bottomHandle, {
        button: 0,
        pointerId: 2,
        clientX: 500,
        clientY: canvasHeight / 2,
      });
      expect(bottomHandle.style.top).toBe(bottomStyleBefore);
      fireEvent.pointerMove(bottomCase.layer, {
        pointerId: 2,
        clientX: 500,
        clientY: canvasHeight / 2 + deltaPx,
      });
      const bottomPatch = lastPatch(bottomCase.onChangeAnchor);
      expect(bottomPatch.cy).toBeCloseTo(0.525, 6);
      expect(bottomPatch.height).toBeCloseTo(0.06, 6);
      expect(bottomPatch.cy! - bottomPatch.height! / 2).toBeCloseTo(0.495, 6);
      expect(bottomPatch.cy! + bottomPatch.height! / 2).toBeCloseTo(0.555, 6);
      expect(bottomPatch).not.toHaveProperty("cx");
      fireEvent.pointerUp(bottomCase.layer, { pointerId: 2 });
      expect(bottomCase.onCommitAnchor).toHaveBeenCalledWith(1);
      bottomCase.view.unmount();

      // 中心圆点拖拽：整体移动且不改高度，按下瞬间几何不跳变。
      const centerCase = renderMinimalLayer(canvasHeight);
      const centerHandle = screen.getByTestId("anchor-center-handle-1");
      const centerStyleBefore = centerHandle.style.top;
      fireEvent.pointerDown(centerHandle, {
        button: 0,
        pointerId: 3,
        clientX: 500,
        clientY: canvasHeight / 2,
      });
      expect(centerHandle.style.top).toBe(centerStyleBefore);
      fireEvent.pointerMove(centerCase.layer, {
        pointerId: 3,
        clientX: 500,
        clientY: canvasHeight / 2 + deltaPx,
      });
      const centerPatch = lastPatch(centerCase.onChangeAnchor);
      expect(centerPatch.cx).toBeCloseTo(0.5, 6);
      expect(centerPatch.cy).toBeCloseTo(0.55, 6);
      expect(centerPatch).not.toHaveProperty("height");
      fireEvent.pointerUp(centerCase.layer, { pointerId: 3 });
      expect(centerCase.onCommitAnchor).toHaveBeenCalledWith(1);
      centerCase.view.unmount();
    },
  );
});

describe("PreviewCanvas anchor 模式挂载", () => {
  it("默认不传 selectionMode 时挂载 AnchorLayer，显式 box 模式渲染 RoiLayer 替代 AnchorLayer", () => {
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn().mockReturnValue({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }),
    });
    const baseProps = {
      preview: { jpeg_base64: "ZmFrZQ==", width: 1920, height: 1080, time_ms: 1000 },
      loading: false,
      roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 },
      onRoiChange: () => {},
      onRetry: () => {},
    };
    const { rerender } = render(
      <PreviewCanvas
        {...baseProps}
        anchorLines={anchors}
        activeAnchorId={1}
        frameAnchorProbes={probes}
        onSelectAnchor={() => {}}
        onUpdateAnchor={() => {}}
        onCommitAnchor={() => {}}
      />,
    );

    expect(screen.getByTestId("anchor-layer")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-dedup-box-1")).toBeInTheDocument();
    expect(screen.queryByLabelText("字幕区域（框1）")).not.toBeInTheDocument();

    rerender(<PreviewCanvas {...baseProps} selectionMode="box" />);
    expect(screen.queryByTestId("anchor-layer")).not.toBeInTheDocument();
    expect(screen.getByLabelText("字幕区域（框1）")).toBeInTheDocument();
  });
});

describe("AnchorLayer 贴边热区帧内保留与堆叠几何命中", () => {
  it("100px 帧内贴顶 (cy=0.1, height=0.2) 时上横杠在帧内独立可命中，向下拖 5px 正确回缩", () => {
    const topEdgeAnchors: SubtitleAnchorLineDto[] = [
      {
        id: 1,
        cx: 0.5,
        cy: 0.1,
        height: 0.2,
        dedup_expand_x: 0.1,
        dedup_expand_y: 0.1,
      },
    ];
    const { layer, onChangeAnchor, onCommitAnchor } = renderMeasuredLayer(
      topEdgeAnchors,
      { width: 1000, height: 100 },
    );

    const topHandle = screen.getByTestId("anchor-top-handle-1");
    const centerHandle = screen.getByTestId("anchor-center-handle-1");
    const bottomHandle = screen.getByTestId("anchor-bottom-handle-1");

    const topBox = verticalInterval(topHandle, 100);
    const centerBox = verticalInterval(centerHandle, 100);
    const bottomBox = verticalInterval(bottomHandle, 100);

    // 三个手柄 100% 落在 [0, 100] 帧内，侧向热区互不重叠，中心热区覆盖真实圆心且 z-index 最高。
    expect(topBox.top).toBeGreaterThanOrEqual(0);
    expect(bottomBox.bottom).toBeLessThanOrEqual(100);
    expect(topBox.bottom).toBeLessThanOrEqual(bottomBox.top);
    expect(topBox.bottom - topBox.top).toBeGreaterThanOrEqual(8);
    expect(centerBox.bottom - centerBox.top).toBe(12);
    expect(bottomBox.bottom - bottomBox.top).toBe(18);

    // 视觉横杠仍精确画在真实 top=0% / bottom=20% 边缘，中心圆点在 10%。
    expect(screen.getByTestId("anchor-top-bar-1")).toHaveStyle({ left: "50%", top: "0%" });
    expect(screen.getByTestId("anchor-bottom-bar-1")).toHaveStyle({
      left: "50%",
      top: "20%",
    });
    expect(screen.getByTestId("anchor-center-dot-1")).toHaveStyle({
      left: "50%",
      top: "10%",
    });

    // 帧内裁剪 + 堆叠几何命中：可见圆心精确命中中心手柄，上横杠上方/分翼与下横杠分别独占命中。
    const topExclusiveY = Math.min((topBox.top + centerBox.top) / 2, topBox.bottom - 1);
    const centerDotY = 10;
    const bottomMidY = (bottomBox.top + bottomBox.bottom) / 2;
    expect(hitTestFrameHandle(layer, 500, topExclusiveY, 1000, 100)).toBe(topHandle);
    expect(hitTestFrameHandle(layer, 486, (topBox.top + topBox.bottom) / 2, 1000, 100)).toBe(
      topHandle,
    );
    expect(hitTestFrameHandle(layer, 500, centerDotY, 1000, 100)).toBe(centerHandle);
    expect(hitTestFrameHandle(layer, 500, bottomMidY, 1000, 100)).toBe(bottomHandle);

    // 从帧内命中点按下（无跳变）并向下拖 5px：height 变为 0.15，下沿仍固定 0.2。
    const styleBefore = topHandle.style.top;
    fireEvent.pointerDown(topHandle, {
      button: 0,
      pointerId: 1,
      clientX: 500,
      clientY: topExclusiveY,
    });
    expect(topHandle.style.top).toBe(styleBefore);
    expect(onChangeAnchor).not.toHaveBeenCalled();

    fireEvent.pointerMove(layer, {
      pointerId: 1,
      clientX: 500,
      clientY: topExclusiveY + 5,
    });
    const patch = lastPatch(onChangeAnchor);
    expect(patch.height).toBeCloseTo(0.15, 6);
    expect(patch.cy! + patch.height! / 2).toBeCloseTo(0.2, 6);
    expect(patch.cy! - patch.height! / 2).toBeCloseTo(0.05, 6);
    expect(patch).not.toHaveProperty("cx");

    fireEvent.pointerUp(layer, { pointerId: 1 });
    expect(onCommitAnchor).toHaveBeenCalledWith(1);
  });

  it("100px 帧内贴底 (cy=0.9, height=0.2) 时下横杠在帧内独立可命中，向上拖 5px 正确回缩", () => {
    const bottomEdgeAnchors: SubtitleAnchorLineDto[] = [
      {
        id: 1,
        cx: 0.5,
        cy: 0.9,
        height: 0.2,
        dedup_expand_x: 0.1,
        dedup_expand_y: 0.1,
      },
    ];
    const { layer, onChangeAnchor, onCommitAnchor } = renderMeasuredLayer(
      bottomEdgeAnchors,
      { width: 1000, height: 100 },
    );

    const topHandle = screen.getByTestId("anchor-top-handle-1");
    const centerHandle = screen.getByTestId("anchor-center-handle-1");
    const bottomHandle = screen.getByTestId("anchor-bottom-handle-1");

    const topBox = verticalInterval(topHandle, 100);
    const centerBox = verticalInterval(centerHandle, 100);
    const bottomBox = verticalInterval(bottomHandle, 100);

    expect(topBox.top).toBeGreaterThanOrEqual(0);
    expect(bottomBox.bottom).toBeLessThanOrEqual(100);
    expect(topBox.bottom).toBeLessThanOrEqual(centerBox.top);
    expect(topBox.bottom).toBeLessThanOrEqual(bottomBox.top);
    expect(bottomBox.bottom - bottomBox.top).toBeGreaterThanOrEqual(8);

    // 视觉横杠仍精确画在真实 top=80% / bottom=100% 边缘。
    expect(screen.getByTestId("anchor-top-bar-1")).toHaveStyle({
      left: "50%",
      top: "80%",
    });
    expect(screen.getByTestId("anchor-bottom-bar-1")).toHaveStyle({
      left: "50%",
      top: "100%",
    });

    const topMidY = (topBox.top + topBox.bottom) / 2;
    const centerDotY = 90;
    const bottomExclusiveY = Math.max((centerBox.bottom + bottomBox.bottom) / 2, bottomBox.top + 1);
    expect(hitTestFrameHandle(layer, 500, topMidY, 1000, 100)).toBe(topHandle);
    expect(hitTestFrameHandle(layer, 500, centerDotY, 1000, 100)).toBe(centerHandle);
    expect(hitTestFrameHandle(layer, 500, bottomExclusiveY, 1000, 100)).toBe(bottomHandle);
    expect(hitTestFrameHandle(layer, 486, (bottomBox.top + bottomBox.bottom) / 2, 1000, 100)).toBe(
      bottomHandle,
    );

    // 从帧内命中点按下（无跳变）并向上拖 5px：height 变为 0.15，上沿仍固定 0.8。
    const styleBefore = bottomHandle.style.top;
    fireEvent.pointerDown(bottomHandle, {
      button: 0,
      pointerId: 2,
      clientX: 500,
      clientY: bottomExclusiveY,
    });
    expect(bottomHandle.style.top).toBe(styleBefore);
    expect(onChangeAnchor).not.toHaveBeenCalled();

    fireEvent.pointerMove(layer, {
      pointerId: 2,
      clientX: 500,
      clientY: bottomExclusiveY - 5,
    });
    const patch = lastPatch(onChangeAnchor);
    expect(patch.height).toBeCloseTo(0.15, 6);
    expect(patch.cy! - patch.height! / 2).toBeCloseTo(0.8, 6);
    expect(patch.cy! + patch.height! / 2).toBeCloseTo(0.95, 6);
    expect(patch).not.toHaveProperty("cx");

    fireEvent.pointerUp(layer, { pointerId: 2 });
    expect(onCommitAnchor).toHaveBeenCalledWith(1);
  });

  it.each([500, 100])(
    "真实测量 %ipx 高帧中 cx=cy=0.5, height=0.01 三手柄帧内独立命中且拖拽行为正常",
    (frameHeight) => {
      const minimal: SubtitleAnchorLineDto[] = [
        {
          id: 1,
          cx: 0.5,
          cy: 0.5,
          height: 0.01,
          dedup_expand_x: 0.1,
          dedup_expand_y: 0.1,
        },
      ];
      const { layer, onChangeAnchor, onCommitAnchor } = renderMeasuredLayer(minimal, {
        width: 1000,
        height: frameHeight,
      });

      const topHandle = screen.getByTestId("anchor-top-handle-1");
      const centerHandle = screen.getByTestId("anchor-center-handle-1");
      const bottomHandle = screen.getByTestId("anchor-bottom-handle-1");

      const topBox = verticalInterval(topHandle, frameHeight);
      const centerBox = verticalInterval(centerHandle, frameHeight);
      const bottomBox = verticalInterval(bottomHandle, frameHeight);

      expect(topBox.top).toBeGreaterThanOrEqual(0);
      expect(bottomBox.bottom).toBeLessThanOrEqual(frameHeight);
      expect(topBox.bottom).toBeLessThanOrEqual(centerBox.top);
      expect(centerBox.bottom).toBeLessThanOrEqual(bottomBox.top);

      const topMidY = (topBox.top + topBox.bottom) / 2;
      const centerMidY = (centerBox.top + centerBox.bottom) / 2;
      const bottomMidY = (bottomBox.top + bottomBox.bottom) / 2;
      expect(hitTestFrameHandle(layer, 500, topMidY, 1000, frameHeight)).toBe(topHandle);
      expect(hitTestFrameHandle(layer, 500, centerMidY, 1000, frameHeight)).toBe(
        centerHandle,
      );
      expect(hitTestFrameHandle(layer, 500, bottomMidY, 1000, frameHeight)).toBe(
        bottomHandle,
      );

      // 向外拖上横杠增高且固定下沿 0.505。
      const deltaPx = frameHeight * 0.05;
      fireEvent.pointerDown(topHandle, {
        button: 0,
        pointerId: 1,
        clientX: 500,
        clientY: topMidY,
      });
      fireEvent.pointerMove(layer, {
        pointerId: 1,
        clientX: 500,
        clientY: topMidY - deltaPx,
      });
      let patch = lastPatch(onChangeAnchor);
      expect(patch.height).toBeCloseTo(0.06, 6);
      expect(patch.cy! + patch.height! / 2).toBeCloseTo(0.505, 6);
      fireEvent.pointerUp(layer, { pointerId: 1 });
      expect(onCommitAnchor).toHaveBeenCalledTimes(1);

      // 向外拖下横杠增高且固定上沿 0.495。
      fireEvent.pointerDown(bottomHandle, {
        button: 0,
        pointerId: 2,
        clientX: 500,
        clientY: bottomMidY,
      });
      fireEvent.pointerMove(layer, {
        pointerId: 2,
        clientX: 500,
        clientY: bottomMidY + deltaPx,
      });
      patch = lastPatch(onChangeAnchor);
      expect(patch.height).toBeCloseTo(0.06, 6);
      expect(patch.cy! - patch.height! / 2).toBeCloseTo(0.495, 6);
      fireEvent.pointerUp(layer, { pointerId: 2 });
      expect(onCommitAnchor).toHaveBeenCalledTimes(2);

      // 拖中心不改高且保持边界夹紧。
      fireEvent.pointerDown(centerHandle, {
        button: 0,
        pointerId: 3,
        clientX: 500,
        clientY: centerMidY,
      });
      fireEvent.pointerMove(layer, {
        pointerId: 3,
        clientX: 500,
        clientY: centerMidY + deltaPx,
      });
      patch = lastPatch(onChangeAnchor);
      expect(patch.cy).toBeCloseTo(0.55, 6);
      expect(patch).not.toHaveProperty("height");
      fireEvent.pointerUp(layer, { pointerId: 3 });
      expect(onCommitAnchor).toHaveBeenCalledTimes(3);
    },
  );

  it("1000x100 帧极短贴顶 (cy=0.005, height=0.01) 时按可见圆心 (500, 0.5) 命中中心手柄，下拖 5px 仅更新 cy=0.055 且上/下横杠各有独占命中点", () => {
    const { layer, onChangeAnchor, onCommitAnchor } = renderMeasuredLayer(
      [
        {
          id: 1,
          cx: 0.5,
          cy: 0.005,
          height: 0.01,
          dedup_expand_x: 0.1,
          dedup_expand_y: 0.1,
        },
      ],
      { width: 1000, height: 100 },
    );

    const topHandle = screen.getByTestId("anchor-top-handle-1");
    const centerHandle = screen.getByTestId("anchor-center-handle-1");
    const bottomHandle = screen.getByTestId("anchor-bottom-handle-1");

    const topBox = verticalInterval(topHandle, 100);
    const centerBox = verticalInterval(centerHandle, 100);
    const bottomBox = verticalInterval(bottomHandle, 100);

    expect(topBox.top).toBeGreaterThanOrEqual(0);
    expect(centerBox.top).toBeGreaterThanOrEqual(0);
    expect(bottomBox.bottom).toBeLessThanOrEqual(100);
    expect(topBox.bottom).toBeLessThanOrEqual(bottomBox.top);

    // 真实视觉位置保持在 top=0%, cy=0.5%, bottom=1%。
    expect(screen.getByTestId("anchor-top-bar-1")).toHaveStyle({ left: "50%", top: "0%" });
    expect(screen.getByTestId("anchor-center-dot-1")).toHaveStyle({
      left: "50%",
      top: "0.5%",
    });
    expect(screen.getByTestId("anchor-bottom-bar-1")).toHaveStyle({
      left: "50%",
      top: "1%",
    });

    // ① 可见圆心 (500, 0.5) 必须命中中心手柄；② 上横杠左右分翼与下横杠在帧内各有独占命中点。
    const centerHit = hitTestFrameHandle(layer, 500, 0.5, 1000, 100);
    expect(centerHit).toBe(centerHandle);
    const topWingY = (topBox.top + topBox.bottom) / 2;
    const bottomMidY = (bottomBox.top + bottomBox.bottom) / 2;
    expect(hitTestFrameHandle(layer, 486, topWingY, 1000, 100)).toBe(topHandle);
    expect(hitTestFrameHandle(layer, 514, topWingY, 1000, 100)).toBe(topHandle);
    expect(hitTestFrameHandle(layer, 500, bottomMidY, 1000, 100)).toBe(bottomHandle);

    // 按下可见圆心 (500, 0.5) 无跳变，向帧内下拖 5px：只更新 cx/cy（不含 height），cy === 0.055。
    const styleBefore = centerHandle.style.top;
    fireEvent.pointerDown(centerHit!, {
      button: 0,
      pointerId: 11,
      clientX: 500,
      clientY: 0.5,
    });
    expect(centerHandle.style.top).toBe(styleBefore);
    expect(onChangeAnchor).not.toHaveBeenCalled();

    fireEvent.pointerMove(layer, {
      pointerId: 11,
      clientX: 500,
      clientY: 5.5,
    });
    const patch = lastPatch(onChangeAnchor);
    expect(patch.cx).toBeCloseTo(0.5, 6);
    expect(patch.cy).toBeCloseTo(0.055, 6);
    expect(patch).not.toHaveProperty("height");

    fireEvent.pointerUp(layer, { pointerId: 11 });
    expect(onCommitAnchor).toHaveBeenCalledWith(1);
  });

  it("1000x100 帧极短贴底 (cy=0.995, height=0.01) 时按可见圆心 (500, 99.5) 命中中心手柄，上拖 5px 仅更新 cy=0.945 且上/下横杠各有独占命中点", () => {
    const { layer, onChangeAnchor, onCommitAnchor } = renderMeasuredLayer(
      [
        {
          id: 1,
          cx: 0.5,
          cy: 0.995,
          height: 0.01,
          dedup_expand_x: 0.1,
          dedup_expand_y: 0.1,
        },
      ],
      { width: 1000, height: 100 },
    );

    const topHandle = screen.getByTestId("anchor-top-handle-1");
    const centerHandle = screen.getByTestId("anchor-center-handle-1");
    const bottomHandle = screen.getByTestId("anchor-bottom-handle-1");

    const topBox = verticalInterval(topHandle, 100);
    const centerBox = verticalInterval(centerHandle, 100);
    const bottomBox = verticalInterval(bottomHandle, 100);

    expect(topBox.top).toBeGreaterThanOrEqual(0);
    expect(centerBox.bottom).toBeLessThanOrEqual(100);
    expect(bottomBox.bottom).toBeLessThanOrEqual(100);
    expect(topBox.bottom).toBeLessThanOrEqual(bottomBox.top);

    expect(screen.getByTestId("anchor-top-bar-1")).toHaveStyle({ left: "50%", top: "99%" });
    expect(screen.getByTestId("anchor-center-dot-1")).toHaveStyle({
      left: "50%",
      top: "99.5%",
    });
    expect(screen.getByTestId("anchor-bottom-bar-1")).toHaveStyle({
      left: "50%",
      top: "100%",
    });

    // ① 可见圆心 (500, 99.5) 必须命中中心手柄；② 上横杠与下横杠左右分翼各有独占命中点。
    const centerHit = hitTestFrameHandle(layer, 500, 99.5, 1000, 100);
    expect(centerHit).toBe(centerHandle);
    const topMidY = (topBox.top + topBox.bottom) / 2;
    const bottomWingY = (bottomBox.top + bottomBox.bottom) / 2;
    expect(hitTestFrameHandle(layer, 500, topMidY, 1000, 100)).toBe(topHandle);
    expect(hitTestFrameHandle(layer, 486, bottomWingY, 1000, 100)).toBe(bottomHandle);
    expect(hitTestFrameHandle(layer, 514, bottomWingY, 1000, 100)).toBe(bottomHandle);

    // 按下可见圆心 (500, 99.5) 无跳变，向帧内上拖 5px：只更新 cx/cy（不含 height），cy === 0.945。
    const styleBefore = centerHandle.style.top;
    fireEvent.pointerDown(centerHit!, {
      button: 0,
      pointerId: 12,
      clientX: 500,
      clientY: 99.5,
    });
    expect(centerHandle.style.top).toBe(styleBefore);
    expect(onChangeAnchor).not.toHaveBeenCalled();

    fireEvent.pointerMove(layer, {
      pointerId: 12,
      clientX: 500,
      clientY: 94.5,
    });
    const patch = lastPatch(onChangeAnchor);
    expect(patch.cx).toBeCloseTo(0.5, 6);
    expect(patch.cy).toBeCloseTo(0.945, 6);
    expect(patch).not.toHaveProperty("height");

    fireEvent.pointerUp(layer, { pointerId: 12 });
    expect(onCommitAnchor).toHaveBeenCalledWith(1);
  });

  it("100px 帧满高同时贴顶贴底 (cy=0.5, height=1) 时三手柄均 100% 留在帧内且互不遮挡", () => {
    const { layer } = renderMeasuredLayer(
      [
        {
          id: 1,
          cx: 0.5,
          cy: 0.5,
          height: 1.0,
          dedup_expand_x: 0.1,
          dedup_expand_y: 0.1,
        },
      ],
      { width: 1000, height: 100 },
    );

    const topHandle = screen.getByTestId("anchor-top-handle-1");
    const centerHandle = screen.getByTestId("anchor-center-handle-1");
    const bottomHandle = screen.getByTestId("anchor-bottom-handle-1");

    const topBox = verticalInterval(topHandle, 100);
    const centerBox = verticalInterval(centerHandle, 100);
    const bottomBox = verticalInterval(bottomHandle, 100);

    expect(topBox.top).toBeGreaterThanOrEqual(0);
    expect(bottomBox.bottom).toBeLessThanOrEqual(100);
    expect(topBox.bottom).toBeLessThanOrEqual(centerBox.top);
    expect(centerBox.bottom).toBeLessThanOrEqual(bottomBox.top);

    expect(
      hitTestFrameHandle(layer, 500, (topBox.top + topBox.bottom) / 2, 1000, 100),
    ).toBe(topHandle);
    expect(hitTestFrameHandle(layer, 500, 50, 1000, 100)).toBe(centerHandle);
    expect(
      hitTestFrameHandle(
        layer,
        500,
        (bottomBox.top + bottomBox.bottom) / 2,
        1000,
        100,
      ),
    ).toBe(bottomHandle);
  });
});

describe("AnchorLayer 越界夹紧与零位移去重", () => {
  it("越界输入按有效几何夹紧：零位移与无效回推不改写贴边锚点，真实移动后拖回可恢复", () => {
    const clampedInput: SubtitleAnchorLineDto[] = [
      {
        id: 1,
        cx: 0.5,
        cy: 0.02,
        height: 0.2,
        dedup_expand_x: 0.1,
        dedup_expand_y: 0.1,
      },
    ];
    const { layer, onChangeAnchor, onCommitAnchor } = renderMeasuredLayer(clampedInput, {
      width: 1000,
      height: 500,
    });
    const centerHandle = screen.getByTestId("anchor-center-handle-1");

    // 渲染中心应已夹紧至 halfH = 0.1 -> y = 50px。
    expect(screen.getByTestId("anchor-center-dot-1")).toHaveStyle({
      left: "50%",
      top: "10%",
    });

    // ① 中心按下、原坐标 move、再 up：零位移不得触发 patch 或提交。
    fireEvent.pointerDown(centerHandle, {
      button: 0,
      pointerId: 1,
      clientX: 500,
      clientY: 50,
    });
    fireEvent.pointerMove(layer, {
      pointerId: 1,
      clientX: 500,
      clientY: 50,
    });
    fireEvent.pointerUp(layer, {
      pointerId: 1,
      clientX: 500,
      clientY: 50,
    });
    expect(onChangeAnchor).not.toHaveBeenCalled();
    expect(onCommitAnchor).not.toHaveBeenCalled();

    // ② 中心按下、向上拖 5px（有效中心仍夹紧在 0.1）、再 up：均不得触发 patch 或提交。
    fireEvent.pointerDown(centerHandle, {
      button: 0,
      pointerId: 2,
      clientX: 500,
      clientY: 50,
    });
    fireEvent.pointerMove(layer, {
      pointerId: 2,
      clientX: 500,
      clientY: 45,
    });
    fireEvent.pointerUp(layer, {
      pointerId: 2,
      clientX: 500,
      clientY: 45,
    });
    expect(onChangeAnchor).not.toHaveBeenCalled();
    expect(onCommitAnchor).not.toHaveBeenCalled();

    // ③ 中心按下、向下拖 50px（有效中心变为 0.2）、再拖回 y=50px（恢复至有效中心 0.1）：正确恢复并提交。
    fireEvent.pointerDown(centerHandle, {
      button: 0,
      pointerId: 3,
      clientX: 500,
      clientY: 50,
    });
    fireEvent.pointerMove(layer, {
      pointerId: 3,
      clientX: 500,
      clientY: 100,
    });
    expect(onChangeAnchor).toHaveBeenCalledTimes(1);
    let patch = lastPatch(onChangeAnchor);
    expect(patch.cx).toBeCloseTo(0.5, 6);
    expect(patch.cy).toBeCloseTo(0.2, 6);
    expect(patch).not.toHaveProperty("height");

    fireEvent.pointerMove(layer, {
      pointerId: 3,
      clientX: 500,
      clientY: 50,
    });
    expect(onChangeAnchor).toHaveBeenCalledTimes(2);
    patch = lastPatch(onChangeAnchor);
    expect(patch.cx).toBeCloseTo(0.5, 6);
    expect(patch.cy).toBeCloseTo(0.1, 6);
    expect(patch).not.toHaveProperty("height");

    fireEvent.pointerUp(layer, {
      pointerId: 3,
      clientX: 500,
      clientY: 50,
    });
    expect(onCommitAnchor).toHaveBeenCalledTimes(1);
    expect(onCommitAnchor).toHaveBeenCalledWith(1);
  });
});

describe("AnchorLayer 区域级与全局叠加层隐藏", () => {
  it("隐藏单个区域会同时隐藏其探测框与锚点线/手柄，兄弟锚点保持可见", () => {
    render(
      <AnchorLayer
        anchors={anchors}
        activeAnchorId={1}
        probes={probes}
        showAuxiliaryBoxes
        anchorRegionIdByAnchorId={
          new Map([
            [1, "anchor-region-1"],
            [2, "anchor-region-2"],
          ])
        }
        hiddenRegionIds={{ "anchor-region-1": true }}
        onSelectAnchor={vi.fn()}
        onChangeAnchor={vi.fn()}
      />,
    );

    expect(screen.queryByTestId("anchor-1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-top-handle-1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-center-handle-1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-dedup-box-1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-ocr-box-1")).not.toBeInTheDocument();

    expect(screen.getByTestId("anchor-2")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-top-handle-2")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-center-handle-2")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-dedup-box-2")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-ocr-box-2")).toBeInTheDocument();
  });

  it("hideAllOverlays 为 true 时整层不渲染任何锚点、手柄或探测框", () => {
    const { container } = render(
      <AnchorLayer
        anchors={anchors}
        activeAnchorId={1}
        probes={probes}
        showAuxiliaryBoxes
        hideAllOverlays
        onSelectAnchor={vi.fn()}
        onChangeAnchor={vi.fn()}
      />,
    );

    expect(container.firstChild).toBeNull();
    expect(screen.queryByTestId("anchor-layer")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-1")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-dedup-box-1")).not.toBeInTheDocument();
  });

  it("重新显示叠加层后重新测量新根节点并绑定新的 ResizeObserver", () => {
    const originalResizeObserver = (globalThis as { ResizeObserver?: unknown })
      .ResizeObserver;
    const observedNodes: Element[] = [];
    const instances: Array<{ observed: Element[]; disconnected: boolean }> = [];
    class MockResizeObserver {
      private record: { observed: Element[]; disconnected: boolean };
      constructor(_callback: ResizeObserverCallback) {
        this.record = { observed: [], disconnected: false };
        instances.push(this.record);
      }
      observe(element: Element) {
        this.record.observed.push(element);
        observedNodes.push(element);
      }
      unobserve(element: Element) {
        this.record.observed = this.record.observed.filter((item) => item !== element);
      }
      disconnect() {
        this.record.disconnected = true;
      }
    }
    (globalThis as { ResizeObserver?: unknown }).ResizeObserver = MockResizeObserver;

    const originalGetRect = HTMLElement.prototype.getBoundingClientRect;
    let rootHeight = 300;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.dataset?.testid === "anchor-layer") {
        return {
          left: 0,
          top: 0,
          width: 1000,
          height: rootHeight,
          right: 1000,
          bottom: rootHeight,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        } as DOMRect;
      }
      return originalGetRect.call(this);
    });

    try {
      const props = {
        anchors,
        activeAnchorId: 1,
        onSelectAnchor: vi.fn(),
        onChangeAnchor: vi.fn(),
      };
      const { rerender } = render(<AnchorLayer {...props} />);
      const firstRoot = screen.getByTestId("anchor-layer");
      expect(screen.getByTestId("anchor-center-handle-1").style.top).toBe("234px");
      expect(instances).toHaveLength(1);
      expect(instances[0].observed).toContain(firstRoot);

      rerender(<AnchorLayer {...props} hideAllOverlays />);
      expect(screen.queryByTestId("anchor-layer")).not.toBeInTheDocument();
      expect(instances[0].disconnected).toBe(true);

      rootHeight = 150;
      rerender(<AnchorLayer {...props} hideAllOverlays={false} />);
      const secondRoot = screen.getByTestId("anchor-layer");
      expect(secondRoot).not.toBe(firstRoot);
      expect(screen.getByTestId("anchor-center-handle-1").style.top).toBe("114px");
      expect(instances).toHaveLength(2);
      expect(instances[1].observed).toContain(secondRoot);
      expect(instances[1].observed).not.toContain(firstRoot);
      expect(observedNodes).toContain(firstRoot);
      expect(observedNodes).toContain(secondRoot);
    } finally {
      if (originalResizeObserver === undefined) {
        delete (globalThis as { ResizeObserver?: unknown }).ResizeObserver;
      } else {
        (globalThis as { ResizeObserver?: unknown }).ResizeObserver =
          originalResizeObserver;
      }
    }
  });

  it("初始隐藏时挂载后再显示，会执行测量并绑定 ResizeObserver", () => {
    const originalResizeObserver = (globalThis as { ResizeObserver?: unknown })
      .ResizeObserver;
    const instances: Array<{ observed: Element[]; disconnected: boolean }> = [];
    class MockResizeObserver {
      private record: { observed: Element[]; disconnected: boolean };
      constructor(_callback: ResizeObserverCallback) {
        this.record = { observed: [], disconnected: false };
        instances.push(this.record);
      }
      observe(element: Element) {
        this.record.observed.push(element);
      }
      unobserve(_element: Element) {}
      disconnect() {
        this.record.disconnected = true;
      }
    }
    (globalThis as { ResizeObserver?: unknown }).ResizeObserver = MockResizeObserver;

    const originalGetRect = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
      this: HTMLElement,
    ) {
      if (this.dataset?.testid === "anchor-layer") {
        return {
          left: 0,
          top: 0,
          width: 1000,
          height: 200,
          right: 1000,
          bottom: 200,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        } as DOMRect;
      }
      return originalGetRect.call(this);
    });

    try {
      const props = {
        anchors,
        activeAnchorId: 1,
        onSelectAnchor: vi.fn(),
        onChangeAnchor: vi.fn(),
      };
      const { rerender } = render(<AnchorLayer {...props} hideAllOverlays />);
      expect(screen.queryByTestId("anchor-layer")).not.toBeInTheDocument();
      expect(instances).toHaveLength(0);

      rerender(<AnchorLayer {...props} hideAllOverlays={false} />);
      const root = screen.getByTestId("anchor-layer");
      expect(screen.getByTestId("anchor-center-handle-1").style.top).toBe("154px");
      expect(instances).toHaveLength(1);
      expect(instances[0].observed).toContain(root);
    } finally {
      if (originalResizeObserver === undefined) {
        delete (globalThis as { ResizeObserver?: unknown }).ResizeObserver;
      } else {
        (globalThis as { ResizeObserver?: unknown }).ResizeObserver =
          originalResizeObserver;
      }
    }
  });
});
