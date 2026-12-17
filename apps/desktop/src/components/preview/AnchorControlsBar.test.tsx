import { useState } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SubtitleAnchorLineDto, VideoMetaDto } from "../../ipc/types";
import { createRegion } from "../../lib/regions";
import { anchorLineColor } from "./AnchorLayer";
import {
  AnchorControlsBar,
  type AnchorControlsBarProps,
} from "./AnchorControlsBar";
import { RegionSettingsBar, type RegionSettingsBarProps } from "./RegionSettingsBar";

const EMPTY_HINT =
  "点击「分析字幕行」自动识别双语独立行，或「添加字幕行」手动放置工字锚点";

function makeAnchor(
  id: number,
  patch: Partial<Omit<SubtitleAnchorLineDto, "id">> = {},
): SubtitleAnchorLineDto {
  return {
    id,
    cx: 0.5,
    cy: 0.9,
    height: 0.06,
    dedup_expand_x: 0.5,
    dedup_expand_y: 0.2,
    ...patch,
  };
}

function makeProps(
  overrides: Partial<AnchorControlsBarProps> = {},
): AnchorControlsBarProps {
  return {
    anchors: [],
    activeAnchorId: null,
    videoWidth: 1920,
    videoHeight: 1080,
    hideDetections: false,
    onAnalyzeAnchors: vi.fn(),
    onAddAnchor: vi.fn(),
    onProbeFrame: vi.fn(),
    onToggleHideDetections: vi.fn(),
    onSelectAnchor: vi.fn(),
    onUpdateAnchor: vi.fn(),
    onRemoveAnchor: vi.fn(),
    ...overrides,
  };
}

function renderAnchorBar(overrides: Partial<AnchorControlsBarProps> = {}) {
  return render(<AnchorControlsBar {...makeProps(overrides)} />);
}

interface ControlledAnchorBarProps {
  initialAnchors: SubtitleAnchorLineDto[];
  videoWidth?: number;
  videoHeight?: number;
  onUpdateAnchor: (
    id: number,
    patch: Partial<Omit<SubtitleAnchorLineDto, "id">>,
  ) => void;
}

/** 模拟 store：合并回写补丁并回传最新 anchors，用于验证受控显示与几何约束。 */
function ControlledAnchorBar({
  initialAnchors,
  videoWidth = 1920,
  videoHeight = 1000,
  onUpdateAnchor,
}: ControlledAnchorBarProps) {
  const [anchors, setAnchors] = useState(initialAnchors);
  const update = (
    id: number,
    patch: Partial<Omit<SubtitleAnchorLineDto, "id">>,
  ) => {
    onUpdateAnchor(id, patch);
    setAnchors((prev) =>
      prev.map((anchor) =>
        anchor.id === id ? { ...anchor, ...patch } : anchor,
      ),
    );
  };
  return (
    <AnchorControlsBar
      {...makeProps({
        anchors,
        activeAnchorId: anchors[0]?.id ?? null,
        videoWidth,
        videoHeight,
        onUpdateAnchor: update,
      })}
    />
  );
}

afterEach(cleanup);

