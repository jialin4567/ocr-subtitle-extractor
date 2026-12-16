// 字幕校对工作台的纯函数：时间码格式化、筛选、拼写/审阅替换。
// 与 React、Tauri 解耦，便于单元测试。

import type {
  ReviewCategory,
  ReviewSuggestionDto,
  SpellcheckIssueDto,
  SubtitleCueDto,
  SubtitleFormat,
  TaskDto,
} from "../ipc/types";

const pad = (value: number, width = 2) => String(Math.trunc(value)).padStart(width, "0");

/** 毫秒 → `HH:MM:SS,mmm`（SRT 风格）；ASS 需要逗号变句点时由调用方传 `separator`。 */
export function formatTimecode(ms: number, separator: "," | "." = ","): string {
  const safe = Number.isFinite(ms) ? Math.max(0, Math.floor(ms)) : 0;
  const hours = Math.floor(safe / 3_600_000);
  const minutes = Math.floor((safe % 3_600_000) / 60_000);
  const seconds = Math.floor((safe % 60_000) / 1000);
  const millis = safe % 1000;
  return `${pad(hours)}:${pad(minutes)}:${pad(seconds)}${separator}${pad(millis, 3)}`;
}

/** 毫秒 → 标准 `HH:MM:SS,mmm`（SRT 风格），供行内时间轴编辑回填。 */
export function formatMsToTimecode(ms: number): string {
  return formatTimecode(ms, ",");
}

const TIMECODE_PATTERN = /^(?:(\d+):)?(\d{1,2}):(\d{1,2})[,.](\d{1,3})$/;

/**
 * 解析字幕时间码，支持 `HH:MM:SS,mmm` / `HH:MM:SS.mmm` / `MM:SS,mmm` / `MM:SS.mmm`。
 * 分、秒必须为 `0..59`，毫秒为 `0..999`；格式不符或越界返回 `null`。
 */
export function parseTimecodeToMs(input: string): number | null {
  const text = input.trim();
  if (!text) return null;
  const match = TIMECODE_PATTERN.exec(text);
  if (!match) return null;
  const hours = match[1] === undefined ? 0 : Number(match[1]);
  const minutes = Number(match[2]);
  const seconds = Number(match[3]);
  const millis = Number(match[4].padEnd(3, "0"));
  if (
    !Number.isFinite(hours) ||
    minutes < 0 ||
    minutes > 59 ||
    seconds < 0 ||
    seconds > 59 ||
    millis < 0 ||
    millis > 999
  ) {
    return null;
  }
  return ((hours * 60 + minutes) * 60 + seconds) * 1000 + millis;
}

/** 时间区间合法性：起点非负且终点严格晚于起点。 */
export function isValidCueRange(startMs: number, endMs: number): boolean {
  return (
    Number.isFinite(startMs) &&
    Number.isFinite(endMs) &&
    startMs >= 0 &&
    endMs > startMs
  );
}

/** 新增字幕的默认时长（毫秒）。 */
export const DEFAULT_NEW_CUE_DURATION_MS = 2_000;

/** 表格里展示的 `start --> end` 时间轴。 */
export function formatCueRange(cue: SubtitleCueDto): string {
  return `${formatTimecode(cue.start_ms)} --> ${formatTimecode(cue.end_ms)}`;
}

/** 点击识别结果行时的跳帧目标（毫秒）：起点 + 最多 300ms 的区间中点。 */
export function cueSeekTargetMs(cue: SubtitleCueDto): number {
  const duration = Math.max(0, cue.end_ms - cue.start_ms);
  return Math.max(0, cue.start_ms + Math.min(300, duration / 2));
}

/** 去掉 ASS 覆盖标签（如 `{\an2}`）并把 `\N` 还原为换行，供对照层/列表纯文本展示。 */
export function stripAssTags(text: string): string {
  return text.replace(/\{[^}]*\}/g, "").replace(/\\N/gi, "\n");
}

/** 由文件扩展名推断当前字幕格式；未知扩展名回退 SRT。 */
export function formatFromPath(path: string): SubtitleFormat {
  const ext = path.split(".").pop()?.toLowerCase();
  if (ext === "ass" || ext === "ssa") return "ass";
  if (ext === "vtt") return "vtt";
  return "srt";
}

/** 替换文件扩展名（另存为时给出默认文件名）。 */
export function replaceExtension(path: string, format: SubtitleFormat): string {
  return path.replace(/\.[^./\\]+$/, "") + `.${format}`;
}

export interface CueFilterOptions {
  /** 关键词；按字幕文本与序号匹配。 */
  search: string;
  onlyModified: boolean;
  onlyIssues: boolean;
}

