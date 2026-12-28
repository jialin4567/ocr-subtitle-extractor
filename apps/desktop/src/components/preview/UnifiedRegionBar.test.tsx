import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../../ipc/commands", () => ({
  analyzeRegionStyleRule: vi.fn(),
}));

import { analyzeRegionStyleRule } from "../../ipc/commands";
import type { RoiDto, SubtitleAnchorLineDto } from "../../ipc/types";
import {
  createAnchorRegion,
  createRegion,
  type RegionSlot,
  type SubtitleRegion,
} from "../../lib/regions";
import { roiFromPixels } from "../../lib/roi";
import {
  EMPTY_REGIONS_HINT,
  UnifiedRegionBar,
  type UnifiedRegionBarProps,
} from "./UnifiedRegionBar";

function makeAnchorRegion(
  slot: RegionSlot,
  patch: Partial<Omit<SubtitleAnchorLineDto, "id">> = {},
  options: Partial<
    Pick<SubtitleRegion, "id" | "language" | "alignment" | "wrap">
  > = {},
): SubtitleRegion {
  const anchor: SubtitleAnchorLineDto = {
    id: slot,
    cx: 0.5,
    cy: 0.9,
    height: 0.06,
    dedup_expand_x: 0.1,
    dedup_expand_y: 0,
    ...patch,
  };
  return createAnchorRegion(anchor, slot, options);
}

function makeBoxRegion(
  slot: RegionSlot,
  roi: RoiDto = { x: 0.1, y: 0.5, w: 0.5, h: 0.1 },
  options: Partial<Pick<SubtitleRegion, "language" | "alignment" | "wrap">> = {},
): SubtitleRegion {
  return createRegion({ slot, roi, ...options });
}

function makeProps(
  overrides: Partial<UnifiedRegionBarProps> = {},
): UnifiedRegionBarProps {
  return {
    regions: [],
    selectedRegionId: undefined,
    videoWidth: 1920,
    videoHeight: 1080,
    showAuxiliaryBoxes: false,
    onAnalyzeSubtitles: vi.fn(),
    onAddAnchorRegion: vi.fn(),
    onAddBoxRegion: vi.fn(),
    onToggleAuxiliaryBoxes: vi.fn(),
    onSelectRegion: vi.fn(),
    onRemoveRegion: vi.fn(),
    onChangeLanguage: vi.fn(),
    onChangeAlignment: vi.fn(),
    onChangeWrap: vi.fn(),
    onUpdateAnchorRegion: vi.fn(),
    onUpdateRegionRoi: vi.fn(),
    ...overrides,
  };
}

function renderBar(overrides: Partial<UnifiedRegionBarProps> = {}) {
  const props = makeProps(overrides);
  const view = render(<UnifiedRegionBar {...props} />);
  return { props, ...view };
}

afterEach(cleanup);

describe("UnifiedRegionBar 顶栏动作", () => {
  it("渲染分析字幕 / + 字幕行 / + 区域框 / 辅助框开关与容量计数，且没有旧模式切换", () => {
    const { props, rerender } = renderBar();

    expect(screen.getByRole("button", { name: "分析字幕" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "+ 字幕行" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "+ 区域框" })).toBeEnabled();
    const auxButton = screen.getByRole("button", { name: "显示辅助框" });
    expect(auxButton).toHaveAttribute("aria-pressed", "false");
    expect(screen.getByText("0 / 6")).toBeInTheDocument();

    expect(
      screen.queryByRole("button", { name: /高级：自由框|返回字幕行/ }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("radio", { name: /自由框|工字锚点/ }),
    ).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    fireEvent.click(screen.getByRole("button", { name: "+ 字幕行" }));
    fireEvent.click(screen.getByRole("button", { name: "+ 区域框" }));
    expect(props.onAnalyzeSubtitles).toHaveBeenCalledTimes(1);
    expect(props.onAddAnchorRegion).toHaveBeenCalledTimes(1);
    expect(props.onAddBoxRegion).toHaveBeenCalledTimes(1);

    fireEvent.click(auxButton);
    expect(props.onToggleAuxiliaryBoxes).toHaveBeenLastCalledWith(true);

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          showAuxiliaryBoxes: true,
          onToggleAuxiliaryBoxes: props.onToggleAuxiliaryBoxes,
        })}
      />,
    );
    const hideAuxButton = screen.getByRole("button", { name: "隐藏辅助框" });
    expect(hideAuxButton).toHaveAttribute("aria-pressed", "true");
    fireEvent.click(hideAuxButton);
    expect(props.onToggleAuxiliaryBoxes).toHaveBeenLastCalledWith(false);
  });

  it("分析中显示 loading 并禁用，disabled 时禁用全部顶栏动作与列表操作", () => {
    const first = makeBoxRegion(1);
    const { rerender } = renderBar({
      regions: [first],
      selectedRegionId: first.id,
      analyzing: true,
    });
    const analyzeButton = screen.getByRole("button", { name: "分析字幕" });
    expect(analyzeButton).toBeDisabled();
    expect(analyzeButton).toHaveAttribute("aria-busy", "true");

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [first],
          selectedRegionId: first.id,
          disabled: true,
          onCopyToAll: vi.fn(),
          onClearRegions: vi.fn(),
          onToggleHideDetections: vi.fn(),
          videoCount: 2,
        })}
      />,
    );
    expect(screen.getByRole("button", { name: "分析字幕" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "+ 字幕行" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "+ 区域框" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "显示辅助框" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "应用到全部" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "清空区域" })).toBeDisabled();
    expect(screen.getByRole("checkbox", { name: "隐藏检测框" })).toBeDisabled();
    expect(screen.getByRole("button", { name: /■ 区域框 1/ })).toBeDisabled();
    expect(screen.getByRole("button", { name: "删除区域框 1" })).toBeDisabled();
    expect(screen.getByLabelText("区域框 1 语言")).toBeDisabled();
    expect(screen.getByLabelText("区域框 1 X (px)")).toBeDisabled();
  });

  it("可选次级动作仅在传入回调且满足条件时显示并触发", () => {
    const region = makeAnchorRegion(1);
    const onCopyToAll = vi.fn();
    const onClearRegions = vi.fn();
    const onToggleHideDetections = vi.fn();
    const { rerender } = renderBar({
      regions: [region],
      onCopyToAll,
      onClearRegions,
      onToggleHideDetections,
      hideDetections: false,
      videoCount: 3,
    });

    fireEvent.click(screen.getByRole("button", { name: "应用到全部" }));
    expect(onCopyToAll).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "清空区域" }));
    expect(onClearRegions).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("checkbox", { name: "隐藏检测框" }));
    expect(onToggleHideDetections).toHaveBeenLastCalledWith(true);

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [region],
          onCopyToAll,
          videoCount: 1,
        })}
      />,
    );
    expect(
      screen.queryByRole("button", { name: "应用到全部" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "清空区域" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("checkbox", { name: "隐藏检测框" }),
    ).not.toBeInTheDocument();
  });
});

