import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ipc/commands")>();
  return {
    ...actual,
    removeTask: vi.fn().mockResolvedValue(undefined),
  };
});

import * as ipc from "../../ipc/commands";
import type { TaskDto } from "../../ipc/types";
import { useProject } from "../../store/useProject";
import { useQueue } from "../../store/useQueue";
import { useSettings, DEFAULT_SETTINGS } from "../../store/useSettings";
import { useToastStore } from "../../store/useToast";
import { QueuePanel } from "./QueuePanel";

function task(patch: Partial<TaskDto> = {}): TaskDto {
  return {
    task_id: "movie-1700000000000",
    path: "/videos/movie.mkv",
    name: "movie.mkv",
    status: "paused",
    task_dir: "/tasks/movie-1700000000000",
    run: DEFAULT_SETTINGS.run,
    export: DEFAULT_SETTINGS.export,
    progress: {
      frames_extracted: 100,
      frames_kept: 80,
      batches_done: 12,
      batches_total: 18,
      tokens: 100,
      resumed_from: 12,
    },
    resumable: true,
    ...patch,
  };
}

function seed(tasks: TaskDto[], warnings: { path: string; deviation_percent: number }[] = []) {
  useQueue.setState({
    tasks,
    selectedId: undefined,
    busy: false,
    error: undefined,
    dismissedIds: [],
  });
  useProject.setState({ aspectWarnings: warnings, videos: [] });
}

const noop = () => {};

describe("QueuePanel", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: true, saving: false });
  });

  afterEach(() => {
    cleanup();
    useToastStore.setState({ items: [] });
  });

  it("空队列显示还没有任务", () => {
    seed([]);
    render(<QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />);
    expect(screen.getByText("还没有任务")).toBeInTheDocument();
  });

  it("续跑任务移除时二次确认，可勾选删除任务目录", async () => {
    seed([task()]);
    render(<QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />);

    fireEvent.click(screen.getByRole("button", { name: "移除 movie.mkv" }));
    expect(screen.getByText("移除任务")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("switch", { name: "同时删除任务目录" }));
    fireEvent.click(screen.getByRole("button", { name: "移除" }));

    // confirmRemove 为异步：用 waitFor 包住 promise 落地后的状态更新，避免 act 警告。
    await waitFor(() =>
      expect(ipc.removeTask).toHaveBeenCalledWith({
        task_id: "movie-1700000000000",
        delete_dir: true,
      }),
    );
    await waitFor(() => expect(useQueue.getState().tasks).toHaveLength(0));
  });

  it("宽高比偏差徽标可查看明细，不阻止任务", () => {
    seed([task()], [{ path: "/videos/movie.mkv", deviation_percent: 8.5 }]);
    render(<QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />);

    fireEvent.click(screen.getByRole("button", { name: /宽高比与基准相差 8.5%/ }));
    expect(screen.getByText("宽高比偏差提醒")).toBeInTheDocument();
    expect(screen.getAllByText("8.5%").length).toBeGreaterThan(0);
    expect(screen.getByText("已暂停")).toBeInTheDocument();
  });

  it("点击任务行切换当前选中任务", () => {
    const onSelectTask = vi.fn();
    seed([task()]);
    render(
      <QueuePanel onSelectTask={onSelectTask} onSelectVideo={noop} onOpenLogs={noop} />,
    );

    fireEvent.click(screen.getByText("movie.mkv"));
    expect(onSelectTask).toHaveBeenCalledWith(expect.objectContaining({ task_id: task().task_id }));
  });

  it("清理已完成任务后不再显示，也不影响等待任务", () => {
    seed([
      task({ status: "done", resumable: false, task_id: "a-1", srt_path: "/v/a.srt" }),
      task({ status: "waiting", resumable: false, task_id: "b-2" }),
    ]);
    render(<QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />);
    fireEvent.click(screen.getByRole("button", { name: /清理已完成/ }));
    expect(screen.queryByText("完成")).not.toBeInTheDocument();
    expect(screen.getAllByText("等待").length).toBeGreaterThan(0);
  });

  it("运行中任务之后的下一条等待任务显示自动推进提示", () => {
    seed([
      task({ status: "recognizing", resumable: false, task_id: "a-1" }),
      task({ status: "waiting", resumable: false, task_id: "b-2" }),
    ]);
    render(<QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />);
    expect(screen.getByText(/当前完成后将自动开始/)).toBeInTheDocument();
  });
});
