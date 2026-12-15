import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../ipc/commands", () => ({
  loadSettings: vi.fn(),
  saveSettings: vi.fn(),
  loadSubtitleFile: vi.fn(),
  saveSubtitleFile: vi.fn(),
  listDictionaries: vi.fn(),
  downloadDictionary: vi.fn(),
  spellcheckCues: vi.fn(),
  addIgnoredWord: vi.fn(),
  startAiReview: vi.fn(),
  cancelAiReview: vi.fn(),
}));

import * as ipc from "../ipc/commands";
import type {
  DictionaryInfoDto,
  ReviewProgressPayload,
  ReviewSuggestionDto,
  SpellcheckIssueDto,
  SubtitleCueDto,
} from "../ipc/types";
import { DEFAULT_SETTINGS, useSettings } from "./useSettings";
import { ASS_OVERWRITE_MESSAGE, useProof } from "./useProof";

const CUES: SubtitleCueDto[] = [
  { index: 1, start_ms: 0, end_ms: 1_000, text: "teh cat" },
  { index: 2, start_ms: 1_000, end_ms: 2_000, text: "Hello world" },
];

function issue(patch: Partial<SpellcheckIssueDto> = {}): SpellcheckIssueDto {
  return {
    cue_index: 1,
    word: "teh",
    start_char: 0,
    end_char: 3,
    suggestions: ["the"],
    ...patch,
  };
}

function dictionary(patch: Partial<DictionaryInfoDto> = {}): DictionaryInfoDto {
  return {
    code: "en_US",
    name: "英语（美国）",
    installed: true,
    word_count: 1000,
    file_size_bytes: 4096,
    ...patch,
  };
}

async function openAbc() {
  vi.mocked(ipc.loadSubtitleFile).mockResolvedValue({
    path: "/subs/a.srt",
    cues: CUES,
  });
  expect(await useProof.getState().openFile("/subs/a.srt")).toBe(true);
}

beforeEach(() => {
  vi.clearAllMocks();
  useProof.setState(useProof.getInitialState(), true);
  useSettings.setState({
    settings: DEFAULT_SETTINGS,
    loaded: true,
    saving: false,
    error: undefined,
  });
});

describe("useProof 打开与编辑", () => {
  it("打开字幕文件后重置文档状态", async () => {
    await openAbc();
    const state = useProof.getState();
    expect(ipc.loadSubtitleFile).toHaveBeenCalledWith("/subs/a.srt");
    expect(state.filePath).toBe("/subs/a.srt");
    expect(state.cues).toEqual(CUES);
    expect(state.dirty).toBe(false);
    expect(state.undo).toEqual([]);
    expect(state.modified).toEqual([]);
    expect(state.opening).toBe(false);
  });

  it("记录字幕文档绑定的预览视频路径，关闭文档后清空", async () => {
    vi.mocked(ipc.loadSubtitleFile).mockResolvedValue({
      path: "/subs/a.srt",
      cues: CUES,
    });
    await useProof
      .getState()
      .openFile("/subs/a.srt", { videoPath: "/videos/ep1.mkv" });
    expect(useProof.getState().videoPath).toBe("/videos/ep1.mkv");

    useProof.getState().closeFile();
    expect(useProof.getState().videoPath).toBeUndefined();
  });

  it("有识别结果时默认开启画面字幕对照，关闭文档后重置", async () => {
    await openAbc();
    expect(useProof.getState().comparisonEnabled).toBe(true);
    expect(useProof.getState().viewerIndex).toBeUndefined();

    useProof.getState().setViewerIndex(2);
    useProof.getState().setComparisonEnabled(false);
    expect(useProof.getState().viewerIndex).toBe(2);
    expect(useProof.getState().comparisonEnabled).toBe(false);

    useProof.getState().closeFile();
    expect(useProof.getState().viewerIndex).toBeUndefined();
    expect(useProof.getState().comparisonEnabled).toBe(false);
  });

  it("打开失败时保留可读错误并返回 false", async () => {
    vi.mocked(ipc.loadSubtitleFile).mockRejectedValue({
      message: "读取字幕失败",
      hint: "请检查文件权限",
    });
    const ok = await useProof.getState().openFile("/subs/bad.srt");
    expect(ok).toBe(false);
    expect(useProof.getState().error).toBe("读取字幕失败（请检查文件权限）");
    expect(useProof.getState().filePath).toBeUndefined();
  });

  it("编辑字幕标记脏状态与修改行，撤销按 LIFO 回滚", async () => {
    await openAbc();
    useProof.setState({ spellIssues: [issue()] });

    useProof.getState().setCueText(1, "the cat");
    useProof.getState().setCueText(2, "Hello there");
    let state = useProof.getState();
    expect(state.dirty).toBe(true);
    expect(state.modified).toEqual([1, 2]);
    expect(state.undo).toHaveLength(2);
    expect(state.cues[0].text).toBe("the cat");
    expect(state.spellIssues).toEqual([]);

    useProof.getState().undoEdit();
    state = useProof.getState();
    expect(state.cues.map((cue) => cue.text)).toEqual(["the cat", "Hello world"]);
    expect(state.modified).toEqual([1]);
    expect(state.spellIssues).toHaveLength(0);

    useProof.getState().undoEdit();
    state = useProof.getState();
    expect(state.cues.map((cue) => cue.text)).toEqual(["teh cat", "Hello world"]);
    expect(state.modified).toEqual([]);
    expect(state.dirty).toBe(false);
    expect(state.undo).toEqual([]);
    // 撤销回原始字幕时恢复被编辑清除的拼写问题。
    expect(state.spellIssues).toHaveLength(1);
  });

  it("相同文本或未知 cue 不产生撤销帧，编辑后清掉该行拼写问题", async () => {
    await openAbc();
    useProof.setState({ spellIssues: [issue(), issue({ cue_index: 2, word: "wrld" })] });

    useProof.getState().setCueText(1, "teh cat");
    useProof.getState().setCueText(9, "missing");
    expect(useProof.getState().undo).toEqual([]);
    expect(useProof.getState().spellIssues).toHaveLength(2);

    useProof.getState().setCueText(1, "the cat");
    expect(useProof.getState().spellIssues.map((item) => item.cue_index)).toEqual([2]);
  });
});

