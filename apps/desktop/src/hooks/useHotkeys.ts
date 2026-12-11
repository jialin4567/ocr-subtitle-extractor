import { useEffect, useRef } from "react";

export interface HotkeyHandlers {
  onOpenFiles: () => void;
  onOpenSettings: () => void;
  onOpenLogs: () => void;
  onStart: () => void;
  onEscape?: () => void;
  /** Ctrl/⌘ + 1：切到字幕提取。 */
  onViewExtract?: () => void;
  /** Ctrl/⌘ + 2：切到字幕校对。 */
  onViewProof?: () => void;
}

/** 输入框、文本域、下拉框与可编辑区域不触发全局组合键。 */
export function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  return (
    tag === "INPUT" ||
    tag === "TEXTAREA" ||
    tag === "SELECT" ||
    target.isContentEditable
  );
}

/**
 * 全局快捷键：Ctrl/⌘ + O 导入、, 设置、L 日志、Enter 开始提取、
 * 1/2 切换提取/校对视图；Esc 关闭浮层。
 * 表单输入态忽略组合键，避免误触。
 */
export function useHotkeys(handlers: HotkeyHandlers): void {
  const ref = useRef(handlers);
  ref.current = handlers;

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        ref.current.onEscape?.();
        return;
      }
      if (isEditableTarget(event.target)) return;
      const mod = event.metaKey || event.ctrlKey;
      if (!mod) return;
      const key = event.key.toLowerCase();
      if (key === "o") {
        event.preventDefault();
        ref.current.onOpenFiles();
      } else if (event.key === ",") {
        event.preventDefault();
        ref.current.onOpenSettings();
      } else if (key === "l") {
        event.preventDefault();
        ref.current.onOpenLogs();
      } else if (event.key === "Enter") {
        event.preventDefault();
        ref.current.onStart();
      } else if (key === "1" || event.code === "Digit1") {
        event.preventDefault();
        ref.current.onViewExtract?.();
      } else if (key === "2" || event.code === "Digit2") {
        event.preventDefault();
        ref.current.onViewProof?.();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);
}