describe("UnifiedRegionBar 混合区域列表", () => {
  it("同时展示 ● 字幕行 与 ■ 区域框，按槽位升序，支持选中与独立删除", () => {
    const box = makeBoxRegion(1, { x: 0.1, y: 0.5, w: 0.4, h: 0.1 }, { language: "en" });
    const anchor = makeAnchorRegion(2, { language: "zh" });
    const onSelectRegion = vi.fn();
    const onRemoveRegion = vi.fn();
    renderBar({
      regions: [anchor, box],
      selectedRegionId: box.id,
      onSelectRegion,
      onRemoveRegion,
    });

    const items = screen.getAllByRole("listitem");
    expect(items.map((item) => item.getAttribute("aria-label"))).toEqual([
      "区域框 1",
      "字幕行 2",
    ]);
    expect(screen.getByText("■ 区域框 1")).toBeInTheDocument();
    expect(screen.getByText("英文")).toBeInTheDocument();
    expect(screen.getByText("● 字幕行 2")).toBeInTheDocument();
    expect(screen.getByText("中文")).toBeInTheDocument();
    expect(screen.getByText("2 / 6")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: /■ 区域框 1/ }),
    ).toHaveAttribute("aria-pressed", "true");

    fireEvent.click(screen.getByText("● 字幕行 2"));
    expect(onSelectRegion).toHaveBeenLastCalledWith(anchor.id);
    fireEvent.click(screen.getByRole("listitem", { name: "区域框 1" }));
    expect(onSelectRegion).toHaveBeenLastCalledWith(box.id);

    onSelectRegion.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "删除字幕行 2" }));
    expect(onRemoveRegion).toHaveBeenCalledWith(anchor.id);
    expect(onSelectRegion).not.toHaveBeenCalled();
  });

  it("有效区域达到 6 个时禁用 + 字幕行 与 + 区域框", () => {
    const regions = Array.from({ length: 6 }, (_, index) =>
      index % 2 === 0
        ? makeBoxRegion((index + 1) as RegionSlot, {
            x: 0.1,
            y: 0.08 + index * 0.12,
            w: 0.5,
            h: 0.08,
          })
        : makeAnchorRegion(
            (index + 1) as RegionSlot,
            { cy: 0.15 + index * 0.12 },
          ),
    );
    const { rerender } = renderBar({ regions: regions.slice(0, 5) });
    expect(screen.getByText("5 / 6")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "+ 字幕行" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "+ 区域框" })).toBeEnabled();

    rerender(<UnifiedRegionBar {...makeProps({ regions })} />);
    expect(screen.getByText("6 / 6")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "+ 字幕行" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "+ 区域框" })).toBeDisabled();
  });

  it("过滤 0×0 占位区域并展示空态引导，选中不存在或无效的 id 不回退", () => {
    const placeholder = makeBoxRegion(1, { x: 0, y: 0, w: 0, h: 0 });
    const { rerender } = renderBar({
      regions: [placeholder],
      selectedRegionId: placeholder.id,
    });
    expect(screen.getByText(EMPTY_REGIONS_HINT)).toBeInTheDocument();
    expect(screen.getByText("0 / 6")).toBeInTheDocument();
    expect(screen.queryByRole("listitem")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("region", { name: "选中区域属性" }),
    ).not.toBeInTheDocument();

    const anchor = makeAnchorRegion(2, { language: "en" });
    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [placeholder, anchor],
          selectedRegionId: placeholder.id,
        })}
      />,
    );
    expect(screen.getByText("1 / 6")).toBeInTheDocument();
    expect(screen.getByText("● 字幕行 2")).toBeInTheDocument();
    expect(screen.queryByText("■ 区域框 1")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("region", { name: "选中区域属性" }),
    ).not.toBeInTheDocument();

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [anchor],
          selectedRegionId: "not-exist",
        })}
      />,
    );
    expect(
      screen.queryByRole("region", { name: "选中区域属性" }),
    ).not.toBeInTheDocument();
  });
});

describe("UnifiedRegionBar 编辑期重叠提示", () => {
  it("IoU > 0.5 时显示非阻塞状态提示与列表重叠徽章，不禁用任何操作", () => {
    const first = makeBoxRegion(1, { x: 0.2, y: 0.5, w: 0.4, h: 0.2 });
    const overlapBox = createRegion({
      slot: 2,
      roi: { x: 0.2, y: 0.5, w: 0.4, h: 0.2 },
    });
    const { props } = renderBar({
      regions: [first, overlapBox],
      selectedRegionId: first.id,
      videoCount: 2,
      onCopyToAll: vi.fn(),
    });

    const status = screen.getByRole("status");
    expect(status).toHaveTextContent(
      "区域框 1 与 区域框 2 重叠度较高（100%），可能产生重复识别成本",
    );
    expect(screen.getAllByText("重叠")).toHaveLength(2);
    expect(screen.getByRole("button", { name: "分析字幕" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "+ 字幕行" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "+ 区域框" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "应用到全部" })).toBeEnabled();
    expect(screen.getByRole("button", { name: /■ 区域框 1/ })).toBeEnabled();
    expect(props.onSelectRegion).not.toHaveBeenCalled();
  });

  it("IoU <= 0.5（含等于 0.5 边界）不显示重叠提示", () => {
    const first = makeBoxRegion(1, { x: 0, y: 0.2, w: 0.6, h: 0.2 });
    const second = makeBoxRegion(2, { x: 0.2, y: 0.2, w: 0.6, h: 0.2 });
    renderBar({ regions: [first, second] });

    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    expect(screen.queryByText("重叠")).not.toBeInTheDocument();
  });

  it("支持 probeRoisById 覆盖当前 ROI 计算重叠", () => {
    const first = makeBoxRegion(1, { x: 0, y: 0, w: 0.4, h: 0.2 });
    const second = makeBoxRegion(2, { x: 0.6, y: 0, w: 0.4, h: 0.2 });
    const { rerender } = renderBar({ regions: [first, second] });
    expect(screen.queryByRole("status")).not.toBeInTheDocument();

    const sameRoi = { x: 0.1, y: 0.4, w: 0.4, h: 0.2 };
    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [first, second],
          probeRoisById: { [first.id]: sameRoi, [second.id]: sameRoi },
        })}
      />,
    );
    expect(screen.getByRole("status")).toHaveTextContent(
      "区域框 1 与 区域框 2 重叠度较高（100%）",
    );

    const overlappingA = makeBoxRegion(1, sameRoi);
    const overlappingB = makeBoxRegion(2, sameRoi);
    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [overlappingA, overlappingB],
          probeRoisById: {
            [overlappingB.id]: { x: 0.7, y: 0.7, w: 0.2, h: 0.2 },
          },
        })}
      />,
    );
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });
});

