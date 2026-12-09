import { create } from "zustand";

import * as ipc from "../ipc/commands";
import type { LogPayload } from "../ipc/types";

export const LOG_LIMIT = 2000;

export type LevelFilter = "all" | "info" | "warn" | "error";

interface LogState {
  entries: LogPayload[];
  level: LevelFilter;
  autoScroll: boolean;
  listening: boolean;
  load: () => Promise<void>;
  append: (entry: LogPayload) => void;
  setLevel: (level: LevelFilter) => void;
  setAutoScroll: (on: boolean) => void;
  setListening: (on: boolean) => void;
  clear: () => Promise<void>;
  exportTo: (path: string) => Promise<string | undefined>;
}

export const useLog = create<LogState>((set) => ({
  entries: [],
  level: "all",
  autoScroll: true,
  listening: false,
  load: async () => {
    try {
      const entries = await ipc.getLogs({ limit: LOG_LIMIT });
      set({ entries: entries.slice(-LOG_LIMIT) });
    } catch {
      // 日志读取失败不应打断主界面。
    }
  },
  append: (entry) =>
    set((s) => {
      const entries = [...s.entries, entry];
      if (entries.length > LOG_LIMIT) entries.splice(0, entries.length - LOG_LIMIT);
      return { entries };
    }),
  setLevel: (level) => set({ level }),
  setAutoScroll: (autoScroll) => set({ autoScroll }),
  setListening: (listening) => set({ listening }),
  clear: async () => {
    set({ entries: [] });
    try {
      await ipc.clearLogs();
    } catch {
      // 后端清理失败时仍保留本地已清空视图。
    }
  },
  exportTo: async (path) => {
    try {
      return await ipc.exportLogs({ path });
    } catch (err) {
      console.error("导出日志失败", err);
      return undefined;
    }
  },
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
