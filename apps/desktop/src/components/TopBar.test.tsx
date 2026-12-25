import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import type { ComponentProps } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { McpSettings, McpStatusDto } from "../ipc/types";
import { TopBar } from "./TopBar";

afterEach(cleanup);

describe("TopBar 视图切换", () => {
  it("品牌名右侧提供提取 / 字幕校对分段切换", () => {
    const onViewChange = vi.fn();
    render(
      <TopBar
        appearance="system"
        onCycleAppearance={vi.fn()}
        onAdd={vi.fn()}
        onOpenLogs={vi.fn()}
        onOpenSettings={vi.fn()}
        onStart={vi.fn()}
        canStart={false}
        view="extract"
        onViewChange={onViewChange}
      />,
    );

    expect(screen.getByText("OCR 字幕")).toBeInTheDocument();
    const icon = document.querySelector('img[src="/app-icon.svg"]');
    expect(icon).toBeInTheDocument();
    expect(icon).toHaveAttribute("width", "22");
    expect(screen.getByRole("radio", { name: "提取" })).toHaveAttribute("aria-checked", "true");
    fireEvent.click(screen.getByRole("radio", { name: "字幕校对" }));
    expect(onViewChange).toHaveBeenCalledWith("proof");
  });

  it("右上角环境检测 / 日志 / 设置图标均有明确 Tooltip 与无歧义标签", () => {
    render(
      <TopBar
        appearance="dark"
        onCycleAppearance={vi.fn()}
        onAdd={vi.fn()}
        onOpenLogs={vi.fn()}
        onOpenSettings={vi.fn()}
        onStart={vi.fn()}
        canStart
        view="extract"
        onViewChange={vi.fn()}
        onCheckEnvironment={vi.fn()}
        environmentLabel="环境/硬件检测：FFmpeg 就绪 · CUDA 可用"
      />,
    );

    expect(screen.getByRole("button", { name: "环境与硬件检测" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "打开日志" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "打开设置" })).toBeInTheDocument();

    // Tooltip 在 hover 时渲染完整说明，避免仅有图标无文字。
    fireEvent.pointerEnter(screen.getByRole("button", { name: "打开日志" }).parentElement!);
    expect(screen.getByRole("tooltip")).toHaveTextContent("日志");
  });

  it("开始提取左侧展示预估成本药丸，悬停可查看估算依据", () => {
    render(
      <TopBar
        appearance="system"
        onCycleAppearance={vi.fn()}
        onAdd={vi.fn()}
        onOpenLogs={vi.fn()}
        onOpenSettings={vi.fn()}
        onStart={vi.fn()}
        canStart
        view="extract"
        onViewChange={vi.fn()}
        costLabel="本集预计约 50 批 · 约 ¥0.24"
        costDetail="按 10:00、2 fps 采样、每批 18 行、单框区与当前单价估算（输入 ¥2.00/M · 输出 ¥8.00/M），实际以任务统计为准"
      />,
    );

    const pill = screen.getByText(/本集预计约 50 批/);
    expect(pill).toBeInTheDocument();
    fireEvent.pointerEnter(pill.parentElement!);
    expect(screen.getByRole("tooltip")).toHaveTextContent("2 fps 采样");
    expect(screen.getByRole("tooltip")).toHaveTextContent("单框区");
  });

  it("成本药丸及其外层支持收缩省略，开始提取按钮保持不可收缩", () => {
    render(
      <TopBar
        appearance="system"
        onCycleAppearance={vi.fn()}
        onAdd={vi.fn()}
        onOpenLogs={vi.fn()}
        onOpenSettings={vi.fn()}
        onStart={vi.fn()}
        canStart
        view="extract"
        onViewChange={vi.fn()}
        costLabel="本集预计约 50 批 · 约 ¥0.24"
      />,
    );

    const note = screen.getByRole("note");
    expect(note.className).toMatch(/costPill/);
    expect(note.parentElement?.className).toMatch(/costWrap/);

    const startBtn = screen.getByRole("button", { name: "开始提取" });
    expect(startBtn.className).toMatch(/startBtn/);
    expect(startBtn.parentElement?.className).toMatch(/startWrap/);
  });
});

const MCP_CONFIG: McpSettings = {
  enabled: true,
  bind_mode: { kind: "local_only" },
  port: 37421,
  access_mode: "read_only",
};

function makeMcpStatus(patch: Partial<McpStatusDto> = {}): McpStatusDto {
  return {
    state: "running",
    desired_config: MCP_CONFIG,
    effective_config: MCP_CONFIG,
    effective_listen_addr: "127.0.0.1:37421",
    access_mode: "read_only",
    last_error: null,
    token_configured: true,
    ...patch,
  };
}