describe("useProof 新增、删除与时间轴编辑", () => {
  it("updateCueTime 校验合法区间、进入撤销栈并可回滚", async () => {
    await openAbc();
    const before = useProof.getState();

    expect(useProof.getState().updateCueTime(2, 2_000, 1_000)).toBe(false);
    expect(useProof.getState().updateCueTime(9, 0, 1_000)).toBe(false);
    expect(useProof.getState().undo).toHaveLength(0);

    expect(useProof.getState().updateCueTime(1, 250, 1_250)).toBe(true);
    let state = useProof.getState();
    expect(state.cues[0]).toEqual({
      index: 1,
      start_ms: 250,
      end_ms: 1_250,
      text: "teh cat",
    });
    expect(state.dirty).toBe(true);
    expect(state.modified).toEqual([1]);
    expect(state.revision).toBe(before.revision + 1);
    expect(state.undo).toHaveLength(1);

    useProof.getState().undoEdit();
    state = useProof.getState();
    expect(state.cues).toEqual(CUES);
    expect(state.modified).toEqual([]);
    expect(state.dirty).toBe(false);
  });

  it("after 插入按上下条空档推算时间，并同步重映射编号与问题/建议", async () => {
    await openAbc();
    useProof.setState({
      modified: [1, 2],
      spellIssues: [issue(), issue({ cue_index: 2, word: "wrld" })],
      review: {
        ...useProof.getState().review,
        suggestions: [
          {
            id: "sug-1",
            cue_index: 1,
            category: "other",
            before: "teh",
            after: "the",
          },
          {
            id: "sug-2",
            cue_index: 2,
            category: "other",
            before: "Hello",
            after: "Hi",
          },
        ],
      },
      selectedIndex: 1,
      viewerIndex: 1,
    });

    const newIndex = useProof.getState().insertCue({ mode: "after", anchorIndex: 1 });
    const state = useProof.getState();

    expect(newIndex).toBe(2);
    expect(state.cues.map((cue) => cue.index)).toEqual([1, 2, 3]);
    expect(state.cues[1]).toMatchObject({
      index: 2,
      start_ms: 1_000,
      end_ms: 2_500,
      text: "",
    });
    expect(state.modified).toEqual([1, 3]);
    expect(state.spellIssues.map((item) => item.cue_index)).toEqual([1, 3]);
    expect(state.review.suggestions.map((item) => item.cue_index)).toEqual([1, 3]);
    expect(state.selectedIndex).toBe(2);
    expect(state.viewerIndex).toBe(2);
    expect(state.dirty).toBe(true);
    expect(state.undo).toHaveLength(1);

    useProof.getState().undoEdit();
    expect(useProof.getState().cues).toEqual(CUES);
    expect(useProof.getState().modified).toEqual([1, 2]);
  });

  it("before 首条从 0 开始时兜底为合法区间", async () => {
    await openAbc();
    const newIndex = useProof.getState().insertCue({ mode: "before", anchorIndex: 1 });
    const state = useProof.getState();

    expect(newIndex).toBe(1);
    expect(state.cues.map((cue) => cue.index)).toEqual([1, 2, 3]);
    expect(state.cues[0]).toMatchObject({ start_ms: 0, end_ms: 1_500 });
  });

  it("atTime 按开始时间升序插入并选中新条", async () => {
    await openAbc();
    const newIndex = useProof.getState().insertCue({ mode: "atTime", currentMs: 500 });
    const state = useProof.getState();

    expect(newIndex).toBe(2);
    expect(state.cues.map((cue) => cue.index)).toEqual([1, 2, 3]);
    expect(state.cues[1]).toMatchObject({ start_ms: 500, end_ms: 2_500 });
    expect(state.selectedIndex).toBe(2);
    expect(state.viewerIndex).toBe(2);
  });

  it("deleteCue 删除后连续重编号，选择态移到邻近条并可撤销", async () => {
    await openAbc();
    useProof.setState({
      modified: [1, 2],
      spellIssues: [issue(), issue({ cue_index: 2, word: "wrld" })],
      review: {
        ...useProof.getState().review,
        suggestions: [
          {
            id: "sug-1",
            cue_index: 1,
            category: "other",
            before: "teh",
            after: "the",
          },
          {
            id: "sug-2",
            cue_index: 2,
            category: "other",
            before: "Hello",
            after: "Hi",
          },
        ],
      },
      selectedIndex: 1,
      viewerIndex: 1,
    });

    expect(useProof.getState().deleteCue(9)).toBe(false);
    expect(useProof.getState().deleteCue(1)).toBe(true);
    let state = useProof.getState();
    expect(state.cues).toEqual([
      { index: 1, start_ms: 1_000, end_ms: 2_000, text: "Hello world" },
    ]);
    expect(state.modified).toEqual([1]);
    expect(state.spellIssues.map((item) => item.cue_index)).toEqual([1]);
    expect(state.review.suggestions.map((item) => item.cue_index)).toEqual([1]);
    expect(state.selectedIndex).toBe(1);
    expect(state.viewerIndex).toBe(1);
    expect(state.dirty).toBe(true);
    expect(state.undo).toHaveLength(1);

    useProof.getState().undoEdit();
    state = useProof.getState();
    expect(state.cues).toEqual(CUES);
    expect(state.modified).toEqual([1, 2]);

    // 全部删空后选择态回落为 undefined。
    useProof.getState().deleteCue(1);
    useProof.getState().deleteCue(1);
    state = useProof.getState();
    expect(state.cues).toEqual([]);
    expect(state.selectedIndex).toBeUndefined();
    expect(state.viewerIndex).toBeUndefined();
  });
});

