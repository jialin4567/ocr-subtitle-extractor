import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: vi.fn(),
  save: vi.fn(),
}));

const mockState = vi.hoisted(() => ({ tauri: false }));

vi.mock("../../ipc/commands", () => ({
  isTauriRuntime: () => mockState.tauri,
  loadSubtitleFile: vi.fn(),
  saveSubtitleFile: vi.fn(),
  listDictionaries: vi.fn(),
  downloadDictionary: vi.fn(),
  spellcheckCues: vi.fn(),
  addIgnoredWord: vi.fn(),
  startAiReview: vi.fn(),
  cancelAiReview: vi.fn(),
}));

vi.mock("../../ipc/events", () => ({
  subscribeReviewProgress: vi.fn().mockResolvedValue(() => {}),
}));

import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import * as ipc from "../../ipc/commands";
import type { SubtitleCueDto, TaskDto } from "../../ipc/types";
import { DEFAULT_SETTINGS } from "../../store/useSettings";
import { ASS_OVERWRITE_MESSAGE, useProof, type ReviewState } from "../../store/useProof";
import { useQueue } from "../../store/useQueue";
import { useToastStore } from "../../store/useToast";
import { ProofWorkbench } from "./ProofWorkbench";

const cues: SubtitleCueDto[] = [
  { index: 1, start_ms: 0, end_ms: 1000, text: "Hello world" },
  { index: 2, start_ms: 1000, end_ms: 2000, text: "Second line" },
];

const emptyReview: ReviewState = {
  reviewing: false,
  suggestions: [],
  batchIndex: 0,
  totalBatches: 0,
  tokens: 0,
  promptTokens: 0,
  completionTokens: 0,
  cancelled: false,
  done: false,
};

function resetProof(patch: Partial<ReturnType<typeof useProof.getState>> = {}) {
  useProof.setState({
    filePath: undefined,
    cues: [],
    dirty: false,
    opening: false,
    saving: false,
    undo: [],
    modified: [],
    search: "",
    onlyModified: false,
    onlyIssues: false,
    dictionaries: [],
    dictionaryDir: undefined,
    langCode: "en_US",
    dictionariesLoading: false,
    downloadingCode: undefined,
    spellIssues: [],
    spellchecking: false,
    spellChecked: false,
    spellError: undefined,
    review: { ...emptyReview },
    error: undefined,
    ...patch,
  });
}

function task(patch: Partial<TaskDto> = {}): TaskDto {
  return {
    task_id: "movie-1",
    path: "/videos/movie.mkv",
    name: "movie.mkv",
    status: "done",
    task_dir: "/tasks/movie-1",
    primary_alignment: "an2",
    secondary_alignment: "an8",
    primary_wrap: { prefix: "", suffix: "" },
    secondary_wrap: { prefix: "", suffix: "" },
    run: DEFAULT_SETTINGS.run,
    export: DEFAULT_SETTINGS.export,
    progress: {
      frames_extracted: 10,
      frames_kept: 8,
      batches_done: 1,
      batches_total: 1,
      tokens: 10,
      prompt_tokens: 8,
      completion_tokens: 2,
    },
    resumable: false,
    srt_path: "/videos/movie.srt",
    subtitle_count: 2,
    ...patch,
  };
}

