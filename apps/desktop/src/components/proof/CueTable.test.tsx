import { createRef } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SpellcheckIssueDto, SubtitleCueDto } from "../../ipc/types";
import { CueTable, type CueTableHandle } from "./CueTable";

const CUES: SubtitleCueDto[] = [
  { index: 1, start_ms: 0, end_ms: 1_000, text: "Hello world" },
  { index: 2, start_ms: 1_000, end_ms: 2_000, text: "Second line" },
];

function issue(patch: Partial<SpellcheckIssueDto> = {}): SpellcheckIssueDto {
  return {
    cue_index: 1,
    word: "helo",
    start_char: 0,
    end_char: 4,
    suggestions: ["hello"],
    ...patch,
  };
}

afterEach(cleanup);

describe("CueTable 时间轴编辑", () => {
  it("点击字幕文本进入 textarea，提交时保留换行与 {\\anN} 标签", () => {
    const onCommitText = vi.fn();
    render(
      <CueTable
        cues={CUES}
        modified={[]}
        issuesByCue={new Map()}
        onCommitText={onCommitText}
        totalCues={CUES.length}
      />,
    );

    expect(screen.getByText("00:00:00,000 --> 00:00:01,000")).toBeInTheDocument();
    fireEvent.click(screen.getByText("Hello world"));

    const editor = screen.getByRole("textbox", { name: "编辑第 1 条字幕" }) as HTMLTextAreaElement;
    expect(editor.value).toBe("Hello world");
    fireEvent.change(editor, { target: { value: "{\\an8}Hello\nworld" } });
    fireEvent.blur(editor);

    expect(onCommitText).toHaveBeenCalledWith(1, "{\\an8}Hello\nworld");
    expect(screen.getByText("Hello world")).toBeInTheDocument();
  });

  it("Esc 放弃本次编辑，不触发提交", () => {
    const onCommitText = vi.fn();
    render(
      <CueTable
        cues={CUES}
        modified={[]}
        issuesByCue={new Map()}
        onCommitText={onCommitText}
        totalCues={CUES.length}
      />,
    );

    fireEvent.click(screen.getByText("Second line"));
    const editor = screen.getByRole("textbox", { name: "编辑第 2 条字幕" });
    fireEvent.change(editor, { target: { value: "discarded" } });
    fireEvent.keyDown(editor, { key: "Escape" });

    expect(onCommitText).not.toHaveBeenCalled();
    expect(screen.getByText("Second line")).toBeInTheDocument();
  });

  it("已修改行带 data-modified，并为有问题的字幕显示拼写标记", () => {
    render(
      <CueTable
        cues={CUES}
        modified={[1]}
        issuesByCue={new Map([[1, [issue()]]])}
        onCommitText={vi.fn()}
        totalCues={CUES.length}
      />,
    );

    const rows = screen.getAllByRole("row");
    // rows[0] 是表头，rows[1] 为第 1 条字幕。
    expect(rows[1]).toHaveAttribute("data-modified", "true");
    expect(rows[2]).not.toHaveAttribute("data-modified");
    expect(screen.getByText("拼写 ×1")).toBeInTheDocument();
  });

  it("空结果时提示没有匹配行", () => {
    render(
      <CueTable
        cues={[]}
        modified={[]}
        issuesByCue={new Map()}
        onCommitText={vi.fn()}
        totalCues={CUES.length}
      />,
    );

    expect(screen.getByText("没有匹配的字幕行")).toBeInTheDocument();
    expect(screen.getByText("0 / 2")).toBeInTheDocument();
  });

  it("可通过 flush ref 在不失焦的情况下提交正在编辑的草稿", () => {
    const onCommitText = vi.fn();
    const ref = createRef<CueTableHandle>();
    render(
      <CueTable
        ref={ref}
        cues={CUES}
        modified={[]}
        issuesByCue={new Map()}
        onCommitText={onCommitText}
        totalCues={CUES.length}
      />,
    );

    fireEvent.click(screen.getByText("Hello world"));
    const editor = screen.getByRole("textbox", { name: "编辑第 1 条字幕" });
    fireEvent.change(editor, { target: { value: "Hello live draft" } });

    expect(onCommitText).not.toHaveBeenCalled();
    ref.current?.flush();
    expect(onCommitText).toHaveBeenCalledWith(1, "Hello live draft");
  });

  it("ref.closeDrafts 提交并关闭行内草稿，避免结构变化后草稿错位", () => {
    const onCommitText = vi.fn();
    const ref = createRef<CueTableHandle>();
    render(
      <CueTable
        ref={ref}
        cues={CUES}
        modified={[]}
        issuesByCue={new Map()}
        onCommitText={onCommitText}
        totalCues={CUES.length}
      />,
    );

    fireEvent.click(screen.getByText("Hello world"));
    fireEvent.change(screen.getByRole("textbox", { name: "编辑第 1 条字幕" }), {
      target: { value: "Hello closed draft" },
    });

    act(() => ref.current?.closeDrafts());

    expect(onCommitText).toHaveBeenCalledWith(1, "Hello closed draft");
    expect(
      screen.queryByRole("textbox", { name: "编辑第 1 条字幕" }),
    ).not.toBeInTheDocument();
  });
});

