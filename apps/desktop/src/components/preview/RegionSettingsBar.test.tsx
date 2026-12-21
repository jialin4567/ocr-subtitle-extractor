import { useState } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { VideoMetaDto } from "../../ipc/types";
import {
  createRegion,
  nextFreeSlot,
  sortRegions,
  type SubtitleRegion,
} from "../../lib/regions";
import { RegionSettingsBar } from "./RegionSettingsBar";

const video: VideoMetaDto = {
  path: "/videos/movie.mkv",
  width: 1920,
  height: 1080,
  duration_ms: 600_000,
  fps: 24,
  subtitle_streams: [],
};

const ROI = { x: 0.1, y: 0.5, w: 0.5, h: 0.1 };

function makeRegion(slot: 1 | 2 | 3 | 4 | 5 | 6, roi = ROI): SubtitleRegion {
  return createRegion({ slot, roi });
}

function renderBar(
  overrides: Partial<Parameters<typeof RegionSettingsBar>[0]> = {},
) {
  const regions = overrides.regions ?? [makeRegion(1)];
  return render(
    <RegionSettingsBar
      video={video}
      regions={regions}
      selectedRegionId={regions[0]?.id}
      onSelectRegion={vi.fn()}
      onAddRegion={vi.fn()}
      onRemoveRegion={vi.fn()}
      onUpdateRegion={vi.fn()}
      {...overrides}
    />,
  );
}

function StatefulBar() {
  const [regions, setRegions] = useState<SubtitleRegion[]>([makeRegion(1)]);
  const [selectedId, setSelectedId] = useState<string | undefined>(regions[0]?.id);
  const add = () => {
    const slot = nextFreeSlot(regions);
    if (slot === undefined) return;
    const region = createRegion({
      slot,
      roi: { x: 0.1, y: 0.05 + slot * 0.1, w: 0.4, h: 0.08 },
    });
    setRegions((prev) => sortRegions([...prev, region]));
    setSelectedId(region.id);
  };
  const remove = (id: string) => {
    const next = regions.filter((region) => region.id !== id);
    setRegions(next);
    if (selectedId === id) setSelectedId(next[0]?.id);
  };
  const update = (
    id: string,
    patch: Partial<Omit<SubtitleRegion, "id" | "slot">>,
  ) => {
    setRegions((prev) =>
      prev.map((region) => (region.id === id ? { ...region, ...patch } : region)),
    );
  };
  return (
    <RegionSettingsBar
      video={video}
      regions={regions}
      selectedRegionId={selectedId}
      onSelectRegion={setSelectedId}
      onAddRegion={add}
      onRemoveRegion={remove}
      onUpdateRegion={update}
    />
  );
}

afterEach(cleanup);

