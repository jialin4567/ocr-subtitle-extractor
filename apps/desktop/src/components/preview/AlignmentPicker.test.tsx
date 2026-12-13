import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { AlignmentPicker, ALIGNMENT_CELLS } from "./AlignmentPicker";

describe("AlignmentPicker 紧凑位置选择器", () => {
  afterEach(cleanup);

  it("默认只显示触发按钮，不平铺九宫格", () => {
    render(<AlignmentPicker label="框1" value="an2" onChange={() => {}} />);

    expect(
      screen.getByRole("button", { name: "框1：下中" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "框1：下中" })).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    expect(screen.queryByRole("radiogroup", { name: "框1" })).not.toBeInTheDocument();
    expect(screen.queryAllByRole("radio")).toHaveLength(0);
  });

  it("点击触发按钮弹出 3×3 九宫格，顺序与 an7~an9 / an4~an6 / an1~an3 一致", () => {
    render(<AlignmentPicker label="框1" value="an2" onChange={() => {}} />);

    fireEvent.click(screen.getByRole("button", { name: "框1：下中" }));

    expect(screen.getByRole("radiogroup", { name: "框1" })).toBeInTheDocument();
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
    expect(screen.getAllByRole("radio")).toHaveLength(9);
    expect(screen.getByRole("radio", { name: "框1 下中" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(screen.getByText("{\\an2}")).toBeInTheDocument();
  });

  it("选中位置后回调对应 an 标签并自动收起浮层", () => {
    const onChange = vi.fn();
    render(<AlignmentPicker label="框2" value="an8" onChange={onChange} />);

    fireEvent.click(screen.getByRole("button", { name: "框2：上中" }));
    fireEvent.click(screen.getByRole("radio", { name: "框2 右下" }));

    expect(onChange).toHaveBeenCalledWith("an3");
    expect(screen.queryByRole("radiogroup", { name: "框2" })).not.toBeInTheDocument();
  });

  it("点击外部或按 Esc 收起浮层", () => {
    render(
      <div>
        <div data-testid="outside">外部区域</div>
        <AlignmentPicker label="框1" value="an2" onChange={() => {}} />
      </div>,
    );

    fireEvent.click(screen.getByRole("button", { name: "框1：下中" }));
    expect(screen.getByRole("radiogroup", { name: "框1" })).toBeInTheDocument();
    fireEvent.pointerDown(screen.getByTestId("outside"));
    expect(screen.queryByRole("radiogroup", { name: "框1" })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "框1：下中" }));
    expect(screen.getByRole("radiogroup", { name: "框1" })).toBeInTheDocument();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByRole("radiogroup", { name: "框1" })).not.toBeInTheDocument();
  });
});
