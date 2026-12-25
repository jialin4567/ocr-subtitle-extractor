import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ipc/commands")>();
  return {
    ...actual,
    removeTask: vi.fn().mockResolvedValue(undefined),
    extractPreview: vi.fn().mockResolvedValue({
      jpeg_base64: "frame",
      width: 1920,
      height: 1080,
      time_ms: 0,
    }),
  };
});

import * as ipc from "../../ipc/commands";
import type { TaskDto, VideoMetaDto } from "../../ipc/types";
import { useProject } from "../../store/useProject";
import { useProof } from "../../store/useProof";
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
    primary_alignment: "an2",
    secondary_alignment: "an8",
    primary_wrap: { prefix: "", suffix: "" },
    secondary_wrap: { prefix: "", suffix: "" },
    run: DEFAULT_SETTINGS.run,
    export: DEFAULT_SETTINGS.export,
    progress: {
      frames_extracted: 100,
      frames_kept: 80,
      batches_done: 12,
      batches_total: 18,
      tokens: 100,
      prompt_tokens: 0,
      completion_tokens: 0,
      resumed_from: 12,
    },
    resumable: true,
    ...patch,
  };
}

function seed(
  tasks: TaskDto[],
  warnings: { path: string; deviation_percent: number }[] = [],
  videos: VideoMetaDto[] = [],
) {
  useQueue.setState({
    tasks,
    selectedId: undefined,
    busy: false,
    error: undefined,
    dismissedIds: [],
  });
  useProject.setState({
    aspectWarnings: warnings,
    videos,
    video: videos[0],
    preview: undefined,
    previewError: undefined,
  });
}

function video(path: string): VideoMetaDto {
  return {
    path,
    width: 1920,
    height: 1080,
    duration_ms: 120_000,
    fps: 24,
    subtitle_streams: [],
  };
}

const noop = () => {};

