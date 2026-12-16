import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: vi.fn(),
}));

vi.mock("../../ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ipc/commands")>();
  return {
    ...actual,
    isTauriRuntime: () => false,
    clearCompletedCache: vi.fn(),
    openCacheDir: vi.fn(),
  };
});

import * as ipc from "../../ipc/commands";
import type { CacheDirInfoDto } from "../../ipc/types";
import { DEFAULT_SETTINGS, useSettings } from "../../store/useSettings";
import { useToastStore } from "../../store/useToast";
import { CacheSection } from "./CacheSection";

const INFO: CacheDirInfoDto = {
  path: "/home/user/.cache/ocr/tasks",
  is_portable: true,
  is_custom: false,
  size_bytes: 10 * 1024 * 1024,
  task_count: 2,
};

describe("CacheSection", () => {
  beforeEach(() => {
    vi.clearAllMocks();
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

  it("点击清理已完成缓存先展示二次确认说明，未确认或取消时不调用 clearCompletedCache", () => {
    const onRefresh = vi.fn();
    render(<CacheSection info={INFO} loading={false} onRefresh={onRefresh} />);

    fireEvent.click(screen.getByRole("button", { name: "清理已完成缓存" }));

    expect(ipc.clearCompletedCache).not.toHaveBeenCalled();
    const confirmBox = screen.getByRole("region", { name: "确认清理已完成缓存" });
    expect(confirmBox).toHaveTextContent("中间缓存帧与记录");
    expect(confirmBox).toHaveTextContent(".srt/.ass/.vtt");
    expect(confirmBox).toHaveTextContent("不可逆");

    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    expect(ipc.clearCompletedCache).not.toHaveBeenCalled();
    expect(screen.queryByRole("region", { name: "确认清理已完成缓存" })).not.toBeInTheDocument();
  });

  it("确认清理后调用 clearCompletedCache 并刷新缓存信息", async () => {
    vi.mocked(ipc.clearCompletedCache).mockResolvedValue({
      removed_count: 2,
      freed_bytes: 4 * 1024 * 1024,
    });
    const onRefresh = vi.fn().mockResolvedValue(undefined);
    render(<CacheSection info={INFO} loading={false} onRefresh={onRefresh} />);

    fireEvent.click(screen.getByRole("button", { name: "清理已完成缓存" }));
    expect(ipc.clearCompletedCache).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "确认清理" }));

    await waitFor(() => expect(ipc.clearCompletedCache).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(onRefresh).toHaveBeenCalledTimes(1));
    expect(screen.queryByRole("region", { name: "确认清理已完成缓存" })).not.toBeInTheDocument();
    expect(useToastStore.getState().items).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          kind: "success",
          message: "已清理 2 个已完成任务缓存",
        }),
      ]),
    );
  });

  it("无任务目录时禁用清理已完成缓存按钮", () => {
    render(
      <CacheSection
        info={{ ...INFO, task_count: 0, size_bytes: 0 }}
        loading={false}
        onRefresh={vi.fn()}
      />,
    );
    expect(screen.getByRole("button", { name: "清理已完成缓存" })).toBeDisabled();
  });
});
