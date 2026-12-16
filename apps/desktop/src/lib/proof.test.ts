import { describe, expect, it } from "vitest";

import type {
  ReviewSuggestionDto,
  SpellcheckIssueDto,
  SubtitleCueDto,
  TaskDto,
} from "../ipc/types";
import {
  applyIssueReplacement,
  applyReviewSuggestion,
  applyReviewSuggestionDetail,
  applyReviewSuggestions,
  countReviewCategories,
  countReviewMatches,
  cueSeekTargetMs,
  diffText,
  filterCues,
  formatCueRange,
  formatFromPath,
  formatMsToTimecode,
  formatTimecode,
  groupIssuesByCue,
  hasSubtitleOutput,
  isReviewSuggestionStale,
  isValidCueRange,
  parseTimecodeToMs,
  replaceExtension,
  stripAssTags,
} from "./proof";
import { DEFAULT_SETTINGS } from "../store/useSettings";

function cue(index: number, text: string, start = 0, end = 1000): SubtitleCueDto {
  return { index, start_ms: start, end_ms: end, text };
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

function task(patch: Partial<TaskDto> = {}): TaskDto {
  return {
    task_id: "t-1",
    path: "/videos/a.mkv",
    name: "a.mkv",
    status: "done",
    task_dir: "/tasks/t-1",
    primary_alignment: "an2",
    secondary_alignment: "an8",
    primary_wrap: { prefix: "", suffix: "" },
    secondary_wrap: { prefix: "", suffix: "" },
    run: DEFAULT_SETTINGS.run,
    export: DEFAULT_SETTINGS.export,
    progress: {
      frames_extracted: 0,
      frames_kept: 0,
      batches_done: 0,
      batches_total: 0,
      tokens: 0,
      prompt_tokens: 0,
      completion_tokens: 0,
    },
    resumable: false,
    ...patch,
  };
}

describe("时间码与格式工具", () => {
  it("毫秒格式化为 SRT / ASS 两种时间码", () => {
    expect(formatTimecode(3_723_045)).toBe("01:02:03,045");
    expect(formatTimecode(3_723_045, ".")).toBe("01:02:03.045");
    expect(formatTimecode(-5)).toBe("00:00:00,000");
    expect(formatTimecode(Number.NaN)).toBe("00:00:00,000");
  });

  it("表格时间轴为 start --> end", () => {
    expect(formatCueRange(cue(1, "x", 65_000, 67_500))).toBe(
      "00:01:05,000 --> 00:01:07,500",
    );
  });

  it("按扩展名推断格式并替换扩展名", () => {
    expect(formatFromPath("/a/b.srt")).toBe("srt");
    expect(formatFromPath("/a/b.ASS")).toBe("ass");
    expect(formatFromPath("/a/b.ssa")).toBe("ass");
    expect(formatFromPath("/a/b.vtt")).toBe("vtt");
    expect(formatFromPath("/a/b")).toBe("srt");
    expect(replaceExtension("/a/b.srt", "vtt")).toBe("/a/b.vtt");
    expect(replaceExtension("C:\\a\\b.ass", "srt")).toBe("C:\\a\\b.srt");
  });
});

describe("时间轴解析、格式化与区间校验", () => {
  it("解析 HH:MM:SS,mmm 与 HH:MM:SS.mmm", () => {
    expect(parseTimecodeToMs("01:02:03,045")).toBe(3_723_045);
    expect(parseTimecodeToMs("01:02:03.045")).toBe(3_723_045);
    expect(parseTimecodeToMs("00:00:00,000")).toBe(0);
    expect(parseTimecodeToMs("  00:00:01,500  ")).toBe(1_500);
  });

  it("解析 MM:SS,mmm 与 MM:SS.mmm 简写", () => {
    expect(parseTimecodeToMs("02:03,500")).toBe(123_500);
    expect(parseTimecodeToMs("02:03.5")).toBe(123_500);
    expect(parseTimecodeToMs("0:01,250")).toBe(1_250);
  });

  it("拒绝非法格式、越界分秒与负数", () => {
    expect(parseTimecodeToMs("")).toBeNull();
    expect(parseTimecodeToMs("abc")).toBeNull();
    expect(parseTimecodeToMs("00:60:00,000")).toBeNull();
    expect(parseTimecodeToMs("00:00:60,000")).toBeNull();
    expect(parseTimecodeToMs("00:00:00,1000")).toBeNull();
    expect(parseTimecodeToMs("-00:00:01,000")).toBeNull();
    expect(parseTimecodeToMs("00:00,1,000")).toBeNull();
  });

  it("毫秒格式化为标准 HH:MM:SS,mmm 并可往返解析", () => {
    expect(formatMsToTimecode(3_723_045)).toBe("01:02:03,045");
    expect(formatMsToTimecode(0)).toBe("00:00:00,000");
    expect(parseTimecodeToMs(formatMsToTimecode(987_654))).toBe(987_654);
  });

  it("校验时间区间要求起点非负且终点严格晚于起点", () => {
    expect(isValidCueRange(0, 1_000)).toBe(true);
    expect(isValidCueRange(1_000, 1_000)).toBe(false);
    expect(isValidCueRange(1_000, 900)).toBe(false);
    expect(isValidCueRange(-1, 1_000)).toBe(false);
    expect(isValidCueRange(Number.NaN, 1_000)).toBe(false);
  });
});

describe("行内时间轴解析与格式化", () => {
  it("解析 HH/MM/SS 与逗号/句点毫秒分隔", () => {
    expect(parseTimecodeToMs("01:02:03,045")).toBe(3_723_045);
    expect(parseTimecodeToMs("01:02:03.045")).toBe(3_723_045);
    expect(parseTimecodeToMs("02:03,500")).toBe(123_500);
    expect(parseTimecodeToMs("02:03.500")).toBe(123_500);
    expect(parseTimecodeToMs("00:00:00,001")).toBe(1);
    expect(parseTimecodeToMs(" 01:02:03,045 ")).toBe(3_723_045);
  });

  it("拒绝格式错误或分秒/毫秒越界的时间码", () => {
    expect(parseTimecodeToMs("")).toBeNull();
    expect(parseTimecodeToMs("abc")).toBeNull();
    expect(parseTimecodeToMs("00:60:00,000")).toBeNull();
    expect(parseTimecodeToMs("00:00:60,000")).toBeNull();
    expect(parseTimecodeToMs("00:00:00,1000")).toBeNull();
    expect(parseTimecodeToMs("1:2")).toBeNull();
    expect(parseTimecodeToMs("00:00:00")).toBeNull();
  });

  it("格式化回标准 HH:MM:SS,mmm 并与解析互逆", () => {
    expect(formatMsToTimecode(3_723_045)).toBe("01:02:03,045");
    expect(formatMsToTimecode(0)).toBe("00:00:00,000");
    expect(parseTimecodeToMs(formatMsToTimecode(98_765))).toBe(98_765);
  });

  it("时间区间要求起点非负且终点严格晚于起点", () => {
    expect(isValidCueRange(0, 1)).toBe(true);
    expect(isValidCueRange(1_000, 2_000)).toBe(true);
    expect(isValidCueRange(-1, 1_000)).toBe(false);
    expect(isValidCueRange(1_000, 1_000)).toBe(false);
    expect(isValidCueRange(2_000, 1_000)).toBe(false);
    expect(isValidCueRange(Number.NaN, 1_000)).toBe(false);
  });
});

describe("字幕筛选与问题聚合", () => {
  const cues = [cue(1, "Hello world"), cue(2, "Second line"), cue(11, "World again")];

  it("按关键词同时匹配文本与序号", () => {
    expect(
      filterCues(cues, { search: "world", onlyModified: false, onlyIssues: false }, [], []),
    ).toHaveLength(2);
    expect(
      filterCues(cues, { search: "11", onlyModified: false, onlyIssues: false }, [], []),
    ).toEqual([cues[2]]);
  });

  it("仅已修改 / 仅有拼写问题可叠加关键词过滤", () => {
    const issues = [issue({ cue_index: 2 })];
    expect(
      filterCues(cues, { search: "", onlyModified: true, onlyIssues: false }, [1, 11], issues),
    ).toEqual([cues[0], cues[2]]);
    expect(
      filterCues(cues, { search: "", onlyModified: false, onlyIssues: true }, [], issues),
    ).toEqual([cues[1]]);
    expect(
      filterCues(cues, { search: "world", onlyModified: true, onlyIssues: false }, [1], []),
    ).toEqual([cues[0]]);
  });

  it("按 cue 序号聚合问题并保持顺序", () => {
    const first = issue();
    const second = issue({ word: "wrld", start_char: 6, end_char: 10 });
    const grouped = groupIssuesByCue([first, second, issue({ cue_index: 2 })]);
    expect(grouped.get(1)).toEqual([first, second]);
    expect(grouped.get(2)).toHaveLength(1);
  });
});

describe("拼写问题替换", () => {
  it("替换单词并同步调整同一字幕里后续问题的下标", () => {
    // emoji 占一个 Unicode 标量，验证 start_char 使用字符而非 UTF-16 下标。
    const cues = [cue(1, "😀 teh cat")];
    const issues = [
      issue({ start_char: 2, end_char: 5, suggestions: ["the"] }),
      issue({ cue_index: 1, word: "cat", start_char: 6, end_char: 9, suggestions: ["cat"] }),
    ];

    const result = applyIssueReplacement(cues, issues, issues[0], "thee");
    expect(result.cues[0].text).toBe("😀 thee cat");
    expect(result.issues).toHaveLength(1);
    expect(result.issues[0]).toMatchObject({ word: "cat", start_char: 7, end_char: 10 });
  });

  it("替换后删除目标问题，其余问题保持不变", () => {
    const cues = [cue(1, "teh cat"), cue(2, "teh dog")];
    const issues = [issue(), issue({ cue_index: 2 })];
    const result = applyIssueReplacement(cues, issues, issues[0], "the");
    expect(result.cues).toEqual([cue(1, "the cat"), cues[1]]);
    expect(result.issues).toEqual([issues[1]]);
  });

  it("找不到对应字幕时原样返回副本", () => {
    const cues = [cue(1, "teh")];
    const result = applyIssueReplacement(cues, [], issue({ cue_index: 9 }), "the");
    expect(result.matched).toBe(false);
    expect(result.cues).toEqual(cues);
    expect(result.cues).not.toBe(cues);
  });

  it("原词与 [start_char, end_char] 不匹配或下标越界时拒绝替换", () => {
    const cues = [cue(1, "another word")];
    const issues = [issue({ start_char: 0, end_char: 3, word: "teh" })];
    const mismatch = applyIssueReplacement(cues, issues, issues[0], "the");
    expect(mismatch.matched).toBe(false);
    expect(mismatch.cues).toEqual(cues);
    expect(mismatch.issues).toEqual(issues);

    const outOfBounds = applyIssueReplacement(
      [cue(1, "ab")],
      issues,
      issue({ start_char: 0, end_char: 5, word: "teh" }),
      "the",
    );
    expect(outOfBounds.matched).toBe(false);
  });
});

describe("AI 审阅建议", () => {
  const suggestion: ReviewSuggestionDto = {
    id: "r1",
    cue_index: 1,
    category: "spelling",
    before: "teh",
    after: "the",
  };

  it("替换字幕中首次出现的 before", () => {
    const cues = [cue(1, "teh cat and teh dog")];
    const next = applyReviewSuggestion(cues, suggestion);
    expect(next?.[0].text).toBe("the cat and teh dog");
  });

  it("同句多次出现 before 时支持按 occurrenceIndex 精确替换并返回 matchCount / ambiguous", () => {
    const cues = [cue(1, "teh cat and teh dog and teh bird")];
    expect(countReviewMatches(cues[0].text, "teh")).toBe(3);

    // 未指定 occurrenceIndex：兼容首次替换，并标记 matchCount=3 与 ambiguous=true。
    const detailDefault = applyReviewSuggestionDetail(cues, suggestion);
    expect(detailDefault.matched).toBe(true);
    expect(detailDefault.matchCount).toBe(3);
    expect(detailDefault.appliedOccurrence).toBe(0);
    expect(detailDefault.ambiguous).toBe(true);
    expect(detailDefault.cues[0].text).toBe("the cat and teh dog and teh bird");

    // 指定 occurrenceIndex=1（第 2 处）与 occurrenceIndex=2（第 3 处）精确替换且无歧义。
    const second = applyReviewSuggestionDetail(cues, { ...suggestion, occurrenceIndex: 1 });
    expect(second.matched).toBe(true);
    expect(second.matchCount).toBe(3);
    expect(second.appliedOccurrence).toBe(1);
    expect(second.ambiguous).toBe(false);
    expect(second.cues[0].text).toBe("teh cat and the dog and teh bird");

    const third = applyReviewSuggestion(cues, { ...suggestion, occurrenceIndex: 2 });
    expect(third?.[0].text).toBe("teh cat and teh dog and the bird");

    // 越界或负数 occurrenceIndex 返回 undefined / matched=false。
    expect(applyReviewSuggestion(cues, { ...suggestion, occurrenceIndex: 3 })).toBeUndefined();
    expect(applyReviewSuggestion(cues, { ...suggestion, occurrenceIndex: -1 })).toBeUndefined();
    expect(
      isReviewSuggestionStale(cues, { ...suggestion, occurrenceIndex: 3 }),
    ).toBe(true);
    expect(
      isReviewSuggestionStale(cues, { ...suggestion, occurrenceIndex: 2 }),
    ).toBe(false);
  });

  it("未命中时返回 undefined", () => {
    expect(applyReviewSuggestion([cue(1, "nothing")], suggestion)).toBeUndefined();
    expect(applyReviewSuggestion([cue(2, "teh")], suggestion)).toBeUndefined();
  });

  it("diffText 支持英文词级与中文字符级差异切分", () => {
    expect(diffText("teh cat", "the cat")).toEqual([
      { kind: "delete", text: "teh" },
      { kind: "insert", text: "the" },
      { kind: "equal", text: " cat" },
    ]);

    expect(diffText("你好世介！", "你好世界！")).toEqual([
      { kind: "equal", text: "你好世" },
      { kind: "delete", text: "介" },
      { kind: "insert", text: "界" },
      { kind: "equal", text: "！" },
    ]);

    expect(diffText("same", "same")).toEqual([{ kind: "equal", text: "same" }]);
    expect(diffText("", "new")).toEqual([{ kind: "insert", text: "new" }]);
    expect(diffText("old", "")).toEqual([{ kind: "delete", text: "old" }]);
  });

  it("countReviewCategories 统计各分类条数", () => {
    const items: ReviewSuggestionDto[] = [
      { ...suggestion, id: "1", category: "spelling" },
      { ...suggestion, id: "2", category: "grammar" },
      { ...suggestion, id: "3", category: "spelling" },
      { ...suggestion, id: "4", category: "punctuation" },
      { ...suggestion, id: "5", category: "casing" },
      { ...suggestion, id: "6", category: "other" },
    ];
    expect(countReviewCategories(items)).toEqual({
      all: 6,
      spelling: 2,
      grammar: 1,
      punctuation: 1,
      casing: 1,
      other: 1,
    });
  });

  it("isReviewSuggestionStale 检测原文变化或被手动修改", () => {
    const baseline = { 1: "teh cat" };
    expect(isReviewSuggestionStale([cue(1, "teh cat")], suggestion, baseline)).toBe(false);
    // 即使仍包含子串 "teh"，但整行已被手动改写，也应判定失效。
    expect(isReviewSuggestionStale([cue(1, "teh dog")], suggestion, baseline)).toBe(true);
    expect(isReviewSuggestionStale([cue(2, "teh cat")], suggestion, baseline)).toBe(true);
    expect(isReviewSuggestionStale([cue(1, "no match")], suggestion)).toBe(true);
  });

  it("applyReviewSuggestions 批量应用有效建议并跳过失效条目", () => {
    const cues = [cue(1, "teh cat"), cue(2, "i has apple"), cue(3, "edited manually")];
    const items: ReviewSuggestionDto[] = [
      suggestion,
      {
        id: "r2",
        cue_index: 2,
        category: "grammar",
        before: "i has apple",
        after: "I have an apple",
      },
      {
        id: "r3",
        cue_index: 3,
        category: "other",
        before: "old text",
        after: "new text",
      },
    ];
    const result = applyReviewSuggestions(cues, items, {
      1: "teh cat",
      2: "i has apple",
      3: "old text",
    });
    expect(result.appliedIds).toEqual(["r1", "r2"]);
    expect(result.modifiedIndices).toEqual([1, 2]);
    expect(result.cues.map((c) => c.text)).toEqual([
      "the cat",
      "I have an apple",
      "edited manually",
    ]);
  });
});

describe("任务字幕产出判断", () => {
  it("仅完成 / 部分失败且存在 SRT 路径时可进入校对", () => {
    expect(hasSubtitleOutput(task({ srt_path: "/v/a.srt" }))).toBe(true);
    expect(hasSubtitleOutput(task({ status: "partial", srt_path: "/v/a.srt" }))).toBe(true);
    expect(hasSubtitleOutput(task({ status: "error", srt_path: "/v/a.srt" }))).toBe(false);
    expect(hasSubtitleOutput(task({ status: "done" }))).toBe(false);
  });
});

describe("识别结果跳帧与对照文本", () => {
  it("跳帧目标取起点 + 最多 300ms 的区间中点", () => {
    expect(cueSeekTargetMs({ index: 1, start_ms: 1_000, end_ms: 2_000, text: "" })).toBe(1_300);
    expect(cueSeekTargetMs({ index: 1, start_ms: 1_000, end_ms: 1_200, text: "" })).toBe(1_100);
    // 非法区间（end < start）回退到起点，绝不产生负时间。
    expect(cueSeekTargetMs({ index: 1, start_ms: 500, end_ms: 100, text: "" })).toBe(500);
  });

  it("剥离 ASS 覆盖标签并还原换行", () => {
    expect(stripAssTags("{\\an2}你好\\N世界")).toBe("你好\n世界");
    expect(stripAssTags("plain text")).toBe("plain text");
  });
});
