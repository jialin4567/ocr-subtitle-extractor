import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";

import { autoDetectRoi } from "./commands";

describe("自动框选 IPC 命令", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
  });

  afterEach(() => {
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
  });

  it("auto_detect_roi 顶层参数为 req，并返回预填框与提示", async () => {
    const response = {
      regions: [],
      bands: [],
      samples: [],
      sampled_frames: 8,
      hit_frames: 0,
      low_confidence: true,
      backend: "tract",
      elapsed_ms: 42,
      fallback_hint: "未检测到字幕区，请手动框选",
    };
    vi.mocked(invoke).mockResolvedValue(response);
    const req = { path: "/videos/a.mkv", max_regions: 4 };
    const result = await autoDetectRoi(req);
    expect(invoke).toHaveBeenCalledWith("auto_detect_roi", { req });
    expect(result).toEqual(response);
  });
});
