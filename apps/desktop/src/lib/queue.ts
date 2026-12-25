import type { TaskDto, TaskStatus } from "../ipc/types";

const RUNNING: TaskStatus[] = ["probing", "extracting", "recognizing"];
const ENDED: TaskStatus[] = ["done", "partial", "error", "cancelled"];

export function isRunningTask(task: TaskDto): boolean {
  return RUNNING.includes(task.status);
}

/** 已结束任务：可安全从队列清理，不影响运行中与等待任务。 */
export function isEndedTask(task: TaskDto): boolean {
  return ENDED.includes(task.status);
}

/**
 * 按 task_id 稳定排序。
 * 新 id 形如 `<毫秒时间戳>-<全局序号>-<词干>`，字典序即入队顺序。
 */
export function sortQueue(tasks: TaskDto[]): TaskDto[] {
  return [...tasks].sort((a, b) => a.task_id.localeCompare(b.task_id));
}

/**
 * 下一条应被自动推进的等待任务。
 * `pausedByUser` 对应后端 auto_advance=false：手动暂停后不再自动启动后续任务。
 */
export function nextWaitingTask(tasks: TaskDto[], pausedByUser = false): TaskDto | undefined {
  if (pausedByUser) return undefined;
  if (tasks.some(isRunningTask)) return undefined;
  return sortQueue(tasks).find((task) => task.status === "waiting");
}

/** 队列中的下一条等待任务（不要求队列空闲，用于展示「当前完成后自动开始」）。 */
export function firstWaitingTask(tasks: TaskDto[]): TaskDto | undefined {
  return sortQueue(tasks).find((task) => task.status === "waiting");
}

export function hasRunningTask(tasks: TaskDto[]): boolean {
  return tasks.some(isRunningTask);
}