describe("CueTable 新增、删除与时间轴编辑", () => {
  it("点击时间轴行内编辑，Enter 提交合法起止时间", () => {
    const onCommitTime = vi.fn().mockReturnValue(true);
    render(
      <CueTable
        cues={CUES}
        modified={[]}
        issuesByCue={new Map()}
        onCommitText={vi.fn()}
        onCommitTime={onCommitTime}
        totalCues={CUES.length}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "第 1 条时间轴" }));
    const start = screen.getByLabelText("第 1 条开始时间");
    const end = screen.getByLabelText("第 1 条结束时间");
    fireEvent.change(start, { target: { value: "00:00:00,500" } });
    fireEvent.change(end, { target: { value: "00:00:02,500" } });
    fireEvent.keyDown(end, { key: "Enter" });

    expect(onCommitTime).toHaveBeenCalledWith(1, 500, 2_500);
    expect(screen.queryByLabelText("第 1 条开始时间")).not.toBeInTheDocument();
  });

  it("时间轴格式或区间非法时提示且不提交，Esc 取消", () => {
    const onCommitTime = vi.fn().mockReturnValue(true);
    render(
      <CueTable
        cues={CUES}
        modified={[]}
        issuesByCue={new Map()}
        onCommitText={vi.fn()}
        onCommitTime={onCommitTime}
        totalCues={CUES.length}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "第 2 条时间轴" }));
    const start = screen.getByLabelText("第 2 条开始时间");
    const end = screen.getByLabelText("第 2 条结束时间");

    fireEvent.change(start, { target: { value: "not-a-time" } });
    fireEvent.keyDown(start, { key: "Enter" });
    expect(screen.getByRole("alert")).toHaveTextContent("时间格式不正确");
    expect(onCommitTime).not.toHaveBeenCalled();

    fireEvent.change(start, { target: { value: "00:00:03,000" } });
    fireEvent.change(end, { target: { value: "00:00:02,000" } });
    fireEvent.keyDown(end, { key: "Enter" });
    expect(screen.getByRole("alert")).toHaveTextContent("结束时间必须晚于开始时间");
    expect(onCommitTime).not.toHaveBeenCalled();

    fireEvent.keyDown(end, { key: "Escape" });
    expect(screen.queryByLabelText("第 2 条开始时间")).not.toBeInTheDocument();
    expect(onCommitTime).not.toHaveBeenCalled();
  });

  it("flush ref 同时提交时间轴草稿", () => {
    const onCommitTime = vi.fn().mockReturnValue(true);
    const ref = createRef<CueTableHandle>();
    render(
      <CueTable
        ref={ref}
        cues={CUES}
        modified={[]}
        issuesByCue={new Map()}
        onCommitText={vi.fn()}
        onCommitTime={onCommitTime}
        totalCues={CUES.length}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "第 1 条时间轴" }));
    fireEvent.change(screen.getByLabelText("第 1 条结束时间"), {
      target: { value: "00:00:01,800" },
    });
    ref.current?.flush();

    expect(onCommitTime).toHaveBeenCalledWith(1, 0, 1_800);
  });

  it("右键菜单支持上下插入与删除，插入后自动进入新条编辑", () => {
    const onInsertCue = vi.fn().mockReturnValue(2);
    const onDeleteCue = vi.fn();
    render(
      <CueTable
        cues={CUES}
        modified={[]}
        issuesByCue={new Map()}
        onCommitText={vi.fn()}
        onInsertCue={onInsertCue}
        onDeleteCue={onDeleteCue}
        totalCues={CUES.length}
      />,
    );

    fireEvent.contextMenu(screen.getByText("Hello world"));
    fireEvent.click(screen.getByRole("menuitem", { name: /在下方插入/ }));

    expect(onInsertCue).toHaveBeenCalledWith("after", 1);
    expect(screen.getByLabelText("编辑第 2 条字幕")).toBeInTheDocument();

    fireEvent.keyDown(screen.getByLabelText("编辑第 2 条字幕"), { key: "Escape" });
    fireEvent.contextMenu(screen.getByText("Second line"));
    fireEvent.click(screen.getByRole("menuitem", { name: /删除字幕/ }));
    expect(onDeleteCue).toHaveBeenCalledWith(2);
  });

  it("悬停行内操作按钮可插入与删除", () => {
    const onInsertCue = vi.fn();
    const onDeleteCue = vi.fn();
    render(
      <CueTable
        cues={CUES}
        modified={[]}
        issuesByCue={new Map()}
        onCommitText={vi.fn()}
        onInsertCue={onInsertCue}
        onDeleteCue={onDeleteCue}
        totalCues={CUES.length}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "在第 1 条下方插入" }));
    expect(onInsertCue).toHaveBeenCalledWith("after", 1);

    fireEvent.click(screen.getByRole("button", { name: "删除第 2 条字幕" }));
    expect(onDeleteCue).toHaveBeenCalledWith(2);
  });

  it("autoEditIndex 让指定新条自动进入文本编辑态", () => {
    render(
      <CueTable
        cues={CUES}
        modified={[]}
        issuesByCue={new Map()}
        onCommitText={vi.fn()}
        autoEditIndex={2}
        onAutoEditConsumed={vi.fn()}
        totalCues={CUES.length}
      />,
    );

    expect(screen.getByRole("textbox", { name: "编辑第 2 条字幕" })).toHaveValue(
      "Second line",
    );
  });
});