/** 按关键词 / 已修改 / 有拼写问题过滤字幕；空关键词不参与文本匹配。 */
export function filterCues(
  cues: readonly SubtitleCueDto[],
  options: CueFilterOptions,
  modifiedIndices: readonly number[],
  issues: readonly SpellcheckIssueDto[],
): SubtitleCueDto[] {
  const keyword = options.search.trim().toLowerCase();
  const modified = new Set(modifiedIndices);
  const issueCues = new Set(issues.map((issue) => issue.cue_index));
  return cues.filter((cue) => {
    if (options.onlyModified && !modified.has(cue.index)) return false;
    if (options.onlyIssues && !issueCues.has(cue.index)) return false;
    if (!keyword) return true;
    return cue.text.toLowerCase().includes(keyword) || String(cue.index).includes(keyword);
  });
}

/** 按 cue 序号聚合拼写问题。 */
export function groupIssuesByCue(
  issues: readonly SpellcheckIssueDto[],
): Map<number, SpellcheckIssueDto[]> {
  const map = new Map<number, SpellcheckIssueDto[]>();
  for (const issue of issues) {
    const list = map.get(issue.cue_index);
    if (list) list.push(issue);
    else map.set(issue.cue_index, [issue]);
  }
  return map;
}

/** 文本按 Unicode 标量切分，避免 emoji / 中文下标错位。 */
function chars(text: string): string[] {
  return Array.from(text);
}

export interface IssueReplacementResult {
  cues: SubtitleCueDto[];
  issues: SpellcheckIssueDto[];
  /** 是否校验通过并实际执行了替换；原词不匹配或越界时为 false。 */
  matched: boolean;
}

/**
 * 用候选词替换一条拼写问题，并移除该问题、同步调整同一条字幕里后续问题的下标。
 * 替换前严格校验 `[start_char, end_char]` 处的字符仍等于 `issue.word`，不匹配则拒绝替换。
 */
export function applyIssueReplacement(
  cues: readonly SubtitleCueDto[],
  issues: readonly SpellcheckIssueDto[],
  issue: SpellcheckIssueDto,
  replacement: string,
): IssueReplacementResult {
  const target = cues.find((cue) => cue.index === issue.cue_index);
  if (!target) return { cues: [...cues], issues: [...issues], matched: false };

  const textChars = chars(target.text);
  if (
    issue.start_char < 0 ||
    issue.end_char <= issue.start_char ||
    issue.end_char > textChars.length
  ) {
    return { cues: [...cues], issues: [...issues], matched: false };
  }
  const start = issue.start_char;
  const end = issue.end_char;
  const actualWord = textChars.slice(start, end).join("");
  if (actualWord !== issue.word) {
    return { cues: [...cues], issues: [...issues], matched: false };
  }
  const nextText =
    textChars.slice(0, start).join("") + replacement + textChars.slice(end).join("");
  const delta = chars(replacement).length - (end - start);

  const nextCues = cues.map((cue) =>
    cue.index === issue.cue_index ? { ...cue, text: nextText } : cue,
  );

  const nextIssues: SpellcheckIssueDto[] = [];
  let replaced = false;
  for (const current of issues) {
    const isTarget =
      !replaced &&
      current.cue_index === issue.cue_index &&
      current.start_char === issue.start_char &&
      current.end_char === issue.end_char &&
      current.word === issue.word;
    if (isTarget) {
      replaced = true;
      continue;
    }
    if (current.cue_index === issue.cue_index && current.start_char >= end && delta !== 0) {
      nextIssues.push({
        ...current,
        start_char: current.start_char + delta,
        end_char: current.end_char + delta,
      });
    } else {
      nextIssues.push(current);
    }
  }

  return { cues: nextCues, issues: nextIssues, matched: true };
}

/** 别名：替换单条字幕中校验匹配的拼写问题词。 */
export const replaceWordInCue = applyIssueReplacement;

export interface ReviewSuggestionApplyResult {
  cues: SubtitleCueDto[];
  matched: boolean;
  /** `before` 在目标字幕中出现的总次数（0 表示未命中）。 */
  matchCount: number;
  /** 实际替换的 0-based 出现序号；未替换时为 undefined。 */
  appliedOccurrence?: number;
  /** 目标出现多次且未指定 `occurrenceIndex` 时为 true，提示存在歧义。 */
  ambiguous: boolean;
}

/** 收集 `needle` 在 `text` 中所有不重叠出现的起始字符下标。 */
export function findReviewMatchPositions(text: string, needle: string): number[] {
  if (!needle) return [];
  const positions: number[] = [];
  let cursor = 0;
  while (cursor <= text.length - needle.length) {
    const idx = text.indexOf(needle, cursor);
    if (idx < 0) break;
    positions.push(idx);
    cursor = idx + needle.length;
  }
  return positions;
}

/** 统计 `needle` 在 `text` 中出现的次数。 */
export function countReviewMatches(text: string, needle: string): number {
  return findReviewMatchPositions(text, needle).length;
}

