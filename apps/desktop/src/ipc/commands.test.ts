import { describe, expect, it } from "vitest";

import { detectFfmpeg, isTauriRuntime } from "./commands";

describe("ipc safety", () => {
  it("浏览器环境识别为非 Tauri", () => {
    expect(isTauriRuntime()).toBe(false);
  });

  it("非 Tauri 下调用命令抛出 not_tauri 而不是崩溃", async () => {
    await expect(detectFfmpeg()).rejects.toMatchObject({ code: "not_tauri" });
  });
});