describe("useProof 保存与导出", () => {
  it("保存写回原路径并按扩展名选择格式，成功后清空修改态", async () => {
    await openAbc();
    useProof.getState().setCueText(1, "the cat");
    const edited = useProof.getState().cues;
    vi.mocked(ipc.saveSubtitleFile).mockResolvedValue({
      path: "/subs/a.srt",
      cue_count: 2,
    });

    expect(await useProof.getState().save()).toBe(true);
    expect(ipc.saveSubtitleFile).toHaveBeenCalledWith({
      path: "/subs/a.srt",
      format: "srt",
      cues: edited,
    });
    const state = useProof.getState();
    expect(state.dirty).toBe(false);
    expect(state.modified).toEqual([]);
    expect(state.undo).toEqual([]);
    expect(state.saving).toBe(false);
  });

  it("另存为 VTT 可写入 BOM 并更新当前文件路径", async () => {
    await openAbc();
    useProof.getState().setCueText(1, "the cat");
    vi.mocked(ipc.saveSubtitleFile).mockResolvedValue({
      path: "/subs/out.vtt",
      cue_count: 2,
    });

    expect(await useProof.getState().saveAs("/subs/out.vtt", "vtt", { bom: true })).toBe(true);
    expect(ipc.saveSubtitleFile).toHaveBeenCalledWith({
      path: "/subs/out.vtt",
      format: "vtt",
      cues: useProof.getState().cues,
      bom: true,
    });
    expect(useProof.getState().filePath).toBe("/subs/out.vtt");
  });

  it("保存失败时保留脏状态并记录错误", async () => {
    await openAbc();
    useProof.getState().setCueText(1, "the cat");
    vi.mocked(ipc.saveSubtitleFile).mockRejectedValue({ message: "磁盘只读" });

    expect(await useProof.getState().save()).toBe(false);
    expect(useProof.getState().dirty).toBe(true);
    expect(useProof.getState().error).toBe("磁盘只读");
  });

  it("未打开文件时保存直接返回 false", async () => {
    expect(await useProof.getState().save()).toBe(false);
    expect(ipc.saveSubtitleFile).not.toHaveBeenCalled();
  });
});

describe("useProof 词典与拼写检查", () => {
  it("加载词典后优先保留已安装的当前语言，否则回退第一本已安装词典", async () => {
    vi.mocked(ipc.listDictionaries).mockResolvedValue({
      install_dir: "/data/dictionaries",
      dictionaries: [
        dictionary({ code: "en_US", installed: false, word_count: undefined }),
        dictionary({ code: "fr_FR", name: "法语", installed: true }),
      ],
    });

    await useProof.getState().loadDictionaries();
    expect(useProof.getState().dictionaryDir).toBe("/data/dictionaries");
    expect(useProof.getState().dictionaries).toHaveLength(2);
    expect(useProof.getState().langCode).toBe("fr_FR");
    expect(useProof.getState().dictionariesLoading).toBe(false);
  });

  it("下载词典成功后刷新列表并切到该语言", async () => {
    vi.mocked(ipc.downloadDictionary).mockResolvedValue({
      code: "de_DE",
      path: "/data/dictionaries/de_DE.dic",
      word_count: 20,
      file_size_bytes: 100,
    });
    vi.mocked(ipc.listDictionaries).mockResolvedValue({
      install_dir: "/data/dictionaries",
      dictionaries: [dictionary({ code: "de_DE", name: "德语", installed: true })],
    });

    expect(await useProof.getState().downloadDictionary("de_DE")).toBe(true);
    expect(ipc.downloadDictionary).toHaveBeenCalledWith("de_DE");
    expect(useProof.getState().langCode).toBe("de_DE");
    expect(ipc.listDictionaries).toHaveBeenCalledOnce();
  });

  it("拼写检查透传语言与字幕并保存问题列表", async () => {
    await openAbc();
    useProof.getState().setLangCode("fr_FR");
    const issues = [issue(), issue({ cue_index: 2, word: "wrld" })];
    vi.mocked(ipc.spellcheckCues).mockResolvedValue({ issues });

    await useProof.getState().runSpellcheck();
    expect(ipc.spellcheckCues).toHaveBeenCalledWith({
      lang_code: "fr_FR",
      cues: CUES,
    });
    expect(useProof.getState().spellIssues).toEqual(issues);
    expect(useProof.getState().spellChecked).toBe(true);
    expect(useProof.getState().spellchecking).toBe(false);
  });

  it("拼写检查失败清空问题并保留错误提示", async () => {
    await openAbc();
    vi.mocked(ipc.spellcheckCues).mockRejectedValue({
      message: "词典 fr_FR 尚未安装",
      hint: "先下载词典",
    });

    await useProof.getState().runSpellcheck();
    const state = useProof.getState();
    expect(state.spellChecked).toBe(false);
    expect(state.spellIssues).toEqual([]);
    expect(state.spellError).toBe("词典 fr_FR 尚未安装（先下载词典）");
  });

  it("替换问题候选词会更新字幕、移除问题并进入撤销栈", async () => {
    await openAbc();
    const target = issue();
    useProof.setState({ spellIssues: [target] });

    useProof.getState().replaceIssue(target, "the");
    const state = useProof.getState();
    expect(state.cues[0].text).toBe("the cat");
    expect(state.spellIssues).toEqual([]);
    expect(state.dirty).toBe(true);
    expect(state.modified).toEqual([1]);
    expect(state.undo).toHaveLength(1);
  });

  it("忽略单词调用后端并大小写不敏感地移出问题列表", async () => {
    await openAbc();
    const keep = issue({ cue_index: 2, word: "wrld" });
    useProof.setState({ spellIssues: [issue({ word: "Teh" }), keep] });
    vi.mocked(ipc.addIgnoredWord).mockResolvedValue(null);

    expect(await useProof.getState().ignoreWord("teh")).toBe(true);
    expect(ipc.addIgnoredWord).toHaveBeenCalledWith("teh");
    expect(useProof.getState().spellIssues).toEqual([keep]);
  });

  it("忽略单词失败时保留问题并提示错误", async () => {
    await openAbc();
    const target = issue();
    useProof.setState({ spellIssues: [target] });
    vi.mocked(ipc.addIgnoredWord).mockRejectedValue({ message: "写入失败" });

    expect(await useProof.getState().ignoreWord("teh")).toBe(false);
    expect(useProof.getState().spellIssues).toEqual([target]);
    expect(useProof.getState().spellError).toBe("写入失败");
  });
});

