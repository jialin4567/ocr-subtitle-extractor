import { describe, expect, it } from "vitest";

import {
  clamp,
  formatBytes,
  formatCompactTokens,
  formatCost,
  formatDuration,
  formatTokens,
} from "./format";
import { maskKey } from "./mask";
import { clampRoi } from "./roi";

describe("format helpers", () => {
  it("时长与 token 展示", () => {
    expect(formatDuration(65_000)).toBe("01:05");
    expect(formatDuration(3_725_000)).toBe("1:02:05");
    expect(formatTokens(999)).toBe("999");
    expect(formatTokens(1500)).toBe("1.5k");
    expect(formatCompactTokens(234_000)).toBe("23.4万");
    expect(formatCompactTokens(1_100_000)).toBe("110万");
    expect(formatCompactTokens(2_340)).toBe("2.3k");
    expect(formatCompactTokens(0)).toBe("0");
  });

  it("按每百万 token 单价估算费用", () => {
    expect(formatCost(1_000_000, 2)).toBe("2.00");
    expect(formatCost(120_000, 1)).toBe("0.120");
    expect(formatCost(1_000, 1)).toBe("0.0010");
    expect(formatCost(0, 1)).toBe("0.00");
  });

  it("clamp 与 ROI 收敛", () => {
    expect(clamp(5, 0, 1)).toBe(1);
    const roi = clampRoi({ x: 0.9, y: 0, w: 0.5, h: 2 });
    expect(roi.x).toBe(0.9);
    expect(roi.w).toBeCloseTo(0.1);
    expect(roi.h).toBe(1);
  });

  it("缓存容量格式化为 B/KB/MB/GB", () => {
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(-1)).toBe("0 B");
    expect(formatBytes(1024)).toBe("1.0 KB");
    expect(formatBytes(5 * 1024 * 1024)).toBe("5.0 MB");
    expect(formatBytes(500 * 1024 * 1024)).toBe("500 MB");
    expect(formatBytes(1.5 * 1024 ** 3)).toBe("1.5 GB");
  });

  it("key 脱敏与 Rust 一致", () => {
    expect(maskKey("")).toBe("<未设置>");
    expect(maskKey("short")).toBe("*****");
    expect(maskKey("sk-1234567890abcdef")).toBe("sk-1***cdef");
  });
});