describe("UnifiedRegionBar 选中项独立属性编辑", () => {
  it("选中字幕行展示中心 X / 中心 Y / 字高像素值并回调 onUpdateAnchorRegion", () => {
    const anchorRegion = makeAnchorRegion(
      1,
      { cx: 0.5, cy: 0.9, height: 0.06, language: "zh" },
      { id: "anchor-region-1", alignment: "an2" },
    );
    const onUpdateAnchorRegion = vi.fn();
    renderBar({
      regions: [anchorRegion],
      selectedRegionId: anchorRegion.id,
      videoWidth: 1920,
      videoHeight: 1000,
      onUpdateAnchorRegion,
    });

    const xInput = screen.getByLabelText("字幕行 1 中心 X (px)");
    const yInput = screen.getByLabelText("字幕行 1 中心 Y (px)");
    const heightInput = screen.getByLabelText("字幕行 1 字高 (px)");
    expect(xInput).toHaveValue(960);
    expect(yInput).toHaveValue(900);
    expect(heightInput).toHaveValue(60);
    expect(
      screen.queryByLabelText("字幕行 1 X (px)"),
    ).not.toBeInTheDocument();

    fireEvent.change(xInput, { target: { value: "480" } });
    expect(onUpdateAnchorRegion).toHaveBeenLastCalledWith(
      anchorRegion.id,
      { cx: 480 / 1920 },
    );
    fireEvent.change(yInput, { target: { value: "500" } });
    expect(onUpdateAnchorRegion).toHaveBeenLastCalledWith(
      anchorRegion.id,
      { cy: 0.5 },
    );
    fireEvent.change(heightInput, { target: { value: "100" } });
    expect(onUpdateAnchorRegion).toHaveBeenLastCalledWith(
      anchorRegion.id,
      { height: 0.1 },
    );
  });

  it("选中区域框展示 X / Y / 宽 / 高像素值与预设，并回调 onUpdateRegionRoi", () => {
    const roi = { x: 0.1, y: 0.5, w: 0.5, h: 0.1 };
    const box = makeBoxRegion(2, roi);
    const onUpdateRegionRoi = vi.fn();
    renderBar({
      regions: [box],
      selectedRegionId: box.id,
      videoWidth: 1920,
      videoHeight: 1080,
      onUpdateRegionRoi,
    });

    const xInput = screen.getByLabelText("区域框 2 X (px)");
    const yInput = screen.getByLabelText("区域框 2 Y (px)");
    const wInput = screen.getByLabelText("区域框 2 宽 (px)");
    const hInput = screen.getByLabelText("区域框 2 高 (px)");
    expect(xInput).toHaveValue(192);
    expect(yInput).toHaveValue(540);
    expect(wInput).toHaveValue(960);
    expect(hInput).toHaveValue(108);
    expect(
      screen.queryByLabelText(/中心 X/),
    ).not.toBeInTheDocument();

    fireEvent.change(xInput, { target: { value: "200" } });
    expect(onUpdateRegionRoi).toHaveBeenLastCalledWith(
      box.id,
      roiFromPixels({ x: 200, y: 540, w: 960, h: 108 }, 1920, 1080),
    );
    fireEvent.change(yInput, { target: { value: "400" } });
    expect(onUpdateRegionRoi).toHaveBeenLastCalledWith(
      box.id,
      roiFromPixels({ x: 200, y: 400, w: 960, h: 108 }, 1920, 1080),
    );
    fireEvent.change(wInput, { target: { value: "800" } });
    expect(onUpdateRegionRoi).toHaveBeenLastCalledWith(
      box.id,
      roiFromPixels({ x: 200, y: 400, w: 800, h: 108 }, 1920, 1080),
    );
    fireEvent.change(hInput, { target: { value: "200" } });
    expect(onUpdateRegionRoi).toHaveBeenLastCalledWith(
      box.id,
      roiFromPixels({ x: 200, y: 400, w: 800, h: 200 }, 1920, 1080),
    );

    fireEvent.click(screen.getByRole("button", { name: "底部单行" }));
    expect(onUpdateRegionRoi).toHaveBeenLastCalledWith(box.id, {
      x: 0.1,
      y: 0.86,
      w: 0.8,
      h: 0.1,
    });
  });

  it("字幕行与区域框均支持独立调整语言、对齐与首尾包装", () => {
    const anchorRegion = makeAnchorRegion(
      1,
      { language: "zh" },
      { alignment: "an2", wrap: { prefix: "", suffix: "" } },
    );
    const box = makeBoxRegion(
      2,
      { x: 0.1, y: 0.5, w: 0.5, h: 0.1 },
      { language: "en", alignment: "an2", wrap: { prefix: "", suffix: "" } },
    );
    const onChangeLanguage = vi.fn();
    const onChangeAlignment = vi.fn();
    const onChangeWrap = vi.fn();
    const { rerender } = renderBar({
      regions: [anchorRegion, box],
      selectedRegionId: anchorRegion.id,
      onChangeLanguage,
      onChangeAlignment,
      onChangeWrap,
    });

    fireEvent.change(screen.getByLabelText("字幕行 1 语言"), {
      target: { value: "ja" },
    });
    expect(onChangeLanguage).toHaveBeenLastCalledWith(anchorRegion.id, "ja");

    fireEvent.click(screen.getByRole("button", { name: "字幕行 1：下中" }));
    fireEvent.click(screen.getByRole("radio", { name: "字幕行 1 左上" }));
    expect(onChangeAlignment).toHaveBeenLastCalledWith(anchorRegion.id, "an7");

    fireEvent.click(
      screen.getByRole("button", { name: "字幕行 1首尾包装：无" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "字幕行 1预设：()" }));
    expect(onChangeWrap).toHaveBeenLastCalledWith(anchorRegion.id, {
      prefix: "(",
      suffix: ")",
    });

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [anchorRegion, box],
          selectedRegionId: box.id,
          onChangeLanguage,
          onChangeAlignment,
          onChangeWrap,
        })}
      />,
    );

    fireEvent.change(screen.getByLabelText("区域框 2 语言"), {
      target: { value: "ko" },
    });
    expect(onChangeLanguage).toHaveBeenLastCalledWith(box.id, "ko");

    fireEvent.click(screen.getByRole("button", { name: "区域框 2：下中" }));
    fireEvent.click(screen.getByRole("radio", { name: "区域框 2 左上" }));
    expect(onChangeAlignment).toHaveBeenLastCalledWith(box.id, "an7");

    fireEvent.click(
      screen.getByRole("button", { name: "区域框 2首尾包装：无" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "区域框 2预设：()" }));
    expect(onChangeWrap).toHaveBeenLastCalledWith(box.id, {
      prefix: "(",
      suffix: ")",
    });
  });
});

