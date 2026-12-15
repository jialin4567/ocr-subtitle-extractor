import { create } from "zustand";

import * as ipc from "../ipc/commands";
import type {
  DictionaryInfoDto,
  ReviewProgressPayload,
  ReviewSuggestionDto,
  SpellcheckIssueDto,
  SubtitleCueDto,
  SubtitleFormat,
} from "../ipc/types";
import {
  DEFAULT_NEW_CUE_DURATION_MS,
  applyIssueReplacement,
  applyReviewSuggestion as applySuggestionToCues,
  applyReviewSuggestions as applySuggestionsToCues,
  formatFromPath,
  isValidCueRange,
  isReviewSuggestionStale,
} from "../lib/proof";
import { clampReviewBatchSize, clampReviewConcurrency } from "../lib/settings";
import { convertCuesToSimplified } from "../lib/traditionalToSimplified";
import { useSettings } from "./useSettings";

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string };
  return e?.hint ? `${e.message ?? "操作失败"}（${e.hint}）` : String(e?.message ?? err);
}

function uniqueSorted(values: number[]): number[] {
  return Array.from(new Set(values)).sort((a, b) => a - b);
}

const UNDO_LIMIT = 50;

export const ASS_OVERWRITE_MESSAGE =
  "ASS 原文件暂不支持原位保留样式覆盖，请另存为新文件";

/** 撤销栈中的一帧：字幕、已修改行、脏标记与拼写问题一起回滚；AI 审阅应用时一并保留建议列表。 */
export interface CueSnapshot {
  cues: SubtitleCueDto[];
  modified: number[];
  dirty: boolean;
  spellIssues: SpellcheckIssueDto[];
  reviewSuggestions?: ReviewSuggestionDto[];
}

export interface ReviewTokenOffset {
  tokens: number;
  promptTokens: number;
  completionTokens: number;
}

export interface ReviewState {
  reviewId?: string;
  reviewing: boolean;
  suggestions: ReviewSuggestionDto[];
  batchIndex: number;
  totalBatches: number;
  /** 已完成（非取消）的 0-based 批次索引列表。 */
  completedBatches?: number[];
  /** 失败的 0-based 批次索引列表。 */
  failedBatches?: number[];
  /** 按批次索引记录的错误详情。 */
  batchErrors?: Record<number, string>;
  /** 启动审阅时的字幕文本快照，用于检测建议是否因手动修改而失效。 */
  baselineTexts?: Record<number, string>;
  /** 最近一次审阅的调用参数（重试失败批次时沿用）。 */
  lastOptions?: Omit<StartReviewOptions, "batchIndices">;
  /** 重试失败批次时用于累加前序消耗的 Token 偏移量。 */
  tokenOffset?: ReviewTokenOffset;
  tokens: number;
  promptTokens: number;
  completionTokens: number;
  error?: string;
  cancelled: boolean;
  done: boolean;
}

interface BufferedReviewProgress {
  docGen: number;
  reviewReqGen: number;
  payload: ReviewProgressPayload;
}

const EMPTY_REVIEW: ReviewState = {
  reviewId: undefined,
  reviewing: false,
  suggestions: [],
  batchIndex: 0,
  totalBatches: 0,
  completedBatches: [],
  failedBatches: [],
  batchErrors: {},
  tokens: 0,
  promptTokens: 0,
  completionTokens: 0,
  cancelled: false,
  done: false,
};

export interface SaveSubtitleOptions {
  format?: SubtitleFormat;
  bom?: boolean;
}

export interface OpenFileOptions {
  /** 自动加载守卫：仅当文档代次、编辑版本号未变化且无活跃行内草稿时才提交新文档。 */
  onlyIfUnchanged?: {
    docGen: number;
    revision: number;
  };
  /** 该字幕对应的预览视频路径；手动导入或任务自动载入时用于限定画面叠加范围。 */
  videoPath?: string;
}

export interface StartReviewOptions {
  profileId?: string;
  modelOverride?: string;
  batchSize?: number;
  /** 本次审阅并发请求数；缺省跟随设置。 */
  concurrency?: number;
  language?: string;
  batchIndices?: number[];
}

/** 新增字幕插入位置与时间推算参数。 */
export interface InsertCueOptions {
  mode: "before" | "after" | "atTime";
  /** `before` / `after` 的锚点 cue 序号（1-based）。 */
  anchorIndex?: number;
  /** `atTime` 模式的起始毫秒；缺省为 0。 */
  currentMs?: number;
  /** 新字幕文本；缺省为空串。 */
  text?: string;
}