/**
 * 应用一条 AI 审阅建议并返回匹配计数与歧义状态：
 * - 若 `suggestion.occurrenceIndex` 已指定，仅当该序号合法（0 <= idx < matchCount）时替换对应位置；
 * - 若未指定，按首次出现位置替换（保持向后兼容），并在 `matchCount > 1` 时标记 `ambiguous: true`。
 */
export function applyReviewSuggestionDetail(
  cues: readonly SubtitleCueDto[],
  suggestion: ReviewSuggestionDto,
): ReviewSuggestionApplyResult {
  const target = cues.find((cue) => cue.index === suggestion.cue_index);
  if (!target || !suggestion.before) {
    return { cues: [...cues], matched: false, matchCount: 0, ambiguous: false };
  }
  const positions = findReviewMatchPositions(target.text, suggestion.before);
  const matchCount = positions.length;
  if (matchCount === 0) {
    return { cues: [...cues], matched: false, matchCount: 0, ambiguous: false };
  }

  const hasExplicitIndex = suggestion.occurrenceIndex !== undefined;
  const occurrence = hasExplicitIndex ? suggestion.occurrenceIndex! : 0;
  if (!Number.isInteger(occurrence) || occurrence < 0 || occurrence >= matchCount) {
    return {
      cues: [...cues],
      matched: false,
      matchCount,
      ambiguous: matchCount > 1,
    };
  }

  const position = positions[occurrence];
  const nextText =
    target.text.slice(0, position) +
    suggestion.after +
    target.text.slice(position + suggestion.before.length);
  const nextCues = cues.map((cue) =>
    cue.index === suggestion.cue_index ? { ...cue, text: nextText } : cue,
  );
  return {
    cues: nextCues,
    matched: true,
    matchCount,
    appliedOccurrence: occurrence,
    ambiguous: !hasExplicitIndex && matchCount > 1,
  };
}

/**
 * 应用一条 AI 审阅建议（3B-2b 复用）：支持可选 `occurrenceIndex`，未指定时替换首次出现的 `before`。
 * 未命中或 `occurrenceIndex` 越界时返回 `undefined`，由调用方提示用户。
 */
export function applyReviewSuggestion(
  cues: readonly SubtitleCueDto[],
  suggestion: ReviewSuggestionDto,
): SubtitleCueDto[] | undefined {
  const result = applyReviewSuggestionDetail(cues, suggestion);
  return result.matched ? result.cues : undefined;
}

export const REVIEW_CATEGORY_LABEL: Record<ReviewCategory, string> = {
  spelling: "拼写",
  grammar: "语法",
  punctuation: "标点",
  casing: "大小写",
  other: "其他",
};

export const REVIEW_CATEGORIES: readonly ReviewCategory[] = [
  "spelling",
  "grammar",
  "punctuation",
  "casing",
  "other",
];

export type ReviewCategoryFilter = "all" | ReviewCategory;

/** 统计各分类建议条数，供筛选胶囊角标展示。 */
export function countReviewCategories(
  suggestions: readonly ReviewSuggestionDto[],
): Record<ReviewCategoryFilter, number> {
  const counts: Record<ReviewCategoryFilter, number> = {
    all: suggestions.length,
    spelling: 0,
    grammar: 0,
    punctuation: 0,
    casing: 0,
    other: 0,
  };
  for (const item of suggestions) {
    counts[item.category] += 1;
  }
  return counts;
}

export type DiffKind = "equal" | "delete" | "insert";

export interface DiffSegment {
  kind: DiffKind;
  text: string;
}

/**
 * 将文本切分为适合中英混排字幕的词/字符 Token：
 * 连续英文数字词保持整词比较，空白连续保留，其余按 Unicode 标量逐字切分。
 */
