import { create } from "zustand";

import * as ipc from "../ipc/commands";
import type {
  ExportSettings,
  OcrMode,
  ResumableTaskDto,
  RoiDto,
  RunSettings,
  SubtitleAlignment,
  SubtitleWrap,
  TaskDto,
  TaskProgress,
  TaskStatus,
} from "../ipc/types";
import { isEndedTask } from "../lib/queue";
import type { SubtitleRegion } from "../lib/regions";
import { normalizeSubtitleWrap } from "../lib/subtitleWrap";
import { useSettings } from "./useSettings";

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string };
  return e?.hint ? `${e.message ?? "操作失败"}（${e.hint}）` : String(e?.message ?? err);
}

export interface StartTaskOptions {
  /** 该批视频统一使用内封 PGS 字幕轨直出 OCR（0-based）。 */
  pgsSubtitleIndex?: number;
  /** 主框区字幕位置标签；缺省 an2。 */
  primaryAlignment?: SubtitleAlignment;
  /** 副框区；PGS 直出模式下会被忽略。 */
  secondaryRoi?: RoiDto;
  /** 副框区字幕位置标签；缺省 an8。 */
  secondaryAlignment?: SubtitleAlignment;
  /** 主框区字幕首尾包装；缺省无包装。 */
  primaryWrap?: SubtitleWrap;
  /** 副框区字幕首尾包装；缺省无包装。 */
  secondaryWrap?: SubtitleWrap;
  /** 当前多字幕框配置；为空时后端回退 roi / secondary_roi。 */
  regions?: SubtitleRegion[];
}

interface QueueState {
  tasks: TaskDto[];
  resumables: ResumableTaskDto[];
  /** 本地已清理的已完成任务，避免后续刷新重新出现。 */
  dismissedIds: string[];
  /** 每个任务已应用的最新 `state_seq`，用于拦截晚于新一轮的过期状态事件。 */
  lastStateSeq: Record<string, number>;
  selectedId?: string;
  busy: boolean;
  error?: string;
  loadTasks: () => Promise<void>;
  refreshResumables: () => Promise<void>;
  select: (taskId?: string) => void;
  start: (
    paths: string[],
    roi: RoiDto | undefined,
    run: RunSettings,
    exp: ExportSettings,
    options?: StartTaskOptions,
  ) => Promise<void>;
  pause: (taskId: string) => Promise<void>;
  resume: (taskId: string) => Promise<void>;
  remove: (taskId: string, deleteDir: boolean) => Promise<void>;
  /** 清空已结束任务（done / partial / error / cancelled），保留可续跑的 paused 任务，返回成功移除的数量。 */
  clearFinished: () => Promise<number>;
  patchProgress: (taskId: string, progress: TaskProgress) => void;
  setStatus: (taskId: string, status: TaskStatus) => void;
  /** 应用 `task://state` 单对象事件：同步状态与 `cancelling`，并按 `state_seq` 忽略过期事件；返回是否实际应用。 */
  applyState: (
    taskId: string,
    status: TaskStatus,
    cancelling: boolean,
    stateSeq?: number,
  ) => boolean;
  openOutput: (taskId: string) => Promise<void>;
  openTaskDir: (taskId: string) => Promise<void>;
  revealOutput: (taskId: string) => Promise<void>;
  clearError: () => void;
}

function shouldAcceptSeq(lastSeq: number | undefined, incomingSeq: number | undefined): boolean {
  if (incomingSeq === undefined || incomingSeq <= 0) return true;
  return incomingSeq >= (lastSeq ?? 0);
}

function mergeIncomingTask(
  prevTasks: TaskDto[],
  prevSeqs: Record<string, number>,
  incoming: TaskDto,
  reset = false,
): { tasks: TaskDto[]; lastStateSeq: Record<string, number> } {
  const existingIdx = prevTasks.findIndex((t) => t.task_id === incoming.task_id);
  if (!reset && !shouldAcceptSeq(prevSeqs[incoming.task_id], incoming.state_seq)) {
    return { tasks: prevTasks, lastStateSeq: prevSeqs };
  }
  const nextTasks = prevTasks.slice();
  if (existingIdx < 0) {
    nextTasks.push(incoming);
  } else {
    nextTasks[existingIdx] = { ...nextTasks[existingIdx], ...incoming };
  }
  const nextSeqs = { ...prevSeqs };
  if (reset) {
    if (incoming.state_seq !== undefined && incoming.state_seq > 0) {
      nextSeqs[incoming.task_id] = incoming.state_seq;
    } else {
      delete nextSeqs[incoming.task_id];
    }
  } else if (incoming.state_seq !== undefined && incoming.state_seq > 0) {
    nextSeqs[incoming.task_id] = Math.max(
      nextSeqs[incoming.task_id] ?? 0,
      incoming.state_seq,
    );
  }
  return { tasks: nextTasks, lastStateSeq: nextSeqs };
}

