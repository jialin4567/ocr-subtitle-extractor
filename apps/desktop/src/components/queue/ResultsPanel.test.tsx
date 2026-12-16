import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../ipc/commands", () => ({
  isTauriRuntime: () => false,
  loadSubtitleFile: vi.fn(),
  saveSubtitleFile: vi.fn(),
  listDictionaries: vi.fn(),
  downloadDictionary: vi.fn(),
  spellcheckCues: vi.fn(),
  addIgnoredWord: vi.fn(),
  startAiReview: vi.fn(),
  cancelAiReview: vi.fn(),
}));

import type { SubtitleCueDto } from "../../ipc/types";
import { useProof } from "../../store/useProof";
import { useToastStore } from "../../store/useToast";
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

  it("组件卸载时同步清理 inlineEditing 状态，并自动提交未保存的文本/时间草稿", () => {
    const { unmount } = render(<ResultsPanel />);
    fireEvent.doubleClick(screen.getByRole("button", { name: "第 2 条字幕" }));
    fireEvent.change(screen.getByLabelText("编辑第 2 条字幕"), {
      target: { value: "卸载前未回车提交的文本" },
    });
    expect(useProof.getState().inlineEditing).toBe(true);
    expect(useProof.getState().dirty).toBe(false);

    unmount();
    expect(useProof.getState().inlineEditing).toBe(false);
    expect(useProof.getState().cues[1].text).toBe("卸载前未回车提交的文本");
    expect(useProof.getState().dirty).toBe(true);

    // 时间轴编辑草稿在组件卸载时同样自动提交（非法时间不写入）。
    seed();
    const second = render(<ResultsPanel />);
    fireEvent.click(screen.getByRole("button", { name: "第 2 条时间轴" }));
    fireEvent.change(screen.getByLabelText("编辑第 2 条开始时间"), {
      target: { value: "00:00:03,800" },
    });
    expect(useProof.getState().inlineEditing).toBe(true);

    second.unmount();
    expect(useProof.getState().inlineEditing).toBe(false);
    expect(useProof.getState().cues[1].start_ms).toBe(3_800);
    expect(useProof.getState().dirty).toBe(true);
  });

  it("新增字幕后自动进入文本编辑并选中该条", () => {
    render(<ResultsPanel />);

    fireEvent.click(screen.getByRole("button", { name: "新增" }));

    const state = useProof.getState();
    expect(state.cues).toHaveLength(3);
    expect(state.cues[0].index).toBe(1);
    expect(state.viewerIndex).toBe(1);
    expect(state.dirty).toBe(true);

    const editor = screen.getByLabelText("编辑第 1 条字幕");
    fireEvent.change(editor, { target: { value: "补录字幕" } });
    fireEvent.keyDown(editor, { key: "Enter" });
    expect(useProof.getState().cues[0].text).toBe("补录字幕");
  });

  it("撤销按钮恢复新增前的字幕并退出行内编辑", () => {
    render(<ResultsPanel />);
    fireEvent.click(screen.getByRole("button", { name: "新增" }));
    expect(useProof.getState().cues).toHaveLength(3);

    fireEvent.click(screen.getByRole("button", { name: /^撤销/ }));

    expect(useProof.getState().cues).toEqual(CUES);
    expect(screen.queryByLabelText("编辑第 1 条字幕")).not.toBeInTheDocument();
  });

  it("右键菜单支持上方插入、编辑时间轴与删除字幕", () => {
    render(<ResultsPanel />);

    fireEvent.contextMenu(screen.getByRole("button", { name: "第 1 条字幕" }));
    fireEvent.click(screen.getByRole("menuitem", { name: /在上方插入/ }));
    expect(useProof.getState().cues).toHaveLength(3);
    expect(useProof.getState().cues[0]).toMatchObject({ start_ms: 0, end_ms: 1_000 });
    expect(screen.getByLabelText("编辑第 1 条字幕")).toBeInTheDocument();

    fireEvent.keyDown(screen.getByLabelText("编辑第 1 条字幕"), { key: "Escape" });

    fireEvent.contextMenu(screen.getByRole("button", { name: "第 2 条字幕" }));
    fireEvent.click(screen.getByRole("menuitem", { name: /编辑时间轴/ }));
    expect(screen.getByLabelText("编辑第 2 条开始时间")).toBeInTheDocument();
    fireEvent.keyDown(screen.getByLabelText("编辑第 2 条开始时间"), { key: "Escape" });

    fireEvent.contextMenu(screen.getByRole("button", { name: "第 1 条字幕" }));
    fireEvent.click(screen.getByRole("menuitem", { name: /删除字幕/ }));
    expect(useProof.getState().cues).toHaveLength(2);
    expect(useProof.getState().cues[0].index).toBe(1);
  });

  it("行内时间轴编辑校验格式与区间，合法后写回文档", () => {
    render(<ResultsPanel />);

    fireEvent.click(screen.getByRole("button", { name: "第 2 条时间轴" }));
    const start = screen.getByLabelText("编辑第 2 条开始时间");
    const end = screen.getByLabelText("编辑第 2 条结束时间");

    fireEvent.change(start, { target: { value: "bad" } });
    fireEvent.keyDown(start, { key: "Enter" });
    expect(screen.getByRole("alert")).toHaveTextContent("时间格式不正确");
    expect(useProof.getState().cues[1].start_ms).toBe(4_000);

    fireEvent.change(start, { target: { value: "00:00:03,500" } });
    fireEvent.change(end, { target: { value: "00:00:04,000" } });
    fireEvent.keyDown(end, { key: "Enter" });

    expect(useProof.getState().cues[1]).toMatchObject({
      start_ms: 3_500,
      end_ms: 4_000,
    });
    expect(useProof.getState().dirty).toBe(true);
    expect(useProof.getState().modified).toEqual([2]);
  });

  it("时间轴编辑器可将起止时间设为当前预览帧", () => {
    render(<ResultsPanel currentMs={2_500} />);

    fireEvent.click(screen.getByRole("button", { name: "第 1 条时间轴" }));
    fireEvent.click(
      screen.getByRole("button", { name: "将第 1 条开始时间设为当前帧" }),
    );
    expect(screen.getByLabelText("编辑第 1 条开始时间")).toHaveValue("00:00:02,500");

    fireEvent.keyDown(screen.getByLabelText("编辑第 1 条结束时间"), { key: "Enter" });
    expect(useProof.getState().cues[0]).toMatchObject({
      start_ms: 2_500,
      end_ms: 3_000,
    });
  });

  it("非输入态按 Delete 删除当前选中的字幕条", () => {
    render(<ResultsPanel />);
    fireEvent.click(screen.getByRole("button", { name: "第 2 条字幕" }));
    expect(useProof.getState().viewerIndex).toBe(2);

    fireEvent.keyDown(window, { key: "Delete" });

    expect(useProof.getState().cues).toEqual([CUES[0]]);
    expect(useProof.getState().dirty).toBe(true);
  });

  it("无未保存修改时点击清空直接关闭当前字幕", () => {
    render(<ResultsPanel />);

    fireEvent.click(screen.getByRole("button", { name: "清空" }));

    const state = useProof.getState();
    expect(state.filePath).toBeUndefined();
    expect(state.videoPath).toBeUndefined();
    expect(state.cues).toEqual([]);
    expect(screen.getByText("还没有识别结果")).toBeInTheDocument();
  });

  it("有未保存修改时取消清空保留文档，不保存后关闭", async () => {
    useProof.setState({ dirty: true, modified: [1] });
    render(<ResultsPanel />);

    fireEvent.click(screen.getByRole("button", { name: "清空" }));
    expect(await screen.findByText("有未保存的字幕修改")).toBeInTheDocument();
    expect(screen.getByText(/关闭并清空前是否保存/)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    expect(useProof.getState().filePath).toBe("/videos/movie.srt");

    fireEvent.click(screen.getByRole("button", { name: "清空" }));
    fireEvent.click(screen.getByRole("button", { name: "不保存" }));
    expect(useProof.getState().filePath).toBeUndefined();
    expect(screen.getByText("还没有识别结果")).toBeInTheDocument();
  });

  it("点击「繁→简」转换全部繁体字幕、提示成功并支持撤销还原", () => {
    useToastStore.setState({ items: [] });
    useProof.setState({
      ...useProof.getInitialState(),
      filePath: "/videos/movie.srt",
      cues: [
        { index: 1, start_ms: 1_000, end_ms: 3_000, text: "{\\an2}我們" },
        { index: 2, start_ms: 4_000, end_ms: 5_000, text: "韓國女性富豪" },
      ],
      comparisonEnabled: true,
    });
    render(<ResultsPanel />);

    const button = screen.getByRole("button", { name: "繁→简" });
    expect(button).toHaveAttribute(
      "title",
      "将当前字幕中的繁体中文一键转为简体（支持撤销）",
    );
    fireEvent.click(button);

    expect(useProof.getState().cues.map((cue) => cue.text)).toEqual([
      "{\\an2}我们",
      "韩国女性富豪",
    ]);
    expect(useProof.getState().dirty).toBe(true);
    expect(useToastStore.getState().items).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          kind: "success",
          message: "已将 2 条繁体字幕转为简体",
          details: "可点击撤销恢复",
        }),
      ]),
    );

    fireEvent.click(screen.getByRole("button", { name: /^撤销/ }));
    expect(useProof.getState().cues.map((cue) => cue.text)).toEqual([
      "{\\an2}我們",
      "韓國女性富豪",
    ]);
  });

  it("当前字幕已是简体时点击「繁→简」仅提示无需转换", () => {
    useToastStore.setState({ items: [] });
    render(<ResultsPanel />);

    fireEvent.click(screen.getByRole("button", { name: "繁→简" }));

    expect(useProof.getState().undo).toHaveLength(0);
    expect(useToastStore.getState().items).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          kind: "info",
          message: "当前字幕已是简体，无需转换",
        }),
      ]),
    );
  });

  it("无字幕条目时禁用「繁→简」按钮", () => {
    useProof.setState({ ...useProof.getInitialState(), filePath: "/videos/empty.srt", cues: [] });
    render(<ResultsPanel />);

    expect(screen.getByRole("button", { name: "繁→简" })).toBeDisabled();
  });

  it("清空按钮先用草稿内容触发未保存确认", async () => {
    render(<ResultsPanel />);

    fireEvent.doubleClick(screen.getByRole("button", { name: "第 2 条字幕" }));
    fireEvent.change(screen.getByLabelText("编辑第 2 条字幕"), {
      target: { value: "未提交草稿" },
    });
    expect(useProof.getState().dirty).toBe(false);

    fireEvent.click(screen.getByRole("button", { name: "清空" }));

    expect(await screen.findByText("有未保存的字幕修改")).toBeInTheDocument();
    expect(useProof.getState().cues[1].text).toBe("未提交草稿");
    expect(useProof.getState().dirty).toBe(true);
  });
});
