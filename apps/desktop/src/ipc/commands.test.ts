import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";

import {
  applyMcpConfig,
  cancelTask,
  detectFfmpeg,
  getMcpStatus,
  getMcpToken,
  isTauriRuntime,
  listNetworkInterfaces,
  rotateMcpToken,
} from "./commands";

afterEach(() => {
  delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
  vi.clearAllMocks();
});

describe("ipc safety", () => {
  it("浏览器环境识别为非 Tauri", () => {
    expect(isTauriRuntime()).toBe(false);
  });

  it("非 Tauri 下调用命令抛出 not_tauri 而不是崩溃", async () => {
    await expect(detectFfmpeg()).rejects.toMatchObject({ code: "not_tauri" });
    await expect(cancelTask("task-1")).rejects.toMatchObject({ code: "not_tauri" });
    await expect(cancelTask({ task_id: "task-1" })).rejects.toMatchObject({
      code: "not_tauri",
    });
  });

  it("cancelTask 沿用 req 参数结构调用后端 cancel_task", async () => {
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
    const response = { task_id: "task-1" };
    vi.mocked(invoke).mockResolvedValue(response);

    await expect(cancelTask({ task_id: "task-1" })).resolves.toBe(response);
    expect(invoke).toHaveBeenLastCalledWith("cancel_task", { req: { task_id: "task-1" } });

    await expect(cancelTask("task-1")).resolves.toBe(response);
    expect(invoke).toHaveBeenLastCalledWith("cancel_task", { req: { task_id: "task-1" } });
  });

  it("MCP IPC 命令按约定命令名与参数结构调用", async () => {
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
    const config = {
      enabled: true,
      bind_mode: { kind: "interface_ip" as const, ip: "100.64.0.2" },
      port: 37421,
      access_mode: "read_write" as const,
    };
    const status = {
      state: "running",
      desired_config: config,
      effective_config: config,
      effective_listen_addr: "100.64.0.2:37421",
      access_mode: "read_write",
      last_error: null,
      token_configured: true,
    };
    const interfaces = [
      { name: "eth0", ip: "192.168.1.2", kind: "lan", recommended: true },
    ];
    vi.mocked(invoke)
      .mockResolvedValueOnce(status)
      .mockResolvedValueOnce(status)
      .mockResolvedValueOnce({ token: "tok-1" })
      .mockResolvedValueOnce({ token: "tok-2" })
      .mockResolvedValueOnce(interfaces);

    await expect(getMcpStatus()).resolves.toBe(status);
    expect(invoke).toHaveBeenLastCalledWith("get_mcp_status", undefined);

    await expect(applyMcpConfig(config)).resolves.toBe(status);
    expect(invoke).toHaveBeenLastCalledWith("apply_mcp_config", { config });

    await expect(getMcpToken()).resolves.toEqual({ token: "tok-1" });
    expect(invoke).toHaveBeenLastCalledWith("get_mcp_token", undefined);

    await expect(rotateMcpToken()).resolves.toEqual({ token: "tok-2" });
    expect(invoke).toHaveBeenLastCalledWith("rotate_mcp_token", undefined);

    await expect(listNetworkInterfaces()).resolves.toBe(interfaces);
    expect(invoke).toHaveBeenLastCalledWith("list_network_interfaces", undefined);
  });
});