interface ProofState {
  /** 当前打开的字幕文件；未打开时为 undefined。 */
  filePath?: string;
  /**
   * 当前字幕文档绑定的预览视频路径。
   * 任务自动载入时取任务视频；手动导入字幕时取导入瞬间的预览视频。
   * 未记录绑定（如先导入字幕后导入视频）时由 `App` 按任务/当前视频推断。
   */
  videoPath?: string;
  cues: SubtitleCueDto[];
  dirty: boolean;
  opening: boolean;
  saving: boolean;
  /** 文档代次：每次加载新文件或关闭重置时递增，用于隔离跨文档异步回调。 */
  docGen: number;
  /** 文档编辑版本号：每次修改字幕递增，用于保存与拼写检查竞态校验。 */
  revision: number;
  /** 打开文件请求代次：防止并发打开旧请求覆盖新请求。 */
  openGen: number;
  /** 拼写检查请求代次：防止并发拼写检查状态互相覆盖。 */
  spellReqGen: number;
  /** AI 审阅请求代次：每次启动/重置/切文档递增，防止旧任务与启动竞态。 */
  reviewReqGen: number;
  /** `startAiReview` 等待返回期间缓存的进度事件，待拿到 `review_id` 后按代次匹配回放。 */
  reviewProgressBuffer: BufferedReviewProgress[];
  /** 撤销栈（最近的在末尾）。 */
  undo: CueSnapshot[];
  /** 本次打开后手动改过的 cue 序号。 */
  modified: number[];

  search: string;
  onlyModified: boolean;
  onlyIssues: boolean;

  /** 右侧「识别结果」当前选中的字幕序号（1-based）；用于跳帧高亮与画面叠加。 */
  viewerIndex?: number;
  /** 字幕校对表格当前选中的字幕序号（1-based）；与 `viewerIndex` 独立。 */
  selectedIndex?: number;
  /** 画面「字幕对照」叠加开关；有识别结果时默认开启。 */
  comparisonEnabled: boolean;
  /** 右侧「识别结果」是否存在尚未提交的行内编辑草稿。 */
  inlineEditing: boolean;
  setViewerIndex: (index?: number) => void;
  setSelectedIndex: (index?: number) => void;
  setComparisonEnabled: (enabled: boolean) => void;
  setInlineEditing: (editing: boolean) => void;

  dictionaries: DictionaryInfoDto[];
  dictionaryDir?: string;
  langCode: string;
  dictionariesLoading: boolean;
  downloadingCode?: string;

  spellIssues: SpellcheckIssueDto[];
  spellchecking: boolean;
  /** 是否已至少成功跑过一次拼写检查（用于区分空态与「无问题」）。 */
  spellChecked: boolean;
  spellError?: string;

  /** AI 审阅状态（3B-2b 直接复用）。 */
  review: ReviewState;

  error?: string;

  openFile: (path: string, options?: OpenFileOptions) => Promise<boolean>;
  closeFile: () => void;
  setCueText: (cueIndex: number, text: string) => void;
  /** 更新目标 cue 起止时间；格式或区间非法时返回 false。 */
  updateCueTime: (cueIndex: number, startMs: number, endMs: number) => boolean;
  /** 新增一条字幕并重新连续编号；返回新 cue 的 index（失败为 null）。 */
  insertCue: (options: InsertCueOptions) => number | null;
  /** 删除目标 cue 并重新连续编号；成功返回 true。 */
  deleteCue: (cueIndex: number) => boolean;
  undoEdit: () => void;
  /** 将当前字幕中的繁体中文一键转为简体（整批进入撤销栈）；返回变更条数。 */
  convertAllToSimplified: () => number;
  save: (options?: SaveSubtitleOptions) => Promise<boolean>;
  saveAs: (
    path: string,
    format: SubtitleFormat,
    options?: Omit<SaveSubtitleOptions, "format">,
  ) => Promise<boolean>;

  setSearch: (search: string) => void;
  setOnlyModified: (enabled: boolean) => void;
  setOnlyIssues: (enabled: boolean) => void;

  loadDictionaries: () => Promise<void>;
  downloadDictionary: (code: string) => Promise<boolean>;
  setLangCode: (code: string) => void;

  runSpellcheck: () => Promise<void>;
  replaceIssue: (issue: SpellcheckIssueDto, replacement: string) => boolean;
  ignoreWord: (word: string) => Promise<boolean>;
  clearSpellError: () => void;

  startReview: (options?: StartReviewOptions) => Promise<boolean>;
  cancelReview: () => Promise<void>;
  applyReviewProgress: (payload: ReviewProgressPayload) => void;
  applyReviewSuggestion: (suggestion: ReviewSuggestionDto) => void;
  applyReviewSuggestions: (suggestions: ReviewSuggestionDto[]) => number;
  dismissReviewSuggestion: (id: string) => void;
  resetReview: () => void;

  clearError: () => void;
}

function initialDocState() {
  return {
    filePath: undefined,
    videoPath: undefined,
    cues: [] as SubtitleCueDto[],
    dirty: false,
    inlineEditing: false,
    revision: 0,
    undo: [] as CueSnapshot[],
    modified: [] as number[],
    search: "",
    onlyModified: false,
    onlyIssues: false,
    viewerIndex: undefined,
    selectedIndex: undefined,
    comparisonEnabled: false,
    spellIssues: [] as SpellcheckIssueDto[],
    spellChecked: false,
    spellError: undefined,
    review: { ...EMPTY_REVIEW },
    reviewProgressBuffer: [] as BufferedReviewProgress[],
  };
}

