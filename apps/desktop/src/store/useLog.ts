import { create } from "zustand";

import * as ipc from "../ipc/commands";
import type { LogPayload } from "../ipc/types";

export const LOG_LIMIT = 2000;

export type LevelFilter = "all" | "info" | "warn" | "error";

interface LogState {
  entries: LogPayload[];
  level: LevelFilter;
  autoScroll: boolean;
  error?: string;
  load: () => Promise<void>;
  append: (entry: LogPayload) => void;
  setLevel: (level: LevelFilter) => void;
  setAutoScroll: (on: boolean) => void;
  clear: () => Promise<void>;
  exportTo: (path: string) => Promise<string | undefined>;
  clearError: () => void;
}

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string };
  return e?.hint ? `${e.message ?? "操作失败"}（${e.hint}）` : String(e?.message ?? err);
}

function logKey(entry: LogPayload): string {
  return JSON.stringify([
    entry.ts,
    entry.level,
    entry.task_id ?? "",
    entry.stage ?? "",
    entry.text,
  ]);
}

/** 合并历史日志与等待期间新到达的实时日志，按完整字段计数去重并限制环形上限。 */
function mergeLogs(
  fetched: readonly LogPayload[],
  live: readonly LogPayload[],
): LogPayload[] {
  if (live.length === 0) return fetched.slice(-LOG_LIMIT);
  const counts = new Map<string, number>();
  for (const item of fetched) {
    const key = logKey(item);
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  const merged = [...fetched];
  for (const item of live) {
    const key = logKey(item);
    const remaining = counts.get(key) ?? 0;
    if (remaining > 0) {
      counts.set(key, remaining - 1);
      continue;
    }
    merged.push(item);
  }
  return merged.slice(-LOG_LIMIT);
}

let loadCount = 0;
let inFlightAppends: LogPayload[] = [];
let clearSeq = 0;

export const useLog = create<LogState>((set) => ({
  entries: [],
  level: "all",
  autoScroll: true,
  error: undefined,
  load: async () => {
    loadCount += 1;
    const myStart = inFlightAppends.length;
    const startClearSeq = clearSeq;
    try {
      const fetched = await ipc.getLogs({ limit: LOG_LIMIT });
      const live = inFlightAppends.slice(myStart);
      if (clearSeq !== startClearSeq) return;
      set({ entries: mergeLogs(fetched, live), error: undefined });
    } catch {
      // 日志读取失败不应打断主界面。
    } finally {
      loadCount = Math.max(0, loadCount - 1);
      if (loadCount === 0) inFlightAppends = [];
    }
  },
  append: (entry) => {
    if (loadCount > 0) inFlightAppends.push(entry);
    set((s) => {
      const entries = [...s.entries, entry];
      if (entries.length > LOG_LIMIT) entries.splice(0, entries.length - LOG_LIMIT);
      return { entries };
    });
  },
  setLevel: (level) => set({ level }),
  setAutoScroll: (autoScroll) => set({ autoScroll }),
  clear: async () => {
    set({ error: undefined });
    try {
      await ipc.clearLogs();
      clearSeq += 1;
      inFlightAppends = [];
      set({ entries: [], error: undefined });
    } catch (err) {
      set({ error: errorText(err) });
    }
  },
  exportTo: async (path) => {
    set({ error: undefined });
    try {
      return await ipc.exportLogs({ path });
    } catch (err) {
      set({ error: errorText(err) });
      return undefined;
    }
  },
  clearError: () => set({ error: undefined }),
}));

export function visibleLogs(entries: LogPayload[], level: LevelFilter): LogPayload[] {
  if (level === "all") return entries;
  return entries.filter((e) => e.level.toLowerCase() === level);
}

/** 级别 + 关键词组合筛选；关键词匹配文本、任务与阶段。 */
export function filterLogs(
  entries: LogPayload[],
  level: LevelFilter,
  keyword: string,
): LogPayload[] {
  const list = visibleLogs(entries, level);
  const term = keyword.trim().toLowerCase();
  if (!term) return list;
  return list.filter((e) =>
    [e.text, e.task_id ?? "", e.stage ?? ""].some((v) => v.toLowerCase().includes(term)),
  );
}

export function formatLogTime(ts: number): string {
  const d = new Date(ts);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}
