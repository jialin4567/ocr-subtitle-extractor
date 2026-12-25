import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

vi.mock("@tauri-apps/plugin-clipboard-manager", () => ({
  writeText: vi.fn(),
}));

vi.mock("../ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../ipc/commands")>();
  return {
    ...actual,
    isTauriRuntime: vi.fn(),
    reportClientLog: vi.fn(),
  };
});

import { invoke } from "@tauri-apps/api/core";
import { writeText as tauriWriteText } from "@tauri-apps/plugin-clipboard-manager";

import { isTauriRuntime, reportClientLog } from "../ipc/commands";
import { copyText } from "./clipboard";

const SECRET = "tok_9f8e7d6c5b4a3210_secret-value";

const navigatorWriteText = vi.fn<(data: string) => Promise<void>>();
const execCommandMock = vi.fn<(commandId: string, showUI?: boolean, value?: string) => boolean>();

function reportedArgs(): string[] {
  return vi
    .mocked(reportClientLog)
    .mock.calls.flatMap((call) => call.map((arg) => String(arg)));
}

function setupFocusedButton(): HTMLButtonElement {
  const button = document.createElement("button");
  button.textContent = "copy target";
  document.body.appendChild(button);
  button.focus();
  expect(document.activeElement).toBe(button);
  return button;
}

beforeEach(() => {
  vi.clearAllMocks();
  vi.mocked(invoke).mockReset();
  document.body.innerHTML = "";

  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: { writeText: navigatorWriteText },
  });
  Object.defineProperty(document, "execCommand", {
    configurable: true,
    writable: true,
    value: execCommandMock,
  });

  vi.mocked(isTauriRuntime).mockReturnValue(true);
  vi.mocked(reportClientLog).mockResolvedValue(undefined);
  vi.mocked(tauriWriteText).mockResolvedValue(undefined);
  navigatorWriteText.mockResolvedValue(undefined);
  execCommandMock.mockReturnValue(false);
});

afterEach(() => {
  vi.restoreAllMocks();
  Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
});

