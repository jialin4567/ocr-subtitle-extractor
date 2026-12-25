import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ipc/commands")>();
  return {
    ...actual,
    isTauriRuntime: vi.fn(() => false),
    getMcpStatus: vi.fn(),
    applyMcpConfig: vi.fn(),
    getMcpToken: vi.fn(),
    rotateMcpToken: vi.fn(),
    listNetworkInterfaces: vi.fn(),
  };
});

vi.mock("../../ipc/events", () => ({
  subscribeMcpStatus: vi.fn(),
}));

vi.mock("../../lib/clipboard", () => ({
  copyText: vi.fn(),
}));

import * as ipc from "../../ipc/commands";
import * as events from "../../ipc/events";
import type { McpSettings, McpStatusDto, NetworkInterfaceDto } from "../../ipc/types";
import { copyText } from "../../lib/clipboard";
import { DEFAULT_SETTINGS, useSettings } from "../../store/useSettings";
import { useToastStore } from "../../store/useToast";
import { McpSection } from "./McpSection";

const CONFIG: McpSettings = {
  enabled: false,
  bind_mode: { kind: "local_only" },
  port: 37421,
  access_mode: "read_only",
};

const STATUS: McpStatusDto = {
  state: "disabled",
  desired_config: CONFIG,
  effective_config: null,
  effective_listen_addr: null,
  access_mode: "read_only",
  last_error: null,
  token_configured: true,
};

const INTERFACES: NetworkInterfaceDto[] = [
  { name: "eth0", ip: "192.168.1.20", kind: "lan", recommended: false },
  { name: "tailscale0", ip: "100.64.0.5", kind: "tailscale", recommended: true },
  { name: "lo", ip: "127.0.0.1", kind: "loopback", recommended: false },
];

function toastMessages() {
  return useToastStore.getState().items.map((item) => `${item.message} ${item.details ?? ""}`);
}

