import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { TaskDto, TaskStatus } from "../../ipc/types";
import { DEFAULT_SETTINGS, useSettings } from "../../store/useSettings";
import { TaskRow } from "./TaskRow";

function task(patch: Partial<TaskDto> & { status?: TaskStatus } = {}): TaskDto {
  return {
    task_id: "movie-1700000000000",
    path: "/videos/movie.mkv",
    name: "movie.mkv",
    status: "waiting",
    task_dir: "/tasks/movie-1700000000000",
    primary_alignment: "an2",
    secondary_alignment: "an8",
    primary_wrap: { prefix: "", suffix: "" },
    secondary_wrap: { prefix: "", suffix: "" },
    run: DEFAULT_SETTINGS.run,
    export: DEFAULT_SETTINGS.export,
    progress: {
      frames_extracted: 100,
      frames_kept: 80,
      batches_done: 0,
      batches_total: 18,
      tokens: 0,
      prompt_tokens: 0,
      completion_tokens: 0,
    },
    resumable: false,
    ...patch,
  };
}

describe("TaskRow", () => {
  afterEach(() => {
    cleanup();
    useSettings.setState({ settings: DEFAULT_SETTINGS });
  });

  it("抽帧中优先展示已采样帧，并显示模型、解码器与预估费用", () => {
    useSettings.setState({
      settings: { ...DEFAULT_SETTINGS, cost_per_million_tokens: 10 },
    });
    render(
      <TaskRow
        task={task({
          status: "recognizing",
          progress: {
            frames_extracted: 120,
            frames_kept: 0,
            batches_done: 2,
            batches_total: 18,
            tokens: 150_000,
            prompt_tokens: 0,
            completion_tokens: 0,
            model: "qwen-vl-max",
            decoder: "cuda",
          },
        })}
      />,
    );

    expect(screen.getByText("已采样 120 帧")).toBeInTheDocument();
    expect(screen.getByText("qwen-vl-max")).toBeInTheDocument();
    expect(screen.getByText("cuda")).toBeInTheDocument();
    expect(screen.getByText("约 ¥1.50")).toBeInTheDocument();
  });

  it("任务完成时按分项 token 标注实际费用", () => {
    useSettings.setState({
      settings: {
        ...DEFAULT_SETTINGS,
        input_cost_per_million: 2,
        output_cost_per_million: 8,
        currency: "CNY",
      },
    });
    render(
      <TaskRow
        task={task({
          status: "done",
          progress: {
            frames_extracted: 120,
            frames_kept: 90,
            batches_done: 18,
            batches_total: 18,
            tokens: 1_100_000,
            prompt_tokens: 1_000_000,
            completion_tokens: 100_000,
          },
        })}
      />,
    );

    expect(screen.getByText("约 ¥2.80")).toBeInTheDocument();
  });

  it("未绑定历史计价快照时完成任务也不标为实际花费，且支持单侧分项单价", () => {
    useSettings.setState({
      settings: {
        ...DEFAULT_SETTINGS,
        input_cost_per_million: 2,
        output_cost_per_million: undefined,
        currency: "USD",
      },
    });
    render(
      <TaskRow
        task={task({
          status: "done",
          progress: {
            frames_extracted: 120,
            frames_kept: 90,
            batches_done: 18,
            batches_total: 18,
            tokens: 1_100_000,
            prompt_tokens: 1_000_000,
            completion_tokens: 100_000,
          },
        })}
      />,
    );

    expect(screen.getByText("约 $2.00")).toBeInTheDocument();
    expect(screen.queryByText(/实际/)).not.toBeInTheDocument();
  });

  it("旧任务 failed_batches 为 0 时回退 batch_errors 标出失败批次", () => {
    render(
      <TaskRow
        task={task({
          status: "partial",
          batch_errors: 2,
          failed_rows: 6,
          progress: {
            frames_extracted: 90,
            frames_kept: 80,
            batches_done: 18,
            batches_total: 18,
            tokens: 1000,
            prompt_tokens: 0,
            completion_tokens: 0,
            failed_batches: 0,
            failed_batch_indices: [],
          },
        })}
      />,
    );

    expect(screen.getAllByTestId("progress-failed")).toHaveLength(2);
    expect(screen.getByText(/· 2 批/)).toBeInTheDocument();
  });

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
            prompt_tokens: 0,
            completion_tokens: 0,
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
    expect(screen.getByRole("button", { name: "继续补齐" })).toBeInTheDocument();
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

  it("完成且导出 SRT 时提供一键校对入口", () => {
    const onProofread = vi.fn();
    const done = task({ status: "done", srt_path: "/videos/movie.srt", subtitle_count: 12 });
    render(<TaskRow task={done} onProofread={onProofread} />);

    fireEvent.click(screen.getByRole("button", { name: /校对/ }));
    expect(onProofread).toHaveBeenCalledWith(done);
  });

  it("部分失败但有导出 SRT 时也提供校对入口", () => {
    const onProofread = vi.fn();
    render(
      <TaskRow
        task={task({ status: "partial", srt_path: "/videos/movie.srt" })}
        onProofread={onProofread}
      />,
    );
    expect(screen.getByRole("button", { name: /校对/ })).toBeInTheDocument();
  });

  it("PGS 直出任务在解码器旁标注字幕轨序号", () => {
    render(
      <TaskRow
        task={task({
          status: "recognizing",
          pgs_subtitle_index: 2,
          progress: {
            frames_extracted: 0,
            frames_kept: 0,
            batches_done: 1,
            batches_total: 6,
            tokens: 120,
            prompt_tokens: 0,
            completion_tokens: 0,
            decoder: "cuda",
          },
        })}
      />,
    );

    expect(screen.getByText("PGS 轨 #2")).toBeInTheDocument();
    expect(screen.getByText("cuda")).toBeInTheDocument();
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