describe("copyText", () => {
  it("Tauri 运行时插件写入成功时直接返回 true，不触发回退与日志上报", async () => {
    const result = await copyText(SECRET);

    expect(result).toBe(true);
    expect(tauriWriteText).toHaveBeenCalledWith(SECRET);
    expect(navigatorWriteText).not.toHaveBeenCalled();
    expect(execCommandMock).not.toHaveBeenCalled();
    expect(reportClientLog).not.toHaveBeenCalled();
  });

  it("Tauri 插件失败后回退浏览器剪贴板成功，上报脱敏 warn 且不含 Token 原文", async () => {
    vi.mocked(tauriWriteText).mockRejectedValue(new Error(`plugin failed: ${SECRET}`));

    const result = await copyText(SECRET);

    expect(result).toBe(true);
    expect(tauriWriteText).toHaveBeenCalledWith(SECRET);
    expect(navigatorWriteText).toHaveBeenCalledWith(SECRET);
    expect(execCommandMock).not.toHaveBeenCalled();
    expect(reportClientLog).toHaveBeenCalledTimes(1);
    expect(reportClientLog).toHaveBeenCalledWith(
      "warn",
      "clipboard",
      expect.stringContaining("tauri_plugin"),
    );
    expect(reportClientLog).toHaveBeenCalledWith(
      "warn",
      "clipboard",
      expect.stringContaining("navigator_clipboard"),
    );
    const args = reportedArgs();
    expect(args.join(" ")).not.toContain(SECRET);
    expect(args.join(" ")).not.toContain("tok_9f8e7d6c5b4a3210");
  });

  it("Tauri 插件与浏览器剪贴板均失败后由 execCommand 兜底，且 DOM 不残留 textarea", async () => {
    vi.mocked(tauriWriteText).mockRejectedValue(new Error("plugin unavailable"));
    navigatorWriteText.mockRejectedValue(new Error("navigator denied"));
    const captured: { el: HTMLTextAreaElement | null } = { el: null };
    execCommandMock.mockImplementation(() => {
      captured.el = document.querySelector("textarea");
      return true;
    });

    const result = await copyText(SECRET);

    expect(result).toBe(true);
    expect(execCommandMock).toHaveBeenCalledWith("copy");
    expect(captured.el).not.toBeNull();
    expect(captured.el?.value).toBe("");
    expect(document.querySelector("textarea")).toBeNull();
    expect(reportClientLog).toHaveBeenCalledTimes(1);
    expect(reportClientLog).toHaveBeenCalledWith(
      "warn",
      "clipboard",
      expect.stringContaining("exec_command"),
    );
    expect(reportedArgs().join(" ")).not.toContain(SECRET);
  });

  it("全部剪贴板路径均失败时返回 false，上报脱敏 warn 且不含 Token 原文或片段", async () => {
    vi.mocked(tauriWriteText).mockRejectedValue(new Error(`write failed ${SECRET}`));
    navigatorWriteText.mockRejectedValue(new Error("permission denied"));
    execCommandMock.mockReturnValue(false);

    const result = await copyText(SECRET);

    expect(result).toBe(false);
    expect(document.querySelector("textarea")).toBeNull();
    expect(reportClientLog).toHaveBeenCalledTimes(1);
    expect(reportClientLog).toHaveBeenCalledWith(
      "warn",
      "clipboard",
      expect.stringContaining("失败"),
    );
    const args = reportedArgs();
    expect(args.join(" ")).not.toContain(SECRET);
    expect(args.join(" ")).not.toContain("tok_9f8e7d6c5b4a3210");
    expect(args.join(" ")).not.toContain("secret-value");
  });

  it("非 Tauri 环境走 navigator.clipboard.writeText 成功，不调用插件与日志上报", async () => {
    vi.mocked(isTauriRuntime).mockReturnValue(false);

    const result = await copyText(SECRET);

    expect(result).toBe(true);
    expect(tauriWriteText).not.toHaveBeenCalled();
    expect(navigatorWriteText).toHaveBeenCalledWith(SECRET);
    expect(execCommandMock).not.toHaveBeenCalled();
    expect(reportClientLog).not.toHaveBeenCalled();
  });

  it("非 Tauri 环境 navigator 失败时回退 execCommand 成功，不调用插件与日志上报", async () => {
    vi.mocked(isTauriRuntime).mockReturnValue(false);
    navigatorWriteText.mockRejectedValue(new Error("navigator denied"));
    execCommandMock.mockReturnValue(true);

    const result = await copyText(SECRET);

    expect(result).toBe(true);
    expect(tauriWriteText).not.toHaveBeenCalled();
    expect(navigatorWriteText).toHaveBeenCalledWith(SECRET);
    expect(execCommandMock).toHaveBeenCalledWith("copy");
    expect(document.querySelector("textarea")).toBeNull();
    expect(reportClientLog).not.toHaveBeenCalled();
  });

  it("反例①：插件异常回显敏感片段，浏览器剪贴板兜底成功时返回 true 且日志不含该片段", async () => {
    const text = "tok_demo_private_123";
    vi.mocked(tauriWriteText).mockRejectedValue(new Error("tok_demo_private"));

    const result = await copyText(text);

    expect(result).toBe(true);
    expect(navigatorWriteText).toHaveBeenCalledWith(text);
    expect(execCommandMock).not.toHaveBeenCalled();
    expect(reportClientLog).toHaveBeenCalledTimes(1);
    const args = reportedArgs();
    expect(args.join(" ")).not.toContain("tok_demo_private");
    expect(args.join(" ")).not.toContain(text);
  });

  it("反例①：插件异常回显敏感片段，execCommand 兜底成功时返回 true 且日志不含该片段", async () => {
    const text = "tok_demo_private_123";
    vi.mocked(tauriWriteText).mockRejectedValue(new Error("tok_demo_private"));
    navigatorWriteText.mockRejectedValue(new Error("tok_demo_private"));
    execCommandMock.mockReturnValue(true);

    const result = await copyText(text);

    expect(result).toBe(true);
    expect(execCommandMock).toHaveBeenCalledWith("copy");
    expect(reportClientLog).toHaveBeenCalledTimes(1);
    const args = reportedArgs();
    expect(args.join(" ")).not.toContain("tok_demo_private");
    expect(args.join(" ")).not.toContain(text);
  });

  it("反例②：浏览器异常回显完整原文且所有路径失败，日志不含原文归一化文本或两侧标记", async () => {
    const text = "demo-left\n\t demo-right";
    vi.mocked(tauriWriteText).mockRejectedValue(new Error(text));
    navigatorWriteText.mockRejectedValue(new Error(`copy failed: ${text}`));
    execCommandMock.mockReturnValue(false);

    const result = await copyText(text);

    expect(result).toBe(false);
    expect(reportClientLog).toHaveBeenCalledTimes(1);
    const joined = reportedArgs().join(" ");
    expect(joined).not.toContain("demo-left demo-right");
    expect(joined).not.toContain("demo-left");
    expect(joined).not.toContain("demo-right");
    expect(joined).not.toContain(text);
  });

  it("appendChild 插入后同步抛错时仍清空并移除临时节点且保持原焦点", async () => {
    vi.mocked(isTauriRuntime).mockReturnValue(false);
    navigatorWriteText.mockRejectedValue(new Error("navigator denied"));
    const button = setupFocusedButton();
    const body = document.body;
    const originalAppendChild = body.appendChild.bind(body);
    const appended: { node: HTMLTextAreaElement | null } = { node: null };
    const appendSpy = vi.spyOn(body, "appendChild");
    appendSpy.mockImplementation(((node: Node) => {
      if (node instanceof HTMLTextAreaElement) {
        appended.node = node;
      }
      originalAppendChild(node);
      throw new Error("appendChild boom");
    }) as typeof body.appendChild);

    const result = await copyText(SECRET);

    expect(result).toBe(false);
    expect(appended.node).not.toBeNull();
    expect(appended.node?.value).toBe("");
    expect(appended.node?.isConnected).toBe(false);
    expect(document.querySelector("textarea")).toBeNull();
    expect(document.activeElement).toBe(button);
    appendSpy.mockRestore();
  });

  it("navigator.clipboard 为 undefined 时进入 execCommand 回退：成功返回 true 且清空移除并恢复焦点", async () => {
    vi.mocked(isTauriRuntime).mockReturnValue(false);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: undefined,
    });
    const button = setupFocusedButton();
    const captured: { el: HTMLTextAreaElement | null } = { el: null };
    execCommandMock.mockImplementation(() => {
      captured.el = document.querySelector("textarea");
      return true;
    });

    const result = await copyText(SECRET);

    expect(result).toBe(true);
    expect(execCommandMock).toHaveBeenCalledWith("copy");
    expect(captured.el).not.toBeNull();
    expect(captured.el?.value).toBe("");
    expect(captured.el?.isConnected).toBe(false);
    expect(document.querySelector("textarea")).toBeNull();
    expect(document.activeElement).toBe(button);
  });

  it("navigator.clipboard 为 undefined 时 execCommand 返回 false：返回 false 且清空移除并恢复焦点", async () => {
    vi.mocked(isTauriRuntime).mockReturnValue(false);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: undefined,
    });
    const button = setupFocusedButton();
    const captured: { el: HTMLTextAreaElement | null } = { el: null };
    execCommandMock.mockImplementation(() => {
      captured.el = document.querySelector("textarea");
      return false;
    });

    const result = await copyText(SECRET);

    expect(result).toBe(false);
    expect(execCommandMock).toHaveBeenCalledWith("copy");
    expect(captured.el).not.toBeNull();
    expect(captured.el?.value).toBe("");
    expect(captured.el?.isConnected).toBe(false);
    expect(document.querySelector("textarea")).toBeNull();
    expect(document.activeElement).toBe(button);
  });

  it("navigator.clipboard 为 undefined 时 execCommand 同步抛错：返回 false 且清空移除并恢复焦点", async () => {
    vi.mocked(isTauriRuntime).mockReturnValue(false);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: undefined,
    });
    const button = setupFocusedButton();
    const captured: { el: HTMLTextAreaElement | null } = { el: null };
    execCommandMock.mockImplementation(() => {
      captured.el = document.querySelector("textarea");
      throw new Error("exec boom");
    });

    const result = await copyText(SECRET);

    expect(result).toBe(false);
    expect(execCommandMock).toHaveBeenCalledWith("copy");
    expect(captured.el).not.toBeNull();
    expect(captured.el?.value).toBe("");
    expect(captured.el?.isConnected).toBe(false);
    expect(document.querySelector("textarea")).toBeNull();
    expect(document.activeElement).toBe(button);
  });

  it("document.body 为空时直接返回 false 且不调用 execCommand", async () => {
    vi.mocked(isTauriRuntime).mockReturnValue(false);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: undefined,
    });
    const originalOwnBody = Object.getOwnPropertyDescriptor(document, "body");
    Object.defineProperty(document, "body", {
      configurable: true,
      get: () => null,
    });
    try {
      const result = await copyText(SECRET);
      expect(result).toBe(false);
      expect(execCommandMock).not.toHaveBeenCalled();
    } finally {
      if (originalOwnBody) {
        Object.defineProperty(document, "body", originalOwnBody);
      } else {
        Reflect.deleteProperty(document, "body");
      }
    }
  });
});

