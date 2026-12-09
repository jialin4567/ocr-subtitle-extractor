import { create } from "zustand";

export type ToastKind = "info" | "success" | "error";

export interface ToastItem {
  id: number;
  kind: ToastKind;
  message: string;
  details?: string;
}

interface ToastState {
  items: ToastItem[];
  push: (kind: ToastKind, message: string, details?: string) => number;
  dismiss: (id: number) => void;
  clear: () => void;
}

let seq = 0;

export const useToastStore = create<ToastState>((set) => ({
  items: [],
  push: (kind, message, details) => {
    const id = ++seq;
    set((s) => ({ items: [...s.items, { id, kind, message, details }] }));
    return id;
  },
  dismiss: (id) => set((s) => ({ items: s.items.filter((t) => t.id !== id) })),
  clear: () => set({ items: [] }),
}));

/** 命令式入口，组件外也能触发（例如全局快捷键或异步回调）。 */
export const toast = {
  info: (message: string, details?: string) => useToastStore.getState().push("info", message, details),
  success: (message: string, details?: string) =>
    useToastStore.getState().push("success", message, details),
  error: (message: string, details?: string) =>
    useToastStore.getState().push("error", message, details),
  dismiss: (id: number) => useToastStore.getState().dismiss(id),
};