describe("McpSection", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(ipc.getMcpStatus).mockResolvedValue(STATUS);
    vi.mocked(ipc.listNetworkInterfaces).mockResolvedValue(INTERFACES);
    vi.mocked(ipc.getMcpToken).mockResolvedValue({ token: "secret-token-123" });
    vi.mocked(ipc.applyMcpConfig).mockImplementation(async (config) => ({
      ...STATUS,
      desired_config: config,
      effective_config: config.enabled ? config : null,
      effective_listen_addr: config.enabled ? "127.0.0.1:37421" : null,
      state: config.enabled ? "running" : "disabled",
      access_mode: config.access_mode,
    }));
    vi.mocked(ipc.rotateMcpToken).mockResolvedValue({ token: "rotated-token-456" });
    vi.mocked(events.subscribeMcpStatus).mockResolvedValue(() => {});
    vi.mocked(copyText).mockResolvedValue(true);
    useSettings.setState({
      settings: DEFAULT_SETTINGS,
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });
    useToastStore.setState({ items: [] });
  });

  afterEach(cleanup);

  it("独立草稿改动不写入设置，点击应用才调用 applyMcpConfig", async () => {
    render(<McpSection />);
    expect(await screen.findByText("已停用（disabled）")).toBeInTheDocument();

    const toggle = screen.getByRole("switch", { name: "启用 MCP 服务" });
    expect(toggle).toHaveAttribute("aria-checked", "false");
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-checked", "true");
    expect(useSettings.getState().settings).toEqual(DEFAULT_SETTINGS);
    expect(ipc.applyMcpConfig).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "应用" }));
    await waitFor(() => expect(ipc.applyMcpConfig).toHaveBeenCalledTimes(1));
    expect(ipc.applyMcpConfig).toHaveBeenCalledWith({
      enabled: true,
      bind_mode: { kind: "local_only" },
      port: 37421,
      access_mode: "read_only",
    });
    expect(useSettings.getState().settings).toEqual(DEFAULT_SETTINGS);
    await waitFor(() =>
      expect(toastMessages().some((text) => text.includes("MCP 服务配置已应用"))).toBe(true),
    );
  });

  it("端口小于 1024 时展示行内错误并阻止提交", async () => {
    render(<McpSection />);
    await screen.findByText("已停用（disabled）");

    const portInput = screen.getByLabelText("监听端口") as HTMLInputElement;
    fireEvent.change(portInput, { target: { value: "80" } });
    expect(screen.getByRole("alert")).toHaveTextContent("监听端口需在 1024–65535 范围内");

    fireEvent.click(screen.getByRole("button", { name: "应用" }));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(ipc.applyMcpConfig).not.toHaveBeenCalled();
  });

  it("地址选择器展示 Tailscale 推荐与局域网 IP，选中 LAN 时提示明文 HTTP", async () => {
    render(<McpSection />);
    await screen.findByText("已停用（disabled）");

    const select = screen.getByLabelText("监听地址") as HTMLSelectElement;
    await waitFor(() =>
      expect(
        Array.from(select.options).some((option) => option.textContent?.includes("100.64.0.5")),
      ).toBe(true),
    );
    const labels = Array.from(select.options).map((option) => option.textContent ?? "");
    expect(labels[0]).toContain("127.0.0.1 (仅本机)");
    expect(labels.some((label) => label.includes("100.64.0.5") && label.includes("Tailscale 推荐"))).toBe(
      true,
    );
    expect(labels.some((label) => label.includes("192.168.1.20") && label.includes("局域网 IP"))).toBe(
      true,
    );

    fireEvent.change(select, { target: { value: "ip:192.168.1.20" } });
    const warning = await screen.findByRole("alert");
    expect(warning).toHaveTextContent("明文 HTTP");
    expect(warning).toHaveTextContent("Tailscale");
    expect(warning).toHaveTextContent("HTTPS 反向代理");

    fireEvent.change(select, { target: { value: "ip:100.64.0.5" } });
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("当前配置 IP 不在网卡列表时仍保留选项", async () => {
    const config: McpSettings = {
      ...CONFIG,
      bind_mode: { kind: "interface_ip", ip: "10.0.0.99" },
    };
    vi.mocked(ipc.getMcpStatus).mockResolvedValue({
      ...STATUS,
      desired_config: config,
      effective_config: config,
      effective_listen_addr: "10.0.0.99:37421",
      state: "running",
    });

    render(<McpSection />);
    expect(await screen.findByText("运行中（running）")).toBeInTheDocument();
    await waitFor(() =>
      expect(screen.getByLabelText("监听地址")).toHaveValue("ip:10.0.0.99"),
    );
    expect(
      screen.getByRole("option", { name: /10\.0\.0\.99（当前配置）/ }),
    ).toBeInTheDocument();
  });

  it("Token 默认掩码，支持显隐切换、复制与行内二次确认重置", async () => {
    render(<McpSection />);
    const tokenInput = (await screen.findByLabelText("MCP Token")) as HTMLInputElement;
    await waitFor(() => expect(tokenInput.value).toBe("secret-token-123"));
    expect(tokenInput).toHaveAttribute("type", "password");

    fireEvent.click(screen.getByRole("button", { name: "显示 Token" }));
    expect(tokenInput).toHaveAttribute("type", "text");
    fireEvent.click(screen.getByRole("button", { name: "隐藏 Token" }));
    expect(tokenInput).toHaveAttribute("type", "password");

    fireEvent.click(screen.getByRole("button", { name: "复制 Token" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledWith("secret-token-123"));
    await waitFor(() =>
      expect(toastMessages().some((text) => text.includes("已复制 MCP Token"))).toBe(true),
    );

    fireEvent.click(screen.getByRole("button", { name: "重置 Token" }));
    expect(ipc.rotateMcpToken).not.toHaveBeenCalled();
    const confirmBox = screen.getByRole("region", { name: "确认重置 MCP Token" });
    expect(confirmBox).toHaveTextContent("旧 Token 会立即失效");

    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    expect(ipc.rotateMcpToken).not.toHaveBeenCalled();
    expect(screen.queryByRole("region", { name: "确认重置 MCP Token" })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "重置 Token" }));
    fireEvent.click(screen.getByRole("button", { name: "确认重置" }));
    await waitFor(() => expect(ipc.rotateMcpToken).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(tokenInput.value).toBe("rotated-token-456"));
    expect(screen.queryByRole("region", { name: "确认重置 MCP Token" })).not.toBeInTheDocument();
    await waitFor(() =>
      expect(toastMessages().some((text) => text.includes("已重置 MCP Token"))).toBe(true),
    );
  });

  it("复制连接配置与含 Token 配置分别生成占位符 JSON 和真实 Token JSON", async () => {
    vi.mocked(ipc.getMcpStatus).mockResolvedValue({
      ...STATUS,
      state: "running",
      desired_config: { ...CONFIG, enabled: true },
      effective_config: { ...CONFIG, enabled: true },
      effective_listen_addr: "127.0.0.1:37421",
    });
    render(<McpSection />);
    await screen.findByText("运行中（running）");
    const tokenInput = screen.getByLabelText("MCP Token") as HTMLInputElement;
    await waitFor(() => expect(tokenInput.value).toBe("secret-token-123"));

    fireEvent.click(screen.getByRole("button", { name: "复制连接配置（不含密钥）" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledTimes(1));
    const placeholderJson = vi.mocked(copyText).mock.calls[0][0];
    expect(placeholderJson).toContain("http://127.0.0.1:37421/mcp");
    expect(placeholderJson).toContain("Bearer <YOUR_MCP_TOKEN>");
    expect(placeholderJson).not.toContain("secret-token-123");
    expect(JSON.parse(placeholderJson).mcpServers["ocr-desktop"].url).toBe(
      "http://127.0.0.1:37421/mcp",
    );

    fireEvent.click(screen.getByRole("button", { name: "复制含 Token 配置" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledTimes(2));
    const tokenJson = vi.mocked(copyText).mock.calls[1][0];
    expect(tokenJson).toContain("http://127.0.0.1:37421/mcp");
    expect(tokenJson).toContain("Bearer secret-token-123");
    await waitFor(() =>
      expect(
        toastMessages().some((text) =>
          text.includes("已复制含敏感密钥的连接配置，请勿泄露"),
        ),
      ).toBe(true),
    );
  });

  it("failed 状态展示 last_error", async () => {
    vi.mocked(ipc.getMcpStatus).mockResolvedValue({
      ...STATUS,
      state: "failed",
      last_error: "端口 37421 已被占用",
    });
    render(<McpSection />);
    expect(await screen.findByText("异常（failed）")).toBeInTheDocument();
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("端口 37421 已被占用");
    expect(screen.getByText("未监听")).toBeInTheDocument();
  });

  it("没有有效监听地址时展示未监听提示并禁用两个连接配置复制按钮", async () => {
    vi.mocked(ipc.getMcpStatus).mockResolvedValue({
      ...STATUS,
      desired_config: {
        ...CONFIG,
        bind_mode: { kind: "interface_ip", ip: "fd00::1" },
        port: 37422,
      },
    });
    render(<McpSection />);
    await screen.findByText("已停用（disabled）");
    expect(screen.getByText("未监听 / 请先启用并应用服务")).toBeInTheDocument();
    expect(screen.queryByText(/http:\/\//)).not.toBeInTheDocument();

    const placeholderBtn = screen.getByRole("button", { name: /复制连接配置（不含密钥）/ });
    const tokenBtn = screen.getByRole("button", { name: /复制含 Token 配置/ });
    expect(placeholderBtn).toBeDisabled();
    expect(tokenBtn).toBeDisabled();
    fireEvent.click(placeholderBtn);
    fireEvent.click(tokenBtn);
    expect(copyText).not.toHaveBeenCalled();
  });

  it("effective_listen_addr 优先于草稿改动，IPv6 方括号 URL 正确且凭据分别生成", async () => {
    vi.mocked(ipc.getMcpStatus).mockResolvedValue({
      ...STATUS,
      state: "running",
      desired_config: { ...CONFIG, enabled: true },
      effective_config: { ...CONFIG, enabled: true },
      effective_listen_addr: "[fd00::1]:37421",
    });
    render(<McpSection />);
    await screen.findByText("运行中（running）");
    const tokenInput = screen.getByLabelText("MCP Token") as HTMLInputElement;
    await waitFor(() => expect(tokenInput.value).toBe("secret-token-123"));

    const portInput = screen.getByLabelText("监听端口") as HTMLInputElement;
    fireEvent.change(portInput, { target: { value: "39000" } });
    expect(screen.getByText("http://[fd00::1]:37421/mcp")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "复制连接配置（不含密钥）" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledTimes(1));
    const placeholderJson = vi.mocked(copyText).mock.calls[0][0];
    expect(JSON.parse(placeholderJson).mcpServers["ocr-desktop"].url).toBe(
      "http://[fd00::1]:37421/mcp",
    );
    expect(placeholderJson).toContain("Bearer <YOUR_MCP_TOKEN>");
    expect(placeholderJson).not.toContain("secret-token-123");

    fireEvent.click(screen.getByRole("button", { name: "复制含 Token 配置" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledTimes(2));
    const tokenJson = vi.mocked(copyText).mock.calls[1][0];
    expect(JSON.parse(tokenJson).mcpServers["ocr-desktop"].url).toBe(
      "http://[fd00::1]:37421/mcp",
    );
    expect(tokenJson).toContain("Bearer secret-token-123");
  });

  it("应用期间继续编辑草稿时响应后保留最新输入与未应用标记，再次应用提交新端口", async () => {
    let resolveApply!: (value: McpStatusDto) => void;
    vi.mocked(ipc.applyMcpConfig).mockImplementationOnce(
      () =>
        new Promise<McpStatusDto>((resolve) => {
          resolveApply = resolve;
        }),
    );
    render(<McpSection />);
    await screen.findByText("已停用（disabled）");
    const portInput = screen.getByLabelText("监听端口") as HTMLInputElement;

    fireEvent.change(portInput, { target: { value: "37422" } });
    fireEvent.click(screen.getByRole("button", { name: "应用" }));
    await waitFor(() => expect(ipc.applyMcpConfig).toHaveBeenCalledTimes(1));
    expect(vi.mocked(ipc.applyMcpConfig).mock.calls[0][0]).toMatchObject({ port: 37422 });

    fireEvent.change(portInput, { target: { value: "37423" } });
    expect(screen.getByText("有未应用的更改")).toBeInTheDocument();

    await act(async () => {
      resolveApply({
        ...STATUS,
        state: "running",
        desired_config: { ...CONFIG, port: 37422 },
        effective_config: { ...CONFIG, port: 37422 },
        effective_listen_addr: "127.0.0.1:37422",
      });
    });

    await screen.findByText("运行中（running）");
    expect(portInput.value).toBe("37423");
    expect(screen.getByText("有未应用的更改")).toBeInTheDocument();
    expect(screen.getByText("http://127.0.0.1:37422/mcp")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "应用" }));
    await waitFor(() => expect(ipc.applyMcpConfig).toHaveBeenCalledTimes(2));
    expect(vi.mocked(ipc.applyMcpConfig).mock.calls[1][0]).toMatchObject({ port: 37423 });
    await waitFor(() =>
      expect(screen.queryByText("有未应用的更改")).not.toBeInTheDocument(),
    );
  });

  it("重置成功后迟到的初始 Token 读取不覆盖新值，复制 Token 与含 Token JSON 均用新值", async () => {
    let resolveInitial!: (value: { token: string }) => void;
    vi.mocked(ipc.getMcpToken).mockImplementationOnce(
      () =>
        new Promise<{ token: string }>((resolve) => {
          resolveInitial = resolve;
        }),
    );
    vi.mocked(ipc.getMcpStatus).mockResolvedValue({
      ...STATUS,
      state: "running",
      desired_config: { ...CONFIG, enabled: true },
      effective_config: { ...CONFIG, enabled: true },
      effective_listen_addr: "127.0.0.1:37421",
    });
    vi.mocked(ipc.rotateMcpToken).mockResolvedValue({ token: "new-token-999" });
    render(<McpSection />);
    await screen.findByText("运行中（running）");

    fireEvent.click(screen.getByRole("button", { name: "重置 Token" }));
    fireEvent.click(screen.getByRole("button", { name: "确认重置" }));
    await waitFor(() => expect(ipc.rotateMcpToken).toHaveBeenCalledTimes(1));
    const tokenInput = screen.getByLabelText("MCP Token") as HTMLInputElement;
    await waitFor(() => expect(tokenInput.value).toBe("new-token-999"));
    expect(tokenInput).toHaveAttribute("type", "password");

    await act(async () => {
      resolveInitial({ token: "stale-old-token" });
    });
    expect(tokenInput.value).toBe("new-token-999");
    expect(tokenInput).toHaveAttribute("type", "password");

    fireEvent.click(screen.getByRole("button", { name: "复制 Token" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledWith("new-token-999"));
    fireEvent.click(screen.getByRole("button", { name: "复制含 Token 配置" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledTimes(2));
    const tokenJson = vi.mocked(copyText).mock.calls[1][0];
    expect(tokenJson).toContain("Bearer new-token-999");
    expect(tokenJson).not.toContain("stale-old-token");
  });

  it("按钮触发的 Token 读取在重置后返回旧值时不得传给 copyText", async () => {
    let resolveInitial!: (value: { token: string }) => void;
    let resolveButtonRead!: (value: { token: string }) => void;
    vi.mocked(ipc.getMcpToken)
      .mockImplementationOnce(
        () =>
          new Promise<{ token: string }>((resolve) => {
            resolveInitial = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise<{ token: string }>((resolve) => {
            resolveButtonRead = resolve;
          }),
      );
    vi.mocked(ipc.rotateMcpToken).mockResolvedValue({ token: "rotated-token-777" });
    render(<McpSection />);
    await screen.findByText("已停用（disabled）");
    await waitFor(() => expect(ipc.getMcpToken).toHaveBeenCalledTimes(1));

    fireEvent.click(screen.getByRole("button", { name: "复制 Token" }));
    await waitFor(() => expect(ipc.getMcpToken).toHaveBeenCalledTimes(2));

    fireEvent.click(screen.getByRole("button", { name: "重置 Token" }));
    fireEvent.click(screen.getByRole("button", { name: "确认重置" }));
    await waitFor(() => expect(ipc.rotateMcpToken).toHaveBeenCalledTimes(1));
    const tokenInput = screen.getByLabelText("MCP Token") as HTMLInputElement;
    await waitFor(() => expect(tokenInput.value).toBe("rotated-token-777"));

    await act(async () => {
      resolveButtonRead({ token: "old-token-button-read" });
    });
    await act(async () => {
      resolveInitial({ token: "old-token-initial-read" });
    });
    expect(copyText).not.toHaveBeenCalled();
    expect(tokenInput.value).toBe("rotated-token-777");
    expect(tokenInput).toHaveAttribute("type", "password");

    fireEvent.click(screen.getByRole("button", { name: "复制 Token" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledWith("rotated-token-777"));
    expect(vi.mocked(copyText).mock.calls.some((call) => String(call[0]).includes("old-token"))).toBe(
      false,
    );
  });

  it("父级传入受控 mcpStatus 或 onStatusChange 时不重复本地读取与订阅", async () => {
    const { unmount } = render(
      <McpSection
        mcpStatus={{
          ...STATUS,
          state: "running",
          effective_listen_addr: "127.0.0.1:37421",
        }}
      />,
    );
    expect(await screen.findByText("运行中（running）")).toBeInTheDocument();
    expect(events.subscribeMcpStatus).not.toHaveBeenCalled();
    expect(ipc.getMcpStatus).not.toHaveBeenCalled();
    unmount();

    render(<McpSection onStatusChange={vi.fn()} />);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(events.subscribeMcpStatus).not.toHaveBeenCalled();
    expect(ipc.getMcpStatus).not.toHaveBeenCalled();
  });

  it("StrictMode 独立模式下先收到推送时迟到快照不覆盖新状态", async () => {
    let resolveSnapshot!: (status: McpStatusDto) => void;
    vi.mocked(ipc.getMcpStatus).mockReturnValueOnce(
      new Promise<McpStatusDto>((resolve) => {
        resolveSnapshot = resolve;
      }),
    );
    const handlers: Array<(status: McpStatusDto) => void> = [];
    vi.mocked(events.subscribeMcpStatus).mockImplementation(async (handler) => {
      handlers.push(handler);
      return () => {};
    });
    render(
      <StrictMode>
        <McpSection />
      </StrictMode>,
    );
    await waitFor(() => expect(handlers.length).toBeGreaterThanOrEqual(2));
    await waitFor(() => expect(ipc.getMcpStatus).toHaveBeenCalledTimes(1));
    const currentHandler = handlers[handlers.length - 1];
    await act(async () => {
      currentHandler({ ...STATUS, state: "running", effective_listen_addr: "127.0.0.1:37421" });
    });
    expect(await screen.findByText("运行中（running）")).toBeInTheDocument();

    await act(async () => {
      resolveSnapshot({ ...STATUS, state: "disabled" });
    });
    expect(screen.getByText("运行中（running）")).toBeInTheDocument();
    expect(screen.queryByText("已停用（disabled）")).not.toBeInTheDocument();
  });

  it("裸 IPv6 监听地址整串作为主机生成 URL，不误拆末段为端口", async () => {
    vi.mocked(ipc.getMcpStatus).mockResolvedValue({
      ...STATUS,
      state: "running",
      desired_config: { ...CONFIG, enabled: true },
      effective_config: { ...CONFIG, enabled: true },
      effective_listen_addr: "2001:db8::1:1234",
    });
    render(<McpSection />);
    await screen.findByText("运行中（running）");

    expect(screen.getByText("http://[2001:db8::1:1234]/mcp")).toBeInTheDocument();
    expect(screen.queryByText("http://[2001:db8::1]:1234/mcp")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /复制连接配置（不含密钥）/ }));
    await waitFor(() => expect(copyText).toHaveBeenCalledTimes(1));
    const json = vi.mocked(copyText).mock.calls[0][0];
    expect(JSON.parse(json).mcpServers["ocr-desktop"].url).toBe(
      "http://[2001:db8::1:1234]/mcp",
    );
  });

  it("非法监听地址显示未监听并禁用复制按钮且不触发复制", async () => {
    vi.mocked(ipc.getMcpStatus).mockResolvedValue({
      ...STATUS,
      state: "running",
      desired_config: { ...CONFIG, enabled: true },
      effective_config: { ...CONFIG, enabled: true },
      effective_listen_addr: "[not-an-ip]:37421",
    });
    render(<McpSection />);
    await screen.findByText("运行中（running）");

    expect(screen.getByText("未监听 / 请先启用并应用服务")).toBeInTheDocument();
    expect(screen.queryByText(/http:\/\//)).not.toBeInTheDocument();
    const placeholderBtn = screen.getByRole("button", { name: /复制连接配置（不含密钥）/ });
    const tokenBtn = screen.getByRole("button", { name: /复制含 Token 配置/ });
    expect(placeholderBtn).toBeDisabled();
    expect(tokenBtn).toBeDisabled();
    fireEvent.click(placeholderBtn);
    fireEvent.click(tokenBtn);
    expect(copyText).not.toHaveBeenCalled();
  });

  it("重置期间禁止显隐与复制旧 Token，成功后仅能复制新值", async () => {
    vi.mocked(ipc.getMcpToken).mockResolvedValue({ token: "old-token-111" });
    vi.mocked(ipc.getMcpStatus).mockResolvedValue({
      ...STATUS,
      state: "running",
      desired_config: { ...CONFIG, enabled: true },
      effective_config: { ...CONFIG, enabled: true },
      effective_listen_addr: "127.0.0.1:37421",
    });
    let resolveRotate!: (value: { token: string }) => void;
    vi.mocked(ipc.rotateMcpToken).mockImplementationOnce(
      () =>
        new Promise<{ token: string }>((resolve) => {
          resolveRotate = resolve;
        }),
    );
    render(<McpSection />);
    await screen.findByText("运行中（running）");
    const tokenInput = screen.getByLabelText("MCP Token") as HTMLInputElement;
    await waitFor(() => expect(tokenInput.value).toBe("old-token-111"));

    fireEvent.click(screen.getByRole("button", { name: "显示 Token" }));
    expect(tokenInput).toHaveAttribute("type", "text");

    fireEvent.click(screen.getByRole("button", { name: "重置 Token" }));
    fireEvent.click(screen.getByRole("button", { name: "确认重置" }));
    await waitFor(() => expect(ipc.rotateMcpToken).toHaveBeenCalledTimes(1));

    expect(tokenInput).toHaveAttribute("type", "password");
    const showBtn = screen.getByRole("button", { name: "显示 Token" });
    const copyTokenBtn = screen.getByRole("button", { name: "复制 Token" });
    const copyConfigTokenBtn = screen.getByRole("button", { name: /复制含 Token 配置/ });
    expect(showBtn).toBeDisabled();
    expect(copyTokenBtn).toBeDisabled();
    expect(copyConfigTokenBtn).toBeDisabled();
    fireEvent.click(showBtn);
    fireEvent.click(copyTokenBtn);
    fireEvent.click(copyConfigTokenBtn);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(tokenInput).toHaveAttribute("type", "password");
    expect(copyText).not.toHaveBeenCalled();

    await act(async () => {
      resolveRotate({ token: "new-token-222" });
    });
    await waitFor(() => expect(tokenInput.value).toBe("new-token-222"));
    expect(tokenInput).toHaveAttribute("type", "password");

    fireEvent.click(screen.getByRole("button", { name: "复制 Token" }));
    await waitFor(() => expect(copyText).toHaveBeenCalledWith("new-token-222"));
    fireEvent.click(screen.getByRole("button", { name: /复制含 Token 配置/ }));
    await waitFor(() => expect(copyText).toHaveBeenCalledTimes(2));
    const tokenJson = vi.mocked(copyText).mock.calls[1][0];
    expect(tokenJson).toContain("Bearer new-token-222");
    expect(
      vi.mocked(copyText).mock.calls.some((call) => String(call[0]).includes("old-token-111")),
    ).toBe(false);
  });

  it("重置失败结束被作废读取的加载态且旧读取不被采纳，可重新读取新值", async () => {
    let resolveInitial!: (value: { token: string }) => void;
    vi.mocked(ipc.getMcpToken)
      .mockImplementationOnce(
        () =>
          new Promise<{ token: string }>((resolve) => {
            resolveInitial = resolve;
          }),
      )
      .mockResolvedValue({ token: "new-token-after-fail" });
    vi.mocked(ipc.rotateMcpToken).mockRejectedValueOnce(new Error("重置失败"));
    render(<McpSection />);
    await screen.findByText("已停用（disabled）");
    await waitFor(() => expect(ipc.getMcpToken).toHaveBeenCalledTimes(1));
    const tokenInput = screen.getByLabelText("MCP Token") as HTMLInputElement;
    expect(tokenInput).toHaveAttribute("placeholder", "读取中…");

    fireEvent.click(screen.getByRole("button", { name: "重置 Token" }));
    fireEvent.click(screen.getByRole("button", { name: "确认重置" }));
    await waitFor(() => expect(ipc.rotateMcpToken).toHaveBeenCalledTimes(1));
    await waitFor(() =>
      expect(toastMessages().some((text) => text.includes("重置 MCP Token 失败"))).toBe(true),
    );
    expect(tokenInput).not.toHaveAttribute("placeholder", "读取中…");
    expect(tokenInput.value).toBe("");

    await act(async () => {
      resolveInitial({ token: "stale-old-token" });
    });
    expect(tokenInput).not.toHaveAttribute("placeholder", "读取中…");
    expect(tokenInput.value).toBe("");

    fireEvent.click(screen.getByRole("button", { name: "显示 Token" }));
    await waitFor(() => expect(tokenInput.value).toBe("new-token-after-fail"));
    expect(tokenInput).toHaveAttribute("type", "text");
  });
});
