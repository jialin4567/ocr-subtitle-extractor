import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";

import {
  analyzeRegionStyleRule,
  applyMcpConfig,
  cancelTask,
  detectFfmpeg,
  getMcpStatus,
  getMcpToken,
  isTauriRuntime,
  listNetworkInterfaces,
  rotateMcpToken,
} from "./commands";
import type {
  AnalyzeRegionStyleRuleRequest,
  AnalyzeRegionStyleRuleResult,
} from "./types";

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
    await expect(
      analyzeRegionStyleRule({ intent: "exclude_matching", sampleImages: ["aGVsbG8="] }),
    ).rejects.toMatchObject({ code: "not_tauri" });
    expect(invoke).not.toHaveBeenCalled();
  });

  it("analyzeRegionStyleRule 按 camelCase 入参调用 analyze_region_style_rule", async () => {
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
    const req: AnalyzeRegionStyleRuleRequest = {
      intent: "keep_matching",
      sampleImages: ["aW1nMQ=="],
      contrastImages: ["aW1nMg=="],
      path: "/videos/movie.mkv",
      timestampSec: 12.5,
      roi: { x: 0.05, y: 0.8, w: 0.9, h: 0.12 },
      captureCurrentFrame: true,
      api: {
        base_url: "https://example.com/v1",
        api_key: "sk-test",
        model: "qwen-vl-max",
        concurrency: 2,
        timeout_secs: 60,
        json_object: true,
        disable_thinking: true,
      },
      ffmpegPath: "/usr/bin/ffmpeg",
      ffprobePath: "/usr/bin/ffprobe",
    };
    const response: AnalyzeRegionStyleRuleResult = {
      usable: true,
      visualTraits: "倾斜连笔手写花体",
      contrastTraits: "端正规整无衬线黑体",
      warning: "",
      styleRule: "仅保留视觉样式明显匹配的文字",
      excludeStyleRule: "排除视觉样式匹配的文字",
      keepStyleRule: "仅保留视觉样式明显匹配的文字",
      autoApply: true,
      model: "qwen-vl-max",
      elapsedMs: 321,
    };
    vi.mocked(invoke).mockResolvedValue(response);

    await expect(analyzeRegionStyleRule(req)).resolves.toBe(response);
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("analyze_region_style_rule", { req });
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