function reduceReviewProgress(
  review: ReviewState,
  payload: ReviewProgressPayload,
): ReviewState {
  const known = new Set(review.suggestions.map((item) => item.id));
  const merged = [...review.suggestions];
  for (const suggestion of payload.suggestions) {
    if (!known.has(suggestion.id)) {
      known.add(suggestion.id);
      merged.push(suggestion);
    }
  }
  const prevCompleted = review.completedBatches ?? [];
  const prevFailed = review.failedBatches ?? [];
  const nextErrors = { ...(review.batchErrors ?? {}) };
  let completedBatches = prevCompleted;
  let failedBatches = prevFailed;
  if (!payload.cancelled) {
    completedBatches = uniqueSorted([...prevCompleted, payload.batch_index]);
    if (payload.error) {
      failedBatches = uniqueSorted([...prevFailed, payload.batch_index]);
      nextErrors[payload.batch_index] = payload.error;
    } else {
      failedBatches = prevFailed.filter((index) => index !== payload.batch_index);
      delete nextErrors[payload.batch_index];
    }
  }
  const offset = review.tokenOffset;
  const tokens = (offset?.tokens ?? 0) + payload.tokens;
  const promptTokens = (offset?.promptTokens ?? 0) + payload.prompt_tokens;
  const completionTokens = (offset?.completionTokens ?? 0) + payload.completion_tokens;
  const nextError =
    payload.error ??
    (failedBatches.length > 0
      ? nextErrors[failedBatches[failedBatches.length - 1]] ?? review.error
      : undefined);

  const isDone = review.done || payload.done;
  const isCancelled = review.cancelled || payload.cancelled;

  return {
    ...review,
    reviewId: payload.review_id,
    batchIndex: payload.batch_index,
    totalBatches: payload.total_batches,
    completedBatches,
    failedBatches,
    batchErrors: nextErrors,
    tokens,
    promptTokens,
    completionTokens,
    suggestions: merged,
    error: nextError,
    cancelled: isCancelled,
    done: isDone,
    reviewing: isDone || isCancelled ? false : true,
  };
}

function isReviewActive(review: ReviewState): boolean {
  return Boolean(
    review.reviewId && (review.reviewing || (!review.done && !review.cancelled)),
  );
}

function matchesOpenGuard(
  state: Pick<ProofState, "docGen" | "revision" | "inlineEditing">,
  guard?: OpenFileOptions["onlyIfUnchanged"],
): boolean {
  if (!guard) return true;
  return (
    state.docGen === guard.docGen &&
    state.revision === guard.revision &&
    !state.inlineEditing
  );
}

/** 依次重新编号为 1..N，并返回「旧序号 → 新序号」重映射表（跳过新插入的 cue）。 */
function renumberCues(
  cues: readonly SubtitleCueDto[],
  inserted?: SubtitleCueDto,
): { cues: SubtitleCueDto[]; map: Map<number, number> } {
  const map = new Map<number, number>();
  const next = cues.map((cue, position) => {
    const index = position + 1;
    if (cue !== inserted) map.set(cue.index, index);
    return cue.index === index ? cue : { ...cue, index };
  });
  return { cues: next, map };
}

/** 按旧→新序号映射一组 cue 序号，丢弃已删除的条目并保持升序去重。 */
function remapCueIndices(
  indices: readonly number[],
  map: Map<number, number>,
): number[] {
  const next: number[] = [];
  for (const index of indices) {
    const mapped = map.get(index);
    if (mapped !== undefined) next.push(mapped);
  }
  return uniqueSorted(next);
}

/** 按旧→新序号映射拼写问题；被删除 cue 的问题直接丢弃。 */
function remapIssues(
  issues: readonly SpellcheckIssueDto[],
  map: Map<number, number>,
): SpellcheckIssueDto[] {
  const next: SpellcheckIssueDto[] = [];
  for (const issue of issues) {
    const mapped = map.get(issue.cue_index);
    if (mapped !== undefined) next.push({ ...issue, cue_index: mapped });
  }
  return next;
}

/** 按旧→新序号映射 AI 审阅建议；被删除 cue 的建议直接丢弃。 */
function remapSuggestions(
  suggestions: readonly ReviewSuggestionDto[],
  map: Map<number, number>,
): ReviewSuggestionDto[] {
  const next: ReviewSuggestionDto[] = [];
  for (const item of suggestions) {
    const mapped = map.get(item.cue_index);
    if (mapped !== undefined) next.push({ ...item, cue_index: mapped });
  }
  return next;
}

/** 按旧→新序号映射审阅基线文本（键为 cue 序号）。 */
function remapBaseline(
  baseline: Record<number, string> | undefined,
  map: Map<number, number>,
): Record<number, string> | undefined {
  if (!baseline) return undefined;
  const next: Record<number, string> = {};
  for (const [key, text] of Object.entries(baseline)) {
    const mapped = map.get(Number(key));
    if (mapped !== undefined) next[mapped] = text;
  }
  return next;
}