describe("useProof AI 审阅状态（3B-2b 预留）", () => {
  const suggestion: ReviewSuggestionDto = {
    id: "s-1",
    cue_index: 1,
    category: "spelling",
    before: "teh",
    after: "the",
  };

  function progress(patch: Partial<ReviewProgressPayload> = {}): ReviewProgressPayload {
    return {
      review_id: "review-1",
      batch_index: 1,
      total_batches: 3,
      suggestions: [suggestion],
      tokens: 120,
      prompt_tokens: 100,
      completion_tokens: 20,
      done: false,
      cancelled: false,
      ...patch,
    };
  }

  it("启动审阅透传选项并记录 review_id", async () => {
    await openAbc();
    vi.mocked(ipc.startAiReview).mockResolvedValue({
      review_id: "review-1",
      total_batches: 3,
    });

    expect(
      await useProof.getState().startReview({ batchSize: 10, language: "en" }),
    ).toBe(true);
    expect(ipc.startAiReview).toHaveBeenCalledWith({
      cues: CUES,
      batch_size: 10,
      concurrency: 6,
      language: "en",
    });
    expect(useProof.getState().review).toMatchObject({
      reviewId: "review-1",
      totalBatches: 3,
      reviewing: true,
    });
  });

  it("默认每批条数与并发请求数跟随设置", async () => {
    useSettings.setState({
      settings: {
        ...DEFAULT_SETTINGS,
        review_concurrency: 9,
        review_batch_size: 35,
      },
      loaded: true,
    });
    await openAbc();
    vi.mocked(ipc.startAiReview).mockResolvedValue({
      review_id: "review-settings",
      total_batches: 1,
    });

    await useProof.getState().startReview();
    expect(ipc.startAiReview).toHaveBeenCalledWith({
      cues: CUES,
      batch_size: 35,
      concurrency: 9,
    });
  });

  it("进度事件按 id 去重合并并更新 token 与批次", async () => {
    await openAbc();
    vi.mocked(ipc.startAiReview).mockResolvedValue({
      review_id: "review-1",
      total_batches: 3,
    });
    await useProof.getState().startReview();

    useProof.getState().applyReviewProgress(progress());
    useProof.getState().applyReviewProgress(
      progress({
        batch_index: 2,
        tokens: 200,
        prompt_tokens: 160,
        completion_tokens: 40,
        suggestions: [suggestion, { ...suggestion, id: "s-2", cue_index: 2 }],
        done: true,
      }),
    );

    const review = useProof.getState().review;
    expect(review.batchIndex).toBe(2);
    expect(review.totalBatches).toBe(3);
    expect(review.tokens).toBe(200);
    expect(review.promptTokens).toBe(160);
    expect(review.completionTokens).toBe(40);
    expect(review.suggestions.map((item) => item.id)).toEqual(["s-1", "s-2"]);
    expect(review.done).toBe(true);
    expect(review.reviewing).toBe(false);
  });

  it("应用建议修改字幕、清理建议，忽略建议只移除条目", async () => {
    await openAbc();
    vi.mocked(ipc.startAiReview).mockResolvedValue({
      review_id: "review-1",
      total_batches: 3,
    });
    await useProof.getState().startReview();
    useProof.getState().applyReviewProgress(progress());

    useProof.getState().applyReviewSuggestion(suggestion);
    expect(useProof.getState().cues[0].text).toBe("the cat");
    expect(useProof.getState().dirty).toBe(true);
    expect(useProof.getState().review.suggestions).toEqual([]);

    useProof.getState().applyReviewProgress(
      progress({ suggestions: [suggestion, { ...suggestion, id: "s-2" }], done: true }),
    );
    useProof.getState().dismissReviewSuggestion("s-2");
    expect(useProof.getState().review.suggestions.map((item) => item.id)).toEqual(["s-1"]);
  });

  it("取消审阅调用后端，重置清空全部审阅状态", async () => {
    await openAbc();
    vi.mocked(ipc.startAiReview).mockResolvedValue({
      review_id: "review-1",
      total_batches: 2,
    });
    await useProof.getState().startReview();
    vi.mocked(ipc.cancelAiReview).mockResolvedValue(true);

    await useProof.getState().cancelReview();
    expect(ipc.cancelAiReview).toHaveBeenCalledWith("review-1");

    useProof.getState().resetReview();
    expect(useProof.getState().review).toMatchObject({
      reviewId: undefined,
      reviewing: false,
      suggestions: [],
      done: false,
    });
  });

  it("记录完成/失败批次，失败重试保留已有建议并累加 Token", async () => {
    await openAbc();
    vi.mocked(ipc.startAiReview)
      .mockResolvedValueOnce({ review_id: "r-1", total_batches: 3 })
      .mockResolvedValueOnce({ review_id: "r-2", total_batches: 3 });

    await useProof.getState().startReview({
      profileId: "p-review",
      modelOverride: "gpt-4o",
      batchSize: 5,
      language: "中文",
    });
    expect(ipc.startAiReview).toHaveBeenLastCalledWith({
      cues: CUES,
      profile_id: "p-review",
      model_override: "gpt-4o",
      batch_size: 5,
      concurrency: 6,
      language: "中文",
    });

    useProof.getState().applyReviewProgress(
      progress({
        review_id: "r-1",
        batch_index: 0,
        total_batches: 3,
        suggestions: [suggestion],
        tokens: 100,
        prompt_tokens: 80,
        completion_tokens: 20,
      }),
    );
    useProof.getState().applyReviewProgress(
      progress({
        review_id: "r-1",
        batch_index: 1,
        total_batches: 3,
        suggestions: [],
        tokens: 100,
        prompt_tokens: 80,
        completion_tokens: 20,
        error: "HTTP 429 限流",
      }),
    );
    useProof.getState().applyReviewProgress(
      progress({
        review_id: "r-1",
        batch_index: 2,
        total_batches: 3,
        suggestions: [{ ...suggestion, id: "s-2", cue_index: 2, before: "Hello", after: "Hi" }],
        tokens: 220,
        prompt_tokens: 170,
        completion_tokens: 50,
        done: true,
      }),
    );

    let review = useProof.getState().review;
    expect(review.completedBatches).toEqual([0, 1, 2]);
    expect(review.failedBatches).toEqual([1]);
    expect(review.error).toBe("HTTP 429 限流");

    // 传入 batchIndices 重试失败批次，保留已有建议与参数。
    await useProof.getState().startReview({ batchIndices: [1] });
    expect(ipc.startAiReview).toHaveBeenLastCalledWith({
      cues: CUES,
      profile_id: "p-review",
      model_override: "gpt-4o",
      batch_size: 5,
      concurrency: 6,
      language: "中文",
      batch_indices: [1],
    });
    expect(useProof.getState().review.suggestions.map((item) => item.id)).toEqual(["s-1", "s-2"]);
    expect(useProof.getState().review.failedBatches).toEqual([]);

    useProof.getState().applyReviewProgress(
      progress({
        review_id: "r-2",
        batch_index: 1,
        total_batches: 3,
        suggestions: [{ ...suggestion, id: "s-3", cue_index: 2, before: "world", after: "World" }],
        tokens: 50,
        prompt_tokens: 40,
        completion_tokens: 10,
        done: true,
      }),
    );

    review = useProof.getState().review;
    expect(review.failedBatches).toEqual([]);
    expect(review.error).toBeUndefined();
    expect(review.tokens).toBe(270);
    expect(review.suggestions.map((item) => item.id)).toEqual(["s-1", "s-2", "s-3"]);
  });

  it("取消事件不计入已完成批次，且忽略过期 review_id", async () => {
    await openAbc();
    vi.mocked(ipc.startAiReview).mockResolvedValue({ review_id: "r-active", total_batches: 2 });
    await useProof.getState().startReview();

    // 过期事件被忽略。
    useProof.getState().applyReviewProgress(
      progress({ review_id: "r-stale", batch_index: 0, total_batches: 2 }),
    );
    expect(useProof.getState().review.suggestions).toEqual([]);

    useProof.getState().applyReviewProgress(
      progress({ review_id: "r-active", batch_index: 0, total_batches: 2, suggestions: [suggestion] }),
    );
    useProof.getState().applyReviewProgress(
      progress({
        review_id: "r-active",
        batch_index: 1,
        total_batches: 2,
        suggestions: [],
        done: true,
        cancelled: true,
      }),
    );

    const review = useProof.getState().review;
    expect(review.completedBatches).toEqual([0]);
    expect(review.cancelled).toBe(true);
    expect(review.reviewing).toBe(false);
  });

  it("批量应用所选修改合并为一步撤销，撤销可一键还原字幕与建议", async () => {
    await openAbc();
    vi.mocked(ipc.startAiReview).mockResolvedValue({ review_id: "r-1", total_batches: 1 });
    await useProof.getState().startReview();

    const s1: ReviewSuggestionDto = {
      id: "s-1",
      cue_index: 1,
      category: "spelling",
      before: "teh cat",
      after: "the cat",
    };
    const s2: ReviewSuggestionDto = {
      id: "s-2",
      cue_index: 2,
      category: "punctuation",
      before: "Hello world",
      after: "Hello, world!",
    };
    const s3: ReviewSuggestionDto = {
      id: "s-3",
      cue_index: 2,
      category: "casing",
      before: "world",
      after: "World",
    };

    useProof.getState().applyReviewProgress(
      progress({
        review_id: "r-1",
        batch_index: 0,
        total_batches: 1,
        suggestions: [s1, s2, s3],
        done: true,
      }),
    );

    const applied = useProof.getState().applyReviewSuggestions([s1, s2]);
    expect(applied).toBe(2);
    expect(useProof.getState().cues.map((c) => c.text)).toEqual(["the cat", "Hello, world!"]);
    expect(useProof.getState().undo).toHaveLength(1);
    expect(useProof.getState().modified).toEqual([1, 2]);
    expect(useProof.getState().review.suggestions.map((item) => item.id)).toEqual(["s-3"]);

    // 一步撤销还原全部字幕与建议。
    useProof.getState().undoEdit();
    expect(useProof.getState().cues.map((c) => c.text)).toEqual(["teh cat", "Hello world"]);
    expect(useProof.getState().dirty).toBe(false);
    expect(useProof.getState().modified).toEqual([]);
    expect(useProof.getState().review.suggestions.map((item) => item.id)).toEqual([
      "s-1",
      "s-2",
      "s-3",
    ]);
  });
});

