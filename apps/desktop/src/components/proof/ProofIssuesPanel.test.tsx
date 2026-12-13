import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../ipc/commands", () => ({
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

import * as ipc from "../../ipc/commands";
import type {
  ProviderProfileDto,
  ReviewSuggestionDto,
  SpellcheckIssueDto,
  SubtitleCueDto,
} from "../../ipc/types";
import { useProof } from "../../store/useProof";
import { DEFAULT_SETTINGS, useSettings } from "../../store/useSettings";
import { ProofIssuesPanel } from "./ProofIssuesPanel";

const CUES: SubtitleCueDto[] = [
  { index: 1, start_ms: 0, end_ms: 1_000, text: "teh cat" },
  { index: 2, start_ms: 1_000, end_ms: 2_000, text: "Hello wrld" },
  { index: 3, start_ms: 2_000, end_ms: 3_000, text: "i am fine" },
];

function profile(id: string, name: string, model: string): ProviderProfileDto {
  return {
    id,
    name,
    api: { ...DEFAULT_SETTINGS.api, base_url: "https://example.com/v1", api_key: "sk-1", model },
    currency: "CNY",
  };
}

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

function suggestion(patch: Partial<ReviewSuggestionDto> = {}): ReviewSuggestionDto {
  return {
    id: "s-1",
    cue_index: 2,
    category: "spelling",
    before: "Hello wrld",
    after: "Hello world",
    reason: "疑似拼写错误",
    ...patch,
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  useProof.setState(useProof.getInitialState(), true);
  useSettings.setState({
    settings: { ...DEFAULT_SETTINGS },
    loaded: false,
    saving: false,
    error: undefined,
  });
  useProof.setState({
    filePath: "/subs/a.srt",
    cues: CUES,
    spellChecked: true,
    spellIssues: [issue(), issue({ cue_index: 2, word: "wrld", start_char: 6, end_char: 10 })],
  });
});

afterEach(cleanup);

describe("ProofIssuesPanel 拼写检查", () => {
  it("列出问题并一键替换候选词，随后问题消失", () => {
    render(<ProofIssuesPanel onManageDictionaries={vi.fn()} />);

    expect(screen.getByText("teh")).toBeInTheDocument();
    fireEvent.click(screen.getAllByRole("button", { name: "the" })[0]);

    expect(useProof.getState().cues[0].text).toBe("the cat");
    expect(useProof.getState().spellIssues).toHaveLength(1);
    expect(screen.queryByText("teh")).not.toBeInTheDocument();
  });

  it("忽略此词调用后端并移出问题列表", async () => {
    vi.mocked(ipc.addIgnoredWord).mockResolvedValue(null);
    render(<ProofIssuesPanel onManageDictionaries={vi.fn()} />);

    const ignoreButtons = screen.getAllByRole("button", { name: "忽略此词" });
    fireEvent.click(ignoreButtons[0]);
    await waitFor(() => expect(ipc.addIgnoredWord).toHaveBeenCalledWith("teh"));
    await waitFor(() =>
      expect(useProof.getState().spellIssues.map((item) => item.word)).toEqual(["wrld"]),
    );
  });

  it("词典管理按钮回传给工作台", () => {
    const onManage = vi.fn();
    render(<ProofIssuesPanel onManageDictionaries={onManage} />);
    fireEvent.click(screen.getByRole("button", { name: "词典管理" }));
    expect(onManage).toHaveBeenCalledOnce();
  });

  it("无问题且已检查时显示空结果提示", () => {
    useProof.setState({ spellIssues: [] });
    render(<ProofIssuesPanel onManageDictionaries={vi.fn()} />);
    expect(screen.getByText("未发现拼写问题。")).toBeInTheDocument();
  });
});

