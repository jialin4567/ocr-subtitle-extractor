import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";

import {
  addIgnoredWord,
  cancelAiReview,
  downloadDictionary,
  listDictionaries,
  loadSubtitleFile,
  saveSubtitleFile,
  spellcheckCues,
  startAiReview,
} from "./commands";
import type { SubtitleCueDto } from "./types";

const cues: SubtitleCueDto[] = [{ index: 1, start_ms: 0, end_ms: 1000, text: "hello" }];

describe("字幕校对 IPC 命令", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    // 模拟 Tauri 运行时，让 call() 走到 invoke。
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
  });

  afterEach(() => {
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
  });

  it("load_subtitle_file 顶层参数为 path", async () => {
    vi.mocked(invoke).mockResolvedValue({ path: "/a.srt", cues });
    await loadSubtitleFile("/a.srt");
    expect(invoke).toHaveBeenCalledWith("load_subtitle_file", { path: "/a.srt" });
  });

  it("save_subtitle_file 顶层参数为 req", async () => {
    vi.mocked(invoke).mockResolvedValue({ path: "/a.ass", cue_count: 1 });
    const req = { path: "/a.ass", format: "ass" as const, cues, bom: true };
    await saveSubtitleFile(req);
    expect(invoke).toHaveBeenCalledWith("save_subtitle_file", { req });
  });

  it("list_dictionaries 无参数", async () => {
    vi.mocked(invoke).mockResolvedValue({ install_dir: "/d", dictionaries: [] });
    await listDictionaries();
    expect(invoke).toHaveBeenCalledWith("list_dictionaries", undefined);
  });

  it("download_dictionary 顶层参数为 code", async () => {
    vi.mocked(invoke).mockResolvedValue({ code: "en_US" });
    await downloadDictionary("en_US");
    expect(invoke).toHaveBeenCalledWith("download_dictionary", { code: "en_US" });
  });

  it("spellcheck_cues 顶层参数为 req", async () => {
    vi.mocked(invoke).mockResolvedValue({ issues: [] });
    const req = { lang_code: "en_US", cues };
    await spellcheckCues(req);
    expect(invoke).toHaveBeenCalledWith("spellcheck_cues", { req });
  });

  it("add_ignored_word 顶层参数为 word", async () => {
    vi.mocked(invoke).mockResolvedValue(null);
    await addIgnoredWord("teh");
    expect(invoke).toHaveBeenCalledWith("add_ignored_word", { word: "teh" });
  });

  it("start_ai_review 顶层参数为 req", async () => {
    vi.mocked(invoke).mockResolvedValue({ review_id: "r1", total_batches: 1 });
    const req = { cues, profile_id: "p1", batch_size: 10 };
    await startAiReview(req);
    expect(invoke).toHaveBeenCalledWith("start_ai_review", { req });
  });

  it("cancel_ai_review 顶层参数为 review_id", async () => {
    vi.mocked(invoke).mockResolvedValue(true);
    const result = await cancelAiReview("review-1");
    expect(invoke).toHaveBeenCalledWith("cancel_ai_review", { review_id: "review-1" });
    expect(result).toBe(true);
  });
});