describe("AnchorControlsBar 工字锚点控制面板", () => {
  it("空列表展示引导文案，禁用探测当前帧，并展示分辨率与锚点模式切换", () => {
    renderAnchorBar({
      onSelectMode: vi.fn(),
    });

    expect(screen.getByText(EMPTY_HINT)).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "探测当前帧" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "分析字幕行" }),
    ).toBeEnabled();
    expect(
      screen.getByRole("button", { name: "添加字幕行 (0/6)" }),
    ).toBeEnabled();
    expect(screen.getByText("1920×1080")).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: "自由框" })).toHaveAttribute(
      "aria-checked",
      "false",
    );
    expect(screen.getByRole("radio", { name: "工字锚点" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
  });

  it("按 1920×1080 展示两条中/韩字幕行的像素值、色块、语言与激活态", () => {
    const anchors = [
      makeAnchor(1, { cx: 0.5, cy: 0.9, height: 0.06, language: "zh" }),
      makeAnchor(8, { cx: 0.25, cy: 0.2, height: 0.08, language: "ko" }),
    ];
    renderAnchorBar({ anchors, activeAnchorId: 1 });

    expect(screen.getByLabelText("字幕行 1 X (px)")).toHaveValue(960);
    expect(screen.getByLabelText("字幕行 1 Y (px)")).toHaveValue(972);
    expect(screen.getByLabelText("字幕行 1 高度 (px)")).toHaveValue(65);
    expect(screen.getByLabelText("字幕行 2 X (px)")).toHaveValue(480);
    expect(screen.getByLabelText("字幕行 2 Y (px)")).toHaveValue(216);
    expect(screen.getByLabelText("字幕行 2 高度 (px)")).toHaveValue(86);

    expect(screen.getByLabelText("字幕行 1 语言")).toHaveValue("zh");
    expect(screen.getByLabelText("字幕行 1 语言")).toHaveDisplayValue(
      "简体中文",
    );
    expect(screen.getByLabelText("字幕行 2 语言")).toHaveValue("ko");
    expect(screen.getByLabelText("字幕行 2 语言")).toHaveDisplayValue("韩语");

    const head1 = screen.getByRole("button", { name: "字幕行 1" });
    const head2 = screen.getByRole("button", { name: "字幕行 2" });
    expect(head1).toHaveAttribute("aria-pressed", "true");
    expect(head2).toHaveAttribute("aria-pressed", "false");
    expect(head1).toContainElement(
      head1.querySelector(
        "span[aria-hidden='true']",
      ) as HTMLElement | null,
    );
    expect(
      head1.querySelector("span[aria-hidden='true']"),
    ).toHaveStyle({ background: anchorLineColor(0) });
    expect(
      head2.querySelector("span[aria-hidden='true']"),
    ).toHaveStyle({ background: anchorLineColor(1) });

    expect(screen.getByRole("group", { name: "字幕行 1" })).toHaveAttribute(
      "data-active",
      "true",
    );
    expect(screen.getByRole("group", { name: "字幕行 2" })).not.toHaveAttribute(
      "data-active",
    );
  });

  it("修改 X / Y / 高度像素输入触发精确归一化，非法空输入静默忽略", () => {
    const anchor = makeAnchor(3);
    const onUpdateAnchor = vi.fn();
    renderAnchorBar({
      anchors: [anchor],
      activeAnchorId: anchor.id,
      onUpdateAnchor,
    });

    const xInput = screen.getByLabelText("字幕行 1 X (px)");
    const yInput = screen.getByLabelText("字幕行 1 Y (px)");
    const heightInput = screen.getByLabelText("字幕行 1 高度 (px)");

    fireEvent.change(xInput, { target: { value: "1000" } });
    expect(onUpdateAnchor).toHaveBeenLastCalledWith(3, {
      cx: 1000 / 1920,
    });

    fireEvent.change(yInput, { target: { value: "500" } });
    expect(onUpdateAnchor).toHaveBeenLastCalledWith(3, {
      cy: 500 / 1080,
    });

    fireEvent.change(heightInput, { target: { value: "100" } });
    expect(onUpdateAnchor).toHaveBeenLastCalledWith(3, {
      height: 100 / 1080,
    });

    onUpdateAnchor.mockClear();
    fireEvent.change(xInput, { target: { value: "" } });
    fireEvent.change(yInput, { target: { value: "abc" } });
    fireEvent.change(heightInput, { target: { value: "NaN" } });
    expect(onUpdateAnchor).not.toHaveBeenCalled();

    fireEvent.change(xInput, { target: { value: "5000" } });
    expect(onUpdateAnchor).toHaveBeenLastCalledWith(3, { cx: 1 });

    fireEvent.change(yInput, { target: { value: "-100" } });
    expect(onUpdateAnchor).toHaveBeenLastCalledWith(3, { cy: 0.03 });

    fireEvent.change(heightInput, { target: { value: "1" } });
    expect(onUpdateAnchor).toHaveBeenLastCalledWith(3, {
      height: 0.01,
    });
  });

  it("受控反例：Y 提交按半高约束夹紧且仅提交 cy，失焦后显示夹紧值", () => {
    const onUpdateAnchor = vi.fn();
    render(
      <ControlledAnchorBar
        initialAnchors={[makeAnchor(1, { cy: 0.5, height: 0.2 })]}
        videoHeight={1000}
        onUpdateAnchor={onUpdateAnchor}
      />,
    );

    const yInput = screen.getByLabelText("字幕行 1 Y (px)");
    fireEvent.focus(yInput);
    fireEvent.change(yInput, { target: { value: "-100" } });

    expect(onUpdateAnchor).toHaveBeenCalledTimes(1);
    expect(onUpdateAnchor).toHaveBeenLastCalledWith(1, { cy: 0.1 });

    fireEvent.blur(yInput);
    expect(yInput).toHaveValue(100);
  });

  it("受控反例：改高度时一次提交 height 与被夹紧的 cy，失焦后下缘不超过画面", () => {
    const onUpdateAnchor = vi.fn();
    render(
      <ControlledAnchorBar
        initialAnchors={[makeAnchor(1, { cy: 0.9, height: 0.2 })]}
        videoHeight={1000}
        onUpdateAnchor={onUpdateAnchor}
      />,
    );

    const yInput = screen.getByLabelText("字幕行 1 Y (px)");
    const heightInput = screen.getByLabelText("字幕行 1 高度 (px)");
    fireEvent.focus(heightInput);
    fireEvent.change(heightInput, { target: { value: "600" } });

    expect(onUpdateAnchor).toHaveBeenCalledTimes(1);
    expect(onUpdateAnchor).toHaveBeenLastCalledWith(1, {
      height: 0.6,
      cy: 0.7,
    });

    fireEvent.blur(heightInput);
    expect(heightInput).toHaveValue(600);
    expect(yInput).toHaveValue(700);
  });

  it("受控反例：编辑高度时同排 Y 在失焦前实时刷新，失焦不额外发补丁", () => {
    const onUpdateAnchor = vi.fn();
    render(
      <ControlledAnchorBar
        initialAnchors={[makeAnchor(1, { cy: 0.9, height: 0.2 })]}
        videoHeight={1000}
        onUpdateAnchor={onUpdateAnchor}
      />,
    );

    const yInput = screen.getByLabelText("字幕行 1 Y (px)");
    const heightInput = screen.getByLabelText("字幕行 1 高度 (px)");
    heightInput.focus();
    expect(heightInput).toHaveFocus();
    fireEvent.change(heightInput, { target: { value: "600" } });

    expect(onUpdateAnchor).toHaveBeenCalledTimes(1);
    expect(heightInput).toHaveFocus();
    expect(heightInput).toHaveValue(600);
    expect(yInput).toHaveValue(700);

    fireEvent.blur(heightInput);
    expect(onUpdateAnchor).toHaveBeenCalledTimes(1);
    expect(heightInput).toHaveValue(600);
    expect(yInput).toHaveValue(700);
  });

  it("语言下拉支持预设切换、切回自动传 null，并保留未知标签显示", () => {
    const anchor = makeAnchor(4, { language: "foreign" });
    const onUpdateAnchor = vi.fn();
    renderAnchorBar({ anchors: [anchor], onUpdateAnchor });

    const select = screen.getByLabelText("字幕行 1 语言");
    expect(select).toHaveValue("foreign");
    expect(select).toHaveDisplayValue("foreign");
    expect(screen.getByRole("option", { name: "foreign" })).toBeInTheDocument();

    fireEvent.change(select, { target: { value: "zh-tw" } });
    expect(onUpdateAnchor).toHaveBeenLastCalledWith(4, {
      language: "zh-tw",
    });

    fireEvent.change(select, { target: { value: "en" } });
    expect(onUpdateAnchor).toHaveBeenLastCalledWith(4, { language: "en" });

    fireEvent.change(select, { target: { value: "" } });
    expect(onUpdateAnchor).toHaveBeenLastCalledWith(4, { language: null });
  });

  it("点击分析/添加/探测/隐藏检测框/选择行/删除/切回自由框触发对应回调", () => {
    const anchors = [makeAnchor(1), makeAnchor(2)];
    const props = makeProps({
      anchors,
      activeAnchorId: 1,
      hideDetections: false,
      onSelectMode: vi.fn(),
    });
    render(<AnchorControlsBar {...props} />);

    fireEvent.click(screen.getByRole("button", { name: "分析字幕行" }));
    expect(props.onAnalyzeAnchors).toHaveBeenCalledTimes(1);

    fireEvent.click(
      screen.getByRole("button", { name: "添加字幕行 (2/6)" }),
    );
    expect(props.onAddAnchor).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "探测当前帧" }));
    expect(props.onProbeFrame).toHaveBeenCalledTimes(1);

    const checkbox = screen.getByRole("checkbox", { name: "隐藏检测框" });
    expect(checkbox).not.toBeChecked();
    fireEvent.click(checkbox);
    expect(props.onToggleHideDetections).toHaveBeenCalledWith(true);

    fireEvent.click(screen.getByRole("button", { name: "字幕行 2" }));
    expect(props.onSelectAnchor).toHaveBeenCalledWith(2);

    fireEvent.click(
      screen.getByRole("button", { name: "删除字幕行 2" }),
    );
    expect(props.onRemoveAnchor).toHaveBeenCalledWith(2);

    fireEvent.click(screen.getByRole("radio", { name: "自由框" }));
    expect(props.onSelectMode).toHaveBeenCalledWith("box");
  });

  it("隐藏检测框受控值变化后点击回传反值", () => {
    const onToggleHideDetections = vi.fn();
    const { rerender } = renderAnchorBar({
      hideDetections: true,
      onToggleHideDetections,
    });
    expect(
      screen.getByRole("checkbox", { name: "隐藏检测框" }),
    ).toBeChecked();

    fireEvent.click(screen.getByRole("checkbox", { name: "隐藏检测框" }));
    expect(onToggleHideDetections).toHaveBeenCalledWith(false);

    rerender(
      <AnchorControlsBar
        {...makeProps({
          hideDetections: true,
          onToggleHideDetections,
        })}
      />,
    );
    expect(
      screen.getByRole("checkbox", { name: "隐藏检测框" }),
    ).toBeChecked();
  });

  it("满 6 条时禁用添加字幕行，分析/探测中显示 loading 文案并禁用", () => {
    const full = Array.from({ length: 6 }, (_, index) =>
      makeAnchor(index + 1),
    );
    const { rerender } = renderAnchorBar({ anchors: full });
    expect(
      screen.getByRole("button", { name: "添加字幕行 (6/6)" }),
    ).toBeDisabled();

    rerender(
      <AnchorControlsBar
        {...makeProps({
          anchors: [makeAnchor(1)],
          analyzing: true,
        })}
      />,
    );
    expect(screen.getByRole("button", { name: "分析中…" })).toBeDisabled();

    rerender(
      <AnchorControlsBar
        {...makeProps({
          anchors: [makeAnchor(1)],
          probing: true,
        })}
      />,
    );
    expect(screen.getByRole("button", { name: "探测中…" })).toBeDisabled();
  });

  it("disabled 时禁用分析/添加/探测/删除、像素输入与语言下拉", () => {
    renderAnchorBar({
      anchors: [makeAnchor(1)],
      activeAnchorId: 1,
      disabled: true,
    });

    expect(
      screen.getByRole("button", { name: "分析字幕行" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "添加字幕行 (1/6)" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "探测当前帧" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "删除字幕行 1" }),
    ).toBeDisabled();
    expect(screen.getByLabelText("字幕行 1 X (px)")).toBeDisabled();
    expect(screen.getByLabelText("字幕行 1 Y (px)")).toBeDisabled();
    expect(screen.getByLabelText("字幕行 1 高度 (px)")).toBeDisabled();
    expect(screen.getByLabelText("字幕行 1 语言")).toBeDisabled();
    expect(
      screen.getByRole("checkbox", { name: "隐藏检测框" }),
    ).toBeDisabled();
  });
});

