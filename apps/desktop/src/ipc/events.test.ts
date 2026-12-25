import { listen } from "@tauri-apps/api/event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../ipc/commands", () => ({ isTauriRuntime: vi.fn(() => true) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));

import { isTauriRuntime } from "./commands";
import {
  EVENT_MCP_STATUS,
  subscribeMcpStatus,
  subscribeReviewProgress,
  subscribeTaskEvents,
} from "./events";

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

  it("订阅 proof://review_progress 并转发事件负载", async () => {
    const off = vi.fn();
    let deliver: ((event: { payload: unknown }) => void) | undefined;
    vi.mocked(listen).mockImplementation(async (_event, handler) => {
      deliver = handler as (event: { payload: unknown }) => void;
      return off;
    });
    const onProgress = vi.fn();

    const unsubscribe = await subscribeReviewProgress(onProgress);
    expect(listen).toHaveBeenCalledWith("proof://review_progress", expect.any(Function));

    const payload = {
      review_id: "review-1",
      batch_index: 0,
      total_batches: 2,
      suggestions: [],
      tokens: 10,
      prompt_tokens: 8,
      completion_tokens: 2,
      done: false,
      cancelled: false,
    };
    deliver?.({ payload });
    expect(onProgress).toHaveBeenCalledWith(payload);

    unsubscribe();
    expect(off).toHaveBeenCalledOnce();
  });
});

describe("subscribeMcpStatus", () => {
  beforeEach(() => {
    vi.mocked(listen).mockReset();
    vi.mocked(isTauriRuntime).mockReset();
    vi.mocked(isTauriRuntime).mockReturnValue(true);
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("订阅 mcp://status 并透传状态负载，cleanup 幂等", async () => {
    const off = vi.fn();
    let deliver: ((event: { payload: unknown }) => void) | undefined;
    vi.mocked(listen).mockImplementation(async (_event, handler) => {
      deliver = handler as (event: { payload: unknown }) => void;
      return off;
    });
    const onStatus = vi.fn();

    expect(EVENT_MCP_STATUS).toBe("mcp://status");
    const unsubscribe = await subscribeMcpStatus(onStatus);
    expect(listen).toHaveBeenCalledWith("mcp://status", expect.any(Function));

    const payload = {
      state: "running",
      desired_config: {
        enabled: true,
        bind_mode: { kind: "local_only" },
        port: 37421,
        access_mode: "read_only",
      },
      effective_config: {
        enabled: true,
        bind_mode: { kind: "local_only" },
        port: 37421,
        access_mode: "read_only",
      },
      effective_listen_addr: "127.0.0.1:37421",
      access_mode: "read_only",
      last_error: null,
      token_configured: true,
    };
    deliver?.({ payload });
    expect(onStatus).toHaveBeenCalledWith(payload);

    unsubscribe();
    unsubscribe();
    expect(off).toHaveBeenCalledTimes(1);
  });

  it("非 Tauri 环境返回 no-op 且不注册监听", async () => {
    vi.mocked(isTauriRuntime).mockReturnValue(false);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const onStatus = vi.fn();

    const unsubscribe = await subscribeMcpStatus(onStatus);
    expect(listen).not.toHaveBeenCalled();
    expect(warn).toHaveBeenCalled();
    unsubscribe();
    unsubscribe();
    expect(onStatus).not.toHaveBeenCalled();
  });
});