describe("ProofWorkbench", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockState.tauri = false;
    useToastStore.setState({ items: [] });
    vi.mocked(ipc.loadSubtitleFile).mockResolvedValue({
      path: "/videos/movie.srt",
      cues,
    });
    vi.mocked(ipc.saveSubtitleFile).mockResolvedValue({
      path: "/videos/movie.srt",
      cue_count: cues.length,
    });
    useQueue.setState({ tasks: [] });
    resetProof();
  });

  afterEach(() => {
    cleanup();
  });

  it("空态展示打开按钮与最近完成任务的快捷入口", async () => {
    useQueue.setState({ tasks: [task()] });
    render(<ProofWorkbench />);

    expect(
      screen.getByRole("button", { name: "打开字幕文件（.srt / .ass / .vtt）" }),
    ).toBeInTheDocument();
    expect(screen.getByText("movie.mkv")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /movie\.mkv/ }));
    await waitFor(() => expect(useProof.getState().filePath).toBe("/videos/movie.srt"));
    expect(ipc.loadSubtitleFile).toHaveBeenCalledWith("/videos/movie.srt");
  });

  it("点击字幕文本进入多行编辑，失焦提交", async () => {
    resetProof({ filePath: "/videos/movie.srt", cues });
    render(<ProofWorkbench />);

    expect(screen.getByText(/Hello world/)).toBeInTheDocument();
    fireEvent.click(screen.getAllByTitle("点击编辑字幕文本")[0]);
    const editor = screen.getByLabelText("编辑第 1 条字幕");
    fireEvent.change(editor, { target: { value: "Hello\nworld" } });
    fireEvent.blur(editor);

    expect(useProof.getState().cues[0].text).toBe("Hello\nworld");
    expect(useProof.getState().dirty).toBe(true);
  });

  it("保存写回原文件并清除修改圆点", async () => {
    resetProof({
      filePath: "/videos/movie.srt",
      cues: [{ ...cues[0], text: "Changed" }],
      dirty: true,
      modified: [1],
    });
    render(<ProofWorkbench />);

    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(useProof.getState().dirty).toBe(false));
    expect(ipc.saveSubtitleFile).toHaveBeenCalledWith(
      expect.objectContaining({ path: "/videos/movie.srt", format: "srt" }),
    );
  });

  it("搜索与筛选栏按关键词过滤表格行", () => {
    resetProof({ filePath: "/videos/movie.srt", cues });
    render(<ProofWorkbench />);

    fireEvent.change(screen.getByLabelText("搜索字幕文本或序号"), {
      target: { value: "second" },
    });

    expect(screen.getByText(/Second line/)).toBeInTheDocument();
    expect(screen.queryByText(/Hello world/)).not.toBeInTheDocument();
  });

  it("AI 审阅批量应用后可通过工具栏「撤销」一步还原", () => {
    resetProof({
      filePath: "/videos/movie.srt",
      cues,
      review: {
        ...emptyReview,
        reviewId: "rev-1",
        totalBatches: 1,
        done: true,
        suggestions: [
          {
            id: "sug-1",
            cue_index: 1,
            category: "punctuation",
            before: "Hello world",
            after: "Hello, world!",
          },
          {
            id: "sug-2",
            cue_index: 2,
            category: "other",
            before: "Second line",
            after: "Second line.",
          },
        ],
      },
    });
    render(<ProofWorkbench />);

    fireEvent.click(screen.getByRole("tab", { name: /AI 审阅/ }));
    fireEvent.click(screen.getByRole("button", { name: "全选" }));
    fireEvent.click(screen.getByRole("button", { name: "应用所选修改" }));

    expect(useProof.getState().cues.map((c) => c.text)).toEqual([
      "Hello, world!",
      "Second line.",
    ]);
    expect(useProof.getState().dirty).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: "撤销" }));
    expect(useProof.getState().cues.map((c) => c.text)).toEqual([
      "Hello world",
      "Second line",
    ]);
    expect(useProof.getState().dirty).toBe(false);
  });

  it("在编辑框输入后不失焦直接按 Ctrl+S 或点保存时一并提交并保存最新内容", async () => {
    resetProof({ filePath: "/videos/movie.srt", cues });
    render(<ProofWorkbench />);

    fireEvent.click(screen.getAllByTitle("点击编辑字幕文本")[0]);
    const editor = screen.getByLabelText("编辑第 1 条字幕");
    fireEvent.change(editor, { target: { value: "Edited without blur" } });

    fireEvent.keyDown(editor, { key: "s", ctrlKey: true });

    await waitFor(() =>
      expect(ipc.saveSubtitleFile).toHaveBeenCalledWith(
        expect.objectContaining({
          path: "/videos/movie.srt",
          cues: expect.arrayContaining([
            expect.objectContaining({ index: 1, text: "Edited without blur" }),
          ]),
        }),
      ),
    );
    await waitFor(() => expect(useProof.getState().dirty).toBe(false));
  });

  it("打开 .ass 文件点击保存时提示并自动引导另存为，禁止原位覆盖", async () => {
    mockState.tauri = true;
    vi.mocked(saveDialog).mockResolvedValue("/videos/movie.edited.ass");
    vi.mocked(ipc.saveSubtitleFile).mockResolvedValue({
      path: "/videos/movie.edited.ass",
      cue_count: cues.length,
    });
    resetProof({ filePath: "/videos/movie.ass", cues, dirty: true, modified: [1] });
    render(<ProofWorkbench />);

    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(saveDialog).toHaveBeenCalled());
    expect(useToastStore.getState().items.some((t) => t.message === ASS_OVERWRITE_MESSAGE)).toBe(
      true,
    );
    expect(ipc.saveSubtitleFile).toHaveBeenCalledWith(
      expect.objectContaining({ path: "/videos/movie.edited.ass", format: "ass" }),
    );
    expect(useProof.getState().filePath).toBe("/videos/movie.edited.ass");
  });

  it("工具栏「新增字幕」在选中行后插入并自动进入文本编辑", () => {
    resetProof({ filePath: "/videos/movie.srt", cues, selectedIndex: 1 });
    render(<ProofWorkbench />);

    fireEvent.click(screen.getByRole("button", { name: "新增字幕" }));

    const state = useProof.getState();
    expect(state.cues.map((cue) => cue.index)).toEqual([1, 2, 3]);
    expect(state.cues[1]).toMatchObject({ start_ms: 1_000, end_ms: 2_500 });
    expect(state.selectedIndex).toBe(2);
    expect(state.dirty).toBe(true);
    expect(screen.getByLabelText("编辑第 2 条字幕")).toHaveValue("");
  });

  it("工具栏「新增字幕」先提交并关闭行内草稿，避免重新编号后草稿错位", () => {
    resetProof({ filePath: "/videos/movie.srt", cues, selectedIndex: 2 });
    render(<ProofWorkbench />);

    fireEvent.click(screen.getByText("Hello world"));
    fireEvent.change(screen.getByRole("textbox", { name: "编辑第 1 条字幕" }), {
      target: { value: "Hello committed draft" },
    });

    fireEvent.click(screen.getByRole("button", { name: "新增字幕" }));

    expect(useProof.getState().cues[0].text).toBe("Hello committed draft");
    expect(
      screen.queryByRole("textbox", { name: "编辑第 1 条字幕" }),
    ).not.toBeInTheDocument();
    expect(useProof.getState().cues.map((cue) => cue.index)).toEqual([1, 2, 3]);
    expect(screen.getByLabelText("编辑第 2 条字幕")).toHaveValue("");
  });

  it("有未保存修改时打开新字幕弹窗确认，保存失败中止切换", async () => {
    mockState.tauri = true;
    vi.mocked(openDialog).mockResolvedValue("/videos/next.srt");
    vi.mocked(ipc.saveSubtitleFile).mockRejectedValueOnce({ message: "磁盘已满" });
    resetProof({ filePath: "/videos/movie.srt", cues, dirty: true, modified: [1] });
    render(<ProofWorkbench />);

    fireEvent.click(screen.getByRole("button", { name: "打开" }));
    expect(await screen.findByText("有未保存的字幕修改")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "保存并继续" }));
    await waitFor(() => expect(ipc.saveSubtitleFile).toHaveBeenCalledTimes(1));
    expect(ipc.loadSubtitleFile).not.toHaveBeenCalled();
    expect(useProof.getState().filePath).toBe("/videos/movie.srt");

    // 取消可关闭弹窗不切换；不保存则直接切换。
    fireEvent.click(screen.getByRole("button", { name: "不保存" }));
    await waitFor(() => expect(ipc.loadSubtitleFile).toHaveBeenCalledWith("/videos/next.srt"));
  });

  it("无未保存修改时点击清空直接关闭字幕并清除视频绑定", () => {
    resetProof({
      filePath: "/videos/movie.srt",
      videoPath: "/videos/movie.mkv",
      cues,
      comparisonEnabled: true,
    });
    render(<ProofWorkbench />);

    fireEvent.click(screen.getByRole("button", { name: "清空" }));

    const state = useProof.getState();
    expect(state.filePath).toBeUndefined();
    expect(state.videoPath).toBeUndefined();
    expect(state.cues).toEqual([]);
    expect(state.comparisonEnabled).toBe(false);
    expect(screen.queryByText(/Hello world/)).not.toBeInTheDocument();
    expect(screen.getByText("字幕校对")).toBeInTheDocument();
  });

  it("有未保存修改时清空需确认，取消保留当前字幕", async () => {
    resetProof({ filePath: "/videos/movie.srt", cues, dirty: true, modified: [1] });
    render(<ProofWorkbench />);

    fireEvent.click(screen.getByRole("button", { name: "清空" }));
    expect(await screen.findByText("有未保存的字幕修改")).toBeInTheDocument();
    expect(screen.getByText(/关闭并清空前是否保存/)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    expect(useProof.getState().filePath).toBe("/videos/movie.srt");
    expect(useProof.getState().cues).toEqual(cues);

    // 再次确认并选择「不保存」后关闭。
    fireEvent.click(screen.getByRole("button", { name: "清空" }));
    fireEvent.click(screen.getByRole("button", { name: "不保存" }));
    expect(useProof.getState().filePath).toBeUndefined();
    expect(useProof.getState().cues).toEqual([]);
  });

  it("工具栏「繁→简」转换全部繁体字幕并可通过「撤销」一步还原", () => {
    resetProof({
      filePath: "/videos/movie.srt",
      cues: [
        { index: 1, start_ms: 0, end_ms: 1000, text: "{\\an8}<i>我們</i>" },
        { index: 2, start_ms: 1000, end_ms: 2000, text: "美麗動人" },
      ],
    });
    render(<ProofWorkbench />);

    const button = screen.getByRole("button", { name: "繁→简" });
    expect(button).toHaveAttribute(
      "title",
      "将当前字幕中的繁体中文一键转为简体（支持撤销）",
    );
    fireEvent.click(button);

    expect(useProof.getState().cues.map((cue) => cue.text)).toEqual([
      "{\\an8}<i>我们</i>",
      "美丽动人",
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

    fireEvent.click(screen.getByRole("button", { name: "撤销" }));
    expect(useProof.getState().cues.map((cue) => cue.text)).toEqual([
      "{\\an8}<i>我們</i>",
      "美麗動人",
    ]);
    expect(useProof.getState().dirty).toBe(false);
  });

  it("工具栏「繁→简」对已简体字幕不修改并可提示无需转换", () => {
    resetProof({
      filePath: "/videos/movie.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1000, text: "我们已经是简体" }],
    });
    render(<ProofWorkbench />);

    fireEvent.click(screen.getByRole("button", { name: "繁→简" }));

    expect(useProof.getState().undo).toHaveLength(0);
    expect(useProof.getState().dirty).toBe(false);
    expect(useToastStore.getState().items).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          kind: "info",
          message: "当前字幕已是简体，无需转换",
        }),
      ]),
    );
  });

  it("有未保存修改时选择保存并清空，先写回再关闭文档", async () => {
    resetProof({ filePath: "/videos/movie.srt", cues, dirty: true, modified: [1] });
    render(<ProofWorkbench />);

    fireEvent.click(screen.getByRole("button", { name: "清空" }));
    fireEvent.click(await screen.findByRole("button", { name: "保存并继续" }));

    await waitFor(() => expect(ipc.saveSubtitleFile).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(useProof.getState().filePath).toBeUndefined());
    expect(useProof.getState().cues).toEqual([]);
  });
});