describe("useProof 字幕增删与时间轴编辑", () => {
  const THREE: SubtitleCueDto[] = [
    { index: 1, start_ms: 0, end_ms: 1_000, text: "one" },
    { index: 2, start_ms: 2_000, end_ms: 3_000, text: "two" },
    { index: 3, start_ms: 4_000, end_ms: 5_000, text: "three" },
  ];

  async function openThree(cues: SubtitleCueDto[] = THREE) {
    vi.mocked(ipc.loadSubtitleFile).mockResolvedValue({
      path: "/subs/a.srt",
      cues,
    });
    expect(await useProof.getState().openFile("/subs/a.srt")).toBe(true);
  }

  function suggestion(cueIndex: number, id: string): ReviewSuggestionDto {
    return { id, cue_index: cueIndex, category: "other", before: "x", after: "y" };
  }

  it("在 #1 之后插入：按下一条起点推算区间并同步重映射所有序号", async () => {
    await openThree();
    useProof.setState({
      modified: [1, 2],
      selectedIndex: 1,
      viewerIndex: 2,
      spellIssues: [issue({ cue_index: 2 })],
      review: {
        ...useProof.getState().review,
        suggestions: [suggestion(1, "s-1"), suggestion(2, "s-2")],
      },
    });
    const revision = useProof.getState().revision;

    const newIndex = useProof.getState().insertCue({ mode: "after", anchorIndex: 1 });

    expect(newIndex).toBe(2);
    const state = useProof.getState();
    expect(state.cues.map((cue) => cue.index)).toEqual([1, 2, 3, 4]);
    expect(state.cues[1]).toMatchObject({ start_ms: 1_000, end_ms: 2_000, text: "" });
    expect(state.modified).toEqual([1, 3]);
    expect(state.spellIssues.map((item) => item.cue_index)).toEqual([3]);
    expect(state.review.suggestions.map((item) => [item.id, item.cue_index])).toEqual([
      ["s-1", 1],
      ["s-2", 3],
    ]);
    expect(state.selectedIndex).toBe(2);
    expect(state.viewerIndex).toBe(2);
    expect(state.dirty).toBe(true);
    expect(state.revision).toBe(revision + 1);
    expect(state.undo).toHaveLength(1);

    useProof.getState().undoEdit();
    const restored = useProof.getState();
    expect(restored.cues.map((cue) => [cue.index, cue.text])).toEqual([
      [1, "one"],
      [2, "two"],
      [3, "three"],
    ]);
    expect(restored.modified).toEqual([1, 2]);
    expect(restored.spellIssues.map((item) => item.cue_index)).toEqual([2]);
  });

  it("相邻字幕首尾相接时在 after 位置兜底 1500ms 时长", async () => {
    await openThree([
      { index: 1, start_ms: 0, end_ms: 2_000, text: "one" },
      { index: 2, start_ms: 2_000, end_ms: 3_000, text: "two" },
    ]);
    const newIndex = useProof.getState().insertCue({ mode: "after", anchorIndex: 1 });
    expect(newIndex).toBe(2);
    expect(useProof.getState().cues[1]).toMatchObject({
      start_ms: 2_000,
      end_ms: 3_500,
    });
  });

  it("在首条之前插入时若区间非法则兜底为 0 → 1500ms", async () => {
    await openThree();
    const newIndex = useProof.getState().insertCue({ mode: "before", anchorIndex: 1 });
    expect(newIndex).toBe(1);
    const state = useProof.getState();
    expect(state.cues.map((cue) => cue.index)).toEqual([1, 2, 3, 4]);
    expect(state.cues[0]).toMatchObject({ start_ms: 0, end_ms: 1_500 });
    // 原 #1 顺延为 #2。
    expect(state.cues[1]).toMatchObject({ index: 2, text: "one" });
  });

  it("在中间条之前插入时参考上一条结束时间", async () => {
    await openThree();
    const newIndex = useProof.getState().insertCue({ mode: "before", anchorIndex: 2 });
    expect(newIndex).toBe(2);
    expect(useProof.getState().cues[1]).toMatchObject({
      start_ms: 1_000,
      end_ms: 2_000,
    });
  });

  it("atTime 按起点升序插入，空列表时直接生成首条", async () => {
    await openThree([
      { index: 1, start_ms: 0, end_ms: 1_000, text: "one" },
      { index: 2, start_ms: 5_000, end_ms: 6_000, text: "two" },
    ]);
    const newIndex = useProof.getState().insertCue({ mode: "atTime", currentMs: 2_500.4 });
    expect(newIndex).toBe(2);
    expect(useProof.getState().cues[1]).toMatchObject({
      start_ms: 2_500,
      end_ms: 4_500,
    });

    useProof.setState({ cues: [], modified: [] });
    expect(useProof.getState().insertCue({ mode: "atTime", currentMs: 1_234 })).toBe(1);
    expect(useProof.getState().cues[0]).toMatchObject({
      index: 1,
      start_ms: 1_234,
      end_ms: 3_234,
    });
  });

  it("锚点缺失时不插入并返回 null", async () => {
    await openThree();
    expect(
      useProof.getState().insertCue({ mode: "after", anchorIndex: 99 }),
    ).toBeNull();
    expect(useProof.getState().cues).toHaveLength(3);
    expect(useProof.getState().undo).toEqual([]);
  });

  it("updateCueTime 校验合法区间并标记修改、进入撤销栈", async () => {
    await openThree();
    const revision = useProof.getState().revision;

    expect(useProof.getState().updateCueTime(2, 2_100, 3_200)).toBe(true);
    let state = useProof.getState();
    expect(state.cues[1]).toMatchObject({ start_ms: 2_100, end_ms: 3_200 });
    expect(state.dirty).toBe(true);
    expect(state.modified).toEqual([2]);
    expect(state.revision).toBe(revision + 1);
    expect(state.undo).toHaveLength(1);

    expect(useProof.getState().updateCueTime(2, 3_000, 3_000)).toBe(false);
    expect(useProof.getState().updateCueTime(2, 3_000, 2_000)).toBe(false);
    expect(useProof.getState().updateCueTime(2, -1, 1_000)).toBe(false);
    expect(useProof.getState().updateCueTime(2, 0, Number.POSITIVE_INFINITY)).toBe(false);
    expect(useProof.getState().updateCueTime(99, 0, 1_000)).toBe(false);
    state = useProof.getState();
    expect(state.cues[1]).toMatchObject({ start_ms: 2_100, end_ms: 3_200 });
    expect(state.undo).toHaveLength(1);
  });

  it("deleteCue 重排编号、同步问题/建议并把选中项移到邻近有效条", async () => {
    await openThree();
    useProof.setState({
      modified: [1, 2, 3],
      selectedIndex: 2,
      viewerIndex: 3,
      spellIssues: [issue({ cue_index: 2 }), issue({ cue_index: 3 })],
      review: {
        ...useProof.getState().review,
        suggestions: [suggestion(1, "s-1"), suggestion(3, "s-3")],
      },
    });

    expect(useProof.getState().deleteCue(2)).toBe(true);
    const state = useProof.getState();
    expect(state.cues.map((cue) => [cue.index, cue.text])).toEqual([
      [1, "one"],
      [2, "three"],
    ]);
    expect(state.modified).toEqual([1, 2]);
    expect(state.spellIssues.map((item) => item.cue_index)).toEqual([2]);
    expect(state.review.suggestions.map((item) => [item.id, item.cue_index])).toEqual([
      ["s-1", 1],
      ["s-3", 2],
    ]);
    // 删除当前选中条时选中项落到邻近有效条。
    expect(state.selectedIndex).toBe(2);
    expect(state.viewerIndex).toBe(2);
    expect(state.dirty).toBe(true);
    expect(state.undo).toHaveLength(1);

    useProof.getState().undoEdit();
    expect(useProof.getState().cues.map((cue) => cue.text)).toEqual(["one", "two", "three"]);
    expect(useProof.getState().modified).toEqual([1, 2, 3]);
    expect(useProof.getState().spellIssues.map((item) => item.cue_index)).toEqual([2, 3]);
  });

  it("删除唯一字幕清空选中态，未知序号返回 false", async () => {
    await openThree([{ index: 1, start_ms: 0, end_ms: 1_000, text: "only" }]);
    useProof.setState({ selectedIndex: 1, viewerIndex: 1 });

    expect(useProof.getState().deleteCue(9)).toBe(false);
    expect(useProof.getState().deleteCue(1)).toBe(true);
    const state = useProof.getState();
    expect(state.cues).toEqual([]);
    expect(state.selectedIndex).toBeUndefined();
    expect(state.viewerIndex).toBeUndefined();
  });
});

