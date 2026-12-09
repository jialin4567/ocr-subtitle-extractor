import { describe, expect, it } from "vitest";

import { clamp, formatDuration, formatTokens } from "./format";
import { maskKey } from "./mask";
import { clampRoi } from "./roi";

describe("format helpers", () => {
  it("时长与 token 展示", () => {
    expect(formatDuration(65_000)).toBe("01:05");
    expect(formatDuration(3_725_000)).toBe("1:02:05");
    expect(formatTokens(999)).toBe("999");
    expect(formatTokens(1500)).toBe("1.5k");
  });

  it("clamp 与 ROI 收敛", () => {
    expect(clamp(5, 0, 1)).toBe(1);
    const roi = clampRoi({ x: 0.9, y: 0, w: 0.5, h: 2 });
    expect(roi.x).toBe(0.9);
    expect(roi.w).toBeCloseTo(0.1);
    expect(roi.h).toBe(1);
  });

  it("key 脱敏与 Rust 一致", () => {
    expect(maskKey("")).toBe("<未设置>");
    expect(maskKey("short")).toBe("*****");
    expect(maskKey("sk-1234567890abcdef")).toBe("sk-1***cdef");
  });
});
