import { describe, expect, it } from "vitest";

import type { TaskDto, TaskStatus } from "../ipc/types";
import { DEFAULT_SETTINGS } from "../store/useSettings";
import { isEndedTask, nextWaitingTask, sortQueue } from "./queue";

function task(id: string, status: TaskStatus): TaskDto {
  return {
    task_id: id,
    path: `/v/${id}.mkv`,
    name: `${id}.mkv`,
    status,
    task_dir: `/tasks/${id}`,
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
      batches_total: 18,
      tokens: 0,
      prompt_tokens: 0,
      completion_tokens: 0,
    },
    resumable: false,
  };
}

describe("队列自动推进", () => {
  it("按 task_id 时间顺序选择下一条等待任务", () => {
    const tasks = [task("c-3", "waiting"), task("a-1", "waiting"), task("b-2", "waiting")];
    expect(sortQueue(tasks).map((t) => t.task_id)).toEqual(["a-1", "b-2", "c-3"]);
    expect(nextWaitingTask(tasks)?.task_id).toBe("a-1");
  });

  it("时间戳+序号前缀保证按入队顺序而非文件名字典序推进", () => {
    const tasks = [
      task("1700000000002-000002-zzz", "waiting"),
      task("1700000000001-000001-aaa", "waiting"),
      task("1700000000001-000010-bbb", "waiting"),
    ];
    expect(sortQueue(tasks).map((t) => t.task_id)).toEqual([
      "1700000000001-000001-aaa",
      "1700000000001-000010-bbb",
      "1700000000002-000002-zzz",
    ]);
  });

  it("已有运行中任务时不再并行启动", () => {
    const tasks = [task("a-1", "recognizing"), task("b-2", "waiting")];
    expect(nextWaitingTask(tasks)).toBeUndefined();
  });

  it("用户手动暂停后暂停自动推进", () => {
    const tasks = [task("a-1", "paused"), task("b-2", "waiting")];
    expect(nextWaitingTask(tasks)?.task_id).toBe("b-2");
    expect(nextWaitingTask(tasks, true)).toBeUndefined();
  });

  it("isEndedTask 仅匹配 done/partial/error，排除可续跑的 paused", () => {
    expect(isEndedTask(task("1", "done"))).toBe(true);
    expect(isEndedTask(task("2", "partial"))).toBe(true);
    expect(isEndedTask(task("3", "error"))).toBe(true);
    expect(isEndedTask(task("4", "paused"))).toBe(false);
    expect(isEndedTask(task("5", "waiting"))).toBe(false);
    expect(isEndedTask(task("6", "recognizing"))).toBe(false);
  });

  it("isEndedTask 将 cancelled 视为终态，不阻塞后续等待任务自动推进", () => {
    expect(isEndedTask(task("1", "cancelled"))).toBe(true);
    const tasks = [task("a-1", "cancelled"), task("b-2", "waiting")];
    expect(nextWaitingTask(tasks)?.task_id).toBe("b-2");
  });
});