describe("UnifiedRegionBar 外部拖动同步与 disabled 透传", () => {
  it("ROI 外部拖动后编辑宽时以最新 props 为基底，不回退旧草稿坐标", () => {
    const box = makeBoxRegion(2, { x: 0.1, y: 0.5, w: 0.5, h: 0.1 });
    const onUpdateRegionRoi = vi.fn();
    const { rerender } = renderBar({
      regions: [box],
      selectedRegionId: box.id,
      videoWidth: 1920,
      videoHeight: 1080,
      onUpdateRegionRoi,
    });

    const xInput = screen.getByLabelText("区域框 2 X (px)");
    fireEvent.focus(xInput);
    expect(xInput).toHaveValue(192);

    const dragged = {
      ...box,
      roi: { x: 0.4, y: 0.2, w: 0.3, h: 0.2 },
    };
    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [dragged],
          selectedRegionId: box.id,
          videoWidth: 1920,
          videoHeight: 1080,
          onUpdateRegionRoi,
        })}
      />,
    );

    expect(screen.getByLabelText("区域框 2 X (px)")).toHaveValue(768);
    expect(screen.getByLabelText("区域框 2 Y (px)")).toHaveValue(216);
    expect(screen.getByLabelText("区域框 2 宽 (px)")).toHaveValue(576);
    expect(screen.getByLabelText("区域框 2 高 (px)")).toHaveValue(216);

    fireEvent.change(screen.getByLabelText("区域框 2 宽 (px)"), {
      target: { value: "800" },
    });
    expect(onUpdateRegionRoi).toHaveBeenLastCalledWith(
      box.id,
      roiFromPixels({ x: 768, y: 216, w: 800, h: 216 }, 1920, 1080),
    );
    const lastRoi =
      onUpdateRegionRoi.mock.calls[onUpdateRegionRoi.mock.calls.length - 1]?.[1];
    expect(lastRoi).toMatchObject({ x: 0.4, y: 0.2, h: 0.2 });
  });

  it("锚点当前聚焦字段随外部拖动立即刷新，随后编辑其它字段不带回旧 cy", () => {
    const anchorRegion = makeAnchorRegion(1, {
      cx: 0.5,
      cy: 0.9,
      height: 0.06,
    });
    const onUpdateAnchorRegion = vi.fn();
    const { rerender } = renderBar({
      regions: [anchorRegion],
      selectedRegionId: anchorRegion.id,
      videoWidth: 1920,
      videoHeight: 1080,
      onUpdateAnchorRegion,
    });

    const yInput = screen.getByLabelText("字幕行 1 中心 Y (px)");
    fireEvent.focus(yInput);
    expect(yInput).toHaveValue(972);

    const dragged = {
      ...anchorRegion,
      anchor: { ...anchorRegion.anchor!, cy: 0.7 },
    };
    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [dragged],
          selectedRegionId: anchorRegion.id,
          videoWidth: 1920,
          videoHeight: 1080,
          onUpdateAnchorRegion,
        })}
      />,
    );

    expect(screen.getByLabelText("字幕行 1 中心 Y (px)")).toHaveValue(756);

    fireEvent.change(screen.getByLabelText("字幕行 1 中心 X (px)"), {
      target: { value: "480" },
    });
    const lastPatch =
      onUpdateAnchorRegion.mock.calls[
        onUpdateAnchorRegion.mock.calls.length - 1
      ]?.[1];
    expect(onUpdateAnchorRegion).toHaveBeenLastCalledWith(anchorRegion.id, {
      cx: 480 / 1920,
    });
    expect(lastPatch).not.toHaveProperty("cy");
  });

  it("disabled 时选中 anchor 的对齐与首尾包装按钮不打开弹层且不回调", () => {
    const anchorRegion = makeAnchorRegion(
      1,
      { language: "zh" },
      { alignment: "an2", wrap: { prefix: "", suffix: "" } },
    );
    const onChangeAlignment = vi.fn();
    const onChangeWrap = vi.fn();
    renderBar({
      regions: [anchorRegion],
      selectedRegionId: anchorRegion.id,
      disabled: true,
      onChangeAlignment,
      onChangeWrap,
    });

    const alignmentButton = screen.getByRole("button", {
      name: "字幕行 1：下中",
    });
    expect(alignmentButton).toBeDisabled();
    fireEvent.click(alignmentButton);
    expect(
      screen.queryByRole("radiogroup", { name: "字幕行 1" }),
    ).not.toBeInTheDocument();
    expect(onChangeAlignment).not.toHaveBeenCalled();

    const wrapButton = screen.getByRole("button", {
      name: "字幕行 1首尾包装：无",
    });
    expect(wrapButton).toBeDisabled();
    fireEvent.click(wrapButton);
    expect(
      screen.queryByRole("group", { name: "字幕行 1首尾包装预设" }),
    ).not.toBeInTheDocument();
    expect(onChangeWrap).not.toHaveBeenCalled();
  });

  it("disabled 时选中 box 的预设与重置按钮不回调 onUpdateRegionRoi", () => {
    const box = makeBoxRegion(2);
    const onUpdateRegionRoi = vi.fn();
    renderBar({
      regions: [box],
      selectedRegionId: box.id,
      disabled: true,
      onUpdateRegionRoi,
    });

    const singleLine = screen.getByRole("button", { name: "底部单行" });
    const reset = screen.getByRole("button", { name: "重置" });
    expect(singleLine).toBeDisabled();
    expect(reset).toBeDisabled();
    fireEvent.click(singleLine);
    fireEvent.click(reset);
    expect(onUpdateRegionRoi).not.toHaveBeenCalled();
  });

  it("已打开的对齐/包装弹层在切为 disabled 时自动关闭且不回调", () => {
    const anchorRegion = makeAnchorRegion(
      1,
      { language: "zh" },
      { alignment: "an2", wrap: { prefix: "", suffix: "" } },
    );
    const onChangeAlignment = vi.fn();
    const onChangeWrap = vi.fn();
    const { rerender } = renderBar({
      regions: [anchorRegion],
      selectedRegionId: anchorRegion.id,
      onChangeAlignment,
      onChangeWrap,
    });

    fireEvent.click(screen.getByRole("button", { name: "字幕行 1：下中" }));
    fireEvent.click(
      screen.getByRole("button", { name: "字幕行 1首尾包装：无" }),
    );
    expect(
      screen.getByRole("radiogroup", { name: "字幕行 1" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("group", { name: "字幕行 1首尾包装预设" }),
    ).toBeInTheDocument();

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [anchorRegion],
          selectedRegionId: anchorRegion.id,
          disabled: true,
          onChangeAlignment,
          onChangeWrap,
        })}
      />,
    );
    expect(
      screen.queryByRole("radiogroup", { name: "字幕行 1" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("group", { name: "字幕行 1首尾包装预设" }),
    ).not.toBeInTheDocument();
    expect(onChangeAlignment).not.toHaveBeenCalled();
    expect(onChangeWrap).not.toHaveBeenCalled();
  });
});

