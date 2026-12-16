import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../../ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ipc/commands")>();
  return {
    ...actual,
    saveSettings: vi.fn(async (settings) => settings),
    testConnection: vi.fn(),
  };
});

import { testConnection } from "../../ipc/commands";
import type { ProviderProfileDto } from "../../ipc/types";
import { DEFAULT_SETTINGS, useSettings } from "../../store/useSettings";
import { useToastStore } from "../../store/useToast";
import { ApiSection } from "./ApiSection";

function profile(patch: Partial<ProviderProfileDto> & { id: string; name: string }): ProviderProfileDto {
  return {
    api: {
      ...DEFAULT_SETTINGS.api,
      base_url: `https://${patch.id}.example/v1`,
      model: `model-${patch.id}`,
      api_key: `sk-${patch.id}`,
    },
    currency: "CNY",
    ...patch,
  };
}

function seed(patch: Partial<typeof DEFAULT_SETTINGS> = {}) {
  useSettings.setState({
    settings: { ...DEFAULT_SETTINGS, ...patch },
    loaded: false,
    saving: false,
    error: undefined,
  });
}

describe("ApiSection 配置档与计价", () => {
  afterEach(() => {
    cleanup();
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: false, error: undefined });
    useToastStore.setState({ items: [] });
    vi.clearAllMocks();
  });

  it("新增配置档时复制当前 API 并切换为活跃 OCR 档", () => {
    seed({
      api: {
        ...DEFAULT_SETTINGS.api,
        base_url: "https://api.example/v1",
        model: "qwen-vl-max",
        api_key: "sk-live",
      },
    });
    render(<ApiSection />);

    fireEvent.click(screen.getByRole("button", { name: "新增配置档" }));

    const state = useSettings.getState().settings;
    expect(state.profiles).toHaveLength(1);
    expect(state.active_ocr_profile_id).toBe(state.profiles[0].id);
    expect(state.profiles[0]).toMatchObject({
      name: "配置档 1",
      currency: "CNY",
      api: { model: "qwen-vl-max", base_url: "https://api.example/v1" },
    });
    expect(screen.getByLabelText("配置档名称")).toHaveValue("配置档 1");
  });

  it("切换配置档会同步顶层 API、分项单价与币种", () => {
    seed({
      profiles: [
        profile({ id: "p1", name: "人民币档", input_cost_per_million: 1, output_cost_per_million: 2 }),
        profile({
          id: "p2",
          name: "美元档",
          input_cost_per_million: 3,
          output_cost_per_million: 4,
          currency: "USD",
        }),
      ],
      active_ocr_profile_id: "p1",
      currency: "CNY",
    });
    render(<ApiSection />);

    fireEvent.change(screen.getByLabelText("供应商配置档"), { target: { value: "p2" } });

    const state = useSettings.getState().settings;
    expect(state.active_ocr_profile_id).toBe("p2");
    expect(state.api.model).toBe("model-p2");
    expect(state.input_cost_per_million).toBe(3);
    expect(state.output_cost_per_million).toBe(4);
    expect(state.currency).toBe("USD");
    expect(screen.getByLabelText("模型")).toHaveValue("model-p2");
  });

  it("支持重命名与删除当前配置档", () => {
    seed({ profiles: [profile({ id: "p1", name: "旧名称" })], active_ocr_profile_id: "p1" });
    render(<ApiSection />);

    const input = screen.getByLabelText("配置档名称");
    fireEvent.change(input, { target: { value: "新名称" } });
    fireEvent.blur(input);
    expect(useSettings.getState().settings.profiles[0].name).toBe("新名称");

    fireEvent.click(screen.getByRole("button", { name: "删除" }));
    const afterDelete = useSettings.getState().settings;
    expect(afterDelete.profiles).toHaveLength(0);
    expect(afterDelete.active_ocr_profile_id).toBeUndefined();
  });

  it("配置档名称可清空全部字符后再输入新名称，回车提交", () => {
    seed({ profiles: [profile({ id: "p1", name: "旧名称" })], active_ocr_profile_id: "p1" });
    render(<ApiSection />);

    const input = screen.getByLabelText("配置档名称");
    // 逐字删除到空：受控草稿必须允许 value 为 ""，否则最后一个字符删不掉。
    fireEvent.change(input, { target: { value: "旧名" } });
    fireEvent.change(input, { target: { value: "旧" } });
    fireEvent.change(input, { target: { value: "" } });
    expect(input).toHaveValue("");
    // 清空过程中不得把空名称写回 store。
    expect(useSettings.getState().settings.profiles[0].name).toBe("旧名称");

    fireEvent.change(input, { target: { value: "重写名称" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(useSettings.getState().settings.profiles[0].name).toBe("重写名称");
    expect(input).toHaveValue("重写名称");
  });

  it("配置档名称中文输入法组合态（isComposing / keyCode 229）回车不提交", () => {
    seed({ profiles: [profile({ id: "p1", name: "旧名称" })], active_ocr_profile_id: "p1" });
    render(<ApiSection />);

    const input = screen.getByLabelText("配置档名称");
    fireEvent.change(input, { target: { value: "中文档位" } });

    fireEvent.keyDown(input, { key: "Enter", isComposing: true });
    expect(useSettings.getState().settings.profiles[0].name).toBe("旧名称");

    fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
    expect(useSettings.getState().settings.profiles[0].name).toBe("旧名称");

    fireEvent.keyDown(input, { key: "Enter" });
    expect(useSettings.getState().settings.profiles[0].name).toBe("中文档位");
  });

  it("清空配置档名称后失焦回退为原名", () => {
    seed({ profiles: [profile({ id: "p1", name: "原名" })], active_ocr_profile_id: "p1" });
    render(<ApiSection />);

    const input = screen.getByLabelText("配置档名称");
    fireEvent.change(input, { target: { value: "" } });
    expect(input).toHaveValue("");
    fireEvent.blur(input);

    expect(input).toHaveValue("原名");
    expect(useSettings.getState().settings.profiles[0].name).toBe("原名");
  });

  it("RPM 留空/0 表示不限速，正整数写入设置", () => {
    seed({ api: { ...DEFAULT_SETTINGS.api, rpm: undefined } });
    render(<ApiSection />);

    const rpm = screen.getByLabelText("每分钟最大请求数（RPM）");
    fireEvent.change(rpm, { target: { value: "30" } });
    expect(useSettings.getState().settings.api.rpm).toBe(30);

    fireEvent.change(rpm, { target: { value: "0" } });
    expect(useSettings.getState().settings.api.rpm).toBe(0);

    fireEvent.change(rpm, { target: { value: "" } });
    expect(useSettings.getState().settings.api.rpm).toBeUndefined();
  });

  it("AI 审阅并发与每批条数写入设置并钳制范围", () => {
    seed({
      review_concurrency: 6,
      review_batch_size: 20,
    });
    render(<ApiSection />);

    const concurrency = screen.getByLabelText("AI 审阅并发请求");
    const batchSize = screen.getByLabelText("AI 审阅每批条数");
    expect(concurrency).toHaveValue(6);
    expect(batchSize).toHaveValue(20);

    fireEvent.change(concurrency, { target: { value: "12" } });
    fireEvent.change(batchSize, { target: { value: "50" } });
    expect(useSettings.getState().settings.review_concurrency).toBe(12);
    expect(useSettings.getState().settings.review_batch_size).toBe(50);

    fireEvent.change(concurrency, { target: { value: "99" } });
    fireEvent.change(batchSize, { target: { value: "1" } });
    expect(useSettings.getState().settings.review_concurrency).toBe(32);
    expect(useSettings.getState().settings.review_batch_size).toBe(5);
  });

  it("输入/输出单价与币种会同步到活跃配置档", () => {
    seed({ profiles: [profile({ id: "p1", name: "档位" })], active_ocr_profile_id: "p1" });
    render(<ApiSection />);

    fireEvent.change(screen.getByLabelText("输入单价（每百万 Token）"), {
      target: { value: "2.5" },
    });
    fireEvent.change(screen.getByLabelText("输出单价（每百万 Token）"), {
      target: { value: "7.5" },
    });
    fireEvent.change(screen.getByLabelText("计价币种"), { target: { value: "USD" } });

    const state = useSettings.getState().settings;
    expect(state.input_cost_per_million).toBe(2.5);
    expect(state.output_cost_per_million).toBe(7.5);
    expect(state.currency).toBe("USD");
    expect(state.profiles[0]).toMatchObject({
      input_cost_per_million: 2.5,
      output_cost_per_million: 7.5,
      currency: "USD",
    });
  });

  it("切换配置档时同步重置 extra_body 草稿与错误提示且绝不串写", () => {
    const p1 = profile({
      id: "p1",
      name: "档位 A",
      api: {
        ...DEFAULT_SETTINGS.api,
        base_url: "https://p1.example/v1",
        model: "model-p1",
        api_key: "sk-p1",
        extra_body: { top_k: 1 },
      },
    });
    const p2 = profile({
      id: "p2",
      name: "档位 B",
      api: {
        ...DEFAULT_SETTINGS.api,
        base_url: "https://p2.example/v1",
        model: "model-p2",
        api_key: "sk-p2",
        extra_body: undefined,
      },
    });
    seed({
      profiles: [p1, p2],
      active_ocr_profile_id: "p1",
      api: p1.api,
    });
    render(<ApiSection />);

    const textarea = screen.getByLabelText("自定义额外参数（extra_body JSON）");
    expect(textarea).toHaveValue('{\n  "top_k": 1\n}');

    // 在 A 档输入非法 JSON 产生错误提示，随后切到 B 档：B 档必须保持为空且无错误。
    fireEvent.change(textarea, { target: { value: "{bad json" } });
    fireEvent.blur(textarea);
    expect(screen.getByText(/JSON 解析失败/)).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText("供应商配置档"), { target: { value: "p2" } });
    expect(textarea).toHaveValue("");
    expect(screen.queryByText(/JSON 解析失败/)).not.toBeInTheDocument();
    expect(useSettings.getState().settings.profiles[1].api.extra_body).toBeUndefined();

    // 在 B 档失焦也不能把 A 档数据写入 B 档。
    fireEvent.blur(textarea);
    expect(useSettings.getState().settings.profiles[1].api.extra_body).toBeUndefined();

    // 切回 A 档应仍保留 A 档原本合法的 extra_body；若编辑 A 档草稿后外部先切档再触发旧 textarea blur，同样不能覆盖 B 档。
    fireEvent.change(screen.getByLabelText("供应商配置档"), { target: { value: "p1" } });
    expect(textarea).toHaveValue('{\n  "top_k": 1\n}');
    fireEvent.change(textarea, { target: { value: '{"from_a": true}' } });
    useSettings.getState().setActiveOcrProfileId("p2");
    fireEvent.blur(textarea);
    expect(useSettings.getState().settings.profiles[1].api.extra_body).toBeUndefined();
    expect(useSettings.getState().settings.api.extra_body).toBeUndefined();
  });

  it("代理地址默认留空，输入后同步活跃配置档并透传给连通测试", async () => {
    vi.mocked(testConnection).mockResolvedValue({
      ok: true,
      latency_ms: 500,
      tokens: 12,
      content_excerpt: "",
    });
    const p1 = profile({
      id: "p1",
      name: "档位",
      api: {
        ...DEFAULT_SETTINGS.api,
        base_url: "https://p1.example/v1",
        model: "model-p1",
        api_key: "sk-p1",
        proxy_url: "",
      },
    });
    seed({ profiles: [p1], active_ocr_profile_id: "p1", api: p1.api });
    render(<ApiSection />);

    const proxy = screen.getByLabelText("代理地址") as HTMLInputElement;
    expect(proxy).toHaveValue("");
    expect(proxy).toHaveAttribute(
      "placeholder",
      "留空直连，支持 http://127.0.0.1:7890 或 socks5://127.0.0.1:7891",
    );

    fireEvent.change(proxy, { target: { value: "socks5://127.0.0.1:7891" } });
    expect(useSettings.getState().settings.api.proxy_url).toBe("socks5://127.0.0.1:7891");
    expect(useSettings.getState().settings.profiles[0].api.proxy_url).toBe(
      "socks5://127.0.0.1:7891",
    );

    fireEvent.click(screen.getByRole("button", { name: "测试连通" }));
    await waitFor(() => expect(testConnection).toHaveBeenCalledTimes(1));
    const req = vi.mocked(testConnection).mock.calls[0][0];
    expect(req.api.proxy_url).toBe("socks5://127.0.0.1:7891");
    expect(req.proxy_url).toBe("socks5://127.0.0.1:7891");
  });

  it("代理开关切换保留已填写地址，并随设置同步透传给连通测试", async () => {
    vi.mocked(testConnection).mockResolvedValue({
      ok: true,
      latency_ms: 300,
      tokens: 8,
      content_excerpt: "",
    });
    const p1 = profile({
      id: "p1",
      name: "档位",
      api: {
        ...DEFAULT_SETTINGS.api,
        base_url: "https://p1.example/v1",
        model: "model-p1",
        api_key: "sk-p1",
        proxy_url: "http://127.0.0.1:7890",
        proxy_enabled: true,
      },
    });
    seed({ profiles: [p1], active_ocr_profile_id: "p1", api: p1.api });
    render(<ApiSection />);

    const toggle = screen.getByRole("switch", { name: "启用代理 · 支持 HTTP / SOCKS5" });
    const proxy = screen.getByLabelText("代理地址") as HTMLInputElement;
    expect(toggle).toHaveAttribute("aria-checked", "true");
    expect(proxy).toHaveValue("http://127.0.0.1:7890");

    // 关闭开关：不清空地址，仅标记停用；配置档同步为 false。
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-checked", "false");
    expect(proxy).toHaveValue("http://127.0.0.1:7890");
    expect(useSettings.getState().settings.api.proxy_enabled).toBe(false);
    expect(useSettings.getState().settings.profiles[0].api.proxy_enabled).toBe(false);
    expect(screen.getByText(/已停用，当前直连/)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "测试连通" }));
    await waitFor(() => expect(testConnection).toHaveBeenCalledTimes(1));
    const req = vi.mocked(testConnection).mock.calls[0][0];
    expect(req.proxy_enabled).toBe(false);
    expect(req.proxy_url).toBe("http://127.0.0.1:7890");
    expect(req.api.proxy_enabled).toBe(false);
    expect(req.api.proxy_url).toBe("http://127.0.0.1:7890");
  });

  it("API Key 默认为 password 框，聚焦不自动暴露明文，仅通过显式按钮切换显示与隐藏", () => {
    seed({
      api: { ...DEFAULT_SETTINGS.api, api_key: "sk-secret-123456" },
    });
    render(<ApiSection />);

    const input = screen.getByLabelText("API Key") as HTMLInputElement;
    expect(input).toHaveAttribute("type", "password");
    expect(input).not.toHaveAttribute("readonly");
    expect(input.value).toBe("sk-secret-123456");

    // 聚焦输入框不得自动切换为明文 text。
    fireEvent.focus(input);
    expect(input).toHaveAttribute("type", "password");

    // 在密文态下仍可直接输入/修改 Key。
    fireEvent.change(input, { target: { value: "sk-updated-key" } });
    expect(useSettings.getState().settings.api.api_key).toBe("sk-updated-key");
    expect(input).toHaveAttribute("type", "password");

    // 显式点击「显示 API Key」后切换为 type="text"，再次点击「隐藏 API Key」恢复密码框。
    fireEvent.click(screen.getByRole("button", { name: "显示 API Key" }));
    expect(input).toHaveAttribute("type", "text");
    fireEvent.click(screen.getByRole("button", { name: "隐藏 API Key" }));
    expect(input).toHaveAttribute("type", "password");
  });
});