describe("ProofIssuesPanel AI 审阅完整交互", () => {
  it("每批条数默认跟随设置，用户手动改过后不再被设置覆盖", async () => {
    useSettings.setState({
      settings: { ...DEFAULT_SETTINGS, review_batch_size: 42 },
      loaded: false,
    });
    render(<ProofIssuesPanel onManageDictionaries={vi.fn()} />);
    fireEvent.click(screen.getByRole("tab", { name: /AI 审阅/ }));

    const input = screen.getByLabelText("每批条数") as HTMLInputElement;
    expect(input.value).toBe("42");

    act(() => {
      useSettings.setState({
        settings: { ...DEFAULT_SETTINGS, review_batch_size: 55 },
        loaded: false,
      });
    });
    await waitFor(() => expect(input.value).toBe("55"));

    fireEvent.change(input, { target: { value: "15" } });
    act(() => {
      useSettings.setState({
        settings: { ...DEFAULT_SETTINGS, review_batch_size: 80 },
        loaded: false,
      });
    });
    expect(input.value).toBe("15");
  });

  it("控制栏默认选中 active_review_profile_id 并透传审阅参数，运行中展示停止按钮与进度", async () => {
    useSettings.setState({
      settings: {
        ...DEFAULT_SETTINGS,
        profiles: [profile("p-ocr", "OCR 档", "qwen-vl"), profile("p-rev", "审阅档", "gpt-4.1")],
        active_ocr_profile_id: "p-ocr",
        active_review_profile_id: "p-rev",
      },
      loaded: false,
    });
    vi.mocked(ipc.startAiReview).mockResolvedValue({
      review_id: "review-1",
      total_batches: 3,
    });
    vi.mocked(ipc.cancelAiReview).mockResolvedValue(true);

    render(<ProofIssuesPanel onManageDictionaries={vi.fn()} />);
    fireEvent.click(screen.getByRole("tab", { name: /AI 审阅/ }));

    const profileSelect = screen.getByLabelText("AI 审阅配置档") as HTMLSelectElement;
    expect(profileSelect.value).toBe("p-rev");

    fireEvent.change(screen.getByLabelText("覆盖模型名"), { target: { value: "claude-sonnet" } });
    fireEvent.change(screen.getByLabelText("每批条数"), { target: { value: "15" } });
    fireEvent.change(screen.getByLabelText("目标语言"), { target: { value: "English" } });

    fireEvent.click(screen.getByRole("button", { name: "开始 AI 审阅" }));
    await waitFor(() =>
      expect(ipc.startAiReview).toHaveBeenCalledWith({
        cues: CUES,
        profile_id: "p-rev",
        model_override: "claude-sonnet",
        batch_size: 15,
        concurrency: 6,
        language: "English",
      }),
    );

    const stopButton = await screen.findByRole("button", { name: "停止" });
    fireEvent.click(stopButton);
    await waitFor(() => expect(ipc.cancelAiReview).toHaveBeenCalledWith("review-1"));
  });

  it("展示实时进度与失败批次提示条，点击重试失败批次传入 batch_indices", async () => {
    vi.mocked(ipc.startAiReview).mockResolvedValue({
      review_id: "review-retry",
      total_batches: 3,
    });
    useProof.setState({
      review: {
        reviewId: "review-1",
        reviewing: false,
        suggestions: [suggestion()],
        batchIndex: 2,
        totalBatches: 3,
        completedBatches: [0, 1, 2],
        failedBatches: [1],
        batchErrors: { 1: "HTTP 502" },
        lastOptions: { batchSize: 20, language: "中文" },
        tokens: 320,
        promptTokens: 250,
        completionTokens: 70,
        error: "HTTP 502",
        cancelled: false,
        done: true,
      },
    });

    render(<ProofIssuesPanel onManageDictionaries={vi.fn()} />);
    fireEvent.click(screen.getByRole("tab", { name: /AI 审阅/ }));

    expect(screen.getByText(/3 \/ 3 批/)).toBeInTheDocument();
    expect(screen.getByText(/320 tokens/)).toBeInTheDocument();
    expect(screen.getByRole("alert")).toHaveTextContent("1 个批次失败（第 2 批）：HTTP 502");

    fireEvent.change(screen.getByLabelText("每批条数"), { target: { value: "7" } });
    fireEvent.click(screen.getByRole("button", { name: "重试失败批次" }));
    await waitFor(() =>
      expect(ipc.startAiReview).toHaveBeenCalledWith(
        expect.objectContaining({
          batch_indices: [1],
          batch_size: 20,
        }),
      ),
    );
  });

  it("分类胶囊筛选、diff 高亮与全选/反选/取消全选及批量应用（含失效行禁用）", () => {
    useProof.setState({
      cues: [
        { index: 1, start_ms: 0, end_ms: 1000, text: "已手动改写" },
        { index: 2, start_ms: 1000, end_ms: 2000, text: "Hello wrld" },
        { index: 3, start_ms: 2000, end_ms: 3000, text: "i am fine" },
      ],
      review: {
        reviewId: "review-1",
        reviewing: false,
        suggestions: [
          suggestion({ id: "s-stale", cue_index: 1, category: "spelling", before: "teh cat", after: "the cat" }),
          suggestion({ id: "s-spell", cue_index: 2, category: "spelling", before: "Hello wrld", after: "Hello world" }),
          suggestion({ id: "s-case", cue_index: 3, category: "casing", before: "i am fine", after: "I am fine", reason: "句首大写" }),
        ],
        batchIndex: 0,
        totalBatches: 1,
        completedBatches: [0],
        failedBatches: [],
        baselineTexts: { 1: "teh cat", 2: "Hello wrld", 3: "i am fine" },
        tokens: 100,
        promptTokens: 80,
        completionTokens: 20,
        cancelled: false,
        done: true,
      },
    });

    render(<ProofIssuesPanel onManageDictionaries={vi.fn()} />);
    fireEvent.click(screen.getByRole("tab", { name: /AI 审阅/ }));

    // 失效行标记并禁用勾选。
    expect(screen.getByText("已失效")).toBeInTheDocument();
    const staleBox = screen.getByLabelText("应用第 1 条修改") as HTMLInputElement;
    expect(staleBox.disabled).toBe(true);

    // 词级 diff 高亮。
    expect(screen.getByText("wrld", { selector: "del" })).toBeInTheDocument();
    expect(screen.getByText("world", { selector: "ins" })).toBeInTheDocument();

    // 分类筛选胶囊及角标。
    const casingPill = screen.getByRole("button", { name: /大小写/ });
    expect(casingPill).toHaveTextContent("1");
    fireEvent.click(casingPill);
    expect(screen.queryByLabelText("应用第 2 条修改")).not.toBeInTheDocument();
    expect(screen.getByLabelText("应用第 3 条修改")).toBeInTheDocument();

    // 切回全部，测试全选 / 取消全选 / 反选。
    fireEvent.click(screen.getByRole("button", { name: /全部/ }));
    fireEvent.click(screen.getByRole("button", { name: "全选" }));
    expect(staleBox.checked).toBe(false);
    expect((screen.getByLabelText("应用第 2 条修改") as HTMLInputElement).checked).toBe(true);
    expect((screen.getByLabelText("应用第 3 条修改") as HTMLInputElement).checked).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: "取消全选" }));
    expect((screen.getByLabelText("应用第 2 条修改") as HTMLInputElement).checked).toBe(false);
    expect((screen.getByLabelText("应用第 3 条修改") as HTMLInputElement).checked).toBe(false);

    fireEvent.click(screen.getByLabelText("应用第 2 条修改"));
    fireEvent.click(screen.getByRole("button", { name: "反选" }));
    expect((screen.getByLabelText("应用第 2 条修改") as HTMLInputElement).checked).toBe(false);
    expect((screen.getByLabelText("应用第 3 条修改") as HTMLInputElement).checked).toBe(true);

    // 应用所选修改（仅第 3 条）。
    fireEvent.click(screen.getByRole("button", { name: "应用所选修改" }));
    expect(useProof.getState().cues[2].text).toBe("I am fine");
    expect(useProof.getState().undo).toHaveLength(1);
    expect(useProof.getState().review.suggestions.map((item) => item.id)).toEqual([
      "s-stale",
      "s-spell",
    ]);
  });
});