describe("UnifiedRegionBar 视觉样式筛选面板接入", () => {
  it("选中区域后默认折叠显示面板入口；无视频路径时当前帧采样开关禁用", () => {
    const box = makeBoxRegion(1, { x: 0.1, y: 0.5, w: 0.5, h: 0.1 });
    renderBar({ regions: [box], selectedRegionId: box.id });

    const toggle = screen.getByRole("button", {
      name: "视觉样式筛选（可选）",
    });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByText("已设规则")).not.toBeInTheDocument();
    expect(
      screen.queryByLabelText("视觉样式筛选规则"),
    ).not.toBeInTheDocument();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByLabelText("视觉样式筛选规则")).toBeInTheDocument();
    expect(
      screen.getByRole("checkbox", { name: "采样当前视频帧（按当前框裁剪）" }),
    ).toBeDisabled();
  });

  it("已有 styleRule 时折叠头部显示已设规则徽标，并透传视频路径、时间戳与编辑回调", () => {
    const region = createRegion({
      slot: 1,
      roi: { x: 0.1, y: 0.5, w: 0.5, h: 0.1 },
      styleRule: "忽略花体",
    });
    const onChangeStyleRule = vi.fn();
    renderBar({
      regions: [region],
      selectedRegionId: region.id,
      videoPath: "/videos/movie.mkv",
      previewTimeSec: 12.5,
      onChangeStyleRule,
    });

    expect(screen.getByText("已设规则")).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: "视觉样式筛选（可选）" }),
    );
    expect(
      screen.getByRole("checkbox", { name: "采样当前视频帧（按当前框裁剪）" }),
    ).toBeEnabled();
    const textarea = screen.getByLabelText("视觉样式筛选规则");
    expect(textarea).toHaveValue("忽略花体");

    fireEvent.change(textarea, { target: { value: "新规则" } });
    expect(onChangeStyleRule).toHaveBeenLastCalledWith(region.id, "新规则");
  });

  it("disabled=true 时面板内输入、样本操作与分析按钮全部禁用", () => {
    const region = createRegion({
      slot: 1,
      roi: { x: 0.1, y: 0.5, w: 0.5, h: 0.1 },
      styleRule: "忽略花体",
    });
    renderBar({
      regions: [region],
      selectedRegionId: region.id,
      disabled: true,
      videoPath: "/videos/movie.mkv",
      previewTimeSec: 12.5,
      onChangeStyleRule: vi.fn(),
    });

    fireEvent.click(
      screen.getByRole("button", { name: "视觉样式筛选（可选）" }),
    );
    expect(screen.getByLabelText("视觉样式筛选规则")).toBeDisabled();
    expect(screen.getByRole("button", { name: "清空规则" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "排除这类样式" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "仅识别这类样式" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("checkbox", { name: "采样当前视频帧（按当前框裁剪）" }),
    ).toBeDisabled();
    expect(screen.getByLabelText("添加主样本图片")).toBeDisabled();
    expect(screen.getByLabelText("添加对比样本图片")).toBeDisabled();
    expect(screen.getByRole("button", { name: "AI 分析样式" })).toBeDisabled();
  });

  it("框 3 白名单分析后可一键把 excludeStyleRule 同步给框 2，且不重复调 AI", async () => {
    const keepRule = "仅识别 OST 花体";
    const excludeRule = "排除 OST 花体";
    vi.mocked(analyzeRegionStyleRule).mockReset();
    vi.mocked(analyzeRegionStyleRule).mockResolvedValueOnce({
      usable: true,
      visualTraits: "花体",
      contrastTraits: "印刷体",
      warning: "",
      styleRule: keepRule,
      excludeStyleRule: excludeRule,
      keepStyleRule: keepRule,
      autoApply: true,
      model: "test-vision-model",
      elapsedMs: 100,
    });
    const box2 = createRegion({
      slot: 2,
      roi: { x: 0.1, y: 0.1, w: 0.5, h: 0.1 },
    });
    const box3 = createRegion({
      slot: 3,
      roi: { x: 0.1, y: 0.5, w: 0.5, h: 0.1 },
    });
    const onChangeStyleRule = vi.fn();
    renderBar({
      regions: [box3, box2],
      selectedRegionId: box3.id,
      videoPath: "/videos/movie.mkv",
      previewTimeSec: 12.5,
      onChangeStyleRule,
    });

    fireEvent.click(
      screen.getByRole("button", { name: "视觉样式筛选（可选）" }),
    );
    const fileInput = screen.getByLabelText("添加主样本图片");
    const file = new File([new Uint8Array([1, 2, 3])], "ost.png", {
      type: "image/png",
    });
    Object.defineProperty(fileInput, "files", {
      configurable: true,
      value: [file],
    });
    fireEvent.change(fileInput);
    await waitFor(() => {
      expect(screen.getByAltText(/^主样本 1 预览$/)).toBeInTheDocument();
    });

    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(onChangeStyleRule).toHaveBeenCalledWith(box3.id, keepRule);
    });
    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: "应用到 区域框 2" }),
      ).toBeInTheDocument();
    });

    fireEvent.click(
      screen.getByRole("button", { name: "应用到 区域框 2" }),
    );
    expect(onChangeStyleRule).toHaveBeenLastCalledWith(box2.id, excludeRule);
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
  });
});