export const useProof = create<ProofState>((set, get) => {
  const pushUndo = (
    cues: SubtitleCueDto[],
    reviewSuggestions?: ReviewSuggestionDto[],
  ) => {
    const { undo, modified, dirty, spellIssues } = get();
    const next = [
      ...undo,
      {
        cues,
        modified,
        dirty,
        spellIssues,
        ...(reviewSuggestions !== undefined ? { reviewSuggestions } : {}),
      },
    ];
    // 撤销栈只保留最近 N 步，避免长字幕占用过多内存。
    return next.length > UNDO_LIMIT ? next.slice(next.length - UNDO_LIMIT) : next;
  };

  const markModified = (cueIndex: number) => uniqueSorted([...get().modified, cueIndex]);

  return {
    ...initialDocState(),
    docGen: 0,
    openGen: 0,
    spellReqGen: 0,
    reviewReqGen: 0,
    opening: false,
    saving: false,
    dictionaries: [],
    dictionaryDir: undefined,
    langCode: "en_US",
    dictionariesLoading: false,
    downloadingCode: undefined,
    spellchecking: false,
    error: undefined,

    openFile: async (path, options) => {
      const guard = options?.onlyIfUnchanged;
      const before = get();
      if (!matchesOpenGuard(before, guard)) {
        return false;
      }
      const nextOpenGen = before.openGen + 1;
      set({ openGen: nextOpenGen, opening: true, error: undefined });
      try {
        const result = await ipc.loadSubtitleFile(path);
        const current = get();
        if (current.openGen !== nextOpenGen) {
          return false;
        }
        if (!matchesOpenGuard(current, guard)) {
          set({ opening: false });
          return false;
        }
        if (isReviewActive(current.review) && current.review.reviewId) {
          void ipc.cancelAiReview(current.review.reviewId).catch(() => {});
        }
        set({
          ...initialDocState(),
          docGen: current.docGen + 1,
          openGen: nextOpenGen,
          spellReqGen: current.spellReqGen + 1,
          reviewReqGen: current.reviewReqGen + 1,
          filePath: result.path,
          videoPath: options?.videoPath,
          cues: result.cues,
          opening: false,
          saving: false,
          spellchecking: false,
          // 有识别结果时默认开启画面字幕对照，选中行先清空。
          viewerIndex: undefined,
          comparisonEnabled: result.cues.length > 0,
        });
        return true;
      } catch (err) {
        const current = get();
        if (current.openGen !== nextOpenGen) {
          return false;
        }
        if (!matchesOpenGuard(current, guard)) {
          set({ opening: false });
          return false;
        }
        set({ opening: false, error: errorText(err) });
        return false;
      }
    },

    closeFile: () => {
      const current = get();
      if (isReviewActive(current.review) && current.review.reviewId) {
        void ipc.cancelAiReview(current.review.reviewId).catch(() => {});
      }
      set({
        ...initialDocState(),
        docGen: current.docGen + 1,
        openGen: current.openGen + 1,
        spellReqGen: current.spellReqGen + 1,
        reviewReqGen: current.reviewReqGen + 1,
        opening: false,
        saving: false,
        spellchecking: false,
      });
    },

    setCueText: (cueIndex, text) => {
      const { cues, revision } = get();
      const target = cues.find((cue) => cue.index === cueIndex);
      if (!target || target.text === text) return;
      const undo = pushUndo(cues);
      const nextCues = cues.map((cue) =>
        cue.index === cueIndex ? { ...cue, text } : cue,
      );
      set({
        cues: nextCues,
        undo,
        dirty: true,
        revision: revision + 1,
        modified: markModified(cueIndex),
        // 手动改写后原拼写问题下标已失效，直接丢弃该行问题。
        spellIssues: get().spellIssues.filter((issue) => issue.cue_index !== cueIndex),
      });
    },

    updateCueTime: (cueIndex, startMs, endMs) => {
      const state = get();
      if (!isValidCueRange(startMs, endMs)) return false;
      const start = Math.round(startMs);
      const end = Math.round(endMs);
      if (!isValidCueRange(start, end)) return false;
      const target = state.cues.find((cue) => cue.index === cueIndex);
      if (!target) return false;
      const nextCues = state.cues.map((cue) =>
        cue.index === cueIndex ? { ...cue, start_ms: start, end_ms: end } : cue,
      );
      set({
        cues: nextCues,
        undo: pushUndo(state.cues),
        dirty: true,
        revision: state.revision + 1,
        modified: markModified(cueIndex),
      });
      return true;
    },

    insertCue: (options) => {
      const state = get();
      const { cues, revision, modified, spellIssues, review } = state;
      const mode = cues.length === 0 ? "atTime" : options.mode;
      let insertAt = cues.length;
      let startMs = 0;
      let endMs = DEFAULT_NEW_CUE_DURATION_MS;

      if (mode === "after" || mode === "before") {
        const anchorPos = cues.findIndex((cue) => cue.index === options.anchorIndex);
        if (anchorPos < 0) return null;
        const anchor = cues[anchorPos];
        if (mode === "after") {
          startMs = anchor.end_ms;
          const next = cues[anchorPos + 1];
          endMs =
            next && next.start_ms > startMs
              ? Math.min(next.start_ms, startMs + DEFAULT_NEW_CUE_DURATION_MS)
              : startMs + 1_500;
          insertAt = anchorPos + 1;
        } else {
          endMs = anchor.start_ms;
          const prev = cues[anchorPos - 1];
          startMs =
            prev && prev.end_ms < endMs
              ? Math.max(prev.end_ms, endMs - DEFAULT_NEW_CUE_DURATION_MS)
              : Math.max(0, endMs - DEFAULT_NEW_CUE_DURATION_MS);
          // 首条从 0 开始等边界情况下兜底成合法区间。
          if (endMs <= startMs) {
            startMs = 0;
            endMs = Math.max(1_500, endMs);
          }
          insertAt = anchorPos;
        }
      } else {
        startMs = Math.max(0, Math.round(options.currentMs ?? 0));
        endMs = startMs + DEFAULT_NEW_CUE_DURATION_MS;
        const sortedPos = cues.findIndex((cue) => cue.start_ms > startMs);
        insertAt = sortedPos < 0 ? cues.length : sortedPos;
      }

      const newCue: SubtitleCueDto = {
        index: insertAt + 1,
        start_ms: startMs,
        end_ms: endMs,
        text: options.text ?? "",
      };
      const arranged = [
        ...cues.slice(0, insertAt),
        newCue,
        ...cues.slice(insertAt),
      ];
      const renumbered = renumberCues(arranged, newCue);
      const newIndex = insertAt + 1;

      set({
        cues: renumbered.cues,
        undo: pushUndo(cues, review.suggestions),
        dirty: true,
        revision: revision + 1,
        modified: remapCueIndices(modified, renumbered.map),
        spellIssues: remapIssues(spellIssues, renumbered.map),
        selectedIndex: newIndex,
        viewerIndex: newIndex,
        review: {
          ...review,
          suggestions: remapSuggestions(review.suggestions, renumbered.map),
          ...(review.baselineTexts !== undefined
            ? { baselineTexts: remapBaseline(review.baselineTexts, renumbered.map) }
            : {}),
        },
      });
      return newIndex;
    },

    deleteCue: (cueIndex) => {
      const state = get();
      const { cues, revision, modified, spellIssues, review, selectedIndex, viewerIndex } =
        state;
      const position = cues.findIndex((cue) => cue.index === cueIndex);
      if (position < 0) return false;
      const remaining = cues.filter((_, i) => i !== position);
      const renumbered = renumberCues(remaining);

      const neighborIndex =
        remaining.length === 0
          ? undefined
          : Math.min(position, remaining.length - 1) + 1;
      const remapSelection = (previous: number | undefined): number | undefined => {
        if (previous === undefined) return undefined;
        if (previous === cueIndex) return neighborIndex;
        return renumbered.map.get(previous);
      };

      set({
        cues: renumbered.cues,
        undo: pushUndo(cues, review.suggestions),
        dirty: true,
        revision: revision + 1,
        modified: remapCueIndices(modified, renumbered.map),
        spellIssues: remapIssues(spellIssues, renumbered.map),
        selectedIndex: remapSelection(selectedIndex),
        viewerIndex: remapSelection(viewerIndex),
        review: {
          ...review,
          suggestions: remapSuggestions(review.suggestions, renumbered.map),
          ...(review.baselineTexts !== undefined
            ? { baselineTexts: remapBaseline(review.baselineTexts, renumbered.map) }
            : {}),
        },
      });
      return true;
    },

    convertAllToSimplified: () => {
      const { cues, review, modified, spellIssues, revision } = get();
      const result = convertCuesToSimplified(cues);
      if (result.changedCount === 0) return 0;
      const changedIndices: number[] = [];
      cues.forEach((cue, position) => {
        if (result.cues[position].text !== cue.text) changedIndices.push(cue.index);
      });
      const changedSet = new Set(changedIndices);
      set({
        cues: result.cues,
        undo: pushUndo(cues, review.suggestions),
        dirty: true,
        revision: revision + 1,
        modified: uniqueSorted([...modified, ...changedIndices]),
        spellIssues: spellIssues.filter((issue) => !changedSet.has(issue.cue_index)),
      });
      return result.changedCount;
    },

    undoEdit: () => {
      const { undo, revision, viewerIndex, selectedIndex } = get();
      if (undo.length === 0) return;
      const previous = undo[undo.length - 1];
      const hasIndex = (index: number | undefined) =>
        index !== undefined && previous.cues.some((cue) => cue.index === index);
      set((s) => ({
        cues: previous.cues,
        modified: previous.modified,
        dirty: previous.dirty,
        revision: revision + 1,
        spellIssues: previous.spellIssues,
        // 撤销可能移除新增行：指向不存在序号的选择态回退为空。
        viewerIndex: hasIndex(viewerIndex) ? viewerIndex : undefined,
        selectedIndex: hasIndex(selectedIndex) ? selectedIndex : undefined,
        undo: undo.slice(0, -1),
        ...(previous.reviewSuggestions !== undefined
          ? {
              review: {
                ...s.review,
                suggestions: previous.reviewSuggestions,
              },
            }
          : {}),
      }));
    },

    save: async (options) => {
      const { filePath, saving } = get();
      if (!filePath || saving) return false;
      if (formatFromPath(filePath) === "ass" && (!options?.format || options.format === "ass")) {
        set({ error: ASS_OVERWRITE_MESSAGE });
        return false;
      }
      return get().saveAs(filePath, options?.format ?? formatFromPath(filePath), options);
    },

    saveAs: async (path, format, options) => {
      const state = get();
      if (state.saving) return false;
      const { cues, docGen, revision } = state;
      set({ saving: true, error: undefined });
      try {
        const result = await ipc.saveSubtitleFile({
          path,
          format,
          cues,
          ...(options?.bom ? { bom: true } : {}),
        });
        const current = get();
        // 跨文档异步响应直接丢弃，避免污染新文档状态。
        if (current.docGen !== docGen) {
          return false;
        }
        // 保存期间未发生新编辑时才清空脏标记与撤销栈。
        if (current.revision === revision) {
          set({
            saving: false,
            filePath: result.path,
            dirty: false,
            modified: [],
            undo: [],
          });
        } else {
          set({
            saving: false,
            filePath: result.path,
          });
        }
        return true;
      } catch (err) {
        if (get().docGen !== docGen) {
          return false;
        }
        set({ saving: false, error: errorText(err) });
        return false;
      }
    },

    setSearch: (search) => set({ search }),
    setOnlyModified: (onlyModified) => set({ onlyModified }),
    setOnlyIssues: (onlyIssues) => set({ onlyIssues }),
    setViewerIndex: (viewerIndex) => set({ viewerIndex }),
    setSelectedIndex: (selectedIndex) => set({ selectedIndex }),
    setComparisonEnabled: (comparisonEnabled) => set({ comparisonEnabled }),
    setInlineEditing: (inlineEditing) => set({ inlineEditing }),

    loadDictionaries: async () => {
      set({ dictionariesLoading: true });
      try {
        const result = await ipc.listDictionaries();
        const installed = result.dictionaries.filter((item) => item.installed);
        set((s) => ({
          dictionaries: result.dictionaries,
          dictionaryDir: result.install_dir,
          dictionariesLoading: false,
          // 当前语言尚未安装时，优先切到第一本已安装词典。
          langCode: installed.some((item) => item.code === s.langCode)
            ? s.langCode
            : (installed[0]?.code ?? s.langCode),
        }));
      } catch (err) {
        set({ dictionariesLoading: false, error: errorText(err) });
      }
    },

    downloadDictionary: async (code) => {
      set({ downloadingCode: code, error: undefined });
      try {
        await ipc.downloadDictionary(code);
        set({ downloadingCode: undefined, langCode: code });
        await get().loadDictionaries();
        return true;
      } catch (err) {
        set({ downloadingCode: undefined, error: errorText(err) });
        return false;
      }
    },

    setLangCode: (langCode) =>
      set((s) => ({
        langCode,
        spellReqGen: s.spellReqGen + 1,
        spellchecking: false,
        // 切换语言后旧语言的问题列表不再可信，重置为空态。
        spellIssues: [],
        spellChecked: false,
        spellError: undefined,
      })),

    runSpellcheck: async () => {
      const { langCode, cues, docGen, revision, spellReqGen } = get();
      if (cues.length === 0) return;
      const capturedReqGen = spellReqGen + 1;
      set({ spellReqGen: capturedReqGen, spellchecking: true, spellError: undefined });
      try {
        const result = await ipc.spellcheckCues({ lang_code: langCode, cues });
        const current = get();
        if (
          current.docGen !== docGen ||
          current.revision !== revision ||
          current.langCode !== langCode
        ) {
          if (current.spellReqGen === capturedReqGen) {
            set({ spellchecking: false });
          }
          return;
        }
        if (current.spellReqGen !== capturedReqGen) {
          return;
        }
        set({ spellchecking: false, spellChecked: true, spellIssues: result.issues });
      } catch (err) {
        const current = get();
        if (
          current.docGen !== docGen ||
          current.revision !== revision ||
          current.langCode !== langCode ||
          current.spellReqGen !== capturedReqGen
        ) {
          if (current.spellReqGen === capturedReqGen) {
            set({ spellchecking: false });
          }
          return;
        }
        set({
          spellchecking: false,
          spellChecked: false,
          spellIssues: [],
          spellError: errorText(err),
        });
      }
    },

    replaceIssue: (issue, replacement) => {
      const { cues, spellIssues, revision } = get();
      const target = cues.find((cue) => cue.index === issue.cue_index);
      if (!target) {
        set({ spellError: "未找到对应字幕行，请重新运行拼写检查" });
        return false;
      }
      const result = applyIssueReplacement(cues, spellIssues, issue, replacement);
      if (!result.matched) {
        set({ spellError: "该条字幕文本已发生变化，请重新运行拼写检查" });
        return false;
      }
      set({
        cues: result.cues,
        spellIssues: result.issues,
        spellError: undefined,
        undo: pushUndo(cues),
        dirty: true,
        revision: revision + 1,
        modified: markModified(issue.cue_index),
      });
      return true;
    },

    ignoreWord: async (word) => {
      try {
        await ipc.addIgnoredWord(word);
        const lower = word.toLowerCase();
        set({
          spellIssues: get().spellIssues.filter(
            (issue) => issue.word.toLowerCase() !== lower,
          ),
        });
        return true;
      } catch (err) {
        set({ spellError: errorText(err) });
        return false;
      }
    },

    clearSpellError: () => set({ spellError: undefined }),

    startReview: async (options) => {
      const state = get();
      const { cues, review: prevReview, docGen, reviewReqGen } = state;
      if (cues.length === 0 || prevReview.reviewing) return false;
      const settings = useSettings.getState().settings;
      const retryIndices = options?.batchIndices
        ? uniqueSorted(options.batchIndices)
        : undefined;
      const isRetry = Boolean(retryIndices && retryIndices.length > 0);
      const effectiveOptions = isRetry
        ? { ...prevReview.lastOptions, ...options }
        : options;
      const hasExplicitProfile = Boolean(
        effectiveOptions && "profileId" in effectiveOptions,
      );
      const profileId = hasExplicitProfile
        ? effectiveOptions?.profileId || undefined
        : settings.active_review_profile_id;
      const modelOverride = effectiveOptions?.modelOverride?.trim() || undefined;
      // 重试失败批次严格沿用原始 batchSize，保证批号与分批范围一一对应。
      const batchSize = clampReviewBatchSize(
        isRetry
          ? (prevReview.lastOptions?.batchSize ?? effectiveOptions?.batchSize)
          : effectiveOptions?.batchSize ?? settings.review_batch_size,
      );
      // 重试失败批次同样沿用首次审阅的并发请求数。
      const concurrency = clampReviewConcurrency(
        isRetry
          ? (prevReview.lastOptions?.concurrency ?? effectiveOptions?.concurrency)
          : effectiveOptions?.concurrency ?? settings.review_concurrency,
      );
      const language = effectiveOptions?.language?.trim() || undefined;
      const effectiveBatchSize = batchSize;

      let baselineTexts: Record<number, string>;
      if (isRetry && prevReview.baselineTexts && retryIndices) {
        baselineTexts = { ...prevReview.baselineTexts };
        for (const batchIdx of retryIndices) {
          const start = Math.min(batchIdx * effectiveBatchSize, cues.length);
          const end = Math.min(start + effectiveBatchSize, cues.length);
          for (const cue of cues.slice(start, end)) {
            baselineTexts[cue.index] = cue.text;
          }
        }
      } else {
        baselineTexts = Object.fromEntries(cues.map((cue) => [cue.index, cue.text]));
      }

      const nextLastOptions: Omit<StartReviewOptions, "batchIndices"> = {
        profileId,
        modelOverride,
        batchSize,
        concurrency,
        language,
      };
      const capturedReqGen = reviewReqGen + 1;

      if (isRetry && retryIndices) {
        const retrySet = new Set(retryIndices);
        const nextErrors = { ...(prevReview.batchErrors ?? {}) };
        for (const index of retryIndices) delete nextErrors[index];
        set({
          reviewReqGen: capturedReqGen,
          reviewProgressBuffer: [],
          error: undefined,
          review: {
            ...prevReview,
            reviewId: undefined,
            reviewing: true,
            cancelled: false,
            done: false,
            error: undefined,
            completedBatches: (prevReview.completedBatches ?? []).filter(
              (index) => !retrySet.has(index),
            ),
            failedBatches: (prevReview.failedBatches ?? []).filter(
              (index) => !retrySet.has(index),
            ),
            batchErrors: nextErrors,
            baselineTexts,
            lastOptions: nextLastOptions,
            tokenOffset: {
              tokens: prevReview.tokens,
              promptTokens: prevReview.promptTokens,
              completionTokens: prevReview.completionTokens,
            },
          },
        });
      } else {
        set({
          reviewReqGen: capturedReqGen,
          reviewProgressBuffer: [],
          error: undefined,
          review: {
            ...EMPTY_REVIEW,
            reviewing: true,
            baselineTexts,
            lastOptions: nextLastOptions,
          },
        });
      }

      try {
        const result = await ipc.startAiReview({
          cues,
          ...(profileId ? { profile_id: profileId } : {}),
          ...(modelOverride ? { model_override: modelOverride } : {}),
          ...(batchSize ? { batch_size: batchSize } : {}),
          concurrency,
          ...(language ? { language } : {}),
          ...(isRetry && retryIndices ? { batch_indices: retryIndices } : {}),
        });
        const current = get();
        if (current.docGen !== docGen || current.reviewReqGen !== capturedReqGen) {
          void ipc.cancelAiReview(result.review_id).catch(() => {});
          return false;
        }
        set((s) => {
          if (s.docGen !== docGen || s.reviewReqGen !== capturedReqGen) {
            return s;
          }
          const buffered = s.reviewProgressBuffer.filter(
            (entry) =>
              entry.docGen === docGen &&
              entry.reviewReqGen === capturedReqGen &&
              entry.payload.review_id === result.review_id,
          );
          let nextReview: ReviewState = {
            ...s.review,
            reviewId: result.review_id,
            totalBatches: result.total_batches,
            reviewing: !s.review.done && !s.review.cancelled && result.total_batches > 0,
            done: s.review.done || result.total_batches === 0,
          };
          for (const entry of buffered) {
            if (nextReview.done || nextReview.cancelled) break;
            nextReview = reduceReviewProgress(nextReview, entry.payload);
          }
          return {
            reviewProgressBuffer: [],
            review: nextReview,
          };
        });
        return true;
      } catch (err) {
        const current = get();
        if (current.docGen !== docGen || current.reviewReqGen !== capturedReqGen) {
          return false;
        }
        const message = errorText(err);
        set((s) => {
          if (isRetry && retryIndices) {
            return {
              error: message,
              reviewProgressBuffer: [],
              review: {
                ...s.review,
                reviewing: false,
                done: true,
                error: message,
                failedBatches: uniqueSorted([
                  ...(s.review.failedBatches ?? []),
                  ...retryIndices,
                ]),
              },
            };
          }
          return {
            error: message,
            reviewProgressBuffer: [],
            review: { ...EMPTY_REVIEW, error: message },
          };
        });
        return false;
      }
    },

    cancelReview: async () => {
      const { review, reviewReqGen } = get();
      if (!review.reviewId) {
        if (review.reviewing) {
          set((s) => ({
            reviewReqGen: reviewReqGen + 1,
            reviewProgressBuffer: [],
            review: {
              ...s.review,
              reviewing: false,
              cancelled: true,
              done: true,
            },
          }));
        }
        return;
      }
      try {
        await ipc.cancelAiReview(review.reviewId);
      } catch (err) {
        set({ error: errorText(err) });
      }
    },

    applyReviewProgress: (payload) => {
      set((s) => {
        if (s.review.reviewing && !s.review.reviewId) {
          return {
            reviewProgressBuffer: [
              ...s.reviewProgressBuffer,
              { docGen: s.docGen, reviewReqGen: s.reviewReqGen, payload },
            ],
          };
        }
        if (
          !s.review.reviewing ||
          !s.review.reviewId ||
          s.review.reviewId !== payload.review_id
        ) {
          return s;
        }
        return {
          review: reduceReviewProgress(s.review, payload),
        };
      });
    },

    applyReviewSuggestion: (suggestion) => {
      const { cues, review, spellIssues, revision } = get();
      if (isReviewSuggestionStale(cues, suggestion, review.baselineTexts)) return;
      const nextCues = applySuggestionToCues(cues, suggestion);
      if (!nextCues) return;
      set({
        cues: nextCues,
        undo: pushUndo(cues, review.suggestions),
        dirty: true,
        revision: revision + 1,
        modified: markModified(suggestion.cue_index),
        spellIssues: spellIssues.filter((issue) => issue.cue_index !== suggestion.cue_index),
        review: {
          ...review,
          suggestions: review.suggestions.filter((item) => item.id !== suggestion.id),
        },
      });
    },

    applyReviewSuggestions: (suggestions) => {
      const { cues, review, modified, spellIssues, revision } = get();
      const result = applySuggestionsToCues(cues, suggestions, review.baselineTexts);
      if (result.appliedIds.length === 0) return 0;
      const appliedSet = new Set(result.appliedIds);
      const modifiedSet = new Set(result.modifiedIndices);
      set({
        cues: result.cues,
        undo: pushUndo(cues, review.suggestions),
        dirty: true,
        revision: revision + 1,
        modified: uniqueSorted([...modified, ...result.modifiedIndices]),
        spellIssues: spellIssues.filter((issue) => !modifiedSet.has(issue.cue_index)),
        review: {
          ...review,
          suggestions: review.suggestions.filter((item) => !appliedSet.has(item.id)),
        },
      });
      return result.appliedIds.length;
    },

    dismissReviewSuggestion: (id) =>
      set((s) => ({
        review: {
          ...s.review,
          suggestions: s.review.suggestions.filter((item) => item.id !== id),
        },
      })),

    resetReview: () => {
      const current = get();
      if (isReviewActive(current.review) && current.review.reviewId) {
        void ipc.cancelAiReview(current.review.reviewId).catch(() => {});
      }
      set({
        reviewReqGen: current.reviewReqGen + 1,
        reviewProgressBuffer: [],
        review: { ...EMPTY_REVIEW },
      });
    },

    clearError: () => set({ error: undefined }),
  };
});
