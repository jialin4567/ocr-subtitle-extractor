import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SubtitleWrap } from "../../ipc/types";
import { SubtitleWrapPicker } from "./SubtitleWrapPicker";

const EMPTY: SubtitleWrap = { prefix: "", suffix: "" };

describe("SubtitleWrapPicker 首尾包装选择器", () => {
  afterEach(cleanup);

  it("默认只显示回显按钮，弹层内提供全部内置预设", () => {
    render(<SubtitleWrapPicker label="主语" value={EMPTY} onChange={() => {}} />);

    const trigger = screen.getByRole("button", { name: "主语首尾包装：无" });
    expect(trigger).toHaveAttribute("aria-expanded", "false");
    expect(
      screen.queryByRole("group", { name: "主语首尾包装预设" }),
    ).not.toBeInTheDocument();

    fireEvent.click(trigger);
    const group = screen.getByRole("group", { name: "主语首尾包装预设" });
    expect(group).toBeInTheDocument();
    expect(within(group).getAllByRole("button").map((el) => el.textContent)).toEqual([
      "无",
      "()",
      "（）",
      "[]",
      "【】",
      "「」",
    ]);
    expect(screen.getByRole("button", { name: "主语预设：无" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(screen.getByRole("button", { name: "主语预设：()" })).toHaveAttribute(
      "aria-pressed",
      "false",
    );
  });

  it("选择预设后回调前后缀并自动收起浮层", () => {
    const onChange = vi.fn();
    render(<SubtitleWrapPicker label="副语" value={EMPTY} onChange={onChange} />);

    fireEvent.click(screen.getByRole("button", { name: "副语首尾包装：无" }));
    fireEvent.click(screen.getByRole("button", { name: "副语预设：【】" }));

    expect(onChange).toHaveBeenCalledWith({ prefix: "【", suffix: "】" });
    expect(
      screen.queryByRole("group", { name: "副语首尾包装预设" }),
    ).not.toBeInTheDocument();
  });

  it("自定义前缀/后缀实时回调，并在弹层内展示效果示例", () => {
    const onChange = vi.fn();
    const value: SubtitleWrap = { prefix: "", suffix: "》" };
    render(<SubtitleWrapPicker label="主语" value={value} onChange={onChange} />);

    fireEvent.click(screen.getByRole("button", { name: "主语首尾包装：…》" }));
    expect(screen.getByText("示例字幕》")).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText("主语自定义前缀"), {
      target: { value: "《" },
    });
    expect(onChange).toHaveBeenLastCalledWith({ prefix: "《", suffix: "》" });

    fireEvent.change(screen.getByLabelText("主语自定义后缀"), {
      target: { value: "!" },
    });
    expect(onChange).toHaveBeenLastCalledWith({ prefix: "", suffix: "!" });
  });

  it("自定义前后缀在触发按钮回显，并标记为非预设", () => {
    render(
      <SubtitleWrapPicker
        label="主语"
        value={{ prefix: "<", suffix: ">" }}
        onChange={() => {}}
      />,
    );

    expect(
      screen.getByRole("button", { name: "主语首尾包装：<…>" }),
    ).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "主语首尾包装：<…>" }));
    expect(screen.queryByRole("button", { pressed: true })).not.toBeInTheDocument();
  });

  it("点击外部或按 Esc 收起浮层，并把焦点还给触发按钮", () => {
    render(
      <div>
        <div data-testid="outside">外部区域</div>
        <SubtitleWrapPicker label="主语" value={EMPTY} onChange={() => {}} />
      </div>,
    );

    const trigger = screen.getByRole("button", { name: "主语首尾包装：无" });
    fireEvent.click(trigger);
    expect(
      screen.getByRole("group", { name: "主语首尾包装预设" }),
    ).toBeInTheDocument();
    fireEvent.pointerDown(screen.getByTestId("outside"));
    expect(
      screen.queryByRole("group", { name: "主语首尾包装预设" }),
    ).not.toBeInTheDocument();

    fireEvent.click(trigger);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(
      screen.queryByRole("group", { name: "主语首尾包装预设" }),
    ).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });
});
