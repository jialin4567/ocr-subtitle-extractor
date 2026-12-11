import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import { isTauriRuntime } from "./commands";
import type {
  LogPayload,
  ProgressPayload,
  ReviewProgressPayload,
  TaskStatePayload,
} from "./types";

export interface TaskEventHandlers {
  onProgress?: (payload: ProgressPayload) => void;
  onState?: (payload: TaskStatePayload) => void;
  onLog?: (payload: LogPayload) => void;
}

/** 订阅三类任务事件；返回取消订阅函数。非 Tauri 环境返回 no-op。 */
export async function subscribeTaskEvents(handlers: TaskEventHandlers): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    console.warn("[ipc] 当前不在 Tauri 运行时，任务事件不会被派发。");
    return () => {};
  }
  const unlisteners: UnlistenFn[] = [];
  const cleanup = () => {
    for (const off of unlisteners) off();
    unlisteners.length = 0;
  };
  try {
    if (handlers.onProgress) {
      unlisteners.push(await listen<ProgressPayload>("task://progress", (e) => handlers.onProgress?.(e.payload)));
    }
    if (handlers.onState) {
      unlisteners.push(await listen<TaskStatePayload>("task://state", (e) => handlers.onState?.(e.payload)));
    }
    if (handlers.onLog) {
      unlisteners.push(await listen<LogPayload>("task://log", (e) => handlers.onLog?.(e.payload)));
    }
  } catch (err) {
    // 注册中途失败时释放已成功监听，避免泄漏。
    cleanup();
    throw err;
  }
  return cleanup;
}

/** 订阅 AI 审阅进度事件（`proof://review_progress`）；非 Tauri 环境返回 no-op。 */
export async function subscribeReviewProgress(
  onProgress: (payload: ReviewProgressPayload) => void,
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    console.warn("[ipc] 当前不在 Tauri 运行时，审阅进度事件不会被派发。");
    return () => {};
  }
  return listen<ReviewProgressPayload>("proof://review_progress", (event) =>
    onProgress(event.payload),
  );
}