describe("UnifiedRegionBar 区域用途与名称", () => {
  it("列表行展示角色短标签与自定义名称，通用/未命名省略且保持 aria-label", () => {
    const general = createRegion({
      slot: 1,
      roi: { x: 0.1, y: 0.1, w: 0.4, h: 0.08 },
    });
    const note = createRegion({
      slot: 2,
      roi: { x: 0.1, y: 0.3, w: 0.4, h: 0.08 },
      role: "note",
      name: "  顶部注释  ",
    });
    const dialogue = createRegion({
      slot: 3,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.08 },
      role: "dialogue",
    });
    const ost = createRegion({
      slot: 4,
      roi: { x: 0.1, y: 0.7, w: 0.4, h: 0.08 },
      role: "ost",
    });
    renderBar({ regions: [general, note, dialogue, ost] });

    expect(
      screen.getAllByRole("listitem").map((item) => item.getAttribute("aria-label")),
    ).toEqual(["区域框 1", "区域框 2", "区域框 3", "区域框 4"]);
    expect(screen.getByText("注释")).toBeInTheDocument();
    expect(screen.getByText("顶部注释")).toBeInTheDocument();
    expect(screen.getByText("主对白")).toBeInTheDocument();
    expect(screen.getByText("OST")).toBeInTheDocument();
    expect(screen.queryByText("通用")).not.toBeInTheDocument();
  });

  it("用途下拉与名称输入透传回调，名称保留输入中的中间空格并在失焦归一", () => {
    const box = createRegion({
      id: "box-1",
      slot: 1,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      role: "general",
    });
    const onChangeRole = vi.fn();
    const onChangeName = vi.fn();
    const { rerender } = renderBar({
      regions: [box],
      selectedRegionId: box.id,
      preOcrFilterMode: "off",
      onChangeRole,
      onChangeName,
    });

    const select = screen.getByLabelText("区域框 1 用途");
    expect(select).toHaveValue("general");
    expect(
      Array.from((select as HTMLSelectElement).options).map(
        (option) => option.textContent,
      ),
    ).toEqual(["通用", "主对白", "注释字幕", "OST 歌词"]);
    fireEvent.change(select, { target: { value: "note" } });
    expect(onChangeRole).toHaveBeenLastCalledWith("box-1", "note");

    const input = screen.getByLabelText("区域框 1 名称");
    expect(input).toHaveValue("");
    expect(input).toHaveAttribute("placeholder", "可选，如顶部注释 / OST");
    expect(input).not.toHaveAttribute("maxlength");
    fireEvent.change(input, { target: { value: "  顶部注释  " } });
    expect(onChangeName).toHaveBeenLastCalledWith("box-1", "顶部注释");
    expect(input).toHaveValue("  顶部注释  ");

    // 父级回传归一化名称时保留当前原始输入，不抢空格/光标。
    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [{ ...box, name: "顶部注释" }],
          selectedRegionId: box.id,
          preOcrFilterMode: "off",
          onChangeRole,
          onChangeName,
        })}
      />,
    );
    expect(screen.getByLabelText("区域框 1 名称")).toHaveValue("  顶部注释  ");
    fireEvent.blur(screen.getByLabelText("区域框 1 名称"));
    expect(screen.getByLabelText("区域框 1 名称")).toHaveValue("顶部注释");

    fireEvent.change(screen.getByLabelText("区域框 1 名称"), {
      target: { value: "   " },
    });
    expect(onChangeName).toHaveBeenLastCalledWith("box-1", undefined);
  });

  it("名称草稿随选中区域切换/外部改名同步，收起配置隐藏用途与名称", () => {
    const first = createRegion({
      id: "first",
      slot: 1,
      roi: { x: 0.1, y: 0.2, w: 0.4, h: 0.1 },
      name: "A名",
    });
    const second = createRegion({
      id: "second",
      slot: 2,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
    });
    const { rerender } = renderBar({
      regions: [first, second],
      selectedRegionId: first.id,
    });
    expect(screen.getByLabelText("区域框 1 名称")).toHaveValue("A名");

    rerender(
      <UnifiedRegionBar
        {...makeProps({ regions: [first, second], selectedRegionId: second.id })}
      />,
    );
    expect(screen.getByLabelText("区域框 2 名称")).toHaveValue("");
    expect(screen.getByLabelText("区域框 2 用途")).toHaveValue("general");

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [{ ...first, name: "A新" }, second],
          selectedRegionId: first.id,
        })}
      />,
    );
    expect(screen.getByLabelText("区域框 1 名称")).toHaveValue("A新");

    fireEvent.click(screen.getByRole("button", { name: "收起配置" }));
    expect(screen.queryByLabelText("区域框 1 用途")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("区域框 1 名称")).not.toBeInTheDocument();
  });

  it("注释/OST 角色按全局过滤模式展示提示，通用/主对白或关闭模式不展示", () => {
    const note = createRegion({
      id: "note",
      slot: 1,
      roi: { x: 0.1, y: 0.2, w: 0.4, h: 0.1 },
      role: "note",
    });
    const observeHint =
      "已跳过人声 VAD；当前全局过滤为「观察记录」，切至「启用拦截」后将按视觉门控自动省 Token";
    const enforceHint = "已跳过人声 VAD，并按纯视觉空帧门控省 Token";
    const { rerender } = renderBar({
      regions: [note],
      selectedRegionId: note.id,
      preOcrFilterMode: "observe",
    });
    expect(screen.getByText(observeHint)).toBeInTheDocument();

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [note],
          selectedRegionId: note.id,
          preOcrFilterMode: "enforce",
        })}
      />,
    );
    expect(screen.getByText(enforceHint)).toBeInTheDocument();

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [note],
          selectedRegionId: note.id,
          preOcrFilterMode: "off",
        })}
      />,
    );
    expect(screen.queryByText(/已跳过人声 VAD/)).not.toBeInTheDocument();

    const ost = { ...note, role: "ost" as const };
    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [ost],
          selectedRegionId: note.id,
          preOcrFilterMode: "observe",
        })}
      />,
    );
    expect(screen.getByText(observeHint)).toBeInTheDocument();

    const dialogue = { ...note, role: "dialogue" as const };
    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [dialogue],
          selectedRegionId: note.id,
          preOcrFilterMode: "observe",
        })}
      />,
    );
    expect(screen.queryByText(/已跳过人声 VAD/)).not.toBeInTheDocument();
  });

  it("IME 组合期间仅展示本地候选，组合结束只提交一次并忽略尾随 change", () => {
    const box = createRegion({
      id: "ime-1",
      slot: 1,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      name: "原名",
    });
    const onChangeName = vi.fn();
    renderBar({
      regions: [box],
      selectedRegionId: box.id,
      onChangeName,
    });
    const input = screen.getByLabelText("区域框 1 名称");
    expect(input).toHaveValue("原名");

    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: "zhong" } });
    expect(input).toHaveValue("zhong");
    expect(onChangeName).not.toHaveBeenCalled();
    fireEvent.change(input, { target: { value: "中" } });
    expect(input).toHaveValue("中");
    expect(onChangeName).not.toHaveBeenCalled();

    fireEvent.compositionEnd(input, { data: "中" });
    expect(onChangeName).toHaveBeenCalledTimes(1);
    expect(onChangeName).toHaveBeenLastCalledWith("ime-1", "中");

    fireEvent.change(input, { target: { value: "中" } });
    expect(onChangeName).toHaveBeenCalledTimes(1);
  });

  it("IME 取消组合或组合中失焦恢复原名，不提交临时候选", () => {
    const box = createRegion({
      id: "ime-cancel",
      slot: 1,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      name: "原名",
    });
    const onChangeName = vi.fn();
    renderBar({
      regions: [box],
      selectedRegionId: box.id,
      onChangeName,
    });
    const input = screen.getByLabelText("区域框 1 名称");

    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: "zhong" } });
    fireEvent.change(input, { target: { value: "原名" } });
    fireEvent.compositionEnd(input, { data: "" });
    fireEvent.blur(input);
    expect(input).toHaveValue("原名");
    expect(onChangeName).not.toHaveBeenCalled();

    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: "候选" } });
    fireEvent.blur(input);
    expect(input).toHaveValue("原名");
    expect(onChangeName).not.toHaveBeenCalled();
  });

  it("IME 组合中切换选中区域后旧组合与尾随输入不会写入新区域", () => {
    const first = createRegion({
      id: "ime-first",
      slot: 1,
      roi: { x: 0.1, y: 0.2, w: 0.4, h: 0.1 },
      name: "原名",
    });
    const second = createRegion({
      id: "ime-second",
      slot: 2,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      name: "B名",
    });
    const onChangeName = vi.fn();
    const { rerender } = renderBar({
      regions: [first, second],
      selectedRegionId: first.id,
      onChangeName,
    });
    const input = screen.getByLabelText("区域框 1 名称");
    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: "中" } });

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [first, second],
          selectedRegionId: second.id,
          onChangeName,
        })}
      />,
    );
    const nextInput = screen.getByLabelText("区域框 2 名称");
    expect(nextInput).toHaveValue("B名");
    fireEvent.compositionEnd(nextInput, { data: "中" });
    fireEvent.change(nextInput, { target: { value: "中" } });
    expect(nextInput).toHaveValue("B名");
    expect(onChangeName).not.toHaveBeenCalled();
  });

  it("IME 组合中切换区域且未触发 compositionEnd 时，新区域正常输入仍可提交", () => {
    const first = createRegion({
      id: "ime-switch-a",
      slot: 1,
      roi: { x: 0.1, y: 0.2, w: 0.4, h: 0.1 },
      name: "A名",
    });
    const second = createRegion({
      id: "ime-switch-b",
      slot: 2,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      name: "B名",
    });
    const onChangeName = vi.fn();
    const { rerender } = renderBar({
      regions: [first, second],
      selectedRegionId: first.id,
      onChangeName,
    });
    const inputA = screen.getByLabelText("区域框 1 名称");
    fireEvent.compositionStart(inputA);
    fireEvent.change(inputA, { target: { value: "zhong" } });

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [first, second],
          selectedRegionId: second.id,
          onChangeName,
        })}
      />,
    );
    const inputB = screen.getByLabelText("区域框 2 名称");
    expect(inputB).toHaveValue("B名");
    fireEvent.change(inputB, { target: { value: "B新名" } });

    expect(inputB).toHaveValue("B新名");
    expect(onChangeName).toHaveBeenCalledTimes(1);
    expect(onChangeName).toHaveBeenLastCalledWith(second.id, "B新名");
  });

  it("IME 失焦后迟到的 compositionEnd 与尾随 change 不提交候选文本", () => {
    const box = createRegion({
      id: "ime-blur-late",
      slot: 1,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      name: "原名",
    });
    const onChangeName = vi.fn();
    renderBar({
      regions: [box],
      selectedRegionId: box.id,
      onChangeName,
    });
    const input = screen.getByLabelText("区域框 1 名称");
    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: "候选" } });
    fireEvent.blur(input);
    expect(input).toHaveValue("原名");

    fireEvent.compositionEnd(input, { data: "候选" });
    fireEvent.change(input, { target: { value: "候选" } });

    expect(input).toHaveValue("原名");
    expect(onChangeName).not.toHaveBeenCalled();
  });

  it("Unicode 名称：32 个 emoji 外侧带空格可提交完整码点，失焦去除外侧空格", () => {
    const emoji32 = "😀".repeat(32);
    const padded = `  ${emoji32}  `;
    const box = createRegion({
      id: "unicode-32",
      slot: 1,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      name: "原名",
    });
    const onChangeName = vi.fn();
    renderBar({
      regions: [box],
      selectedRegionId: box.id,
      onChangeName,
    });
    const input = screen.getByLabelText("区域框 1 名称");

    fireEvent.change(input, { target: { value: padded } });
    expect(input).toHaveValue(padded);
    expect(onChangeName).toHaveBeenCalledTimes(1);
    expect(onChangeName).toHaveBeenLastCalledWith("unicode-32", emoji32);

    fireEvent.blur(input);
    expect(input).toHaveValue(emoji32);
    expect(onChangeName).toHaveBeenCalledTimes(1);
  });

  it("Unicode 名称：33 个 emoji 超长不触发回调、不截断代理对，失焦恢复上一合法名称", () => {
    const emoji33 = "😀".repeat(33);
    const box = createRegion({
      id: "unicode-33",
      slot: 1,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      name: "上一名称",
    });
    const onChangeName = vi.fn();
    renderBar({
      regions: [box],
      selectedRegionId: box.id,
      onChangeName,
    });
    const input = screen.getByLabelText("区域框 1 名称");

    fireEvent.change(input, { target: { value: emoji33 } });
    expect(input).toHaveValue(emoji33);
    expect(onChangeName).not.toHaveBeenCalled();

    fireEvent.blur(input);
    expect(input).toHaveValue("上一名称");
    expect(onChangeName).not.toHaveBeenCalled();
  });

  it("disabled 时用途下拉与名称输入均禁用", () => {
    const box = createRegion({
      slot: 1,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
    });
    renderBar({
      regions: [box],
      selectedRegionId: box.id,
      disabled: true,
      onChangeRole: vi.fn(),
      onChangeName: vi.fn(),
    });
    expect(screen.getByLabelText("区域框 1 用途")).toBeDisabled();
    expect(screen.getByLabelText("区域框 1 名称")).toBeDisabled();
  });
});

