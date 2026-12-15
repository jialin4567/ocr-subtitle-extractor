import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { VideoMetaDto } from "../../ipc/types";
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

function renderBar(
  overrides: Partial<Parameters<typeof RegionSettingsBar>[0]> = {},
) {
  return render(
    <RegionSettingsBar
      video={video}
      roi={ROI}
      onRoiChange={vi.fn()}
      dualRoi={false}
      onDualRoiChange={vi.fn()}
      primaryAlignment="an2"
      secondaryAlignment="an8"
      onPrimaryAlignmentChange={vi.fn()}
      onSecondaryAlignmentChange={vi.fn()}
      primaryWrap={{ prefix: "", suffix: "" }}
      secondaryWrap={{ prefix: "", suffix: "" }}
      onPrimaryWrapChange={vi.fn()}
      onSecondaryWrapChange={vi.fn()}
      {...overrides}
    />,
  );
}

afterEach(cleanup);

describe("区域设置栏", () => {
  it("按视频分辨率展示像素值，并提供底部双语区/单行/重置预设", () => {
    const onRoiChange = vi.fn();
    renderBar({ onRoiChange });

    expect(screen.getByText("1920×1080")).toBeInTheDocument();
    expect(screen.getByLabelText("主框 X (px)")).toHaveValue(192);
    expect(screen.getByLabelText("主框 Y (px)")).toHaveValue(540);
    expect(screen.getByLabelText("主框 宽 (px)")).toHaveValue(960);
    expect(screen.getByLabelText("主框 高 (px)")).toHaveValue(108);

    fireEvent.click(screen.getByRole("button", { name: "底部单行" }));
    expect(onRoiChange).toHaveBeenCalledWith({ x: 0.1, y: 0.86, w: 0.8, h: 0.1 });

    fireEvent.click(screen.getByRole("button", { name: "重置" }));
    expect(onRoiChange).toHaveBeenCalledWith({ x: 0, y: 0, w: 0, h: 0 });
  });

  it("像素输入实时换算为归一化 ROI，越界值失焦时夹紧", () => {
    const onRoiChange = vi.fn();
    renderBar({ onRoiChange });

    const xInput = screen.getByLabelText("主框 X (px)");
    fireEvent.change(xInput, { target: { value: "200" } });
    expect(onRoiChange).toHaveBeenLastCalledWith({
      x: 200 / 1920,
      y: 540 / 1080,
      w: 960 / 1920,
      h: 108 / 1080,
    });

    fireEvent.change(xInput, { target: { value: "5000" } });
    fireEvent.blur(xInput);
    // 宽度 960px 时 x 最大为 1920 - 960 = 960。
    expect(onRoiChange).toHaveBeenLastCalledWith({
      x: 0.5,
      y: 0.5,
      w: 0.5,
      h: 0.1,
    });
  });

  it("编辑中清空输入框不提前提交为 0，失焦回退当前有效像素值", () => {
    const onRoiChange = vi.fn();
    renderBar({ onRoiChange });

    const xInput = screen.getByLabelText("主框 X (px)");
    fireEvent.focus(xInput);
    fireEvent.change(xInput, { target: { value: "" } });
    expect(onRoiChange).not.toHaveBeenCalled();
    expect(xInput).toHaveValue(null);

    fireEvent.blur(xInput);
    expect(onRoiChange).not.toHaveBeenCalled();
    expect(xInput).toHaveValue(192);
  });

  it("输入法组合回车不触发提交，非组合回车正常提交并归一化", () => {
    const onRoiChange = vi.fn();
    renderBar({ onRoiChange });

    const xInput = screen.getByLabelText("主框 X (px)");
    fireEvent.focus(xInput);
    fireEvent.change(xInput, { target: { value: "" } });

    // IME 组合期间按 Enter（isComposing / keyCode 229）不得触发提交或回退。
    fireEvent.keyDown(xInput, { key: "Enter", isComposing: true });
    expect(onRoiChange).not.toHaveBeenCalled();
    expect(xInput).toHaveValue(null);

    fireEvent.keyDown(xInput, { key: "Enter", keyCode: 229 });
    expect(onRoiChange).not.toHaveBeenCalled();
    expect(xInput).toHaveValue(null);

    fireEvent.change(xInput, { target: { value: "384" } });
    onRoiChange.mockClear();
    fireEvent.keyDown(xInput, { key: "Enter", isComposing: false });
    expect(onRoiChange).toHaveBeenCalledTimes(1);
    expect(onRoiChange).toHaveBeenLastCalledWith({
      x: 384 / 1920,
      y: 540 / 1080,
      w: 960 / 1920,
      h: 108 / 1080,
    });
  });

  it("画布上拖动 ROI 后，像素微调输入自动同步新值", () => {
    const { rerender } = renderBar();

    expect(screen.getByLabelText("主框 X (px)")).toHaveValue(192);
    rerender(
      <RegionSettingsBar
        video={video}
        roi={{ x: 0.25, y: 0.5, w: 0.4, h: 0.12 }}
        onRoiChange={vi.fn()}
        dualRoi={false}
        onDualRoiChange={vi.fn()}
        primaryAlignment="an2"
        secondaryAlignment="an8"
        onPrimaryAlignmentChange={vi.fn()}
        onSecondaryAlignmentChange={vi.fn()}
        primaryWrap={{ prefix: "", suffix: "" }}
        secondaryWrap={{ prefix: "", suffix: "" }}
        onPrimaryWrapChange={vi.fn()}
        onSecondaryWrapChange={vi.fn()}
      />,
    );

    expect(screen.getByLabelText("主框 X (px)")).toHaveValue(480);
    expect(screen.getByLabelText("主框 宽 (px)")).toHaveValue(768);
    expect(screen.getByLabelText("主框 高 (px)")).toHaveValue(130);
  });

  it("双框区开关开启后展示框1/框2九宫格选择器", () => {
    const onDualRoiChange = vi.fn();
    const onPrimaryAlignmentChange = vi.fn();

    const { rerender } = renderBar({ dualRoi: false, onDualRoiChange });
    const toggle = screen.getByRole("switch", { name: "双框区" });
    const label = screen.getByText("双框区");
    expect(label.parentElement).toBe(toggle.parentElement);
    expect(toggle).toHaveAttribute("aria-checked", "false");
    fireEvent.click(toggle);
    expect(onDualRoiChange).toHaveBeenCalledWith(true);

    rerender(
      <RegionSettingsBar
        video={video}
        roi={ROI}
        onRoiChange={vi.fn()}
        dualRoi
        onDualRoiChange={onDualRoiChange}
        primaryAlignment="an2"
        secondaryAlignment="an8"
        onPrimaryAlignmentChange={onPrimaryAlignmentChange}
        onSecondaryAlignmentChange={vi.fn()}
        primaryWrap={{ prefix: "", suffix: "" }}
        secondaryWrap={{ prefix: "", suffix: "" }}
        onPrimaryWrapChange={vi.fn()}
        onSecondaryWrapChange={vi.fn()}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "框1：下中" }));
    fireEvent.click(screen.getByRole("radio", { name: "框1 上中" }));
    expect(onPrimaryAlignmentChange).toHaveBeenCalledWith("an8");

    expect(screen.getByRole("button", { name: "框2：上中" })).toBeInTheDocument();
  });

  it("主语包装入口始终显示并在触发按钮回显预设，副语入口仅双框区开启时显示", () => {
    const onPrimaryWrapChange = vi.fn();
    const { rerender } = renderBar({ onPrimaryWrapChange });

    const primaryTrigger = screen.getByRole("button", { name: "主语首尾包装：无" });
    expect(primaryTrigger).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^副语首尾包装/ })).not.toBeInTheDocument();

    fireEvent.click(primaryTrigger);
    fireEvent.click(screen.getByRole("button", { name: "主语预设：()" }));
    expect(onPrimaryWrapChange).toHaveBeenCalledWith({ prefix: "(", suffix: ")" });
    expect(
      screen.queryByRole("group", { name: "主语首尾包装预设" }),
    ).not.toBeInTheDocument();

    rerender(
      <RegionSettingsBar
        video={video}
        roi={ROI}
        onRoiChange={vi.fn()}
        dualRoi
        onDualRoiChange={vi.fn()}
        primaryAlignment="an2"
        secondaryAlignment="an8"
        onPrimaryAlignmentChange={vi.fn()}
        onSecondaryAlignmentChange={vi.fn()}
        primaryWrap={{ prefix: "(", suffix: ")" }}
        secondaryWrap={{ prefix: "【", suffix: "】" }}
        onPrimaryWrapChange={vi.fn()}
        onSecondaryWrapChange={vi.fn()}
      />,
    );
    expect(screen.getByRole("button", { name: "主语首尾包装：()" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "副语首尾包装：【】" })).toBeInTheDocument();
  });

  it("自定义前后缀在触发按钮以「前缀…后缀」回显", () => {
    renderBar({ primaryWrap: { prefix: "<", suffix: ">" } });
    expect(
      screen.getByRole("button", { name: "主语首尾包装：<…>" }),
    ).toBeInTheDocument();
  });

  it("提供自动框选入口并在检测中显示 loading 禁用态", () => {
    const onAutoDetect = vi.fn();
    const { rerender } = renderBar({ onAutoDetect, autoDetecting: false });
    const button = screen.getByRole("button", { name: "自动框选" });
    expect(button).toBeEnabled();
    fireEvent.click(button);
    expect(onAutoDetect).toHaveBeenCalledTimes(1);

    rerender(
      <RegionSettingsBar
        video={video}
        roi={ROI}
        onRoiChange={vi.fn()}
        dualRoi={false}
        onDualRoiChange={vi.fn()}
        primaryAlignment="an2"
        secondaryAlignment="an8"
        onPrimaryAlignmentChange={vi.fn()}
        onSecondaryAlignmentChange={vi.fn()}
        primaryWrap={{ prefix: "", suffix: "" }}
        secondaryWrap={{ prefix: "", suffix: "" }}
        onPrimaryWrapChange={vi.fn()}
        onSecondaryWrapChange={vi.fn()}
        onAutoDetect={onAutoDetect}
        autoDetecting
      />,
    );
    expect(screen.getByRole("button", { name: "自动框选" })).toBeDisabled();
  });
});
