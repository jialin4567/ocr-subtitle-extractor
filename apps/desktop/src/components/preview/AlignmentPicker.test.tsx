import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { AlignmentPicker, ALIGNMENT_CELLS } from "./AlignmentPicker";

describe("AlignmentPicker", () => {
  afterEach(cleanup);

  it("按 an7~an9 / an4~an6 / an1~an3 顺序渲染九宫格中文标签", () => {
    render(<AlignmentPicker label="主框位置" value="an2" onChange={() => {}} />);

    expect(ALIGNMENT_CELLS.map((cell) => cell.label)).toEqual([
      "左上",
      "上中",
      "右上",
      "左中",
      "居中",
      "右中",
      "左下",
      "下中",
      "右下",
    ]);
    const group = screen.getByRole("radiogroup", { name: "主框位置" });
    const radios = screen.getAllByRole("radio");
    expect(radios).toHaveLength(9);
    expect(group).toContainElement(radios[0]);
    expect(screen.getByRole("radio", { name: "主框位置 下中" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(screen.getByText("{\\an2}")).toBeInTheDocument();
  });

  it("点击格子回调对应的 an 标签", () => {
    const onChange = vi.fn();
    render(<AlignmentPicker label="副框位置" value="an8" onChange={onChange} />);

    fireEvent.click(screen.getByRole("radio", { name: "副框位置 右下" }));
    expect(onChange).toHaveBeenCalledWith("an3");
  });
});
