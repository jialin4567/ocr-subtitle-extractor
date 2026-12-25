import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../ipc/commands", () => ({
  startTask: vi.fn(),
  removeTask: vi.fn(),
  listTasks: vi.fn(),
  listResumableTasks: vi.fn(),
  pauseTask: vi.fn(),
  resumeTask: vi.fn(),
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
    useQueue.setState({ tasks: [], dismissedIds: [], lastStateSeq: {}, selectedId: undefined, busy: false, error: undefined });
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

  it("clearFinished 将 cancelled 作为终态一并清理，保留 paused 与 waiting", async () => {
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
        makeTask("t-cancelled", "cancelled"),
        makeTask("t-paused", "paused"),
        makeTask("t-waiting", "waiting"),
      ],
      dismissedIds: [],
      selectedId: "t-cancelled",
    });
    vi.mocked(ipc.removeTask).mockResolvedValue(undefined);

    const removed = await useQueue.getState().clearFinished();
    expect(removed).toBe(1);
    expect(ipc.removeTask).toHaveBeenCalledTimes(1);
    expect(ipc.removeTask).toHaveBeenCalledWith({
      task_id: "t-cancelled",
      delete_dir: false,
    });
    expect(useQueue.getState().tasks.map((t) => t.task_id)).toEqual([
      "t-paused",
      "t-waiting",
    ]);
    expect(useQueue.getState().dismissedIds).toEqual(["t-cancelled"]);
    expect(useQueue.getState().selectedId).toBeUndefined();
  });

  it("applyState 按 state_seq 单调过滤过期状态事件", () => {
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
      resumable: false,
      cancelling: false,
      state_seq: 1,
    });

    useQueue.setState({
      tasks: [makeTask("t-seq", "waiting")],
      lastStateSeq: { "t-seq": 5 },
    });

    // 晚到的旧 Paused 事件（state_seq = 4 < 5）必须被忽略。
    expect(useQueue.getState().applyState("t-seq", "paused", false, 4)).toBe(false);
    expect(useQueue.getState().tasks[0].status).toBe("waiting");
    expect(useQueue.getState().lastStateSeq["t-seq"]).toBe(5);

    // 新一轮状态（state_seq = 6 >= 5）正常应用并推进 lastStateSeq。
    expect(useQueue.getState().applyState("t-seq", "probing", false, 6)).toBe(true);
    expect(useQueue.getState().tasks[0].status).toBe("probing");
    expect(useQueue.getState().lastStateSeq["t-seq"]).toBe(6);

    // 未携带 state_seq（0/undefined，兼容旧事件）仍允许应用且不倒退 lastStateSeq。
    expect(useQueue.getState().applyState("t-seq", "recognizing", true, 0)).toBe(true);
    expect(useQueue.getState().tasks[0].status).toBe("recognizing");
    expect(useQueue.getState().tasks[0].cancelling).toBe(true);
    expect(useQueue.getState().lastStateSeq["t-seq"]).toBe(6);
  });

  it("延迟的 resumeTask 与 listTasks 旧序号快照不得覆盖较新的 state_seq 状态", async () => {
    const makeTask = (
      task_id: string,
      status: TaskStatus,
      state_seq: number,
    ): TaskDto => ({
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
      cancelling: false,
      state_seq,
    });

    // 1) 应用 probing (seq=6) 后释放延迟的 resumeTask → waiting (seq=5)，保持 probing 与 seq=6。
    let resolveResume!: (task: TaskDto) => void;
    vi.mocked(ipc.resumeTask).mockImplementation(
      () =>
        new Promise<TaskDto>((resolve) => {
          resolveResume = resolve;
        }),
    );
    useQueue.setState({
      tasks: [makeTask("t-resume-stale", "paused", 4)],
      lastStateSeq: { "t-resume-stale": 4 },
    });
    const resumePromise = useQueue.getState().resume("t-resume-stale");
    await vi.waitFor(() => expect(resolveResume).toBeDefined());

    expect(
      useQueue.getState().applyState("t-resume-stale", "probing", false, 6),
    ).toBe(true);
    resolveResume(makeTask("t-resume-stale", "waiting", 5));
    await resumePromise;

    expect(useQueue.getState().tasks[0].status).toBe("probing");
    expect(useQueue.getState().lastStateSeq["t-resume-stale"]).toBe(6);

    // 2) 应用 done (seq=8) 后释放旧 listTasks → recognizing (seq=7)，保持 done 与 seq=8。
    let resolveList!: (tasks: TaskDto[]) => void;
    vi.mocked(ipc.listTasks).mockImplementation(
      () =>
        new Promise<TaskDto[]>((resolve) => {
          resolveList = resolve;
        }),
    );
    const loadPromise = useQueue.getState().loadTasks();
    await vi.waitFor(() => expect(resolveList).toBeDefined());

    expect(
      useQueue.getState().applyState("t-resume-stale", "done", false, 8),
    ).toBe(true);
    resolveList([makeTask("t-resume-stale", "recognizing", 7)]);
    await loadPromise;

    expect(useQueue.getState().tasks[0].status).toBe("done");
    expect(useQueue.getState().lastStateSeq["t-resume-stale"]).toBe(8);
  });
});