describe("UnifiedRegionBar 叠加层显隐与配置折叠", () => {
  it("全局隐藏全部框开关切换文案与 aria-pressed，并触发回调", () => {
    const onToggleHideAllRegionOverlays = vi.fn();
    const { rerender } = renderBar({
      hideAllRegionOverlays: false,
      onToggleHideAllRegionOverlays,
    });

    const hideAll = screen.getByRole("button", { name: "隐藏全部框" });
    expect(hideAll).toHaveAttribute("aria-pressed", "false");
    fireEvent.click(hideAll);
    expect(onToggleHideAllRegionOverlays).toHaveBeenCalledTimes(1);

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          hideAllRegionOverlays: true,
          onToggleHideAllRegionOverlays,
        })}
      />,
    );
    const showAll = screen.getByRole("button", { name: "显示全部框" });
    expect(showAll).toHaveAttribute("aria-pressed", "true");
    fireEvent.click(showAll);
    expect(onToggleHideAllRegionOverlays).toHaveBeenCalledTimes(2);
  });

  it("单行隐藏/显示按钮只切换叠加层，不选中也不删除该行，并弱化隐藏行样式", () => {
    const box = makeBoxRegion(1, { x: 0.1, y: 0.5, w: 0.4, h: 0.1 });
    const onToggleRegionHidden = vi.fn();
    const onSelectRegion = vi.fn();
    const onRemoveRegion = vi.fn();
    const { rerender } = renderBar({
      regions: [box],
      onToggleRegionHidden,
      onSelectRegion,
      onRemoveRegion,
    });

    const hideButton = screen.getByRole("button", {
      name: "隐藏区域框 1 叠加层",
    });
    expect(hideButton).toHaveAttribute("aria-pressed", "false");
    expect(hideButton).toHaveTextContent("隐藏");
    fireEvent.click(hideButton);
    expect(onToggleRegionHidden).toHaveBeenCalledWith(box.id);
    expect(onSelectRegion).not.toHaveBeenCalled();
    expect(onRemoveRegion).not.toHaveBeenCalled();

    rerender(
      <UnifiedRegionBar
        {...makeProps({
          regions: [box],
          hiddenRegionIds: { [box.id]: true },
          onToggleRegionHidden,
        })}
      />,
    );
    const showButton = screen.getByRole("button", {
      name: "显示区域框 1 叠加层",
    });
    expect(showButton).toHaveAttribute("aria-pressed", "true");
    expect(showButton).toHaveTextContent("显示");
    const row = screen.getByRole("listitem", { name: "区域框 1" });
    expect(row).toHaveAttribute("data-hidden", "true");
    expect(screen.getByText("已隐藏")).toBeInTheDocument();
  });

  it("选中区域默认展开配置，可通过「收起配置」/「展开配置」一键隐藏与恢复编辑体", () => {
    const box = makeBoxRegion(1);
    renderBar({ regions: [box], selectedRegionId: box.id });

    expect(screen.getByLabelText("区域框 1 X (px)")).toBeInTheDocument();
    const collapse = screen.getByRole("button", { name: "收起配置" });
    expect(collapse).toHaveAttribute("aria-expanded", "true");
    fireEvent.click(collapse);

    expect(
      screen.queryByLabelText("区域框 1 X (px)"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "视觉样式筛选（可选）" }),
    ).not.toBeInTheDocument();
    const expand = screen.getByRole("button", { name: "展开配置" });
    expect(expand).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(expand);

    expect(screen.getByLabelText("区域框 1 X (px)")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "视觉样式筛选（可选）" }),
    ).toBeInTheDocument();
  });

  it("回归：自由框不渲染任何中心 X/Y/字高输入，锚点行仅渲染一组", () => {
    const box = makeBoxRegion(1, { x: 0.1, y: 0.5, w: 0.4, h: 0.1 });
    const anchor = makeAnchorRegion(2);
    const { rerender } = renderBar({
      regions: [box, anchor],
      selectedRegionId: box.id,
    });

    expect(screen.queryAllByLabelText(/中心 X/)).toHaveLength(0);
    expect(screen.queryAllByLabelText(/中心 Y/)).toHaveLength(0);
    expect(screen.queryAllByLabelText(/字高/)).toHaveLength(0);
    expect(screen.getByLabelText("区域框 1 X (px)")).toBeInTheDocument();
    expect(screen.getByLabelText("区域框 1 Y (px)")).toBeInTheDocument();
    expect(screen.getByLabelText("区域框 1 宽 (px)")).toBeInTheDocument();
    expect(screen.getByLabelText("区域框 1 高 (px)")).toBeInTheDocument();

    rerender(
      <UnifiedRegionBar
        {...makeProps({ regions: [box, anchor], selectedRegionId: anchor.id })}
      />,
    );
    expect(screen.getAllByLabelText(/中心 X/)).toHaveLength(1);
    expect(screen.getAllByLabelText(/中心 Y/)).toHaveLength(1);
    expect(screen.getAllByLabelText(/字高/)).toHaveLength(1);
    expect(
      screen.queryByLabelText("字幕行 2 X (px)"),
    ).not.toBeInTheDocument();
  });

  it("回归：锚点与自由框反复切换不残留中心输入，也不产生重复 key 警告", () => {
    const anchor = makeAnchorRegion(1);
    const box = makeBoxRegion(2);
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});

    const select = (
      rerender: ReturnType<typeof renderBar>["rerender"],
      id: string,
    ) => {
      rerender(
        <UnifiedRegionBar
          {...makeProps({ regions: [anchor, box], selectedRegionId: id })}
        />,
      );
    };

    try {
      const { rerender } = renderBar({
        regions: [anchor, box],
        selectedRegionId: anchor.id,
      });
      expect(screen.queryAllByLabelText(/中心 X/)).toHaveLength(1);

      for (let cycle = 0; cycle < 3; cycle += 1) {
        select(rerender, box.id);
        expect(screen.queryAllByLabelText(/中心 X/)).toHaveLength(0);
        select(rerender, anchor.id);
        expect(screen.queryAllByLabelText(/中心 X/)).toHaveLength(1);
      }

      select(rerender, box.id);
      expect(screen.queryAllByLabelText(/中心 X/)).toHaveLength(0);

      select(rerender, anchor.id);
      fireEvent.click(screen.getByRole("button", { name: "收起配置" }));
      expect(screen.queryAllByLabelText(/中心 X/)).toHaveLength(0);
      fireEvent.click(screen.getByRole("button", { name: "展开配置" }));
      expect(screen.queryAllByLabelText(/中心 X/)).toHaveLength(1);

      select(rerender, box.id);
      fireEvent.click(screen.getByRole("button", { name: "收起配置" }));
      expect(screen.queryAllByLabelText(/中心 X/)).toHaveLength(0);

      const duplicateKeyWarnings = errorSpy.mock.calls.filter((args) =>
        args.some(
          (arg) =>
            typeof arg === "string" &&
            arg.includes("Encountered two children with the same key"),
        ),
      );
      expect(duplicateKeyWarnings).toHaveLength(0);
    } finally {
      errorSpy.mockRestore();
    }
  });
});
