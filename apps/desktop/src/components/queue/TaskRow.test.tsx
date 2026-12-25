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

  it("任务完成时展示实耗批数、Token 与实际费用", () => {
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

    expect(screen.getByTestId("actual-usage")).toHaveTextContent(
      "实耗 18 批 · 110万 tok · 实费 ¥2.80",
    );
    // 完成后不再重复显示运行态估算与旧 Token 元信息。
    expect(screen.queryByText("约 ¥2.80")).not.toBeInTheDocument();
    expect(screen.queryByText(/本次 Token/)).not.toBeInTheDocument();
  });

  it("完成任务支持单侧分项单价", () => {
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

    expect(screen.getByTestId("actual-usage")).toHaveTextContent(
      "实耗 18 批 · 110万 tok · 实费 $2.00（未配置输出单价，按 0 计）",
    );
  });

  it("完成任务未配置单价或 token 为 0 时只展示批数与 Token", () => {
    useSettings.setState({
      settings: { ...DEFAULT_SETTINGS, currency: "CNY" },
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
            tokens: 234_000,
            prompt_tokens: 200_000,
            completion_tokens: 34_000,
          },
        })}
      />,
    );

    expect(screen.getByText("实耗 18 批 · 23.4万 tok")).toBeInTheDocument();
    expect(screen.queryByText(/实费/)).not.toBeInTheDocument();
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

  it("cancelled 展示已取消，不可继续，可查看日志、打开目录与移除", () => {
    const onOpenLogs = vi.fn();
    const onOpenTaskDir = vi.fn();
    const onRemove = vi.fn();
    const cancelled = task({ status: "cancelled", resumable: true });
    render(
      <TaskRow
        task={cancelled}
        onOpenLogs={onOpenLogs}
        onOpenTaskDir={onOpenTaskDir}
        onRemove={onRemove}
      />,
    );

    expect(screen.getByText("已取消")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /继续/ })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /暂停/ })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "详情" }));
    expect(onOpenLogs).toHaveBeenCalledOnce();

    fireEvent.click(screen.getByRole("button", { name: /打开目录/ }));
    expect(onOpenTaskDir).toHaveBeenCalledWith(cancelled.task_id);

    fireEvent.click(screen.getByRole("button", { name: `移除 ${cancelled.name}` }));
    expect(onRemove).toHaveBeenCalledWith(cancelled);
  });

  it("运行态 cancelling 展示停止中并禁用重复暂停", () => {
    const onPause = vi.fn();
    render(
      <TaskRow
        task={task({ status: "recognizing", cancelling: true })}
        onPause={onPause}
      />,
    );

    expect(screen.getByText("停止中…")).toBeInTheDocument();
    const pauseButton = screen.getByRole("button", { name: /暂停/ });
    expect(pauseButton).toBeDisabled();
    fireEvent.click(pauseButton);
    expect(onPause).not.toHaveBeenCalled();
  });

  it("cancelling 期间禁用继续操作", () => {
    const onResume = vi.fn();
    render(
      <TaskRow
        task={task({ status: "paused", cancelling: true, resumable: true })}
        onResume={onResume}
      />,
    );

    const resumeButton = screen.getByRole("button", { name: "继续" });
    expect(resumeButton).toBeDisabled();
    fireEvent.click(resumeButton);
    expect(onResume).not.toHaveBeenCalled();
  });
});
