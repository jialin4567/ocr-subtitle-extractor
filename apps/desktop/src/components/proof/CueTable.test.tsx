import { createRef } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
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
});
