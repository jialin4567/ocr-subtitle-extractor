import { render, screen, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import type { TaskDto, TaskStatus } from "../../ipc/types";
import { DEFAULT_SETTINGS } from "../../store/useSettings";
import { TaskRow } from "./TaskRow";

function task(patch: Partial<TaskDto> & { status?: TaskStatus } = {}): TaskDto {
  return {
    task_id: "movie-1700000000000",
    path: "/videos/movie.mkv",
    name: "movie.mkv",
    status: "waiting",
    task_dir: "/tasks/movie-1700000000000",
    run: DEFAULT_SETTINGS.run,
    export: DEFAULT_SETTINGS.export,
    progress: {
      frames_extracted: 100,
      frames_kept: 80,
      batches_done: 0,
      batches_total: 18,
      tokens: 0,
    },
    resumable: false,
    ...patch,
  };
}

describe("TaskRow", () => {
  it("续跑任务显示已从第 N 批续接与准确批次", () => {
    render(
      <TaskRow
        task={task({
          status: "paused",
          resumable: true,
          progress: {
            frames_extracted: 100,
            frames_kept: 80,
            batches_done: 12,
            batches_total: 18,
            tokens: 3456,
            resumed_from: 12,
          },
        })}
      />,
    );

    expect(screen.getByText("已暂停")).toBeInTheDocument();
    expect(screen.getByText("已从第 12 批续接")).toBeInTheDocument();
    expect(screen.getByText("批次 12 / 18")).toBeInTheDocument();
    expect(screen.getByText("本次 Token 3.5k")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "继续" })).toBeInTheDocument();
    expect(screen.getByRole("progressbar")).toHaveAttribute("aria-valuenow", "12");
  });

  it("部分失败显示失败行数并支持续跑", () => {
    render(
      <TaskRow
        task={task({
          status: "partial",
          resumable: true,
          failed_rows: 3,
          batch_errors: 1,
        })}
      />,
    );
    expect(screen.getByText(/失败 3 行/)).toBeInTheDocument();
    expect(screen.getByText(/1 批/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "继续" })).toBeInTheDocument();
  });

  it("完成后提供打开、复制与文件夹操作", () => {
    render(
      <TaskRow
        task={task({ status: "done", srt_path: "/videos/movie.srt", subtitle_count: 12 })}
      />,
    );
    expect(screen.getByText("完成")).toBeInTheDocument();
    const row = screen.getByRole("listitem");
    expect(within(row).getByRole("button", { name: /打开 SRT/ })).toBeInTheDocument();
    expect(within(row).getByRole("button", { name: /复制/ })).toBeInTheDocument();
    expect(within(row).getByRole("button", { name: /文件夹/ })).toBeInTheDocument();
  });

  it("失败仅显示一行原因，详情跳日志", () => {
    const onOpenLogs = vi.fn();
    render(
      <TaskRow
        task={task({
          status: "error",
          error: { code: "network", message: "连接超时：api.example.com" },
        })}
        onOpenLogs={onOpenLogs}
      />,
    );
    expect(screen.getByText("连接超时：api.example.com")).toBeInTheDocument();
    screen.getByRole("button", { name: "详情" }).click();
    expect(onOpenLogs).toHaveBeenCalledOnce();
  });
});
