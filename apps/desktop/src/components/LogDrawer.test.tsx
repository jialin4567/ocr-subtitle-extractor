import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({
  save: vi.fn().mockResolvedValue("/tmp/ocr-logs.txt"),
  clearLogs: vi.fn().mockResolvedValue(undefined),
  exportLogs: vi.fn().mockResolvedValue("/tmp/ocr-logs.txt"),
}));

vi.mock("@tauri-apps/plugin-dialog", () => ({ save: mocks.save }));
vi.mock("../ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../ipc/commands")>();
  return {
    ...actual,
    isTauriRuntime: () => true,
    clearLogs: mocks.clearLogs,
    exportLogs: mocks.exportLogs,
  };
});

import type { LogPayload } from "../ipc/types";
import { useLog } from "../store/useLog";
import { useToastStore } from "../store/useToast";
import { LogDrawer } from "./LogDrawer";

const entries: LogPayload[] = [
  { ts: 1_700_000_000_000, level: "info", task_id: "a", stage: "task", text: "开始执行" },
  { ts: 1_700_000_001_000, level: "warn", task_id: "a", stage: "recognize", text: "批次失败" },
  { ts: 1_700_000_002_000, level: "error", task_id: "b", stage: "task", text: "网络错误" },
];

describe("LogDrawer", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useLog.setState({ entries, level: "all", autoScroll: true });
    useToastStore.setState({ items: [] });
  });

  afterEach(() => {
    cleanup();
  });

  it("按级别与关键词过滤日志", () => {
    render(<LogDrawer open onClose={() => {}} />);

    fireEvent.click(screen.getByRole("radio", { name: "Warn" }));
    expect(screen.getByText("批次失败")).toBeInTheDocument();
    expect(screen.queryByText("开始执行")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("radio", { name: "全部" }));
    fireEvent.change(screen.getByLabelText("筛选日志关键词"), { target: { value: "网络" } });
    expect(screen.getByText("网络错误")).toBeInTheDocument();
    expect(screen.queryByText("批次失败")).not.toBeInTheDocument();
  });

  it("清空日志后显示暂无日志", async () => {
    render(<LogDrawer open onClose={() => {}} />);
    fireEvent.click(screen.getByRole("button", { name: "清空日志" }));
    await waitFor(() => expect(mocks.clearLogs).toHaveBeenCalledOnce());
    expect(await screen.findByText("暂无日志")).toBeInTheDocument();
  });

  it("清空日志失败时保留日志并弹出错误提示", async () => {
    mocks.clearLogs.mockRejectedValueOnce({ message: "后端清理失败" });
    render(<LogDrawer open onClose={() => {}} />);
    fireEvent.click(screen.getByRole("button", { name: "清空日志" }));
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some((item) => item.message === "清空日志失败" && item.details === "后端清理失败"),
      ).toBe(true),
    );
    expect(screen.getByText("开始执行")).toBeInTheDocument();
  });

  it("通过保存对话框导出日志文件，失败时附带错误详情提示", async () => {
    render(<LogDrawer open onClose={() => {}} />);
    fireEvent.click(screen.getByRole("button", { name: "导出日志" }));
    await waitFor(() => expect(mocks.save).toHaveBeenCalledOnce());
    await waitFor(() =>
      expect(mocks.exportLogs).toHaveBeenCalledWith({ path: "/tmp/ocr-logs.txt" }),
    );

    mocks.exportLogs.mockRejectedValueOnce({ message: "没有写入权限" });
    fireEvent.click(screen.getByRole("button", { name: "导出日志" }));
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some((item) => item.message === "导出日志失败" && item.details === "没有写入权限"),
      ).toBe(true),
    );
  });
});
