import { listen } from "@tauri-apps/api/event";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../ipc/commands", () => ({ isTauriRuntime: () => true }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));

import { subscribeTaskEvents } from "./events";

describe("subscribeTaskEvents", () => {
  afterEach(() => {
    vi.clearAllMocks();
  });

  it("注册中途失败时释放已成功的监听", async () => {
    const done = vi.fn();
    vi.mocked(listen).mockResolvedValueOnce(done).mockRejectedValueOnce(new Error("listen failed"));

    await expect(
      subscribeTaskEvents({ onProgress: () => {}, onState: () => {} }),
    ).rejects.toThrow("listen failed");
    expect(done).toHaveBeenCalledTimes(1);
  });

  it("cleanup 释放全部监听（StrictMode 双挂载不重复）", async () => {
    const offs = [vi.fn(), vi.fn(), vi.fn()];
    vi.mocked(listen)
      .mockResolvedValueOnce(offs[0])
      .mockResolvedValueOnce(offs[1])
      .mockResolvedValueOnce(offs[2]);

    const off = await subscribeTaskEvents({
      onProgress: () => {},
      onState: () => {},
      onLog: () => {},
    });
    off();
    off(); // 幂等：重复调用不会再次触发底层 unlisten 泄漏

    for (const fn of offs.slice(0, 3)) expect(fn).toHaveBeenCalledTimes(1);
  });
});