describe("QueuePanel", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useSettings.setState({ settings: DEFAULT_SETTINGS, loaded: true, saving: false });
    useProof.setState(useProof.getInitialState(), true);
  });

  afterEach(() => {
    cleanup();
    useProof.setState(useProof.getInitialState(), true);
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

  it("右侧双 Tab 可切到识别结果，点击字幕行回传跳帧目标", () => {
    const onSeekCue = vi.fn();
    seed([task({ status: "done", resumable: false, srt_path: "/videos/movie.srt" })]);
    useProof.setState({
      filePath: "/videos/movie.srt",
      cues: [
        { index: 1, start_ms: 1_000, end_ms: 3_000, text: "第一句" },
        { index: 2, start_ms: 5_000, end_ms: 5_200, text: "第二句" },
      ],
    });

    render(
      <QueuePanel
        onSelectTask={noop}
        onSelectVideo={noop}
        onOpenLogs={noop}
        onSeekCue={onSeekCue}
      />,
    );

    expect(screen.getByRole("button", { name: /^任务队列/ })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    fireEvent.click(screen.getByRole("button", { name: /^识别结果/ }));
    expect(screen.getByRole("button", { name: /^识别结果/ })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    expect(screen.getByRole("button", { name: /^任务队列/ })).toHaveAttribute(
      "aria-pressed",
      "false",
    );

    expect(screen.getByText("第一句")).toBeInTheDocument();
    expect(screen.getByText("第二句")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "第 2 条字幕" }));
    expect(onSeekCue).toHaveBeenCalledWith(
      expect.objectContaining({ index: 2, start_ms: 5_000 }),
    );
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

  it("已完成任务卡片紧凑展示实耗批数、Token 与实际费用，无单价时省略费用", () => {
    useSettings.setState({
      settings: {
        ...DEFAULT_SETTINGS,
        input_cost_per_million: 0.5,
        output_cost_per_million: 2,
        currency: "CNY",
      },
      loaded: true,
      saving: false,
    });
    seed([
      task({
        status: "done",
        resumable: false,
        srt_path: "/videos/movie.srt",
        progress: {
          frames_extracted: 300,
          frames_kept: 260,
          batches_done: 182,
          batches_total: 182,
          tokens: 234_000,
          prompt_tokens: 200_000,
          completion_tokens: 34_000,
        },
      }),
    ]);
    const { unmount } = render(
      <QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />,
    );
    expect(screen.getByTestId("actual-usage")).toHaveTextContent(
      "实耗 182 批 · 23.4万 tok · 实费 ¥0.168",
    );
    unmount();

    useSettings.setState({
      settings: { ...DEFAULT_SETTINGS, currency: "CNY" },
      loaded: true,
      saving: false,
    });
    render(<QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />);
    expect(screen.getByTestId("actual-usage")).toHaveTextContent("实耗 182 批 · 23.4万 tok");
    expect(screen.getByTestId("actual-usage")).not.toHaveTextContent("实费");
  });

  it("完成任务的校对按钮把任务交给上层加载字幕", () => {
    const onProofread = vi.fn();
    seed([task({ status: "done", resumable: false, srt_path: "/videos/movie.srt" })]);
    render(
      <QueuePanel
        onSelectTask={noop}
        onSelectVideo={noop}
        onOpenLogs={noop}
        onProofread={onProofread}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: /校对/ }));
    expect(onProofread).toHaveBeenCalledWith(
      expect.objectContaining({ task_id: "movie-1700000000000", srt_path: "/videos/movie.srt" }),
    );
  });

  it("无运行 / 等待任务时点击「清空队列」移除已结束任务并保留暂停任务与断点目录", async () => {
    seed([
      task({ status: "done", resumable: false, task_id: "a-1", srt_path: "/v/a.srt" }),
      task({ status: "partial", resumable: false, task_id: "c-3" }),
      task({ status: "error", resumable: false, task_id: "d-4" }),
      task({ status: "paused", resumable: true, task_id: "e-5" }),
    ]);
    render(<QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />);
    fireEvent.click(screen.getByRole("button", { name: /清空队列/ }));

    await waitFor(() =>
      expect(useQueue.getState().tasks.map((t) => t.task_id)).toEqual(["e-5"]),
    );
    expect(ipc.removeTask).toHaveBeenCalledTimes(3);
    expect(ipc.removeTask).toHaveBeenCalledWith({ task_id: "a-1", delete_dir: false });
    expect(useQueue.getState().dismissedIds).toEqual(
      expect.arrayContaining(["a-1", "c-3", "d-4"]),
    );
    expect(useQueue.getState().dismissedIds).not.toContain("e-5");
  });

  it("已取消任务展示中性状态并作为终态被清空，保留暂停任务", async () => {
    seed([
      task({ status: "cancelled", resumable: false, task_id: "cancel-1" }),
      task({ status: "paused", resumable: true, task_id: "pause-2" }),
    ]);
    render(<QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />);

    expect(screen.getByText("已取消")).toBeInTheDocument();
    // 仅暂停任务保留「继续」，已取消任务不提供继续入口。
    expect(screen.getAllByRole("button", { name: "继续" })).toHaveLength(1);

    fireEvent.click(screen.getByRole("button", { name: /清空队列/ }));

    await waitFor(() =>
      expect(useQueue.getState().tasks.map((t) => t.task_id)).toEqual(["pause-2"]),
    );
    expect(ipc.removeTask).toHaveBeenCalledTimes(1);
    expect(ipc.removeTask).toHaveBeenCalledWith({ task_id: "cancel-1", delete_dir: false });
    expect(useQueue.getState().dismissedIds).toEqual(["cancel-1"]);
  });

  it("有运行中任务时按钮明确为清空已结束，且不破坏运行态", async () => {
    seed([
      task({ status: "recognizing", resumable: false, task_id: "run-1" }),
      task({ status: "done", resumable: false, task_id: "done-2", srt_path: "/v/b.srt" }),
      task({ status: "waiting", resumable: false, task_id: "wait-3" }),
    ]);
    render(<QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />);

    fireEvent.click(screen.getByRole("button", { name: /清空已结束/ }));

    await waitFor(() =>
      expect(useQueue.getState().tasks.map((t) => t.task_id)).toEqual([
        "run-1",
        "wait-3",
      ]),
    );
    expect(ipc.removeTask).toHaveBeenCalledTimes(1);
    expect(ipc.removeTask).toHaveBeenCalledWith({ task_id: "done-2", delete_dir: false });
    expect(screen.getByText("识别中")).toBeInTheDocument();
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

  it("点击待开始视频的删除按钮会移除并自动切到下一个", async () => {
    seed([], [], [video("/videos/a.mkv"), video("/videos/b.mkv")]);
    render(<QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />);

    fireEvent.click(screen.getByRole("button", { name: "移除待开始 a.mkv" }));

    await waitFor(() =>
      expect(useProject.getState().videos.map((v) => v.path)).toEqual(["/videos/b.mkv"]),
    );
    await waitFor(() => expect(useProject.getState().video?.path).toBe("/videos/b.mkv"));
  });

  it("待开始分组支持一键清空并清空预览", async () => {
    seed([], [], [video("/videos/a.mkv"), video("/videos/b.mkv")]);
    render(<QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />);

    fireEvent.click(screen.getByRole("button", { name: "清空" }));

    await waitFor(() => expect(useProject.getState().videos).toHaveLength(0));
    await waitFor(() => expect(useProject.getState().video).toBeUndefined());
    expect(screen.queryByText("待开始")).not.toBeInTheDocument();
  });

  it("Delete / Backspace 删除当前待开始视频，但输入框、修饰键与 defaultPrevented 不拦截", async () => {
    seed([], [], [video("/videos/a.mkv"), video("/videos/b.mkv")]);
    render(
      <>
        <QueuePanel onSelectTask={noop} onSelectVideo={noop} onOpenLogs={noop} />
        <input aria-label="测试输入" />
      </>,
    );

    fireEvent.keyDown(screen.getByLabelText("测试输入"), { key: "Delete" });
    expect(useProject.getState().videos).toHaveLength(2);

    // 含 Ctrl/Meta/Alt 修饰键时不得误删。
    fireEvent.keyDown(window, { key: "Backspace", ctrlKey: true });
    fireEvent.keyDown(window, { key: "Delete", metaKey: true });
    fireEvent.keyDown(window, { key: "Backspace", altKey: true });
    expect(useProject.getState().videos).toHaveLength(2);

    // 已被上游组件 preventDefault 的按键事件不得误删。
    const prevented = new KeyboardEvent("keydown", { key: "Delete", cancelable: true });
    prevented.preventDefault();
    window.dispatchEvent(prevented);
    expect(useProject.getState().videos).toHaveLength(2);

    fireEvent.keyDown(window, { key: "Backspace" });
    await waitFor(() =>
      expect(useProject.getState().videos.map((v) => v.path)).toEqual(["/videos/b.mkv"]),
    );
  });
});