describe("useProof 生命周期与数据安全回归", () => {
  function progress(patch: Partial<ReviewProgressPayload> = {}): ReviewProgressPayload {
    return {
      review_id: "review-1",
      batch_index: 0,
      total_batches: 1,
      suggestions: [],
      tokens: 50,
      prompt_tokens: 40,
      completion_tokens: 10,
      done: false,
      cancelled: false,
      ...patch,
    };
  }

  it("切文档自动取消旧审阅、递增 docGen 并丢弃旧审阅事件", async () => {
    await openAbc();
    const initialDocGen = useProof.getState().docGen;
    vi.mocked(ipc.startAiReview).mockResolvedValue({
      review_id: "r-doc1",
      total_batches: 2,
    });
    vi.mocked(ipc.cancelAiReview).mockResolvedValue(true);

    await useProof.getState().startReview();
    expect(useProof.getState().review.reviewing).toBe(true);

    vi.mocked(ipc.loadSubtitleFile).mockResolvedValue({
      path: "/subs/b.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1000, text: "Doc B" }],
    });
    await useProof.getState().openFile("/subs/b.srt");

    expect(ipc.cancelAiReview).toHaveBeenCalledWith("r-doc1");
    expect(useProof.getState().docGen).toBe(initialDocGen + 1);
    expect(useProof.getState().review.reviewing).toBe(false);

    // 旧审阅的延迟事件不得污染新文档。
    useProof.getState().applyReviewProgress(
      progress({
        review_id: "r-doc1",
        suggestions: [{ id: "old", cue_index: 1, category: "other", before: "x", after: "y" }],
      }),
    );
    expect(useProof.getState().review.suggestions).toEqual([]);
  });

  it("启动等待期间缓存匹配 review_id，且返回时不反转已 done 的终态并阻止并发启动", async () => {
    await openAbc();
    let resolveStart!: (v: { review_id: string; total_batches: number }) => void;
    vi.mocked(ipc.startAiReview).mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveStart = resolve;
        }),
    );

    const startPromise = useProof.getState().startReview();
    // 禁止重复并发启动。
    expect(await useProof.getState().startReview()).toBe(false);
    expect(ipc.startAiReview).toHaveBeenCalledTimes(1);

    // 启动等待期间同时到达旧任务事件与本任务已 done 事件。
    useProof.getState().applyReviewProgress(
      progress({
        review_id: "r-stale",
        suggestions: [{ id: "stale", cue_index: 1, category: "other", before: "teh", after: "x" }],
      }),
    );
    useProof.getState().applyReviewProgress(
      progress({
        review_id: "r-new",
        batch_index: 0,
        total_batches: 1,
        suggestions: [{ id: "ok", cue_index: 1, category: "spelling", before: "teh", after: "the" }],
        done: true,
      }),
    );

    resolveStart({ review_id: "r-new", total_batches: 1 });
    expect(await startPromise).toBe(true);

    const review = useProof.getState().review;
    expect(review.reviewId).toBe("r-new");
    expect(review.done).toBe(true);
    expect(review.reviewing).toBe(false);
    expect(review.suggestions.map((s) => s.id)).toEqual(["ok"]);
  });

  it("保存期间继续编辑时不清除 dirty，跨文档响应丢弃且禁止并发保存", async () => {
    await openAbc();
    useProof.getState().setCueText(1, "edit 1");

    let resolveSave!: (v: { path: string; cue_count: number }) => void;
    vi.mocked(ipc.saveSubtitleFile).mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveSave = resolve;
        }),
    );

    const savePromise = useProof.getState().save();
    // saving 期间阻止重复并发保存。
    expect(await useProof.getState().save()).toBe(false);
    expect(ipc.saveSubtitleFile).toHaveBeenCalledTimes(1);

    // 保存过程中又做了一次编辑，revision 递增。
    useProof.getState().setCueText(2, "edit 2");
    resolveSave({ path: "/subs/a.srt", cue_count: 2 });
    expect(await savePromise).toBe(true);

    expect(useProof.getState().saving).toBe(false);
    expect(useProof.getState().dirty).toBe(true);
    expect(useProof.getState().modified).toEqual([1, 2]);

    // 跨文档保存响应直接丢弃，不污染新文档。
    let resolveCrossSave!: (v: { path: string; cue_count: number }) => void;
    vi.mocked(ipc.saveSubtitleFile).mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveCrossSave = resolve;
        }),
    );
    const crossSave = useProof.getState().save();
    vi.mocked(ipc.loadSubtitleFile).mockResolvedValue({
      path: "/subs/c.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1000, text: "Doc C" }],
    });
    await useProof.getState().openFile("/subs/c.srt");
    useProof.getState().setCueText(1, "Doc C edited");
    resolveCrossSave({ path: "/subs/a.srt", cue_count: 2 });
    expect(await crossSave).toBe(false);
    expect(useProof.getState().filePath).toBe("/subs/c.srt");
    expect(useProof.getState().dirty).toBe(true);
  });

  it("拼写检查过期响应丢弃，原词不匹配时拒绝替换并提示重检", async () => {
    await openAbc();
    let resolveSpell!: (v: { issues: SpellcheckIssueDto[] }) => void;
    vi.mocked(ipc.spellcheckCues).mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveSpell = resolve;
        }),
    );

    const spellPromise = useProof.getState().runSpellcheck();
    // 期间编辑字幕导致 revision 变化。
    useProof.getState().setCueText(1, "the cat");
    resolveSpell({ issues: [issue()] });
    await spellPromise;

    expect(useProof.getState().spellIssues).toEqual([]);
    expect(useProof.getState().spellChecked).toBe(false);

    // 伪造过期 issue 尝试替换，原词不匹配被拒绝。
    const staleIssue = issue({ word: "teh", start_char: 0, end_char: 3 });
    useProof.setState({ spellIssues: [staleIssue] });
    expect(useProof.getState().replaceIssue(staleIssue, "the")).toBe(false);
    expect(useProof.getState().cues[0].text).toBe("the cat");
    expect(useProof.getState().spellError).toMatch(/重新运行拼写检查/);
  });

  it("重试失败批次锁定原始 batchSize 并为重试批次更新 baselineTexts", async () => {
    await openAbc();
    // 扩充到 12 条字幕，使用每批 5 条得到 3 个批次（batch 1 = 第 6~10 条）。
    useProof.setState({
      cues: Array.from({ length: 12 }, (_, i) => ({
        index: i + 1,
        start_ms: i * 1_000,
        end_ms: (i + 1) * 1_000,
        text: `line ${i + 1}`,
      })),
    });
    vi.mocked(ipc.startAiReview)
      .mockResolvedValueOnce({ review_id: "r-1", total_batches: 3 })
      .mockResolvedValueOnce({ review_id: "r-2", total_batches: 3 });

    await useProof.getState().startReview({ batchSize: 5 });
    useProof.getState().applyReviewProgress(
      progress({ review_id: "r-1", batch_index: 0, total_batches: 3 }),
    );
    useProof.getState().applyReviewProgress(
      progress({
        review_id: "r-1",
        batch_index: 1,
        total_batches: 3,
        error: "HTTP 500",
        done: true,
      }),
    );

    // 重试前手动修改第 7 条字幕（属于 batch 1）。
    useProof.getState().setCueText(7, "Hello wrld");

    // 即便传入不同的 batchSize，也必须锁定原始 batchSize=5。
    await useProof.getState().startReview({ batchIndices: [1], batchSize: 50 });
    expect(ipc.startAiReview).toHaveBeenLastCalledWith(
      expect.objectContaining({
        batch_size: 5,
        concurrency: 6,
        batch_indices: [1],
      }),
    );
    expect(useProof.getState().review.baselineTexts?.[7]).toBe("Hello wrld");
    expect(useProof.getState().review.baselineTexts?.[6]).toBe("line 6");
  });

  it("ASS 原文件禁止直接原位保存", async () => {
    vi.mocked(ipc.loadSubtitleFile).mockResolvedValue({
      path: "/subs/movie.ass",
      cues: CUES,
    });
    await useProof.getState().openFile("/subs/movie.ass");
    useProof.getState().setCueText(1, "the cat");

    expect(await useProof.getState().save()).toBe(false);
    expect(ipc.saveSubtitleFile).not.toHaveBeenCalled();
    expect(useProof.getState().error).toBe(ASS_OVERWRITE_MESSAGE);
    expect(useProof.getState().dirty).toBe(true);
  });

  it("openFile 携带 onlyIfUnchanged 守卫时，异步读取期间若发生编辑或行内编辑则放弃自动覆盖", async () => {
    await openAbc();
    const guard = {
      docGen: useProof.getState().docGen,
      revision: useProof.getState().revision,
    };

    let resolveNext!: (v: { path: string; cues: SubtitleCueDto[] }) => void;
    vi.mocked(ipc.loadSubtitleFile).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveNext = resolve;
        }),
    );

    const autoOpen = useProof
      .getState()
      .openFile("/subs/b.srt", { onlyIfUnchanged: guard });
    // 异步加载期间用户修改了当前文档。
    useProof.getState().setCueText(1, "edited during auto load");
    resolveNext({
      path: "/subs/b.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1_000, text: "B" }],
    });

    expect(await autoOpen).toBe(false);
    expect(useProof.getState().filePath).toBe("/subs/a.srt");
    expect(useProof.getState().cues[0].text).toBe("edited during auto load");
    expect(useProof.getState().dirty).toBe(true);
    expect(useProof.getState().opening).toBe(false);
    expect(useProof.getState().error).toBeUndefined();
  });

  it("openFile 携带 onlyIfUnchanged 守卫时，若出现活跃行内草稿或文档已切换则跳过提交", async () => {
    await openAbc();
    const guard = {
      docGen: useProof.getState().docGen,
      revision: useProof.getState().revision,
    };

    let resolveNext!: (v: { path: string; cues: SubtitleCueDto[] }) => void;
    vi.mocked(ipc.loadSubtitleFile).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveNext = resolve;
        }),
    );

    const autoOpen = useProof
      .getState()
      .openFile("/subs/b.srt", { onlyIfUnchanged: guard });
    // 尚未回车提交，但已进入行内编辑草稿态。
    useProof.getState().setInlineEditing(true);
    resolveNext({
      path: "/subs/b.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1_000, text: "B" }],
    });

    expect(await autoOpen).toBe(false);
    expect(useProof.getState().filePath).toBe("/subs/a.srt");
    expect(useProof.getState().inlineEditing).toBe(true);

    // 取消行内编辑且文档未变时，自动加载正常生效。
    useProof.getState().setInlineEditing(false);
    vi.mocked(ipc.loadSubtitleFile).mockResolvedValueOnce({
      path: "/subs/b.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1_000, text: "B" }],
    });
    expect(
      await useProof.getState().openFile("/subs/b.srt", { onlyIfUnchanged: guard }),
    ).toBe(true);
    expect(useProof.getState().filePath).toBe("/subs/b.srt");
  });
});

