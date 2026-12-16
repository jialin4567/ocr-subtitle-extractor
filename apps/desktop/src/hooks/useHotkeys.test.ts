import { renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { useHotkeys } from "./useHotkeys";

function fire(key: string, init: KeyboardEventInit = {}, target: EventTarget = window) {
  const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...init });
  target.dispatchEvent(event);
  return event;
}

describe("useHotkeys", () => {
  afterEach(() => {
    document.body.innerHTML = "";
  });

  it("触发导入、设置、日志、开始提取与视图切换", () => {
    const handlers = {
      onOpenFiles: vi.fn(),
      onOpenSettings: vi.fn(),
      onOpenLogs: vi.fn(),
      onStart: vi.fn(),
      onEscape: vi.fn(),
      onViewExtract: vi.fn(),
      onViewProof: vi.fn(),
    };
    renderHook(() => useHotkeys(handlers));

    fire("o", { ctrlKey: true });
    fire(",", { metaKey: true });
    fire("l", { ctrlKey: true });
    fire("Enter", { ctrlKey: true });
    fire("1", { ctrlKey: true });
    fire("2", { metaKey: true });
    fire("Escape");

    expect(handlers.onOpenFiles).toHaveBeenCalledOnce();
    expect(handlers.onOpenSettings).toHaveBeenCalledOnce();
    expect(handlers.onOpenLogs).toHaveBeenCalledOnce();
    expect(handlers.onStart).toHaveBeenCalledOnce();
    expect(handlers.onViewExtract).toHaveBeenCalledOnce();
    expect(handlers.onViewProof).toHaveBeenCalledOnce();
    expect(handlers.onEscape).toHaveBeenCalledOnce();
  });

  it("表单输入态不误触组合键", () => {
    const handlers = {
      onOpenFiles: vi.fn(),
      onOpenSettings: vi.fn(),
      onOpenLogs: vi.fn(),
      onStart: vi.fn(),
    };
    renderHook(() => useHotkeys(handlers));

    const input = document.createElement("input");
    document.body.appendChild(input);
    fire("o", { ctrlKey: true }, input);
    fire("Enter", { ctrlKey: true }, input);

    expect(handlers.onOpenFiles).not.toHaveBeenCalled();
    expect(handlers.onStart).not.toHaveBeenCalled();
  });

  it("modalOpen 为 true 或存在打开的对话框时忽略 Ctrl/Cmd+Enter", () => {
    const handlers = {
      onOpenFiles: vi.fn(),
      onOpenSettings: vi.fn(),
      onOpenLogs: vi.fn(),
      onStart: vi.fn(),
      onEscape: vi.fn(),
      modalOpen: true,
    };
    const { rerender } = renderHook((props) => useHotkeys(props), {
      initialProps: handlers,
    });

    fire("Enter", { ctrlKey: true });
    fire("Enter", { metaKey: true });
    expect(handlers.onStart).not.toHaveBeenCalled();

    // Esc 仍应可用，用于关闭抽屉/弹窗。
    fire("Escape");
    expect(handlers.onEscape).toHaveBeenCalledOnce();

    // modalOpen 置 false 后，若 DOM 中仍有打开的 dialog / role="dialog" / aria-modal，同样拦截。
    rerender({ ...handlers, modalOpen: false });
    const roleDialog = document.createElement("div");
    roleDialog.setAttribute("role", "dialog");
    document.body.appendChild(roleDialog);
    fire("Enter", { ctrlKey: true });
    expect(handlers.onStart).not.toHaveBeenCalled();
    roleDialog.remove();

    const ariaModal = document.createElement("div");
    ariaModal.setAttribute("aria-modal", "true");
    document.body.appendChild(ariaModal);
    fire("Enter", { metaKey: true });
    expect(handlers.onStart).not.toHaveBeenCalled();
    ariaModal.remove();

    const nativeDialog = document.createElement("dialog");
    nativeDialog.setAttribute("open", "");
    document.body.appendChild(nativeDialog);
    fire("Enter", { ctrlKey: true });
    expect(handlers.onStart).not.toHaveBeenCalled();
    nativeDialog.remove();

    // 所有模态框关闭后恢复触发。
    fire("Enter", { ctrlKey: true });
    expect(handlers.onStart).toHaveBeenCalledOnce();
  });
});