describe("reportClientLog（真实 IPC 封装）", () => {
  let actualReportClientLog: typeof import("../ipc/commands").reportClientLog;

  beforeAll(async () => {
    const actual = await vi.importActual<typeof import("../ipc/commands")>("../ipc/commands");
    actualReportClientLog = actual.reportClientLog;
  });

  it("Tauri 环境下 invoke 同步抛错时解析为 undefined 且仅调用一次 IPC", async () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      configurable: true,
      writable: true,
      value: {},
    });
    vi.mocked(invoke).mockImplementationOnce(() => {
      throw new Error("invoke sync boom");
    });

    await expect(
      actualReportClientLog("warn", "clipboard", "diagnostic"),
    ).resolves.toBeUndefined();
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("report_client_log", {
      level: "warn",
      source: "clipboard",
      message: "diagnostic",
    });
  });

  it("Tauri 环境下 invoke 返回 rejected Promise 时解析为 undefined 且仅调用一次 IPC", async () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", {
      configurable: true,
      writable: true,
      value: {},
    });
    vi.mocked(invoke).mockRejectedValueOnce(new Error("invoke async boom"));

    await expect(
      actualReportClientLog("warn", "clipboard", "diagnostic"),
    ).resolves.toBeUndefined();
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("report_client_log", {
      level: "warn",
      source: "clipboard",
      message: "diagnostic",
    });
  });

  it("非 Tauri 环境下解析为 undefined 且不调用 invoke", async () => {
    Reflect.deleteProperty(window, "__TAURI_INTERNALS__");

    await expect(
      actualReportClientLog("warn", "clipboard", "diagnostic"),
    ).resolves.toBeUndefined();
    expect(invoke).not.toHaveBeenCalled();
  });
});
