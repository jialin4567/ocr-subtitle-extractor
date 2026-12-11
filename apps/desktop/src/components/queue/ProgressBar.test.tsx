import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { ProgressBar, progressPercent } from "./ProgressBar";

describe("ProgressBar 断点进度", () => {
  it("恢复任务 12/18 首帧直接渲染 66.7%，不出现 0 起跳动画", () => {
    render(<ProgressBar done={12} total={18} />);
    const bar = screen.getByRole("progressbar");
    expect(bar).toHaveAttribute("aria-valuenow", "12");
    expect(bar).toHaveAttribute("aria-valuetext", "12 / 18 批，66.7%");

    const fill = screen.getByTestId("progress-fill");
    expect(Number.parseFloat(fill.style.width)).toBeCloseTo(66.666, 2);
    // 首帧禁用 width transition，避免“从 0 滑到 66.7%”。
    expect(fill).not.toHaveAttribute("data-animate");
  });

  it("抽帧阶段为不确定态，减少动效时静态呈现", () => {
    render(<ProgressBar done={0} total={0} indeterminate />);
    expect(screen.getByTestId("progress-indeterminate")).toBeInTheDocument();
    expect(screen.queryByTestId("progress-fill")).not.toBeInTheDocument();
    expect(screen.getByRole("progressbar")).toHaveAttribute("aria-valuetext", "正在抽帧");
  });

  it("失败批次按位置渲染橙色分段，并写入无障碍文本", () => {
    render(<ProgressBar done={12} total={18} failedIndices={[4, 9]} />);
    const failed = screen.getAllByTestId("progress-failed");
    expect(failed).toHaveLength(2);
    expect(failed.map((node) => node.getAttribute("data-batch-index"))).toEqual(["4", "9"]);
    expect(Number.parseFloat(failed[0].style.left)).toBeCloseTo(22.222, 2);
    expect(screen.getByRole("progressbar")).toHaveAttribute(
      "aria-valuetext",
      "12 / 18 批，66.7%，2 批失败",
    );
  });

  it("百分比夹紧在 0~100", () => {
    expect(progressPercent(0, 18)).toBe(0);
    expect(progressPercent(18, 18)).toBe(100);
    expect(progressPercent(30, 18)).toBe(100);
    expect(progressPercent(0, 0)).toBe(0);
  });
});