function tokenizeForDiff(text: string): string[] {
  const tokens: string[] = [];
  const pattern = /[A-Za-z0-9']+|[^\S\n]+|[\s\S]/gu;
  for (const match of text.matchAll(pattern)) {
    tokens.push(match[0]);
  }
  return tokens;
}

function pushSegment(out: DiffSegment[], kind: DiffKind, text: string) {
  if (!text) return;
  const last = out[out.length - 1];
  if (last && last.kind === kind) last.text += text;
  else out.push({ kind, text });
}

/**
 * 轻量纯 TS 词/字符级 diff：先剥离公共前后缀，再对中间区间做 LCS。
 * 超长文本（DP 单元格 > 40,000）自动退化为整段替换，避免卡顿。
 */
export function diffText(before: string, after: string): DiffSegment[] {
  if (before === after) {
    return before ? [{ kind: "equal", text: before }] : [];
  }
  if (!before) return [{ kind: "insert", text: after }];
  if (!after) return [{ kind: "delete", text: before }];

  const a = tokenizeForDiff(before);
  const b = tokenizeForDiff(after);

  let prefix = 0;
  while (prefix < a.length && prefix < b.length && a[prefix] === b[prefix]) {
    prefix += 1;
  }

  let suffix = 0;
  while (
    suffix < a.length - prefix &&
    suffix < b.length - prefix &&
    a[a.length - 1 - suffix] === b[b.length - 1 - suffix]
  ) {
    suffix += 1;
  }

  const midA = a.slice(prefix, a.length - suffix);
  const midB = b.slice(prefix, b.length - suffix);

  const segments: DiffSegment[] = [];
  if (prefix > 0) pushSegment(segments, "equal", a.slice(0, prefix).join(""));

  const m = midA.length;
  const n = midB.length;
  if (m === 0 && n > 0) {
    pushSegment(segments, "insert", midB.join(""));
  } else if (n === 0 && m > 0) {
    pushSegment(segments, "delete", midA.join(""));
  } else if (m * n > 40_000) {
    pushSegment(segments, "delete", midA.join(""));
    pushSegment(segments, "insert", midB.join(""));
  } else if (m > 0 && n > 0) {
    const stride = n + 1;
    const dp = new Uint32Array((m + 1) * stride);
    for (let i = m - 1; i >= 0; i -= 1) {
      for (let j = n - 1; j >= 0; j -= 1) {
        if (midA[i] === midB[j]) {
          dp[i * stride + j] = dp[(i + 1) * stride + (j + 1)] + 1;
        } else {
          const down = dp[(i + 1) * stride + j];
          const right = dp[i * stride + (j + 1)];
          dp[i * stride + j] = down >= right ? down : right;
        }
      }
    }

    let i = 0;
    let j = 0;
    while (i < m && j < n) {
      if (midA[i] === midB[j]) {
        pushSegment(segments, "equal", midA[i]);
        i += 1;
        j += 1;
      } else if (dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)]) {
        pushSegment(segments, "delete", midA[i]);
        i += 1;
      } else {
        pushSegment(segments, "insert", midB[j]);
        j += 1;
      }
    }
    while (i < m) {
      pushSegment(segments, "delete", midA[i]);
      i += 1;
    }
    while (j < n) {
      pushSegment(segments, "insert", midB[j]);
      j += 1;
    }
  }

  if (suffix > 0) {
    pushSegment(segments, "equal", a.slice(a.length - suffix).join(""));
  }
  return segments;
}

/**
 * 判断一条 AI 审阅建议是否已失效：
 * 1) 对应字幕已被删除；
 * 2) 若记录了审阅发起时的原文快照且用户已手动改动该行，则判定失效；
 * 3) 原文已不再包含建议中的 `before`。
 */
export function isReviewSuggestionStale(
  cues: readonly SubtitleCueDto[],
  suggestion: ReviewSuggestionDto,
  baselineTexts?: Record<number, string>,
): boolean {
  const target = cues.find((cue) => cue.index === suggestion.cue_index);
  if (!target || !suggestion.before) return true;
  if (baselineTexts && suggestion.cue_index in baselineTexts) {
    if (target.text !== baselineTexts[suggestion.cue_index]) return true;
  }
  const matchCount = countReviewMatches(target.text, suggestion.before);
  if (matchCount === 0) return true;
  if (suggestion.occurrenceIndex !== undefined) {
    return (
      !Number.isInteger(suggestion.occurrenceIndex) ||
      suggestion.occurrenceIndex < 0 ||
      suggestion.occurrenceIndex >= matchCount
    );
  }
  return false;
}

export interface BatchReviewApplyResult {
  cues: SubtitleCueDto[];
  appliedIds: string[];
  modifiedIndices: number[];
}

/** 批量应用多条未失效的 AI 审阅建议，返回更新后的字幕列表与实际命中的建议 ID。 */
export function applyReviewSuggestions(
  cues: readonly SubtitleCueDto[],
  suggestions: readonly ReviewSuggestionDto[],
  baselineTexts?: Record<number, string>,
): BatchReviewApplyResult {
  let current = [...cues];
  const appliedIds: string[] = [];
  const modifiedSet = new Set<number>();

  for (const suggestion of suggestions) {
    if (isReviewSuggestionStale(current, suggestion, baselineTexts)) continue;
    const next = applyReviewSuggestion(current, suggestion);
    if (!next) continue;
    current = next;
    appliedIds.push(suggestion.id);
    modifiedSet.add(suggestion.cue_index);
  }

  return {
    cues: current,
    appliedIds,
    modifiedIndices: Array.from(modifiedSet).sort((a, b) => a - b),
  };
}

/** 任务是否已有可校对的字幕产出（完成/部分失败且导出了 SRT）。 */
export function hasSubtitleOutput(task: TaskDto): boolean {
  return Boolean(task.srt_path) && (task.status === "done" || task.status === "partial");
}
