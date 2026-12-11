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
});