function renderTopBar(extra: Partial<ComponentProps<typeof TopBar>> = {}) {
  return render(
    <TopBar
      appearance="system"
      onCycleAppearance={vi.fn()}
      onAdd={vi.fn()}
      onOpenLogs={vi.fn()}
      onOpenSettings={vi.fn()}
      onStart={vi.fn()}
      canStart={false}
      view="extract"
      onViewChange={vi.fn()}
      {...extra}
    />,
  );
}

describe("TopBar MCP 状态药丸", () => {
  it("disabled / starting / stopping / null 不渲染 MCP 药丸", () => {
    const { rerender } = renderTopBar({ mcpStatus: null });
    expect(screen.queryByRole("button", { name: /MCP/ })).not.toBeInTheDocument();

    for (const state of ["disabled", "starting", "stopping"] as const) {
      rerender(
        <TopBar
          appearance="system"
          onCycleAppearance={vi.fn()}
          onAdd={vi.fn()}
          onOpenLogs={vi.fn()}
          onOpenSettings={vi.fn()}
          onStart={vi.fn()}
          canStart={false}
          view="extract"
          onViewChange={vi.fn()}
          mcpStatus={makeMcpStatus({ state })}
        />,
      );
      expect(screen.queryByRole("button", { name: /MCP/ })).not.toBeInTheDocument();
    }
  });

  it("running 本机渲染 MCP · 本机，Tooltip 展示监听地址与权限且不含 Token", () => {
    renderTopBar({ mcpStatus: makeMcpStatus() });

    const pill = screen.getByRole("button", { name: /MCP · 本机/ });
    expect(pill).toHaveTextContent("MCP · 本机");

    fireEvent.pointerEnter(pill.parentElement!);
    const tooltip = screen.getByRole("tooltip");
    expect(tooltip).toHaveTextContent("127.0.0.1:37421");
    expect(tooltip).toHaveTextContent("仅只读");
    expect(tooltip).not.toHaveTextContent(/token/i);
  });

  it("running 远程接口渲染 MCP · 远程，并展示实际监听地址与可控制权限", () => {
    const config: McpSettings = {
      ...MCP_CONFIG,
      bind_mode: { kind: "interface_ip", ip: "192.168.1.20" },
      access_mode: "read_write",
    };
    renderTopBar({
      mcpStatus: makeMcpStatus({
        effective_config: config,
        effective_listen_addr: "192.168.1.20:37421",
        access_mode: "read_write",
      }),
    });

    const pill = screen.getByRole("button", { name: /MCP · 远程/ });
    expect(pill).toHaveTextContent("MCP · 远程");
    fireEvent.pointerEnter(pill.parentElement!);
    const tooltip = screen.getByRole("tooltip");
    expect(tooltip).toHaveTextContent("192.168.1.20:37421");
    expect(tooltip).toHaveTextContent("可控制");
  });

  it("缺少 effective_config 时按 effective_listen_addr 非回环地址判定为远程", () => {
    renderTopBar({
      mcpStatus: makeMcpStatus({
        effective_config: null,
        effective_listen_addr: "192.168.1.20:37421",
      }),
    });
    expect(screen.getByRole("button", { name: /MCP · 远程/ })).toHaveTextContent(
      "MCP · 远程",
    );
  });

  it("effective_listen_addr 为裸 ::1 或带方括号/端口的 ::1 时识别为本机回环", () => {
    for (const address of ["::1", "[::1]", "[::1]:37421", "::1:37421"]) {
      const { unmount } = renderTopBar({
        mcpStatus: makeMcpStatus({
          effective_config: null,
          effective_listen_addr: address,
        }),
      });
      expect(screen.getByRole("button", { name: /MCP · 本机/ })).toHaveTextContent(
        "MCP · 本机",
      );
      unmount();
    }
  });

  it("failed 渲染 MCP · 异常并使用危险样式，Tooltip 展示脱敏后的 last_error", () => {
    renderTopBar({
      mcpStatus: makeMcpStatus({
        state: "failed",
        last_error: "bind failed: Bearer secret-token-123 token=abc123456",
      }),
    });

    const pill = screen.getByRole("button", { name: /MCP · 异常/ });
    expect(pill).toHaveTextContent("MCP · 异常");
    expect(pill.className).toMatch(/mcpPillFailed/);

    fireEvent.pointerEnter(pill.parentElement!);
    const tooltip = screen.getByRole("tooltip");
    expect(tooltip).toHaveTextContent("bind failed");
    expect(tooltip).not.toHaveTextContent("secret-token-123");
    expect(tooltip).not.toHaveTextContent("abc123456");
  });

  it("点击 MCP 药丸触发 onOpenMcpSettings", () => {
    const onOpenMcpSettings = vi.fn();
    renderTopBar({ mcpStatus: makeMcpStatus(), onOpenMcpSettings });

    fireEvent.click(screen.getByRole("button", { name: /MCP · 本机/ }));
    expect(onOpenMcpSettings).toHaveBeenCalledTimes(1);
  });
});
