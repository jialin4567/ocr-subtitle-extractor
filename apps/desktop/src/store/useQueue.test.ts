import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../ipc/commands", () => ({
  startTask: vi.fn(),
  removeTask: vi.fn(),
}));

import * as ipc from "../ipc/commands";
import type { RoiDto, TaskDto, TaskStatus } from "../ipc/types";
import { createRegion } from "../lib/regions";
import { DEFAULT_SETTINGS, useSettings } from "./useSettings";
import { useQueue } from "./useQueue";

const ROI: RoiDto = { x: 0.05, y: 0.8, w: 0.9, h: 0.12 };
const SECONDARY: RoiDto = { x: 0.05, y: 0.04, w: 0.9, h: 0.1 };

describe("useQueue.start 双框区/对齐透传", () => {
  afterEach(() => {
    useQueue.setState({ tasks: [], dismissedIds: [], selectedId: undefined, busy: false, error: undefined });
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: false, error: undefined });
    vi.clearAllMocks();
  });

  it("普通任务透传主/副对齐与副框区", async () => {
    vi.mocked(ipc.startTask).mockResolvedValue([]);
    await useQueue.getState().start(
      ["/videos/a.mkv"],
      ROI,
      DEFAULT_SETTINGS.run,
      DEFAULT_SETTINGS.export,
      {
        primaryAlignment: "an7",
        secondaryAlignment: "an9",
        secondaryRoi: SECONDARY,
      },
    );

    expect(ipc.startTask).toHaveBeenCalledWith({
      paths: ["/videos/a.mkv"],
      roi: ROI,
      primary_alignment: "an7",
      secondary_alignment: "an9",
      primary_wrap: { prefix: "", suffix: "" },
      secondary_wrap: { prefix: "", suffix: "" },
      secondary_roi: SECONDARY,
      run: DEFAULT_SETTINGS.run,
      export: DEFAULT_SETTINGS.export,
    });
  });

  it("透传主语/副语首尾包装，未配置时归一化为空包装", async () => {
    vi.mocked(ipc.startTask).mockResolvedValue([]);
    await useQueue.getState().start(
      ["/videos/c.mkv"],
      ROI,
      DEFAULT_SETTINGS.run,
      DEFAULT_SETTINGS.export,
      {
        primaryAlignment: "an2",
        secondaryAlignment: "an8",
        secondaryRoi: SECONDARY,
        primaryWrap: { prefix: "(", suffix: ")" },
        secondaryWrap: { prefix: "「", suffix: "」" },
      },
    );

    expect(ipc.startTask).toHaveBeenLastCalledWith(
      expect.objectContaining({
        primary_wrap: { prefix: "(", suffix: ")" },
        secondary_wrap: { prefix: "「", suffix: "」" },
      }),
    );

    vi.mocked(ipc.startTask).mockClear();
    await useQueue.getState().start(
      ["/videos/d.mkv"],
      ROI,
      DEFAULT_SETTINGS.run,
      DEFAULT_SETTINGS.export,
      { primaryAlignment: "an2", secondaryAlignment: "an8" },
    );
    expect(ipc.startTask).toHaveBeenLastCalledWith(
      expect.objectContaining({
        primary_wrap: { prefix: "", suffix: "" },
        secondary_wrap: { prefix: "", suffix: "" },
      }),
    );
  });

  it("PGS 直出不传副框区，但仍透传对齐标签", async () => {
    vi.mocked(ipc.startTask).mockResolvedValue([]);
    await useQueue.getState().start(
      ["/videos/b.mkv"],
      undefined,
      DEFAULT_SETTINGS.run,
      DEFAULT_SETTINGS.export,
      {
        pgsSubtitleIndex: 2,
        primaryAlignment: "an2",
        secondaryAlignment: "an8",
        secondaryRoi: SECONDARY,
      },
    );

    const payload = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(payload).toMatchObject({
      paths: ["/videos/b.mkv"],
      pgs_subtitle_index: 2,
      primary_alignment: "an2",
      secondary_alignment: "an8",
    });
    expect(payload).not.toHaveProperty("secondary_roi");
  });

  it("多字幕框配置非空时随入队请求透传，空数组不传", async () => {
    vi.mocked(ipc.startTask).mockResolvedValue([]);
    const regions = [
      createRegion({ slot: 1, roi: ROI, origin: "manual" }),
      createRegion({ slot: 2, roi: SECONDARY, origin: "auto" }),
    ];
    await useQueue.getState().start(
      ["/videos/e.mkv"],
      ROI,
      DEFAULT_SETTINGS.run,
      DEFAULT_SETTINGS.export,
      { regions },
    );
    expect(ipc.startTask).toHaveBeenLastCalledWith(
      expect.objectContaining({ regions, roi: ROI }),
    );

    vi.mocked(ipc.startTask).mockClear();
    await useQueue.getState().start(
      ["/videos/f.mkv"],
      ROI,
      DEFAULT_SETTINGS.run,
      DEFAULT_SETTINGS.export,
      { regions: [] },
    );
    expect(vi.mocked(ipc.startTask).mock.calls[0][0]).not.toHaveProperty("regions");
  });

  it("clearFinished 仅清理 done/partial/error，保留 paused 任务且不写入 dismissedIds", async () => {
    const makeTask = (task_id: string, status: TaskStatus): TaskDto => ({
      task_id,
      path: `/v/${task_id}.mkv`,
      name: `${task_id}.mkv`,
      status,
      task_dir: `/tasks/${task_id}`,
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
        batches_total: 10,
        tokens: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
      },
      resumable: status === "paused",
    });

    useQueue.setState({
      tasks: [
        makeTask("t-done", "done"),
        makeTask("t-partial", "partial"),
        makeTask("t-error", "error"),
        makeTask("t-paused", "paused"),
        makeTask("t-waiting", "waiting"),
      ],
      dismissedIds: [],
      selectedId: "t-done",
    });
    vi.mocked(ipc.removeTask).mockResolvedValue(undefined);

    const removed = await useQueue.getState().clearFinished();
    expect(removed).toBe(3);
    expect(ipc.removeTask).toHaveBeenCalledTimes(3);
    expect(ipc.removeTask).not.toHaveBeenCalledWith(
      expect.objectContaining({ task_id: "t-paused" }),
    );
    expect(useQueue.getState().tasks.map((t) => t.task_id)).toEqual([
      "t-paused",
      "t-waiting",
    ]);
    expect(useQueue.getState().dismissedIds).toEqual(["t-done", "t-partial", "t-error"]);
    expect(useQueue.getState().selectedId).toBeUndefined();
  });
});