describe("useProof 一键繁体转简体", () => {
  it("转换全部繁体字幕后推入撤销栈，undo 一步还原", () => {
    useProof.setState({
      ...useProof.getInitialState(),
      filePath: "/subs/tw.srt",
      cues: [
        { index: 1, start_ms: 0, end_ms: 1_000, text: "{\\an8}<i>我們</i>" },
        { index: 2, start_ms: 1_000, end_ms: 2_000, text: "韓國女性富豪" },
        { index: 3, start_ms: 2_000, end_ms: 3_000, text: "Hello world" },
      ],
    });

    const changed = useProof.getState().convertAllToSimplified();
    let state = useProof.getState();
    expect(changed).toBe(2);
    expect(state.cues.map((cue) => cue.text)).toEqual([
      "{\\an8}<i>我们</i>",
      "韩国女性富豪",
      "Hello world",
    ]);
    expect(state.dirty).toBe(true);
    expect(state.undo).toHaveLength(1);
    expect(state.undo[0].dirty).toBe(false);

    useProof.getState().undoEdit();
    state = useProof.getState();
    expect(state.cues.map((cue) => cue.text)).toEqual([
      "{\\an8}<i>我們</i>",
      "韓國女性富豪",
      "Hello world",
    ]);
    expect(state.dirty).toBe(false);
    expect(state.undo).toHaveLength(0);
  });

  it("已是简体时不写历史栈也不改变 dirty", () => {
    useProof.setState({
      ...useProof.getInitialState(),
      filePath: "/subs/cn.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1_000, text: "我们已经是简体" }],
      dirty: false,
    });

    expect(useProof.getState().convertAllToSimplified()).toBe(0);
    const state = useProof.getState();
    expect(state.undo).toHaveLength(0);
    expect(state.dirty).toBe(false);
  });
});
