import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../ipc/commands")>();
  return {
    ...actual,
    getLogs: vi.fn(),
    clearLogs: vi.fn(),
    exportLogs: vi.fn(),
  };
});

import * as ipc from "../ipc/commands";
import { formatLogTime, LOG_LIMIT, useLog, visibleLogs } from "./useLog";
import type { LogPayload } from "../ipc/types";

const entry = (level: string, text: string, ts = 0): LogPayload => ({ ts, level, text });

describe("log helpers", () => {
  it("按级别过滤", () => {
    const logs = [entry("info", "a"), entry("warn", "b"), entry("error", "c")];
    expect(visibleLogs(logs, "all")).toHaveLength(3);
    expect(visibleLogs(logs, "warn").map((e) => e.text)).toEqual(["b"]);
  });

  it("时间格式固定为 HH:mm:ss", () => {
    const d = new Date(2026, 0, 2, 3, 4, 5).getTime();
    expect(formatLogTime(d)).toBe("03:04:05");
  });

  it("环形上限为 2000", () => {
    expect(LOG_LIMIT).toBe(2000);
  });
});

describe("useLog store", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useLog.setState(useLog.getInitialState(), true);
  });

  it("load() 等待期间通过 append 到达的实时日志会合并并去重，不再被覆盖", async () => {
    let resolveLogs!: (logs: LogPayload[]) => void;
    vi.mocked(ipc.getLogs).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveLogs = resolve;
        }),
    );

    const loadPromise = useLog.getState().load();

    const dup = entry("info", "并发重复日志", 200);
    const liveOnly = entry("warn", "等待期间新到达", 300);
    useLog.getState().append(dup);
    useLog.getState().append(liveOnly);

    resolveLogs([entry("info", "历史日志", 100), dup]);
    await loadPromise;

    expect(useLog.getState().entries).toEqual([
      entry("info", "历史日志", 100),
      dup,
      liveOnly,
    ]);
  });

  it("clear() 后端失败时不清空本地 entries，并记录可读 error", async () => {
    const initial = [entry("info", "保留日志", 100)];
    useLog.setState({ entries: initial });
    vi.mocked(ipc.clearLogs).mockRejectedValueOnce({
      message: "日志目录只读",
      hint: "请检查权限",
    });

    await useLog.getState().clear();

    expect(useLog.getState().entries).toEqual(initial);
    expect(useLog.getState().error).toBe("日志目录只读（请检查权限）");
  });

  it("exportTo() 失败时记录可读 error 并返回 undefined", async () => {
    vi.mocked(ipc.exportLogs).mockRejectedValueOnce({
      message: "磁盘空间不足",
    });

    const result = await useLog.getState().exportTo("/tmp/out.log");

    expect(result).toBeUndefined();
    expect(useLog.getState().error).toBe("磁盘空间不足");
  });
});