describe("区域设置栏", () => {
  it("按视频分辨率展示当前选中框的像素值，并提供底部双语区/单行/重置预设", () => {
    const region = makeRegion(1);
    const onUpdateRegion = vi.fn();
    renderBar({ regions: [region], onUpdateRegion });

    expect(screen.getByText("1920×1080")).toBeInTheDocument();
    expect(screen.getByLabelText("框1 X (px)")).toHaveValue(192);
    expect(screen.getByLabelText("框1 Y (px)")).toHaveValue(540);
    expect(screen.getByLabelText("框1 宽 (px)")).toHaveValue(960);
    expect(screen.getByLabelText("框1 高 (px)")).toHaveValue(108);

    fireEvent.click(screen.getByRole("button", { name: "底部单行" }));
    expect(onUpdateRegion).toHaveBeenCalledWith(region.id, {
      roi: { x: 0.1, y: 0.86, w: 0.8, h: 0.1 },
    });

    fireEvent.click(screen.getByRole("button", { name: "重置" }));
    expect(onUpdateRegion).toHaveBeenCalledWith(region.id, {
      roi: { x: 0, y: 0, w: 0, h: 0 },
    });
  });

  it("像素输入实时换算为归一化 ROI 并回写当前选中框，越界值失焦时夹紧", () => {
    const region = makeRegion(1);
    const onUpdateRegion = vi.fn();
    renderBar({ regions: [region], onUpdateRegion });

    const xInput = screen.getByLabelText("框1 X (px)");
    fireEvent.change(xInput, { target: { value: "200" } });
    expect(onUpdateRegion).toHaveBeenLastCalledWith(region.id, {
      roi: {
        x: 200 / 1920,
        y: 540 / 1080,
        w: 960 / 1920,
        h: 108 / 1080,
      },
    });

    fireEvent.change(xInput, { target: { value: "5000" } });
    fireEvent.blur(xInput);
    // 宽度 960px 时 x 最大为 1920 - 960 = 960。
    expect(onUpdateRegion).toHaveBeenLastCalledWith(region.id, {
      roi: {
        x: 0.5,
        y: 0.5,
        w: 0.5,
        h: 0.1,
      },
    });
  });

  it("编辑中清空输入框不提前提交为 0，失焦回退当前有效像素值", () => {
    const onUpdateRegion = vi.fn();
    renderBar({ onUpdateRegion });

    const xInput = screen.getByLabelText("框1 X (px)");
    fireEvent.focus(xInput);
    fireEvent.change(xInput, { target: { value: "" } });
    expect(onUpdateRegion).not.toHaveBeenCalled();
    expect(xInput).toHaveValue(null);

    fireEvent.blur(xInput);
    expect(onUpdateRegion).not.toHaveBeenCalled();
    expect(xInput).toHaveValue(192);
  });

  it("输入法组合回车不触发提交，非组合回车正常提交并归一化", () => {
    const region = makeRegion(1);
    const onUpdateRegion = vi.fn();
    renderBar({ regions: [region], onUpdateRegion });

    const xInput = screen.getByLabelText("框1 X (px)");
    fireEvent.focus(xInput);
    fireEvent.change(xInput, { target: { value: "" } });

    // IME 组合期间按 Enter（isComposing / keyCode 229）不得触发提交或回退。
    fireEvent.keyDown(xInput, { key: "Enter", isComposing: true });
    expect(onUpdateRegion).not.toHaveBeenCalled();
    expect(xInput).toHaveValue(null);

    fireEvent.keyDown(xInput, { key: "Enter", keyCode: 229 });
    expect(onUpdateRegion).not.toHaveBeenCalled();
    expect(xInput).toHaveValue(null);

    fireEvent.change(xInput, { target: { value: "384" } });
    onUpdateRegion.mockClear();
    fireEvent.keyDown(xInput, { key: "Enter", isComposing: false });
    expect(onUpdateRegion).toHaveBeenCalledTimes(1);
    expect(onUpdateRegion).toHaveBeenLastCalledWith(region.id, {
      roi: {
        x: 384 / 1920,
        y: 540 / 1080,
        w: 960 / 1920,
        h: 108 / 1080,
      },
    });
  });

  it("画布上拖动当前 ROI 后，像素微调输入自动同步新值", () => {
    const region = makeRegion(1);
    const { rerender } = renderBar({ regions: [region] });

    expect(screen.getByLabelText("框1 X (px)")).toHaveValue(192);
    rerender(
      <RegionSettingsBar
        video={video}
        regions={[
          {
            ...region,
            roi: { x: 0.25, y: 0.5, w: 0.4, h: 0.12 },
          },
        ]}
        selectedRegionId={region.id}
        onSelectRegion={vi.fn()}
        onAddRegion={vi.fn()}
        onRemoveRegion={vi.fn()}
        onUpdateRegion={vi.fn()}
      />,
    );

    expect(screen.getByLabelText("框1 X (px)")).toHaveValue(480);
    expect(screen.getByLabelText("框1 宽 (px)")).toHaveValue(768);
    expect(screen.getByLabelText("框1 高 (px)")).toHaveValue(130);
  });

  it("多框管理：连续添加至 6 个框后禁用添加，删除框后恢复可用", () => {
    render(<StatefulBar />);

    const addButton = () => screen.getByRole("button", { name: /添加框/ });
    expect(addButton()).toHaveTextContent("+ 添加框 (1/6)");
    expect(addButton()).toBeEnabled();

    for (let i = 0; i < 5; i += 1) {
      fireEvent.click(addButton());
    }
    expect(addButton()).toHaveTextContent("+ 添加框 (6/6)");
    expect(addButton()).toBeDisabled();
    for (let slot = 1; slot <= 6; slot += 1) {
      expect(screen.getByRole("button", { name: `框${slot}` })).toBeInTheDocument();
    }

    fireEvent.click(screen.getByRole("button", { name: "删除框3" }));
    expect(screen.queryByRole("button", { name: "框3" })).not.toBeInTheDocument();
    expect(addButton()).toHaveTextContent("+ 添加框 (5/6)");
    expect(addButton()).toBeEnabled();
  });

  it("点击彩色标签切换当前框，并支持删除多余框", () => {
    const first = makeRegion(1);
    const second = makeRegion(2, { x: 0.2, y: 0.1, w: 0.6, h: 0.12 });
    const onSelectRegion = vi.fn();
    const onRemoveRegion = vi.fn();
    renderBar({
      regions: [first, second],
      selectedRegionId: first.id,
      onSelectRegion,
      onRemoveRegion,
    });

    expect(screen.getByRole("button", { name: "框1" })).toHaveAttribute("aria-pressed", "true");
    fireEvent.click(screen.getByRole("button", { name: "框2" }));
    expect(onSelectRegion).toHaveBeenCalledWith(second.id);

    fireEvent.click(screen.getByRole("button", { name: "删除框2" }));
    expect(onRemoveRegion).toHaveBeenCalledWith(second.id);
  });

  it("选中框切换后，像素、对齐与包装控件均指向新选中的框", () => {
    const first = makeRegion(1);
    const second = makeRegion(2, { x: 0.2, y: 0.1, w: 0.6, h: 0.12 });
    const onSelectRegion = vi.fn();
    const onUpdateRegion = vi.fn();
    const { rerender } = renderBar({
      regions: [first, second],
      selectedRegionId: first.id,
      onSelectRegion,
      onUpdateRegion,
    });

    fireEvent.click(screen.getByRole("button", { name: "框2" }));
    expect(onSelectRegion).toHaveBeenCalledWith(second.id);

    rerender(
      <RegionSettingsBar
        video={video}
        regions={[first, second]}
        selectedRegionId={second.id}
        onSelectRegion={onSelectRegion}
        onAddRegion={vi.fn()}
        onRemoveRegion={vi.fn()}
        onUpdateRegion={onUpdateRegion}
      />,
    );

    expect(screen.getByLabelText("框2 X (px)")).toHaveValue(384);
    expect(screen.getByLabelText("框2 宽 (px)")).toHaveValue(1152);

    fireEvent.click(screen.getByRole("button", { name: "框2：上中" }));
    fireEvent.click(screen.getByRole("radio", { name: "框2 下中" }));
    expect(onUpdateRegion).toHaveBeenCalledWith(second.id, { alignment: "an2" });

    fireEvent.click(screen.getByRole("button", { name: "框2首尾包装：无" }));
    fireEvent.click(screen.getByRole("button", { name: "框2预设：()" }));
    expect(onUpdateRegion).toHaveBeenCalledWith(second.id, {
      wrap: { prefix: "(", suffix: ")" },
    });
  });

  it("提供全片自动框选与补框当前帧入口，并在检测中显示 loading 禁用态", () => {
    const region = makeRegion(1);
    const onAutoDetect = vi.fn();
    const onDetectFrame = vi.fn();
    const { rerender } = renderBar({
      regions: [region],
      onAutoDetect,
      autoDetecting: false,
      onDetectFrame,
      frameDetecting: false,
    });
    const autoButton = screen.getByRole("button", { name: "全片自动框选" });
    const frameButton = screen.getByRole("button", { name: "+ 补框当前帧" });
    expect(autoButton).toBeEnabled();
    expect(frameButton).toBeEnabled();
    expect(autoButton).toHaveAttribute(
      "title",
      "扫描整部视频自动找出常驻字幕区（底部对话、左上角歌词/注释等），并替换当前框",
    );
    expect(frameButton).toHaveAttribute(
      "title",
      "仅检测当前预览画面里的文字并追加新框，适合补充漏框或偶发画面标题",
    );
    fireEvent.click(autoButton);
    fireEvent.click(frameButton);
    expect(onAutoDetect).toHaveBeenCalledTimes(1);
    expect(onDetectFrame).toHaveBeenCalledTimes(1);

    rerender(
      <RegionSettingsBar
        video={video}
        regions={[region]}
        selectedRegionId={region.id}
        onSelectRegion={vi.fn()}
        onAddRegion={vi.fn()}
        onRemoveRegion={vi.fn()}
        onUpdateRegion={vi.fn()}
        onAutoDetect={onAutoDetect}
        autoDetecting
        onDetectFrame={onDetectFrame}
        frameDetecting
      />,
    );
    expect(screen.getByRole("button", { name: "全片自动框选" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "+ 补框当前帧" })).toBeDisabled();
  });

  it("默认不渲染模式切换与已废弃的隐藏检测框开关", () => {
    const onToggleHideDetections = vi.fn();
    const onHideDetectionsChange = vi.fn();
    renderBar({
      selectionMode: "anchor",
      hideDetections: true,
      onToggleHideDetections,
      onHideDetectionsChange,
    });

    expect(screen.queryByText("高级：自由框")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "返回字幕行" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("checkbox", { name: "隐藏检测框" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("radio", { name: "自由框" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("radio", { name: "工字锚点" }),
    ).not.toBeInTheDocument();
  });

  it("自由框模式展示高级标签与返回字幕行回调，且不再渲染隐藏检测框复选框", () => {
    const onSelectionModeChange = vi.fn();
    const onToggleHideDetections = vi.fn();
    renderBar({
      selectionMode: "box",
      onSelectionModeChange,
      hideDetections: true,
      onToggleHideDetections,
    });

    expect(screen.getByText("高级：自由框")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "高级：自由框" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("radio", { name: "自由框" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("radio", { name: "工字锚点" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("checkbox", { name: "隐藏检测框" }),
    ).not.toBeInTheDocument();
    expect(onToggleHideDetections).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "返回字幕行" }));
    expect(onSelectionModeChange).toHaveBeenCalledWith("anchor");
  });
});
