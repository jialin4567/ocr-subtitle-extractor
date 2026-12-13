import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { SubtitleCueDto } from "../../ipc/types";
import { useProof } from "../../store/useProof";
import { ResultsPanel } from "./ResultsPanel";

const CUES: SubtitleCueDto[] = [
  { index: 1, start_ms: 1_000, end_ms: 3_000, text: "{\\an2}第一句" },
  { index: 2, start_ms: 4_000, end_ms: 4_200, text: "Second line" },
];

function seed() {
  useProof.setState(
    {
      ...useProof.getInitialState(),
      filePath: "/videos/movie.srt",
      cues: CUES,
      comparisonEnabled: true,
      viewerIndex: undefined,
    },
    true,
  );
}

describe("ResultsPanel 识别结果对照", () => {
  beforeEach(seed);
  afterEach(cleanup);

  it("列出全部字幕条并剥离 ASS 位置标签", () => {
    render(<ResultsPanel />);

    expect(screen.getByText("#1")).toBeInTheDocument();
    expect(screen.getByText("#2")).toBeInTheDocument();
    expect(screen.getByText("第一句")).toBeInTheDocument();
    expect(screen.getByText("Second line")).toBeInTheDocument();
    expect(screen.getByText("00:00:01,000 --> 00:00:03,000")).toBeInTheDocument();
  });

  it("单击字幕行触发跳帧回调并高亮选中行", () => {
    const onSeekCue = vi.fn();
    render(<ResultsPanel onSeekCue={onSeekCue} />);

    const row = screen.getByRole("button", { name: "第 2 条字幕" });
    fireEvent.click(row);

    expect(onSeekCue).toHaveBeenCalledWith(CUES[1]);
    expect(row).toHaveAttribute("aria-pressed", "true");
    expect(useProof.getState().viewerIndex).toBe(2);
  });

  it("导出 SRT 为主操作、保存为次操作，深度校对为可点击卡片入口", () => {
    const onDeepProofread = vi.fn();
    render(<ResultsPanel onDeepProofread={onDeepProofread} />);

    const exportButton = screen.getByRole("button", { name: "导出 SRT" });
    const saveButton = screen.getByRole("button", { name: "保存" });
    expect(exportButton.className).not.toBe(saveButton.className);

    fireEvent.click(screen.getByRole("button", { name: /深度校对（词典 \/ AI 审阅）/ }));
    expect(onDeepProofread).toHaveBeenCalledTimes(1);
  });

  it("双击字幕行进入行内编辑，回车提交到共享 useProof 文档", () => {
    render(<ResultsPanel />);

    fireEvent.doubleClick(screen.getByRole("button", { name: "第 2 条字幕" }));
    const editor = screen.getByLabelText("编辑第 2 条字幕");
    expect(editor).toHaveValue("Second line");

    fireEvent.change(editor, { target: { value: "Edited line" } });
    fireEvent.keyDown(editor, { key: "Enter" });

    expect(useProof.getState().cues[1].text).toBe("Edited line");
    expect(useProof.getState().dirty).toBe(true);
    expect(screen.getByText("Edited line")).toBeInTheDocument();
  });

  it("没有加载字幕时展示空态与入口提示", () => {
    useProof.setState({ filePath: undefined, cues: [] });
    render(<ResultsPanel />);
    expect(screen.getByText("还没有识别结果")).toBeInTheDocument();
    expect(screen.getByText(/任务卡片点击「对照」或「校对」/)).toBeInTheDocument();
  });

  it("中文输入法组合态（isComposing / keyCode 229）按回车不触发提交", () => {
    render(<ResultsPanel />);

    fireEvent.doubleClick(screen.getByRole("button", { name: "第 1 条字幕" }));
    const editor = screen.getByLabelText("编辑第 1 条字幕");
    fireEvent.change(editor, { target: { value: "拼音选词中" } });

    fireEvent.keyDown(editor, { key: "Enter", isComposing: true });
    expect(screen.getByLabelText("编辑第 1 条字幕")).toBeInTheDocument();
    expect(useProof.getState().cues[0].text).toBe("{\\an2}第一句");
    expect(useProof.getState().inlineEditing).toBe(true);

    fireEvent.keyDown(editor, { key: "Enter", keyCode: 229 });
    expect(screen.getByLabelText("编辑第 1 条字幕")).toBeInTheDocument();
    expect(useProof.getState().cues[0].text).toBe("{\\an2}第一句");

    fireEvent.keyDown(editor, { key: "Enter" });
    expect(useProof.getState().cues[0].text).toBe("拼音选词中");
    expect(useProof.getState().inlineEditing).toBe(false);
  });

  it("切换字幕文档时立即重置行内编辑草稿，绝不串写到新文档同序号行", () => {
    render(<ResultsPanel />);

    fireEvent.doubleClick(screen.getByRole("button", { name: "第 1 条字幕" }));
    const editor = screen.getByLabelText("编辑第 1 条字幕");
    fireEvent.change(editor, { target: { value: "旧文档未提交草稿" } });
    expect(useProof.getState().inlineEditing).toBe(true);

    // 切到另一份字幕文档（同序号 #1 存在不同文本）。
    act(() => {
      useProof.setState({
        docGen: 1,
        filePath: "/videos/other.srt",
        cues: [{ index: 1, start_ms: 0, end_ms: 2_000, text: "新文档第一句" }],
        dirty: false,
        viewerIndex: undefined,
        inlineEditing: false,
      });
    });

    // 若旧编辑器卸载前仍触发了 blur，也绝不能把旧草稿写入新文档。
    fireEvent.blur(editor);

    expect(screen.queryByLabelText("编辑第 1 条字幕")).not.toBeInTheDocument();
    expect(screen.getByText("新文档第一句")).toBeInTheDocument();
    expect(useProof.getState().cues[0].text).toBe("新文档第一句");
    expect(useProof.getState().dirty).toBe(false);
    expect(useProof.getState().inlineEditing).toBe(false);
  });

  it("组件卸载时同步清理 inlineEditing 状态", () => {
    const { unmount } = render(<ResultsPanel />);
    fireEvent.doubleClick(screen.getByRole("button", { name: "第 2 条字幕" }));
    expect(useProof.getState().inlineEditing).toBe(true);

    unmount();
    expect(useProof.getState().inlineEditing).toBe(false);
  });
});