function mergeIncomingTaskList(
  prevTasks: TaskDto[],
  prevSeqs: Record<string, number>,
  visible: TaskDto[],
): { tasks: TaskDto[]; lastStateSeq: Record<string, number> } {
  const prevById = new Map(prevTasks.map((t) => [t.task_id, t]));
  const nextSeqs = { ...prevSeqs };
  const nextTasks = visible.map((incoming) => {
    const prevTask = prevById.get(incoming.task_id);
    if (!shouldAcceptSeq(nextSeqs[incoming.task_id], incoming.state_seq)) {
      return prevTask ?? incoming;
    }
    if (incoming.state_seq !== undefined && incoming.state_seq > 0) {
      nextSeqs[incoming.task_id] = Math.max(
        nextSeqs[incoming.task_id] ?? 0,
        incoming.state_seq,
      );
    }
    return prevTask ? { ...prevTask, ...incoming } : incoming;
  });
  return { tasks: nextTasks, lastStateSeq: nextSeqs };
}

function omitTaskSeqs(
  prev: Record<string, number>,
  taskIds: string[],
): Record<string, number> {
  const next = { ...prev };
  for (const id of taskIds) {
    delete next[id];
  }
  return next;
}

export const useQueue = create<QueueState>((set, get) => ({
  tasks: [],
  resumables: [],
  dismissedIds: [],
  lastStateSeq: {},
  busy: false,
  loadTasks: async () => {
    try {
      const tasks = await ipc.listTasks();
      const dismissed = get().dismissedIds;
      const visible = tasks.filter((t) => !dismissed.includes(t.task_id));
      set((s) => mergeIncomingTaskList(s.tasks, s.lastStateSeq, visible));
    } catch (err) {
      set({ error: errorText(err) });
    }
  },
  refreshResumables: async () => {
    try {
      const resumables = await ipc.listResumableTasks();
      // 后端会把可续跑任务恢复进内存队列；随后拉取完整任务列表。
      const tasks = await ipc.listTasks();
      const dismissed = get().dismissedIds;
      const visible = tasks.filter((t) => !dismissed.includes(t.task_id));
      set((s) => ({
        resumables,
        ...mergeIncomingTaskList(s.tasks, s.lastStateSeq, visible),
      }));
    } catch (err) {
      set({ error: errorText(err) });
    }
  },
  select: (taskId) => set({ selectedId: taskId }),
  start: async (paths, roi, run, exp, options) => {
    set({ busy: true, error: undefined });
    try {
      // 保证后端流水线读到最新设置（防抖可能尚未落盘）。
      await useSettings.getState().flushSave();
      const pgsIndex = options?.pgsSubtitleIndex;
      const created = await ipc.startTask({
        paths,
        roi,
        primary_alignment: options?.primaryAlignment ?? "an2",
        secondary_alignment: options?.secondaryAlignment ?? "an8",
        primary_wrap: normalizeSubtitleWrap(options?.primaryWrap),
        secondary_wrap: normalizeSubtitleWrap(options?.secondaryWrap),
        run,
        export: exp,
        // PGS 直出不做 ROI 裁切，副框区一律不传。
        ...(pgsIndex === undefined && options?.secondaryRoi
          ? { secondary_roi: options.secondaryRoi }
          : {}),
        ...(options?.regions && options.regions.length > 0
          ? { regions: options.regions }
          : {}),
        ...(pgsIndex !== undefined ? { pgs_subtitle_index: pgsIndex } : {}),
      });
      set((s) => {
        let state = { tasks: s.tasks, lastStateSeq: s.lastStateSeq };
        for (const task of created) {
          state = mergeIncomingTask(state.tasks, state.lastStateSeq, task, true);
        }
        return { ...state, busy: false };
      });
    } catch (err) {
      set({ busy: false, error: errorText(err) });
    }
  },
  pause: async (taskId) => {
    try {
      const task = await ipc.pauseTask({ task_id: taskId });
      set((s) => mergeIncomingTask(s.tasks, s.lastStateSeq, task));
    } catch (err) {
      set({ error: errorText(err) });
    }
  },
  resume: async (taskId) => {
    try {
      // 继续任务会立即读设置，先 flush 防抖中的修改。
      await useSettings.getState().flushSave();
      const task = await ipc.resumeTask({ task_id: taskId });
      set((s) => mergeIncomingTask(s.tasks, s.lastStateSeq, task));
    } catch (err) {
      set({ error: errorText(err) });
    }
  },
  remove: async (taskId, deleteDir) => {
    try {
      await ipc.removeTask({ task_id: taskId, delete_dir: deleteDir });
      set((s) => ({
        tasks: s.tasks.filter((t) => t.task_id !== taskId),
        dismissedIds: [...s.dismissedIds, taskId],
        lastStateSeq: omitTaskSeqs(s.lastStateSeq, [taskId]),
        selectedId: s.selectedId === taskId ? undefined : s.selectedId,
      }));
    } catch (err) {
      set({ error: errorText(err) });
    }
  },
  clearFinished: async () => {
    const finished = get().tasks.filter(isEndedTask);
    if (finished.length === 0) return 0;
    const results = await Promise.allSettled(
      finished.map((task) =>
        ipc.removeTask({ task_id: task.task_id, delete_dir: false }),
      ),
    );
    const removed: string[] = [];
    let firstError: string | undefined;
    results.forEach((result, position) => {
      if (result.status === "fulfilled") removed.push(finished[position].task_id);
      else if (!firstError) firstError = errorText(result.reason);
    });
    if (removed.length > 0) {
      const removedSet = new Set(removed);
      set((s) => ({
        tasks: s.tasks.filter((t) => !removedSet.has(t.task_id)),
        dismissedIds: [...s.dismissedIds, ...removed],
        lastStateSeq: omitTaskSeqs(s.lastStateSeq, removed),
        selectedId: s.selectedId && removedSet.has(s.selectedId) ? undefined : s.selectedId,
        ...(firstError ? { error: firstError } : {}),
      }));
    } else if (firstError) {
      set({ error: firstError });
    }
    return removed.length;
  },
  patchProgress: (taskId, progress) =>
    set((s) => ({
      tasks: s.tasks.map((t) =>
        t.task_id === taskId ? { ...t, progress: { ...t.progress, ...progress } } : t,
      ),
    })),
  setStatus: (taskId, status) =>
    set((s) => ({
      tasks: s.tasks.map((t) => (t.task_id === taskId ? { ...t, status } : t)),
    })),
  applyState: (taskId, status, cancelling, stateSeq) => {
    if (!shouldAcceptSeq(get().lastStateSeq[taskId], stateSeq)) {
      return false;
    }
    set((s) => ({
      tasks: s.tasks.map((t) =>
        t.task_id === taskId
          ? {
              ...t,
              status,
              cancelling,
              ...(stateSeq !== undefined && stateSeq > 0 ? { state_seq: stateSeq } : {}),
            }
          : t,
      ),
      lastStateSeq:
        stateSeq !== undefined && stateSeq > 0
          ? {
              ...s.lastStateSeq,
              [taskId]: Math.max(s.lastStateSeq[taskId] ?? 0, stateSeq),
            }
          : s.lastStateSeq,
    }));
    return true;
  },
  openOutput: async (taskId) => {
    try {
      await ipc.openOutput({ task_id: taskId });
    } catch (err) {
      set({ error: errorText(err) });
    }
  },
  openTaskDir: async (taskId) => {
    try {
      await ipc.openTaskDir({ task_id: taskId });
    } catch (err) {
      set({ error: errorText(err) });
    }
  },
  revealOutput: async (taskId) => {
    const task = get().tasks.find((t) => t.task_id === taskId);
    if (!task?.srt_path) {
      set({ error: "该任务还没有导出字幕" });
      return;
    }
    try {
      // 只传任务 id，后端从受管任务读取 srt_path，避免任意路径定位。
      await ipc.revealInFolder(taskId);
    } catch (err) {
      set({ error: errorText(err) });
    }
  },
  clearError: () => set({ error: undefined }),
}));

export function isLoadingStatus(status: TaskStatus): boolean {
  return status === "probing" || status === "extracting" || status === "recognizing";
}

export function modeLabel(mode: OcrMode): string {
  return mode === "auto"
    ? "自动识别"
    : mode === "bilingual"
      ? "双语"
      : mode === "zh"
        ? "仅中文"
        : "仅外文";
}