const VIDEO: VideoMetaDto = {
  path: "/videos/movie.mkv",
  width: 1920,
  height: 1080,
  duration_ms: 600_000,
  fps: 24,
  subtitle_streams: [],
};

const REGION = createRegion({
  slot: 1,
  roi: { x: 0.1, y: 0.5, w: 0.5, h: 0.1 },
});

function makeSettingsProps(
  overrides: Partial<RegionSettingsBarProps> = {},
): RegionSettingsBarProps {
  return {
    video: VIDEO,
    regions: [REGION],
    selectedRegionId: REGION.id,
    onSelectRegion: vi.fn(),
    onAddRegion: vi.fn(),
    onRemoveRegion: vi.fn(),
    onUpdateRegion: vi.fn(),
    ...overrides,
  };
}

describe("RegionSettingsBar 选择模式切换", () => {
  it("未传 onSelectionModeChange 时不渲染模式切换，原有控件保持原样", () => {
    render(<RegionSettingsBar {...makeSettingsProps()} />);

    expect(
      screen.queryByRole("radiogroup", { name: "选择模式" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("radio", { name: "自由框" }),
    ).not.toBeInTheDocument();
    expect(screen.getByText("区域设置")).toBeInTheDocument();
    expect(screen.getByLabelText("框1 X (px)")).toHaveValue(192);
    expect(
      screen.getByRole("button", { name: /添加框/ }),
    ).toBeInTheDocument();
  });

  it("传入 onSelectionModeChange 时可切换自由框/工字锚点模式", () => {
    const onSelectionModeChange = vi.fn();
    const { rerender } = render(
      <RegionSettingsBar
        {...makeSettingsProps({
          selectionMode: "box",
          onSelectionModeChange,
        })}
      />,
    );

    expect(screen.getByRole("radio", { name: "自由框" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(screen.getByRole("radio", { name: "工字锚点" })).toHaveAttribute(
      "aria-checked",
      "false",
    );

    fireEvent.click(screen.getByRole("radio", { name: "工字锚点" }));
    expect(onSelectionModeChange).toHaveBeenLastCalledWith("anchor");

    fireEvent.click(screen.getByRole("radio", { name: "自由框" }));
    expect(onSelectionModeChange).toHaveBeenLastCalledWith("box");

    rerender(
      <RegionSettingsBar
        {...makeSettingsProps({
          selectionMode: "anchor",
          onSelectionModeChange,
        })}
      />,
    );
    expect(screen.getByRole("radio", { name: "工字锚点" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
  });
});
