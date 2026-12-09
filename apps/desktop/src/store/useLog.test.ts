import { describe, expect, it } from "vitest";

import { formatLogTime, LOG_LIMIT, visibleLogs } from "./useLog";
import type { LogPayload } from "../ipc/types";

const entry = (level: string, text: string): LogPayload => ({ ts: 0, level, text });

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
