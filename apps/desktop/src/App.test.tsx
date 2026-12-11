import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: vi.fn(),
  save: vi.fn(),
}));

vi.mock("./ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./ipc/commands")>();
  return {
    ...actual,
    isTauriRuntime: () => false,
    detectFfmpeg: vi.fn().mockResolvedValue({ ok: true, version: "7.0" }),
    listResumableTasks: vi.fn().mockResolvedValue([]),
    listLogs: vi.fn().mockResolvedValue([]),
    loadSettings: vi.fn().mockResolvedValue(undefined),
    saveSettings: vi.fn(async (s) => s),
    loadSubtitleFile: vi.fn(),
    saveSubtitleFile: vi.fn(),
  };
});

vi.mock("./ipc/events", () => ({
  subscribeTaskEvents: vi.fn().mockResolvedValue(() => {}),
  subscribeReviewProgress: vi.fn().mockResolvedValue(() => {}),
}));

import * as ipc from "./ipc/commands";
import type { TaskDto } from "./ipc/types";
import { useProof } from "./store/useProof";
import { useQueue } from "./store/useQueue";
import { DEFAULT_SETTINGS, useSettings } from "./store/useSettings";
import { useToastStore } from "./store/useToast";
import App from "./App";

function doneTask(patch: Partial<TaskDto> = {}): TaskDto {
  return {
    task_id: "t-done",
    path: "/videos/ep2.mkv",
    name: "ep2.mkv",
    status: "done",
    task_dir: "/tasks/t-done",
    primary_alignment: "an2",
    secondary_alignment: "an8",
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
    srt_path: "/videos/ep2.srt",
    subtitle_count: 1,
    ...patch,
  };
}

describe("App 队列校对未保存切换保护", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useToastStore.setState({ items: [] });
    useProof.setState(useProof.getInitialState(), true);
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: true, saving: false });
    useQueue.setState({ tasks: [doneTask()], selectedId: undefined, busy: false });
  });

  afterEach(cleanup);

  it("proof.dirty 为 true 时点击队列任务行「校对」弹窗确认，保存失败中止切换", async () => {
    useProof.setState({
      filePath: "/videos/ep1.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1000, text: "Unsaved" }],
      dirty: true,
      modified: [1],
    });
    vi.mocked(ipc.saveSubtitleFile)
      .mockRejectedValueOnce({ message: "权限不足" })
      .mockResolvedValueOnce({ path: "/videos/ep1.srt", cue_count: 1 });
    vi.mocked(ipc.loadSubtitleFile).mockResolvedValue({
      path: "/videos/ep2.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1000, text: "EP2" }],
    });

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: /校对/ }));

    expect(await screen.findByText("有未保存的字幕修改")).toBeInTheDocument();

    // 首次保存失败时中止切换，仍停留在 ep1.srt。
    fireEvent.click(screen.getByRole("button", { name: "保存并继续" }));
    await waitFor(() => expect(ipc.saveSubtitleFile).toHaveBeenCalledTimes(1));
    expect(ipc.loadSubtitleFile).not.toHaveBeenCalled();
    expect(useProof.getState().filePath).toBe("/videos/ep1.srt");

    // 再次点击保存成功并切换到 ep2.srt。
    fireEvent.click(screen.getByRole("button", { name: "保存并继续" }));
    await waitFor(() => expect(ipc.loadSubtitleFile).toHaveBeenCalledWith("/videos/ep2.srt"));
    expect(useProof.getState().filePath).toBe("/videos/ep2.srt");
  });
});
