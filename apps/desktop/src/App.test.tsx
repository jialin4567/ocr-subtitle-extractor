import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: vi.fn(),
  save: vi.fn(),
}));

const windowMocks = vi.hoisted(() => ({
  onCloseRequested: vi.fn(),
  close: vi.fn(),
  destroy: vi.fn(),
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    onCloseRequested: windowMocks.onCloseRequested,
    close: windowMocks.close,
    destroy: windowMocks.destroy,
  }),
}));

vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: vi.fn().mockResolvedValue(() => {}),
  }),
}));

vi.mock("./ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./ipc/commands")>();
  return {
    ...actual,
    isTauriRuntime: vi.fn(() => false),
    detectFfmpeg: vi.fn().mockResolvedValue({ ok: true, version: "7.0" }),
    getMcpStatus: vi.fn(),
    applyMcpConfig: vi.fn(),
    getMcpToken: vi.fn().mockResolvedValue({ token: "secret-token-123" }),
    listResumableTasks: vi.fn().mockResolvedValue([]),
    listLogs: vi.fn().mockResolvedValue([]),
    loadSettings: vi.fn().mockResolvedValue(undefined),
    saveSettings: vi.fn(async (s) => s),
    listTasks: vi.fn().mockResolvedValue([]),
    startTask: vi.fn().mockResolvedValue([]),
    previewOcrFrame: vi.fn().mockResolvedValue({
      text: "",
      secondary_text: "",
      elapsed_ms: 1,
      total_tokens: 0,
      model: "test-model",
    }),
    probeVideo: vi.fn(),
    checkAspectRatios: vi.fn().mockResolvedValue([]),
    probeSubtitleStreams: vi.fn().mockResolvedValue([]),
    extractPreview: vi.fn().mockResolvedValue({
      jpeg_base64: "frame",
      width: 1920,
      height: 1080,
      time_ms: 0,
    }),
    loadSubtitleFile: vi.fn(),
    saveSubtitleFile: vi.fn(),
    autoDetectRoi: vi.fn(),
    detectFrameRois: vi.fn(),
    analyzeSubtitleAnchors: vi.fn(),
    probeFrameAnchors: vi.fn(),
    prepareVideoPlayback: vi.fn().mockResolvedValue({
      media_id: "media-default",
      url: "http://127.0.0.1:1420/playback/default.mp4",
      mode: "direct",
      seekable: true,
      stream_start_ms: 0,
      duration_ms: 60_000,
    }),
    stopVideoPlayback: vi.fn().mockResolvedValue(undefined),
  };
});

vi.mock("./ipc/events", () => ({
  subscribeTaskEvents: vi.fn().mockResolvedValue(() => {}),
  subscribeReviewProgress: vi.fn().mockResolvedValue(() => {}),
  subscribeMcpStatus: vi.fn().mockResolvedValue(() => {}),
}));

import * as ipc from "./ipc/commands";
import * as events from "./ipc/events";
import type {
  AnalyzeSubtitleAnchorsResult,
  AutoDetectRoiResponse,
  McpSettings,
  McpStatusDto,
  PrepareVideoPlaybackResponse,
  ProbeFrameAnchorsResult,
  SubtitleAnchorLineDto,
  TaskDto,
  VideoMetaDto,
} from "./ipc/types";
import { createRegion, type RegionSlot } from "./lib/regions";
import { hasRoi } from "./lib/roi";
import { useProject } from "./store/useProject";
import { useProof } from "./store/useProof";
import { useQueue } from "./store/useQueue";
import { DEFAULT_SETTINGS, useSettings } from "./store/useSettings";
import { useToastStore } from "./store/useToast";
import App, { anchorLinesToRegions } from "./App";
import { PreviewCanvas } from "./components/preview/PreviewCanvas";

function doneTask(patch: Partial<TaskDto> = {}): TaskDto {
  return {
    task_id: "t-done",
    path: "/videos/ep2.mkv",
    name: "ep2.mkv",
    status: "done",
    task_dir: "/tasks/t-done",
    primary_alignment: "an2",
    secondary_alignment: "an8",
    primary_wrap: { prefix: "", suffix: "" },
    secondary_wrap: { prefix: "", suffix: "" },
    run: DEFAULT_SETTINGS.run,
    export: DEFAULT_SETTINGS.export,
    progress: {
      frames_extracted: 10,
      frames_kept: 8,
      batches_done: 1,
      batches_total: 1,
      tokens: 10,
      prompt_tokens: 8,
      completion_tokens: 2,
    },
    resumable: false,
    srt_path: "/videos/ep2.srt",
    subtitle_count: 1,
    ...patch,
  };
}

const MCP_CONFIG: McpSettings = {
  enabled: true,
  bind_mode: { kind: "local_only" },
  port: 37421,
  access_mode: "read_only",
};

function mcpStatus(patch: Partial<McpStatusDto> = {}): McpStatusDto {
  return {
    state: "running",
    desired_config: MCP_CONFIG,
    effective_config: MCP_CONFIG,
    effective_listen_addr: "127.0.0.1:37421",
    access_mode: "read_only",
    last_error: null,
    token_configured: true,
    ...patch,
  };
}

describe("App 队列校对未保存切换保护", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(ipc.isTauriRuntime).mockReturnValue(false);
    windowMocks.onCloseRequested.mockResolvedValue(() => {});
    windowMocks.close.mockResolvedValue(undefined);
    windowMocks.destroy.mockResolvedValue(undefined);
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn().mockReturnValue({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }),
    });
    vi.mocked(events.subscribeTaskEvents).mockResolvedValue(() => {});
    vi.mocked(ipc.getMcpStatus).mockResolvedValue(mcpStatus({ state: "disabled" }));
    vi.mocked(events.subscribeMcpStatus).mockResolvedValue(() => {});
    vi.mocked(ipc.listTasks).mockResolvedValue([]);
    useToastStore.setState({ items: [] });
    useProject.setState(useProject.getInitialState(), true);
    useProof.setState(useProof.getInitialState(), true);
    useSettings.setState({
      settings: DEFAULT_SETTINGS,
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });
    vi.mocked(ipc.loadSettings).mockImplementation(async () => useSettings.getState().settings);
    useQueue.setState({ tasks: [doneTask()], lastStateSeq: {}, selectedId: undefined, busy: false });
  });

  afterEach(cleanup);

  it("proof.dirty 为 true 时点击队列任务行「校对」弹窗确认，保存失败中止切换", async () => {
    useProof.setState({
      filePath: "/videos/ep1.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1000, text: "Unsaved" }],
      dirty: true,
      modified: [1],
    });
    vi.mocked(ipc.saveSubtitleFile)
      .mockRejectedValueOnce({ message: "权限不足" })
      .mockResolvedValueOnce({ path: "/videos/ep1.srt", cue_count: 1 });
    vi.mocked(ipc.loadSubtitleFile).mockResolvedValue({
      path: "/videos/ep2.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1000, text: "EP2" }],
    });

    render(<App />);
    // 已载入字幕后默认停在识别结果 Tab，先切回任务队列再点「校对」。
    fireEvent.click(screen.getByRole("button", { name: /^任务队列/ }));
    fireEvent.click(screen.getByRole("button", { name: "校对" }));

    expect(await screen.findByText("有未保存的字幕修改")).toBeInTheDocument();

    // 首次保存失败时中止切换，仍停留在 ep1.srt。
    fireEvent.click(screen.getByRole("button", { name: "保存并继续" }));
    await waitFor(() => expect(ipc.saveSubtitleFile).toHaveBeenCalledTimes(1));
    expect(ipc.loadSubtitleFile).not.toHaveBeenCalled();
    expect(useProof.getState().filePath).toBe("/videos/ep1.srt");

    // 再次点击保存成功并切换到 ep2.srt。
    fireEvent.click(screen.getByRole("button", { name: "保存并继续" }));
    await waitFor(() => expect(ipc.loadSubtitleFile).toHaveBeenCalledWith("/videos/ep2.srt"));
    expect(useProof.getState().filePath).toBe("/videos/ep2.srt");
  });

  it("后台任务自动完成时，若正在行内编辑草稿则跳过自动覆盖并保留草稿", async () => {
    let taskHandlers!: Parameters<typeof events.subscribeTaskEvents>[0];
    vi.mocked(events.subscribeTaskEvents).mockImplementation(async (handlers) => {
      taskHandlers = handlers;
      return () => {};
    });

    const ep2 = doneTask({
      task_id: "t-ep2",
      path: "/videos/ep2.mkv",
      name: "ep2.mkv",
      srt_path: "/videos/ep2.srt",
    });
    vi.mocked(ipc.listTasks).mockResolvedValue([ep2]);
    useProof.setState({
      docGen: 1,
      filePath: "/videos/ep1.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1_000, text: "EP1 原文" }],
      dirty: false,
    });

    render(<App />);
    await waitFor(() => expect(taskHandlers).toBeDefined());

    // 在右侧「识别结果」双击进入行内编辑且尚未提交（dirty 仍为 false）。
    fireEvent.doubleClick(screen.getByRole("button", { name: "第 1 条字幕" }));
    const editor = screen.getByLabelText("编辑第 1 条字幕");
    fireEvent.change(editor, { target: { value: "EP1 正在编辑的草稿" } });
    expect(useProof.getState().inlineEditing).toBe(true);

    // 后台任务完成触发自动加载对照。
    await act(async () => {
      taskHandlers.onState?.({ task_id: "t-ep2", status: "done" });
    });
    await waitFor(() => expect(ipc.listTasks).toHaveBeenCalled());

    expect(ipc.loadSubtitleFile).not.toHaveBeenCalled();
    expect(useProof.getState().filePath).toBe("/videos/ep1.srt");
    expect(screen.getByLabelText("编辑第 1 条字幕")).toHaveValue("EP1 正在编辑的草稿");
  });

  it("后台任务自动加载异步返回前若用户编辑了当前文档，则放弃覆盖且不弹失败提示", async () => {
    let taskHandlers!: Parameters<typeof events.subscribeTaskEvents>[0];
    vi.mocked(events.subscribeTaskEvents).mockImplementation(async (handlers) => {
      taskHandlers = handlers;
      return () => {};
    });

    const ep2 = doneTask({
      task_id: "t-ep2",
      path: "/videos/ep2.mkv",
      name: "ep2.mkv",
      srt_path: "/videos/ep2.srt",
    });
    vi.mocked(ipc.listTasks).mockResolvedValue([ep2]);

    let resolveAutoLoad!: (v: { path: string; cues: { index: number; start_ms: number; end_ms: number; text: string }[] }) => void;
    vi.mocked(ipc.loadSubtitleFile).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveAutoLoad = resolve;
        }),
    );

    useProof.setState({
      docGen: 1,
      revision: 0,
      filePath: "/videos/ep1.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1_000, text: "EP1 原文" }],
      dirty: false,
    });

    render(<App />);
    await waitFor(() => expect(taskHandlers).toBeDefined());

    await act(async () => {
      taskHandlers.onState?.({ task_id: "t-ep2", status: "done" });
    });
    await waitFor(() => expect(ipc.loadSubtitleFile).toHaveBeenCalledWith("/videos/ep2.srt"));

    // 异步读取未返回前用户编辑了当前字幕。
    await act(async () => {
      useProof.getState().setCueText(1, "EP1 期间新编辑");
      resolveAutoLoad({
        path: "/videos/ep2.srt",
        cues: [{ index: 1, start_ms: 0, end_ms: 1_000, text: "EP2" }],
      });
    });

    await waitFor(() => expect(useProof.getState().opening).toBe(false));
    expect(useProof.getState().filePath).toBe("/videos/ep1.srt");
    expect(useProof.getState().cues[0].text).toBe("EP1 期间新编辑");
    expect(
      useToastStore.getState().items.some((item) => item.message === "加载字幕失败"),
    ).toBe(false);
  });

  it("点击识别结果行跳帧时若 probeVideo 失败则通过 toast 提示", async () => {
    const ep1Task = doneTask({
      task_id: "t-ep1",
      path: "/videos/ep1.mkv",
      name: "ep1.mkv",
      srt_path: "/videos/ep1.srt",
    });
    vi.mocked(ipc.listTasks).mockResolvedValue([ep1Task]);
    useQueue.setState({ tasks: [ep1Task] });
    useProof.setState({
      docGen: 1,
      filePath: "/videos/ep1.srt",
      cues: [{ index: 1, start_ms: 1_000, end_ms: 3_000, text: "EP1 第一句" }],
    });

    vi.mocked(ipc.probeVideo).mockRejectedValueOnce({
      message: "视频文件不存在",
      hint: "可能已被移动",
    });

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "第 1 条字幕" }));

    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some((item) => item.message === "跳帧失败" && item.details?.includes("视频文件不存在")),
      ).toBe(true),
    );
    expect(ipc.extractPreview).not.toHaveBeenCalled();
  });

  it("点击识别结果行切换视频完成前若切了字幕文档，不再误跳帧", async () => {
    const ep1Task = doneTask({
      task_id: "t-ep1",
      path: "/videos/ep1.mkv",
      name: "ep1.mkv",
      srt_path: "/videos/ep1.srt",
    });
    vi.mocked(ipc.listTasks).mockResolvedValue([ep1Task]);
    useQueue.setState({ tasks: [ep1Task] });
    useProof.setState({
      docGen: 1,
      filePath: "/videos/ep1.srt",
      cues: [{ index: 1, start_ms: 1_000, end_ms: 3_000, text: "EP1 第一句" }],
    });

    let resolveProbe!: (v: VideoMetaDto) => void;
    vi.mocked(ipc.probeVideo).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveProbe = resolve;
        }),
    );

    render(<App />);
    await waitFor(() => expect(ipc.listTasks).toHaveBeenCalled());

    vi.useFakeTimers();
    try {
      fireEvent.click(screen.getByRole("button", { name: "第 1 条字幕" }));
      await vi.waitFor(() => expect(ipc.probeVideo).toHaveBeenCalledTimes(1));

      // 切换视频尚未完成时用户切到另一份字幕。
      await act(async () => {
        useProof.setState({
          docGen: 2,
          filePath: "/videos/ep2.srt",
          cues: [{ index: 1, start_ms: 5_000, end_ms: 7_000, text: "EP2" }],
        });
        resolveProbe({
          path: "/videos/ep1.mkv",
          width: 1920,
          height: 1080,
          duration_ms: 60_000,
          fps: 24,
          subtitle_streams: [],
        });
        await vi.runAllTimersAsync();
      });

      // loadVideo 会提取 10% 处（6000ms）的预览，但绝不能再触发 cue 跳帧（1300ms）。
      expect(ipc.extractPreview).not.toHaveBeenCalledWith(
        expect.objectContaining({ time_ms: 1_300 }),
      );
    } finally {
      vi.useRealTimers();
    }
  });
  it("任务完成提示附带实耗批数、Token 与实际费用", async () => {
    let taskHandlers!: Parameters<typeof events.subscribeTaskEvents>[0];
    vi.mocked(events.subscribeTaskEvents).mockImplementation(async (handlers) => {
      taskHandlers = handlers;
      return () => {};
    });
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

    render(<App />);
    await waitFor(() => expect(taskHandlers).toBeDefined());

    await act(async () => {
      taskHandlers.onState?.({
        task_id: "t-done",
        status: "done",
        progress: {
          frames_extracted: 300,
          frames_kept: 260,
          batches_done: 182,
          batches_total: 182,
          tokens: 234_000,
          prompt_tokens: 200_000,
          completion_tokens: 34_000,
        },
      });
    });

    const doneToast = useToastStore
      .getState()
      .items.find((item) => item.message.startsWith("任务完成："));
    expect(doneToast?.message).toMatch(/^任务完成：/);
    expect(doneToast?.details).toBe("实耗 182 批 · 23.4万 tok · 实费 ¥0.168");
  });

  it("外部 task://state 事件同步运行态 cancelling 置位，并在取消终态清除且仅提示一次", async () => {
    let taskHandlers!: Parameters<typeof events.subscribeTaskEvents>[0];
    vi.mocked(events.subscribeTaskEvents).mockImplementation(async (handlers) => {
      taskHandlers = handlers;
      return () => {};
    });

    // 后端运行态枚举为 probing/extracting/recognizing（无独立 running 值）。
    const running = doneTask({
      task_id: "t-cancel-ext",
      path: "/videos/ep1.mkv",
      name: "ep1.mkv",
      status: "recognizing",
      resumable: false,
      srt_path: undefined,
      cancelling: false,
    });
    const cancelled: TaskDto = { ...running, status: "cancelled", cancelling: false };
    vi.mocked(ipc.listTasks).mockResolvedValue([running]);
    useQueue.setState({ tasks: [running], selectedId: undefined, busy: false });

    render(<App />);
    await waitFor(() => expect(taskHandlers).toBeDefined());
    expect(await screen.findByText("识别中")).toBeInTheDocument();

    // 不经本地控制按钮，直接投递外部控制产生的运行态 + cancelling 置位事件。
    await act(async () => {
      taskHandlers.onState?.({
        task_id: running.task_id,
        status: "recognizing",
        cancelling: true,
      });
    });

    expect(screen.getByText("停止中…")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /暂停/ })).toBeDisabled();
    expect(
      useQueue.getState().tasks.find((t) => t.task_id === running.task_id)?.cancelling,
    ).toBe(true);
    expect(useToastStore.getState().items).toHaveLength(0);

    // 执行者收尾后投递终态事件：清除 cancelling、不可恢复且终态提示仅一次。
    vi.mocked(ipc.listTasks).mockResolvedValue([cancelled]);
    await act(async () => {
      taskHandlers.onState?.({
        task_id: running.task_id,
        status: "cancelled",
        cancelling: false,
      });
    });

    expect(await screen.findByText("已取消")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /继续/ })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /暂停/ })).not.toBeInTheDocument();
    const latest = useQueue.getState().tasks.find((t) => t.task_id === running.task_id);
    expect(latest?.status).toBe("cancelled");
    expect(latest?.cancelling).toBe(false);
    expect(
      useToastStore
        .getState()
        .items.filter((item) => item.message.startsWith("任务")),
    ).toHaveLength(1);
    expect(
      useToastStore
        .getState()
        .items.filter((item) => item.message === "任务已取消：ep1.mkv"),
    ).toHaveLength(1);
  });

  it("忽略乱序晚到的过期 task://state 事件，避免旧 Paused 覆盖新一轮状态", async () => {
    let taskHandlers!: Parameters<typeof events.subscribeTaskEvents>[0];
    vi.mocked(events.subscribeTaskEvents).mockImplementation(async (handlers) => {
      taskHandlers = handlers;
      return () => {};
    });

    const resumed = doneTask({
      task_id: "t-seq-race",
      path: "/videos/ep2.mkv",
      name: "ep2.mkv",
      status: "waiting",
      resumable: false,
      srt_path: undefined,
      cancelling: false,
      state_seq: 5,
    });
    vi.mocked(ipc.listTasks).mockResolvedValue([resumed]);
    useQueue.setState({
      tasks: [resumed],
      lastStateSeq: { "t-seq-race": 5 },
      selectedId: undefined,
      busy: false,
    });

    render(<App />);
    await waitFor(() => expect(taskHandlers).toBeDefined());
    expect(await screen.findByText("等待")).toBeInTheDocument();

    // 投递新一轮 probing（state_seq = 6），再延迟投递旧轮 Paused（state_seq = 4）。
    await act(async () => {
      taskHandlers.onState?.({
        task_id: resumed.task_id,
        status: "probing",
        cancelling: false,
        state_seq: 6,
      });
      taskHandlers.onState?.({
        task_id: resumed.task_id,
        status: "paused",
        cancelling: false,
        state_seq: 4,
      });
    });

    expect(await screen.findByText("读取信息")).toBeInTheDocument();
    const latest = useQueue.getState().tasks.find((t) => t.task_id === resumed.task_id);
    expect(latest?.status).toBe("probing");
    expect(useQueue.getState().lastStateSeq[resumed.task_id]).toBe(6);
    expect(
      useToastStore
        .getState()
        .items.filter((item) => item.message.includes("暂停")),
    ).toHaveLength(0);
  });
});

describe("App 区域设置栏与预估成本", () => {
  const video: VideoMetaDto = {
    path: "/videos/ep1.mkv",
    width: 1920,
    height: 1080,
    duration_ms: 600_000,
    fps: 24,
    subtitle_streams: [],
  };

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(ipc.isTauriRuntime).mockReturnValue(false);
    windowMocks.onCloseRequested.mockResolvedValue(() => {});
    windowMocks.close.mockResolvedValue(undefined);
    windowMocks.destroy.mockResolvedValue(undefined);
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn().mockReturnValue({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }),
    });
    vi.mocked(events.subscribeTaskEvents).mockResolvedValue(() => {});
    vi.mocked(ipc.getMcpStatus).mockResolvedValue(mcpStatus({ state: "disabled" }));
    vi.mocked(events.subscribeMcpStatus).mockResolvedValue(() => {});
    vi.mocked(ipc.listTasks).mockResolvedValue([]);
    vi.mocked(ipc.listResumableTasks).mockResolvedValue([]);
    useToastStore.setState({ items: [] });
    useProject.setState(
      {
        ...useProject.getInitialState(),
        videos: [video],
        video,
        selectionMode: "box",
      },
      true,
    );
    useProof.setState(useProof.getInitialState(), true);
    useQueue.setState({ tasks: [], selectedId: undefined, busy: false });
    useSettings.setState({
      settings: {
        ...DEFAULT_SETTINGS,
        input_cost_per_million: 2,
        output_cost_per_million: 8,
      },
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });
    vi.mocked(ipc.loadSettings).mockImplementation(async () => useSettings.getState().settings);
  });

  afterEach(cleanup);

  it("画布上方显示混合区域栏，技术元数据收进视频信息徽章，可在像素级改框", () => {
    render(<App />);

    expect(screen.getByRole("region", { name: "字幕区域" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "底部双语区" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "底部单行" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "清空区域" })).toBeInTheDocument();
    expect(screen.getByRole("list", { name: "混合区域列表" })).toBeInTheDocument();
    expect(screen.getByRole("listitem", { name: "区域框 1" })).toBeInTheDocument();

    // 技术参数不再平铺在底部，而是收进一个可悬停的「视频信息」徽章。
    expect(screen.getByText("视频信息")).toBeInTheDocument();

    // 1920 宽视频中把当前选中框宽度微调到 480px → 归一化 w = 0.25。
    const widthInput = screen.getByLabelText("区域框 1 宽 (px)");
    fireEvent.focus(widthInput);
    fireEvent.change(widthInput, { target: { value: "480" } });
    fireEvent.blur(widthInput);
    expect(useProject.getState().regions[0].roi.w).toBeCloseTo(0.25);
    expect(useProject.getState().roi.w).toBeCloseTo(0.25);
  });

  it("区域用途与名称接入区域栏和注释提示，并原样透传到试识别与入队 IPC", async () => {
    const settings = useSettings.getState().settings;
    useSettings.setState({
      settings: {
        ...settings,
        api: {
          ...settings.api,
          base_url: "https://api.example/v1",
          model: "test-model",
          api_key: "sk-test",
        },
        run: {
          ...settings.run,
          pre_ocr_filter: {
            ...settings.run.pre_ocr_filter,
            mode: "observe",
          },
        },
      },
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });
    vi.mocked(ipc.loadSettings).mockImplementation(
      async () => useSettings.getState().settings,
    );
    const region = createRegion({
      id: "box-1",
      slot: 1,
      roi: { x: 0.1, y: 0.5, w: 0.4, h: 0.1 },
      origin: "manual",
    });
    useProject.setState({
      regions: [region],
      defaultRegions: [region],
      activeRegionId: region.id,
      roi: region.roi,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 },
      timeMs: 0,
      dualRoi: false,
    });
    render(<App />);
    await waitFor(() => expect(ipc.loadSettings).toHaveBeenCalled());

    fireEvent.change(screen.getByLabelText("区域框 1 用途"), {
      target: { value: "note" },
    });
    expect(useProject.getState().regions[0].role).toBe("note");
    expect(
      screen.getByText(
        "已跳过人声 VAD；当前全局过滤为「观察记录」，切至「启用拦截」后将按视觉门控自动省 Token",
      ),
    ).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText("区域框 1 名称"), {
      target: { value: "  顶部注释  " },
    });
    expect(useProject.getState().regions[0].name).toBe("顶部注释");
    expect(screen.getByText("注释")).toBeInTheDocument();
    expect(screen.getByText("顶部注释")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));
    await waitFor(() => expect(ipc.previewOcrFrame).toHaveBeenCalledTimes(1));
    expect(
      vi.mocked(ipc.previewOcrFrame).mock.calls[0][0].regions?.[0],
    ).toMatchObject({ id: region.id, role: "note", name: "顶部注释" });

    const startBtn = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startBtn).toBeEnabled());
    fireEvent.click(startBtn);
    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.regions).toHaveLength(1);
    expect(req.regions?.[0]).toMatchObject({
      id: region.id,
      role: "note",
      name: "顶部注释",
    });
  });

  it("点击「隐藏全部框」仅隐藏画布叠加层并保留 OCR 区域数据，再点击可恢复显示", () => {
    const regions = [
      createRegion({ slot: 1, roi: { x: 0.1, y: 0.1, w: 0.3, h: 0.1 } }),
      createRegion({ slot: 2, roi: { x: 0.2, y: 0.5, w: 0.4, h: 0.1 } }),
    ];
    useProject.setState({
      regions,
      defaultRegions: regions,
      activeRegionId: regions[0].id,
      roi: regions[0].roi,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 },
      timeMs: 0,
    });
    render(<App />);

    expect(screen.getAllByRole("group", { name: /字幕区域（框/ })).toHaveLength(2);
    const hideAll = screen.getByRole("button", { name: "隐藏全部框" });
    expect(hideAll).toHaveAttribute("aria-pressed", "false");
    fireEvent.click(hideAll);

    expect(useProject.getState().hideAllRegionOverlays).toBe(true);
    expect(
      screen.getByRole("button", { name: "显示全部框" }),
    ).toHaveAttribute("aria-pressed", "true");
    expect(screen.queryAllByRole("group", { name: /字幕区域（框/ })).toHaveLength(0);
    const stored = useProject.getState().regions;
    expect(stored).toHaveLength(2);
    expect(stored.map((region) => region.id)).toEqual(regions.map((region) => region.id));
    expect(stored[0].roi).toEqual(regions[0].roi);
    expect(screen.getByRole("listitem", { name: "区域框 1" })).toBeInTheDocument();
    expect(screen.getByRole("listitem", { name: "区域框 2" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "显示全部框" }));
    expect(useProject.getState().hideAllRegionOverlays).toBe(false);
    expect(screen.getAllByRole("group", { name: /字幕区域（框/ })).toHaveLength(2);
  });

  it("存在 3 个有效框时点击清空区域：全部框清空、画布无框且编辑区隐藏", () => {
    const regions = [
      createRegion({ slot: 1, roi: { x: 0.1, y: 0.1, w: 0.3, h: 0.1 } }),
      createRegion({ slot: 2, roi: { x: 0.2, y: 0.4, w: 0.4, h: 0.1 } }),
      createRegion({ slot: 3, roi: { x: 0.3, y: 0.7, w: 0.5, h: 0.1 } }),
    ];
    useProject.setState({
      regions,
      defaultRegions: regions,
      activeRegionId: regions[0].id,
      roi: regions[0].roi,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 },
    });
    render(<App />);

    expect(screen.getAllByRole("group", { name: /字幕区域（框/ })).toHaveLength(3);
    fireEvent.click(screen.getByRole("button", { name: "清空区域" }));

    const state = useProject.getState();
    expect(state.regions.filter((region) => hasRoi(region.roi))).toHaveLength(0);
    expect(state.regions).toHaveLength(1);
    expect(state.regions[0].slot).toBe(1);
    expect(state.regions[0].roi).toEqual({ x: 0, y: 0, w: 0, h: 0 });
    expect(state.activeRegionId).toBe(state.regions[0].id);
    expect(state.roi).toEqual({ x: 0, y: 0, w: 0, h: 0 });

    expect(screen.queryAllByRole("group", { name: /字幕区域（框/ })).toHaveLength(0);
    expect(screen.queryByRole("listitem", { name: "区域框 1" })).not.toBeInTheDocument();
    expect(screen.getByText(/还没有字幕区域/)).toBeInTheDocument();
  });

  it("分析字幕成功后同步锚点区域并选中首个区域", async () => {
    useProject.setState({
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
    });
    const lines = [
      { id: 1, cx: 0.5, cy: 0.85, height: 0.06, language: "zh", dedup_expand_x: 0.1, dedup_expand_y: 0 },
      { id: 2, cx: 0.5, cy: 0.78, height: 0.06, language: "en", dedup_expand_x: 0.1, dedup_expand_y: 0 },
    ];
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue({
      lines,
      regions: [],
      truncated_line_count: 0,
      sampled_frames: 8,
      used_vad_guidance: false,
      used_high_recall_fallback: false,
      low_confidence: false,
      elapsed_ms: 20,
      fallback_hint: null,
    });
    vi.mocked(ipc.probeFrameAnchors).mockResolvedValue({
      time_ms: 0,
      items: [],
      elapsed_ms: 5,
    });
    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));

    await waitFor(() =>
      expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledWith(
        expect.objectContaining({
          path: "/videos/ep1.mkv",
          mode: "auto",
          use_vad: true,
        }),
      ),
    );
    await waitFor(() => expect(useProject.getState().regions).toHaveLength(2));
    expect(useProject.getState().regions.map((r) => r.id)).toEqual(["anchor-1", "anchor-2"]);
    expect(useProject.getState().regions.every((r) => r.anchor?.id)).toBe(true);
    expect(useProject.getState().activeRegionId).toBe("anchor-1");
  });

  it("分析字幕返回 fallback_hint 或空行时展示提示且保留现有区域", async () => {
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue({
      lines: [],
      regions: [],
      truncated_line_count: 0,
      sampled_frames: 8,
      used_vad_guidance: false,
      used_high_recall_fallback: true,
      low_confidence: true,
      elapsed_ms: 30,
      fallback_hint: "未检测到字幕行，请手动添加",
    });
    render(<App />);
    const before = useProject.getState().regions;

    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));

    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some(
            (item) =>
              item.message === "分析字幕行未检测到字幕行" &&
              item.details === "未检测到字幕行，请手动添加",
          ),
      ).toBe(true),
    );
    expect(useProject.getState().regions).toEqual(before);
  });

  it("zh 模式下分析字幕与空区域逐帧白框探测均透传 mode", async () => {
    useSettings.setState((state) => ({
      ...state,
      settings: {
        ...state.settings,
        run: {
          ...state.settings.run,
          mode: "zh",
        },
      },
    }));
    useProject.setState({
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 5_000 },
      timeMs: 5_000,
    });
    const emptyLineResponse = {
      lines: [],
      regions: [],
      truncated_line_count: 0,
      sampled_frames: 4,
      used_vad_guidance: false,
      used_high_recall_fallback: true,
      low_confidence: true,
      elapsed_ms: 12,
      fallback_hint: "未检测到字幕行，请手动添加",
    };
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue(emptyLineResponse);
    vi.mocked(ipc.detectFrameRois).mockResolvedValue({
      regions: [],
      line_boxes: [],
      bands: [],
      samples: [],
      sampled_frames: 1,
      hit_frames: 0,
      low_confidence: true,
      backend: "tract",
      elapsed_ms: 12,
      fallback_hint: "未检测到字幕区，请手动框选",
    });
    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() =>
      expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        mode: "zh",
        use_vad: true,
        vad: {
          threshold: DEFAULT_SETTINGS.run.vad.threshold,
          hysteresis: DEFAULT_SETTINGS.run.vad.hysteresis,
          min_speech_ms: DEFAULT_SETTINGS.run.vad.min_speech_ms,
          min_silence_ms: DEFAULT_SETTINGS.run.vad.min_silence_ms,
          pad_ms: DEFAULT_SETTINGS.run.vad.pad_ms,
        },
      }),
    );
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some(
            (item) =>
              item.message === "分析字幕行未检测到字幕行" &&
              item.details === "未检测到字幕行，请手动添加",
          ),
      ).toBe(true),
    );
    await waitFor(() =>
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 5_000,
        mode: "zh",
      }),
    );
  });

  it("en 模式下分析字幕透传 mode 并展示完成提示", async () => {
    useProject.setState({
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
    });
    useSettings.setState((state) => ({
      ...state,
      settings: {
        ...state.settings,
        run: {
          ...state.settings.run,
          mode: "en",
        },
      },
    }));
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue({
      lines: [
        { id: 1, cx: 0.5, cy: 0.85, height: 0.06, language: "en", dedup_expand_x: 0.1, dedup_expand_y: 0 },
      ],
      regions: [],
      truncated_line_count: 0,
      sampled_frames: 4,
      used_vad_guidance: false,
      used_high_recall_fallback: false,
      low_confidence: false,
      elapsed_ms: 15,
      fallback_hint: null,
    });
    vi.mocked(ipc.probeFrameAnchors).mockResolvedValue({
      time_ms: 8_000,
      items: [],
      elapsed_ms: 5,
    });
    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() =>
      expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledWith(
        expect.objectContaining({ path: "/videos/ep1.mkv", mode: "en" }),
      ),
    );
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some((item) => item.message === "分析字幕行完成：1 行"),
      ).toBe(true),
    );
  });

  it("预估成本药丸位于开始提取附近，并随添加第二个框实时刷新", () => {
    render(<App />);

    // 600s × 2fps × 75% 去重 / 每批 8 行 = 113 批（多框区翻倍为 226 批）。
    expect(screen.getByText(/本集预计约 113 批/)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "+ 区域框" }));
    expect(useProject.getState().regions).toHaveLength(2);
    expect(screen.getByText(/本集预计约 226 批/)).toBeInTheDocument();

    // 开始提取按钮仍在成本药丸右侧，二者同处顶部工具栏。
    expect(screen.getByRole("button", { name: /开始提取/ })).toBeInTheDocument();
  });

  it("空区域时后台调用 detect_frame_rois 并展示逐帧白框，不写入 regions", async () => {
    useProject.setState({
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 12_500 },
      timeMs: 12_500,
    });
    vi.mocked(ipc.detectFrameRois).mockResolvedValue({
      regions: [],
      line_boxes: [{ x: 0.1, y: 0.05, w: 0.8, h: 0.1 }],
      bands: [],
      samples: [],
      sampled_frames: 1,
      hit_frames: 1,
      low_confidence: false,
      backend: "tract",
      elapsed_ms: 20,
      fallback_hint: null,
    });
    render(<App />);

    await waitFor(() =>
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 12_500,
        mode: "auto",
      }),
    );
    await waitFor(() =>
      expect(useProject.getState().frameDetectedBoxes).toEqual([
        { x: 0.1, y: 0.05, w: 0.8, h: 0.1 },
      ]),
    );
    expect(screen.getAllByTestId("frame-detected-box")).toHaveLength(1);
    expect(useProject.getState().regions).toEqual([]);
  });

  it("初始仅有 0×0 空占位框1 时，添加区域框替换为有效框并选中", async () => {
    const ghost = createRegion({ slot: 1, roi: { x: 0, y: 0, w: 0, h: 0 } });
    useProject.setState({
      regions: [ghost],
      defaultRegions: [ghost],
      regionsByVideo: {},
      activeRegionId: ghost.id,
      roi: { x: 0, y: 0, w: 0, h: 0 },
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 },
      timeMs: 0,
    });
    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "+ 区域框" }));
    await waitFor(() => expect(useProject.getState().regions).toHaveLength(1));
    let state = useProject.getState();
    expect(state.regions.map((region) => region.slot)).toEqual([1]);
    expect(state.regions.every((region) => hasRoi(region.roi))).toBe(true);
    expect(state.regions.some((region) => region.id === ghost.id)).toBe(false);
    expect(state.activeRegionId).toBe(state.regions[0].id);

    fireEvent.click(screen.getByRole("button", { name: "+ 区域框" }));
    await waitFor(() => expect(useProject.getState().regions).toHaveLength(2));
    state = useProject.getState();
    expect(state.regions.map((region) => region.slot)).toEqual([1, 2]);
    expect(state.regions.every((region) => hasRoi(region.roi))).toBe(true);
    expect(hasRoi(state.roi)).toBe(true);
  });

  it("空区域逐帧探测未检出时保持 regions 不变且不报错", async () => {
    useProject.setState({
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 },
      timeMs: 0,
    });
    const before = useProject.getState().regions;
    vi.mocked(ipc.detectFrameRois).mockResolvedValue({
      regions: [],
      line_boxes: [],
      bands: [],
      samples: [],
      sampled_frames: 1,
      hit_frames: 0,
      low_confidence: true,
      backend: "tract",
      elapsed_ms: 10,
      fallback_hint: "未检测到字幕区",
    });
    render(<App />);

    await waitFor(() => expect(ipc.detectFrameRois).toHaveBeenCalled());
    expect(useProject.getState().frameDetectedBoxes).toEqual([]);
    expect(useProject.getState().regions).toEqual(before);
    expect(
      useToastStore.getState().items.some((item) => item.message === "探测当前帧失败"),
    ).toBe(false);
  });

  it("逐帧检测响应返回前切帧时丢弃旧响应（不污染检测框与 regions）", async () => {
    useProject.setState({
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
    });
    let resolveDetect!: (value: AutoDetectRoiResponse) => void;
    vi.mocked(ipc.detectFrameRois).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveDetect = resolve;
        }),
    );
    render(<App />);
    const beforeRegions = useProject.getState().regions;

    await waitFor(() =>
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 1_000,
        mode: "auto",
      }),
    );

    await act(async () => {
      await useProject.getState().seek(2_000);
    });

    await act(async () => {
      resolveDetect({
        regions: [],
        bands: [],
        samples: [],
        sampled_frames: 1,
        hit_frames: 1,
        low_confidence: false,
        backend: "tract",
        elapsed_ms: 20,
        fallback_hint: null,
        line_boxes: [{ x: 0.2, y: 0.2, w: 0.3, h: 0.1 }],
      });
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(useProject.getState().timeMs).toBe(2_000);
    expect(useProject.getState().frameDetectedBoxes).toEqual([]);
    expect(useProject.getState().regions).toEqual(beforeRegions);
  });

  it("逐帧检测响应返回前切到其他视频再切回同路径时按代次丢弃旧响应", async () => {
    const videoB: VideoMetaDto = { ...video, path: "/videos/ep2.mkv" };
    useProject.setState({
      videos: [video, videoB],
      video,
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
    });
    let resolveDetect!: (value: AutoDetectRoiResponse) => void;
    vi.mocked(ipc.detectFrameRois).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveDetect = resolve;
        }),
    );
    render(<App />);
    const expectedGeneration = useProject.getState().frameDetectionGeneration;

    await waitFor(() =>
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 1_000,
        mode: "auto",
      }),
    );

    await act(async () => {
      await useProject.getState().selectVideo("/videos/ep2.mkv");
      await useProject.getState().selectVideo("/videos/ep1.mkv");
      await useProject.getState().seek(1_000);
    });
    expect(useProject.getState().video?.path).toBe("/videos/ep1.mkv");
    expect(useProject.getState().timeMs).toBe(1_000);
    expect(useProject.getState().frameDetectionGeneration).toBeGreaterThan(
      expectedGeneration,
    );
    const regionsBeforeResolve = useProject.getState().regions;

    await act(async () => {
      resolveDetect({
        regions: [],
        bands: [],
        samples: [],
        sampled_frames: 1,
        hit_frames: 1,
        low_confidence: false,
        backend: "tract",
        elapsed_ms: 20,
        fallback_hint: null,
        line_boxes: [{ x: 0.2, y: 0.2, w: 0.3, h: 0.1 }],
      });
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(useProject.getState().frameDetectedBoxes).toEqual([]);
    expect(useProject.getState().regions).toEqual(regionsBeforeResolve);
  });

  it("zh 模式下无有效区域时逐帧探测透传 mode 且不提示成功", async () => {
    useSettings.setState((state) => ({
      ...state,
      settings: {
        ...state.settings,
        run: { ...state.settings.run, mode: "zh" },
      },
    }));
    useProject.setState({
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 5_000 },
      timeMs: 5_000,
    });
    vi.mocked(ipc.detectFrameRois).mockResolvedValue({
      regions: [],
      line_boxes: [],
      bands: [],
      samples: [],
      sampled_frames: 4,
      hit_frames: 0,
      low_confidence: true,
      backend: "tract",
      elapsed_ms: 12,
      fallback_hint: "未检测到字幕区，请手动框选",
    });
    render(<App />);

    await waitFor(() =>
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 5_000,
        mode: "zh",
      }),
    );
    expect(useProject.getState().frameDetectedBoxes).toEqual([]);
    expect(useProject.getState().regions).toEqual([]);
  });

  it("en 模式下添加区域框后不再触发后台逐帧探测", async () => {
    useSettings.setState((state) => ({
      ...state,
      settings: {
        ...state.settings,
        run: { ...state.settings.run, mode: "en" },
      },
    }));
    useProject.setState({
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 8_000 },
      timeMs: 8_000,
    });
    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "+ 区域框" }));
    expect(useProject.getState().regions).toHaveLength(1);
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 260));
    });
    expect(ipc.detectFrameRois).not.toHaveBeenCalled();
    expect(screen.queryByTestId("frame-detected-box")).not.toBeInTheDocument();
  });

  it("无队列任务但已手动导入字幕时仍显示字幕对照与字号控件，并叠加当前字幕", () => {
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_200 },
      timeMs: 1_200,
    });
    useProof.setState({
      docGen: 1,
      filePath: "/subs/manual.srt",
      videoPath: "/videos/ep1.mkv",
      cues: [{ index: 1, start_ms: 1_000, end_ms: 2_000, text: "手动导入第一句" }],
      comparisonEnabled: false,
    });

    render(<App />);

    // 队列为空时也必须提供「字幕对照」开关与字号调节。
    const toggle = screen.getByRole("switch", { name: "字幕对照" });
    expect(toggle).toHaveAttribute("aria-checked", "false");
    expect(screen.getByText("20px")).toBeInTheDocument();
    expect(screen.queryByRole("note", { name: "框1 字幕对照" })).not.toBeInTheDocument();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-checked", "true");
    const overlay = screen.getByRole("note", { name: "框1 字幕对照" });
    expect(overlay).toHaveTextContent("手动导入第一句");

    // 调整字号立即作用于画面叠加层。
    fireEvent.click(screen.getByRole("button", { name: "增大预览字幕字号" }));
    expect(screen.getByText("22px")).toBeInTheDocument();
    expect(screen.getByRole("note", { name: "框1 字幕对照" })).toHaveStyle({
      fontSize: "22px",
    });
  });

  it("手动导入字幕绑定到当前视频；切换到其他视频后不再叠加", () => {
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_200 },
      timeMs: 1_200,
    });
    useProof.setState({
      docGen: 1,
      filePath: "/subs/manual.srt",
      videoPath: "/videos/ep1.mkv",
      cues: [{ index: 1, start_ms: 1_000, end_ms: 2_000, text: "手动导入第一句" }],
      comparisonEnabled: true,
    });

    render(<App />);
    expect(screen.getByRole("switch", { name: "字幕对照" })).toBeInTheDocument();
    expect(screen.getByRole("note", { name: "框1 字幕对照" })).toHaveTextContent(
      "手动导入第一句",
    );

    // 绑定视频被切走：隐藏开关与叠加，避免把 ep1 的字幕盖到 ep2 画面上。
    act(() => {
      useProject.setState({
        videos: [
          video,
          {
            ...video,
            path: "/videos/ep2.mkv",
          },
        ],
        video: { ...video, path: "/videos/ep2.mkv" },
      });
    });

    expect(screen.queryByRole("switch", { name: "字幕对照" })).not.toBeInTheDocument();
    expect(screen.queryByRole("note", { name: "框1 字幕对照" })).not.toBeInTheDocument();
  });

  it("清空当前字幕立即隐藏画面字幕对照叠加层", () => {
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_200 },
      timeMs: 1_200,
    });
    useProof.setState({
      docGen: 1,
      filePath: "/subs/manual.srt",
      videoPath: "/videos/ep1.mkv",
      cues: [{ index: 1, start_ms: 1_000, end_ms: 2_000, text: "待清空字幕" }],
      comparisonEnabled: true,
    });

    render(<App />);
    expect(screen.getByRole("note", { name: "框1 字幕对照" })).toHaveTextContent("待清空字幕");

    fireEvent.click(
      screen.getAllByTitle("清空当前加载的字幕（含未保存确认）")[0],
    );

    expect(useProof.getState().filePath).toBeUndefined();
    expect(useProof.getState().videoPath).toBeUndefined();
    expect(screen.queryByRole("switch", { name: "字幕对照" })).not.toBeInTheDocument();
    expect(screen.queryByRole("note", { name: "框1 字幕对照" })).not.toBeInTheDocument();
  });

  it("设置读取失败时顶部展示横幅，支持重试读取与二次确认重置", async () => {
    vi.mocked(ipc.loadSettings).mockRejectedValueOnce(new Error("配置文件损坏"));
    render(<App />);

    expect(
      await screen.findByText("设置文件读取失败，已阻止自动保存以保护原配置"),
    ).toBeInTheDocument();
    expect(useSettings.getState().loaded).toBe(false);
    expect(useSettings.getState().loadFailed).toBe(true);

    // 点击重置按钮先弹出二次确认，未确认前不得写入 defaults。
    fireEvent.click(screen.getByRole("button", { name: "重置为默认（会先备份原文件）" }));
    expect(await screen.findByText("确认重置为默认设置")).toBeInTheDocument();
    expect(ipc.saveSettings).not.toHaveBeenCalled();

    // 取消后尝试重试读取成功，横幅消失。
    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    vi.mocked(ipc.loadSettings).mockResolvedValueOnce(DEFAULT_SETTINGS);
    fireEvent.click(screen.getByRole("button", { name: "重试读取" }));
    await waitFor(() =>
      expect(
        screen.queryByText("设置文件读取失败，已阻止自动保存以保护原配置"),
      ).not.toBeInTheDocument(),
    );
    expect(useSettings.getState().loaded).toBe(true);
    expect(ipc.saveSettings).not.toHaveBeenCalled();
  });

  it("设置读取失败后点击确认重置，调用 saveSettings(DEFAULT_SETTINGS) 恢复可用", async () => {
    vi.mocked(ipc.loadSettings).mockRejectedValueOnce(new Error("配置文件损坏"));
    render(<App />);

    expect(
      await screen.findByText("设置文件读取失败，已阻止自动保存以保护原配置"),
    ).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "重置为默认（会先备份原文件）" }));
    fireEvent.click(screen.getByRole("button", { name: "确认重置" }));

    await waitFor(() => expect(ipc.saveSettings).toHaveBeenCalledWith(DEFAULT_SETTINGS));
    await waitFor(() =>
      expect(
        screen.queryByText("设置文件读取失败，已阻止自动保存以保护原配置"),
      ).not.toBeInTheDocument(),
    );
    expect(useSettings.getState().loaded).toBe(true);
    expect(useSettings.getState().loadFailed).toBe(false);
  });

  it("连续快速按 Ctrl+Enter 仅入队一次，且打开设置抽屉时屏蔽 Ctrl+Enter", async () => {
    const origStart = useQueue.getState().start;
    const startSpy = vi.fn().mockImplementation(
      () => new Promise<void>((resolve) => setTimeout(resolve, 30)),
    );
    useQueue.setState({ start: startSpy });
    try {
      useSettings.setState({
        settings: {
          ...DEFAULT_SETTINGS,
          api: {
            ...DEFAULT_SETTINGS.api,
            base_url: "https://api.example/v1",
            model: "test-model",
            api_key: "sk-test",
          },
        },
        loaded: true,
        loadFailed: false,
        saving: false,
        error: undefined,
      });
      vi.mocked(ipc.loadSettings).mockImplementation(async () => useSettings.getState().settings);

      render(<App />);
      await waitFor(() => expect(ipc.loadSettings).toHaveBeenCalled());

      // 打开设置抽屉时按 Ctrl+Enter 不触发 start。
      fireEvent.click(screen.getByRole("button", { name: "打开设置" }));
      expect(await screen.findByRole("button", { name: "关闭设置" })).toBeInTheDocument();
      fireEvent.keyDown(window, { key: "Enter", ctrlKey: true });
      expect(startSpy).not.toHaveBeenCalled();

      // 关闭设置抽屉后连续按两次 Ctrl+Enter，防重入守卫确保只入队一次。
      fireEvent.click(screen.getByRole("button", { name: "关闭设置" }));
      await waitFor(() => expect(screen.queryByRole("button", { name: "关闭设置" })).not.toBeInTheDocument());

      fireEvent.keyDown(window, { key: "Enter", ctrlKey: true });
      fireEvent.keyDown(window, { key: "Enter", ctrlKey: true });

      await waitFor(() => expect(startSpy).toHaveBeenCalledTimes(1));
    } finally {
      useQueue.setState({ start: origStart });
    }
  });

  it("3 框按实际有效框数估算批次，单边缺单价时提示按 0 计", () => {
    const regions = [
      createRegion({ slot: 1, roi: { x: 0.1, y: 0.1, w: 0.3, h: 0.1 } }),
      createRegion({ slot: 2, roi: { x: 0.1, y: 0.4, w: 0.3, h: 0.1 } }),
      createRegion({ slot: 3, roi: { x: 0.1, y: 0.7, w: 0.3, h: 0.1 } }),
    ];
    useProject.setState({
      regions,
      defaultRegions: regions,
      activeRegionId: regions[0].id,
      roi: regions[0].roi,
    });
    useSettings.setState({
      settings: {
        ...DEFAULT_SETTINGS,
        input_cost_per_million: 2,
        output_cost_per_million: undefined,
      },
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });

    render(<App />);

    // 600s @ 2fps × 75% / 8 行 = 113 批/框，3 框 = 339 批。
    expect(screen.getByText(/本集预计约 339 批/)).toBeInTheDocument();
    expect(
      screen.getByRole("note", { name: /3 框区（3 套识别）.*未配置输出单价，按 0 计/ }),
    ).toBeInTheDocument();
  });

  it("start() 发送后端前过滤 0×0 占位框，仅剩 0×0 占位框时阻止开始", async () => {
    useSettings.setState({
      settings: {
        ...DEFAULT_SETTINGS,
        api: {
          ...DEFAULT_SETTINGS.api,
          base_url: "https://api.example/v1",
          model: "test-model",
          api_key: "sk-test",
        },
      },
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });
    vi.mocked(ipc.loadSettings).mockImplementation(async () => useSettings.getState().settings);

    const valid = createRegion({ slot: 1, roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 } });
    const placeholder = createRegion({ slot: 2, roi: { x: 0, y: 0, w: 0, h: 0 } });
    useProject.setState({
      regions: [valid, placeholder],
      defaultRegions: [valid, placeholder],
      activeRegionId: valid.id,
      roi: valid.roi,
      dualRoi: true,
      secondaryRoi: placeholder.roi,
    });

    render(<App />);
    await waitFor(() => expect(ipc.loadSettings).toHaveBeenCalled());

    fireEvent.click(screen.getByRole("button", { name: /开始提取/ }));
    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));

    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.regions).toEqual([valid]);
    expect(req.secondary_roi).toBeUndefined();

    // 仅剩 0×0 占位框时，开始按钮禁用且不会调用 startTask。
    vi.mocked(ipc.startTask).mockClear();
    act(() => {
      useProject.setState({
        regions: [placeholder],
        defaultRegions: [placeholder],
        activeRegionId: placeholder.id,
        roi: placeholder.roi,
        dualRoi: false,
      });
    });
    const startBtn = screen.getByRole("button", { name: /开始提取/ });
    expect(startBtn).toBeDisabled();
    fireEvent.click(startBtn);
    expect(ipc.startTask).not.toHaveBeenCalled();
  });

  it("初始 getMcpStatus 返回 running 时顶栏展示 MCP 药丸，失败静默忽略", async () => {
    vi.mocked(ipc.getMcpStatus).mockResolvedValueOnce(mcpStatus());
    render(<App />);
    expect(await screen.findByRole("button", { name: /MCP · 本机/ })).toHaveTextContent(
      "MCP · 本机",
    );
    cleanup();

    vi.mocked(ipc.getMcpStatus).mockRejectedValueOnce(new Error("当前不在 Tauri 运行时中"));
    render(<App />);
    await waitFor(() => expect(ipc.getMcpStatus).toHaveBeenCalledTimes(2));
    expect(screen.queryByRole("button", { name: /MCP/ })).not.toBeInTheDocument();
  });

  it("订阅 mcp://status 推送 running / failed 后展示药丸，点击直达设置抽屉并展开 MCP 服务分组", async () => {
    let onStatus!: (status: McpStatusDto) => void;
    vi.mocked(events.subscribeMcpStatus).mockImplementation(async (handler) => {
      onStatus = handler;
      return () => {};
    });

    render(<App />);
    await waitFor(() => expect(onStatus).toBeDefined());
    expect(screen.queryByRole("button", { name: /MCP/ })).not.toBeInTheDocument();

    await act(async () => {
      onStatus(mcpStatus({ state: "running" }));
    });
    expect(await screen.findByRole("button", { name: /MCP · 本机/ })).toHaveTextContent(
      "MCP · 本机",
    );

    await act(async () => {
      onStatus(
        mcpStatus({
          state: "failed",
          effective_config: null,
          effective_listen_addr: null,
          last_error: "监听端口被占用",
        }),
      );
    });
    expect(await screen.findByRole("button", { name: /MCP · 异常/ })).toHaveTextContent(
      "MCP · 异常",
    );

    await act(async () => {
      onStatus(mcpStatus({ state: "running" }));
    });
    fireEvent.click(await screen.findByRole("button", { name: /MCP · 本机/ }));

    expect(await screen.findByRole("button", { name: "关闭设置" })).toBeInTheDocument();
    const mcpGroup = screen.getByRole("button", { name: "MCP 服务" });
    await waitFor(() => expect(mcpGroup).toHaveAttribute("aria-expanded", "true"));
    expect(screen.getByText("当前运行状态")).toBeInTheDocument();
  });

  it("StrictMode 下先收到 running 推送时迟到的 disabled 快照不覆盖顶栏与抽屉状态", async () => {
    let resolveSnapshot!: (status: McpStatusDto) => void;
    const snapshot = new Promise<McpStatusDto>((resolve) => {
      resolveSnapshot = resolve;
    });
    vi.mocked(ipc.getMcpStatus).mockReturnValueOnce(snapshot);
    const handlers: Array<(status: McpStatusDto) => void> = [];
    vi.mocked(events.subscribeMcpStatus).mockImplementation(async (handler) => {
      handlers.push(handler);
      return () => {};
    });

    render(
      <StrictMode>
        <App />
      </StrictMode>,
    );
    await waitFor(() => expect(handlers.length).toBeGreaterThanOrEqual(2));
    await waitFor(() => expect(ipc.getMcpStatus).toHaveBeenCalledTimes(1));

    const currentHandler = handlers[handlers.length - 1];
    await act(async () => {
      currentHandler(mcpStatus({ state: "running" }));
    });
    expect(await screen.findByRole("button", { name: /MCP · 本机/ })).toBeInTheDocument();

    await act(async () => {
      resolveSnapshot(
        mcpStatus({
          state: "disabled",
          effective_config: null,
          effective_listen_addr: null,
        }),
      );
    });
    expect(screen.getByRole("button", { name: /MCP · 本机/ })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /MCP · 异常/ })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /MCP · 本机/ }));
    const mcpGroup = await screen.findByRole("button", { name: "MCP 服务" });
    await waitFor(() => expect(mcpGroup).toHaveAttribute("aria-expanded", "true"));
    expect(await screen.findByText("运行中（running）")).toBeInTheDocument();
    expect(screen.queryByText("已停用（disabled）")).not.toBeInTheDocument();
  });

  it("StrictMode 延迟订阅在清理后完成时只释放旧监听一次，旧回调不能改写状态", async () => {
    let resolveFirstSub!: (off: () => void) => void;
    const offFirst = vi.fn();
    const offSecond = vi.fn();
    const handlers: Array<(status: McpStatusDto) => void> = [];
    let subscriptionCall = 0;
    vi.mocked(events.subscribeMcpStatus).mockImplementation((handler) => {
      subscriptionCall += 1;
      handlers.push(handler);
      if (subscriptionCall === 1) {
        return new Promise<() => void>((resolve) => {
          resolveFirstSub = resolve;
        });
      }
      return Promise.resolve(offSecond);
    });
    vi.mocked(ipc.getMcpStatus).mockResolvedValue(mcpStatus({ state: "running" }));

    render(
      <StrictMode>
        <App />
      </StrictMode>,
    );
    expect(await screen.findByRole("button", { name: /MCP · 本机/ })).toBeInTheDocument();
    expect(handlers).toHaveLength(2);

    await act(async () => {
      resolveFirstSub(offFirst);
    });
    expect(offFirst).toHaveBeenCalledTimes(1);
    expect(offSecond).not.toHaveBeenCalled();

    await act(async () => {
      handlers[0](
        mcpStatus({
          state: "failed",
          effective_config: null,
          effective_listen_addr: null,
          last_error: "旧监听过期事件",
        }),
      );
    });
    expect(offFirst).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("button", { name: /MCP · 本机/ })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /MCP · 异常/ })).not.toBeInTheDocument();
  });

  it("受控状态拒绝迟到应用回包：父级推送已停用后顶栏与抽屉不分叉", async () => {
    let onStatus!: (status: McpStatusDto) => void;
    vi.mocked(events.subscribeMcpStatus).mockImplementation(async (handler) => {
      onStatus = handler;
      return () => {};
    });
    let resolveApply!: (status: McpStatusDto) => void;
    vi.mocked(ipc.applyMcpConfig).mockImplementationOnce(
      () =>
        new Promise<McpStatusDto>((resolve) => {
          resolveApply = resolve;
        }),
    );

    render(<App />);
    await waitFor(() => expect(onStatus).toBeDefined());
    await act(async () => {
      onStatus(mcpStatus({ state: "running" }));
    });
    const pill = await screen.findByRole("button", { name: /MCP · 本机/ });
    fireEvent.click(pill);
    expect(await screen.findByText("运行中（running）")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "应用" }));
    await waitFor(() => expect(ipc.applyMcpConfig).toHaveBeenCalledTimes(1));

    await act(async () => {
      onStatus(
        mcpStatus({
          state: "disabled",
          effective_config: null,
          effective_listen_addr: null,
        }),
      );
    });
    expect(await screen.findByText("已停用（disabled）")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /MCP · 本机/ })).not.toBeInTheDocument();

    await act(async () => {
      resolveApply(mcpStatus({ state: "running" }));
    });

    expect(screen.queryByRole("button", { name: /MCP · 本机/ })).not.toBeInTheDocument();
    expect(screen.getByText("已停用（disabled）")).toBeInTheDocument();
    expect(screen.queryByText("运行中（running）")).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: /复制连接配置（不含密钥）/ }),
    ).toBeDisabled();
    expect(screen.getByRole("button", { name: /复制含 Token 配置/ })).toBeDisabled();
  });
});

describe("App 窗口关闭未保存校对保护 (BUG-11)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(ipc.isTauriRuntime).mockReturnValue(true);
    windowMocks.onCloseRequested.mockResolvedValue(() => {});
    windowMocks.close.mockResolvedValue(undefined);
    windowMocks.destroy.mockResolvedValue(undefined);
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn().mockReturnValue({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }),
    });
    vi.mocked(events.subscribeTaskEvents).mockResolvedValue(() => {});
    vi.mocked(ipc.getMcpStatus).mockResolvedValue(mcpStatus({ state: "disabled" }));
    vi.mocked(events.subscribeMcpStatus).mockResolvedValue(() => {});
    vi.mocked(ipc.listTasks).mockResolvedValue([]);
    vi.mocked(ipc.listResumableTasks).mockResolvedValue([]);
    useToastStore.setState({ items: [] });
    useProject.setState(useProject.getInitialState(), true);
    useProof.setState(useProof.getInitialState(), true);
    useQueue.setState({ tasks: [], selectedId: undefined, busy: false });
    useSettings.setState({
      settings: DEFAULT_SETTINGS,
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });
    vi.mocked(ipc.loadSettings).mockImplementation(async () => useSettings.getState().settings);
  });

  afterEach(cleanup);

  it("非 Tauri 运行环境跳过注册 onCloseRequested 且不报错", () => {
    vi.mocked(ipc.isTauriRuntime).mockReturnValue(false);
    render(<App />);
    expect(windowMocks.onCloseRequested).not.toHaveBeenCalled();
  });

  it("非 dirty 状态关闭窗口直接放行且不弹窗", async () => {
    let closeHandler!: (event: { preventDefault: () => void }) => Promise<void>;
    windowMocks.onCloseRequested.mockImplementation(async (handler) => {
      closeHandler = handler;
      return () => {};
    });

    render(<App />);
    await waitFor(() => expect(closeHandler).toBeDefined());

    const preventDefault = vi.fn();
    await act(async () => {
      await closeHandler({ preventDefault });
    });

    expect(preventDefault).not.toHaveBeenCalled();
    expect(screen.queryByText("有未保存的字幕修改")).not.toBeInTheDocument();
  });

  it("dirty 状态关闭窗口被拦截并弹窗，支持取消、放弃修改并关闭、保存并关闭", async () => {
    let closeHandler!: (event: { preventDefault: () => void }) => Promise<void>;
    windowMocks.onCloseRequested.mockImplementation(async (handler) => {
      closeHandler = handler;
      return () => {};
    });

    useProof.setState({
      filePath: "/videos/ep1.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1000, text: "已修改" }],
      dirty: true,
      modified: [1],
    });
    vi.mocked(ipc.saveSubtitleFile).mockResolvedValue({
      path: "/videos/ep1.srt",
      cue_count: 1,
    });

    render(<App />);
    await waitFor(() => expect(closeHandler).toBeDefined());

    // 1. 首次关闭拦截并弹窗；点「取消」保持窗口打开。
    const preventDefault1 = vi.fn();
    await act(async () => {
      await closeHandler({ preventDefault: preventDefault1 });
    });
    expect(preventDefault1).toHaveBeenCalledOnce();
    expect(await screen.findByText("有未保存的字幕修改")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    expect(screen.queryByText("有未保存的字幕修改")).not.toBeInTheDocument();
    expect(windowMocks.close).not.toHaveBeenCalled();

    // 2. 再次关闭并点击「保存并关闭」：保存成功后调用 close()，且后续放行不再拦截。
    const preventDefault2 = vi.fn();
    await act(async () => {
      await closeHandler({ preventDefault: preventDefault2 });
    });
    expect(preventDefault2).toHaveBeenCalledOnce();

    fireEvent.click(screen.getByRole("button", { name: "保存并关闭" }));
    await waitFor(() => expect(ipc.saveSubtitleFile).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(windowMocks.close).toHaveBeenCalledTimes(1));

    const preventDefault3 = vi.fn();
    await act(async () => {
      await closeHandler({ preventDefault: preventDefault3 });
    });
    expect(preventDefault3).not.toHaveBeenCalled();
  });

  it("dirty 状态点击「放弃修改并关闭」设置放行并调用 close()/destroy() 回退", async () => {
    let closeHandler!: (event: { preventDefault: () => void }) => Promise<void>;
    windowMocks.onCloseRequested.mockImplementation(async (handler) => {
      closeHandler = handler;
      return () => {};
    });
    windowMocks.close.mockRejectedValueOnce(new Error("close failed"));

    useProof.setState({
      filePath: "/videos/ep1.srt",
      cues: [{ index: 1, start_ms: 0, end_ms: 1000, text: "未保存" }],
      dirty: true,
      modified: [1],
    });

    render(<App />);
    await waitFor(() => expect(closeHandler).toBeDefined());

    const preventDefault = vi.fn();
    await act(async () => {
      await closeHandler({ preventDefault });
    });
    expect(preventDefault).toHaveBeenCalledOnce();

    fireEvent.click(screen.getByRole("button", { name: "放弃修改并关闭" }));
    await waitFor(() => expect(windowMocks.close).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(windowMocks.destroy).toHaveBeenCalledTimes(1));
  });
});

describe("App 工字锚点模式端到端", () => {
  const video: VideoMetaDto = {
    path: "/videos/ep1.mkv",
    width: 1920,
    height: 1080,
    duration_ms: 600_000,
    fps: 24,
    subtitle_streams: [],
  };
  const video2: VideoMetaDto = { ...video, path: "/videos/ep2.mkv" };

  function makeAnchor(
    id: number,
    patch: Partial<Omit<SubtitleAnchorLineDto, "id">> = {},
  ): SubtitleAnchorLineDto {
    return {
      id,
      cx: 0.5,
      cy: 0.9,
      height: 0.06,
      language: "zh",
      dedup_expand_x: 0.1,
      dedup_expand_y: 0,
      ...patch,
    };
  }

  function analysisResult(
    lines: SubtitleAnchorLineDto[],
    patch: Partial<AnalyzeSubtitleAnchorsResult> = {},
  ): AnalyzeSubtitleAnchorsResult {
    return {
      lines,
      regions: lines.map((line, index) =>
        createRegion({
          id: `anchor-${line.id}`,
          slot: (index + 1) as RegionSlot,
          roi: { x: 0, y: line.cy - line.height * 0.65, w: 1, h: line.height * 1.3 },
          language: line.language === "en" ? "en" : "zh",
          alignment: "an2",
          origin: "auto",
        }),
      ),
      truncated_line_count: 0,
      sampled_frames: 8,
      used_vad_guidance: false,
      used_high_recall_fallback: false,
      low_confidence: false,
      elapsed_ms: 20,
      fallback_hint: null,
      ...patch,
    };
  }

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(ipc.isTauriRuntime).mockReturnValue(false);
    windowMocks.onCloseRequested.mockResolvedValue(() => {});
    windowMocks.close.mockResolvedValue(undefined);
    windowMocks.destroy.mockResolvedValue(undefined);
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn().mockReturnValue({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }),
    });
    vi.mocked(events.subscribeTaskEvents).mockResolvedValue(() => {});
    vi.mocked(ipc.getMcpStatus).mockResolvedValue(mcpStatus({ state: "disabled" }));
    vi.mocked(events.subscribeMcpStatus).mockResolvedValue(() => {});
    vi.mocked(ipc.listTasks).mockResolvedValue([]);
    vi.mocked(ipc.listResumableTasks).mockResolvedValue([]);
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue(analysisResult([]));
    vi.mocked(ipc.probeFrameAnchors).mockResolvedValue({
      time_ms: 6000,
      items: [],
      elapsed_ms: 5,
    });
    useToastStore.setState({ items: [] });
    useProject.setState(
      {
        ...useProject.getInitialState(),
        videos: [video, video2],
        video,
        preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 6000 },
        timeMs: 6000,
        regions: [],
        defaultRegions: [],
        regionsByVideo: {},
        activeRegionId: undefined,
      },
      true,
    );
    useProof.setState(useProof.getInitialState(), true);
    useQueue.setState({ tasks: [], selectedId: undefined, busy: false });
    useSettings.setState({
      settings: DEFAULT_SETTINGS,
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });
    vi.mocked(ipc.loadSettings).mockImplementation(async () => useSettings.getState().settings);
  });

  afterEach(cleanup);

  function expectMixedBar() {
    expect(screen.getByRole("region", { name: "字幕区域" })).toBeInTheDocument();
    const hasEffective = useProject
      .getState()
      .regions.some((region) => region.anchor || hasRoi(region.roi));
    if (hasEffective) {
      expect(
        screen.getByRole("list", { name: "混合区域列表" }),
      ).toBeInTheDocument();
    } else {
      expect(screen.getByText(/还没有字幕区域/)).toBeInTheDocument();
    }
    expect(screen.getByRole("button", { name: "分析字幕" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "+ 字幕行" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "+ 区域框" })).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "高级：自由框" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "返回字幕行" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "全片自动框选" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "探测当前帧" }),
    ).not.toBeInTheDocument();
  }

  function enterAnchorMode() {
    expectMixedBar();
  }

  function enterBoxMode() {
    expectMixedBar();
  }

  function returnToAnchorMode() {
    expectMixedBar();
  }

  it("切换到工字锚点模式后分析字幕行：同步锚点与区域并自动探测当前帧紧贴框", async () => {
    const lines = [
      makeAnchor(1, { language: "zh", cy: 0.9, height: 0.06 }),
      makeAnchor(2, { language: "en", cy: 0.82, height: 0.06 }),
    ];
    const analysis = analysisResult(lines, {
      used_vad_guidance: true,
    });
    const probe: ProbeFrameAnchorsResult = {
      time_ms: 6000,
      items: [
        {
          anchor_id: 1,
          matched: true,
          dedup_roi: { x: 0.2, y: 0.88, w: 0.6, h: 0.05 },
          ocr_roi: { x: 0.1, y: 0.87, w: 0.8, h: 0.07 },
          matched_boxes: [],
        },
        {
          anchor_id: 2,
          matched: true,
          dedup_roi: { x: 0.25, y: 0.8, w: 0.5, h: 0.05 },
          ocr_roi: { x: 0.15, y: 0.79, w: 0.7, h: 0.07 },
          matched_boxes: [],
        },
      ],
      elapsed_ms: 12,
    };
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue(analysis);
    vi.mocked(ipc.probeFrameAnchors).mockResolvedValue(probe);

    render(<App />);
    enterAnchorMode();
    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));

    await waitFor(() =>
      expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        mode: "auto",
        use_vad: true,
        vad: {
          threshold: DEFAULT_SETTINGS.run.vad.threshold,
          hysteresis: DEFAULT_SETTINGS.run.vad.hysteresis,
          min_speech_ms: DEFAULT_SETTINGS.run.vad.min_speech_ms,
          min_silence_ms: DEFAULT_SETTINGS.run.vad.min_silence_ms,
          pad_ms: DEFAULT_SETTINGS.run.vad.pad_ms,
        },
      }),
    );
    await waitFor(() =>
      expect(
        useProject.getState().regions.map((region) => region.anchor),
      ).toEqual(lines),
    );
    expect(useProject.getState().regions.map((region) => region.id)).toEqual([
      "anchor-1",
      "anchor-2",
    ]);
    expect(useProject.getState().activeRegionId).toBe("anchor-1");

    // 分析完成后立即静默探测当前帧，红/蓝工字锚点与紧贴框同屏渲染。
    await waitFor(() =>
      expect(ipc.probeFrameAnchors).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 6000,
        anchors: lines,
      }),
    );
    await waitFor(() =>
      expect(useProject.getState().frameAnchorProbes).toEqual(probe.items),
    );
    expect(screen.getByTestId("anchor-1")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-2")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-dedup-box-1")).toBeInTheDocument();
    // 辅助框默认仅选中行淡显；打开统一栏「显示辅助框」后两行虚线框均可见。
    expect(screen.queryByTestId("anchor-ocr-box-2")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "显示辅助框" }));
    expect(screen.getByRole("button", { name: "隐藏辅助框" })).toBeInTheDocument();
    expect(screen.getByTestId("anchor-ocr-box-1")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-ocr-box-2")).toBeInTheDocument();
    expect(
      useToastStore
        .getState()
        .items.some(
          (item) =>
            item.message === "分析字幕行完成：2 行" &&
            item.details?.includes("VAD"),
        ),
    ).toBe(true);
  });

  it("切换视频后旧视频的延迟分析响应被丢弃，不污染新视频锚点与区域", async () => {
    let resolveAnalysis!: (value: AnalyzeSubtitleAnchorsResult) => void;
    vi.mocked(ipc.analyzeSubtitleAnchors).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveAnalysis = resolve;
        }),
    );
    const staleLines = [
      makeAnchor(1, { cy: 0.9 }),
      makeAnchor(2, { cy: 0.82 }),
    ];

    render(<App />);
    enterAnchorMode();
    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));

    await act(async () => {
      await useProject.getState().selectVideo("/videos/ep2.mkv");
    });
    expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv");
    const ep2Regions = useProject.getState().regions;
    expect(ep2Regions).toEqual([]);

    await act(async () => {
      resolveAnalysis(analysisResult(staleLines));
      await Promise.resolve();
    });

    expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv");
    expect(useProject.getState().regions).toEqual(ep2Regions);
    expect(useProject.getState().regions.filter((r) => r.anchor)).toEqual([]);
    expect(useProject.getState().activeRegionId).toBeUndefined();
    expect(ipc.probeFrameAnchors).not.toHaveBeenCalled();
  });

  it("切换视频后旧视频的延迟探测响应被丢弃，不污染新视频探针状态", async () => {
    let resolveProbe!: (value: ProbeFrameAnchorsResult) => void;
    vi.mocked(ipc.probeFrameAnchors).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveProbe = resolve;
        }),
    );
    const ep1Anchor = makeAnchor(1);
    const ep1Regions = anchorLinesToRegions([ep1Anchor]);
    useProject.setState({
      regions: ep1Regions,
      defaultRegions: ep1Regions,
      regionsByVideo: { [video.path]: ep1Regions },
      activeRegionId: "anchor-1",
    });

    render(<App />);
    await waitFor(() => expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1));

    await act(async () => {
      await useProject.getState().selectVideo("/videos/ep2.mkv");
    });
    expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv");

    await act(async () => {
      resolveProbe({
        time_ms: 6000,
        items: [
          {
            anchor_id: 1,
            matched: true,
            dedup_roi: { x: 0.2, y: 0.88, w: 0.6, h: 0.05 },
            ocr_roi: { x: 0.1, y: 0.87, w: 0.8, h: 0.07 },
            matched_boxes: [],
          },
        ],
        elapsed_ms: 10,
      });
      await Promise.resolve();
    });

    expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv");
    expect(useProject.getState().frameAnchorProbes).toEqual([]);
    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "探测当前帧失败"),
    ).toBe(false);
  });

  it("添加与删除字幕行同步更新 anchorLines 与提取 regions", async () => {
    render(<App />);
    enterAnchorMode();

    fireEvent.click(screen.getByRole("button", { name: "+ 字幕行" }));
    fireEvent.click(screen.getByRole("button", { name: "+ 字幕行" }));

    let state = useProject.getState();
    expect(state.regions.map((region) => region.anchor?.id)).toEqual([1, 2]);
    expect(state.regions.map((region) => region.id)).toEqual(["anchor-1", "anchor-2"]);
    expect(state.regions.map((region) => region.slot)).toEqual([1, 2]);
    expect(state.regions[0].roi.x).toBe(0);
    expect(state.regions[0].roi.w).toBe(1);
    expect(state.regions[0].roi.y).toBeCloseTo(0.9 - 0.06 * 0.65);
    expect(state.regions[0].roi.h).toBeCloseTo(0.06 * 1.3);
    expect(state.regions[1].anchor?.cy).toBeCloseTo(0.9 - 0.1);

    fireEvent.click(screen.getByRole("button", { name: "删除字幕行 2" }));
    state = useProject.getState();
    expect(state.regions.map((region) => region.anchor?.id)).toEqual([1]);
    expect(state.regions.map((region) => region.id)).toEqual(["anchor-1"]);

    // 删除最后一条锚点不崩溃，页面保持可用。
    fireEvent.click(screen.getByRole("button", { name: "删除字幕行 1" }));
    expect(useProject.getState().regions).toEqual([]);
    expect(screen.getByRole("button", { name: "+ 字幕行" })).toBeEnabled();
  });

  it("修改锚点纵坐标后清空旧 vlm_safe_roi，提取区域跟随锚点新位置", async () => {
    const anchorWithSafe = makeAnchor(1, {
      cy: 0.9,
      height: 0.06,
      vlm_safe_roi: { x: 0.1, y: 0.85, w: 0.8, h: 0.1 },
    });
    const initialRegions = anchorLinesToRegions([anchorWithSafe]);
    useProject.setState({
      regions: initialRegions,
      defaultRegions: initialRegions,
      regionsByVideo: { [video.path]: initialRegions },
      activeRegionId: "anchor-1",
    });

    render(<App />);
    const yInput = screen.getByLabelText("字幕行 1 中心 Y (px)");
    fireEvent.focus(yInput);
    fireEvent.change(yInput, { target: { value: "540" } });

    const state = useProject.getState();
    expect(state.regions[0].anchor?.vlm_safe_roi).toBeUndefined();
    expect(state.regions[0].anchor?.cy).toBeCloseTo(0.5);
    expect(state.regions[0].id).toBe("anchor-1");
    expect(state.regions[0].roi.x).toBe(0);
    expect(state.regions[0].roi.w).toBe(1);
    expect(state.regions[0].roi.y).toBeCloseTo(0.5 - 0.06 * 0.65);
    expect(state.regions[0].roi.h).toBeCloseTo(0.06 * 1.3);
  });

  it("勾选隐藏检测框只隐藏画布探测框，工字锚点仍保留显示", async () => {
    vi.mocked(ipc.probeFrameAnchors).mockResolvedValue({
      time_ms: 6000,
      items: [
        {
          anchor_id: 1,
          matched: true,
          dedup_roi: { x: 0.2, y: 0.88, w: 0.6, h: 0.05 },
          ocr_roi: { x: 0.1, y: 0.87, w: 0.8, h: 0.07 },
          matched_boxes: [],
        },
      ],
      elapsed_ms: 8,
    });
    const ep1Anchor = makeAnchor(1);
    const ep1Regions = anchorLinesToRegions([ep1Anchor]);
    useProject.setState({
      regions: ep1Regions,
      defaultRegions: ep1Regions,
      regionsByVideo: { [video.path]: ep1Regions },
      activeRegionId: "anchor-1",
    });

    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("anchor-dedup-box-1")).toBeInTheDocument(),
    );
    expect(screen.getByTestId("anchor-ocr-box-1")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-1")).toBeInTheDocument();

    const checkbox = screen.getByRole("checkbox", { name: "隐藏检测框" });
    fireEvent.click(checkbox);
    expect(checkbox).toBeChecked();
    expect(useProject.getState().hideDetections).toBe(true);
    await waitFor(() =>
      expect(screen.queryByTestId("anchor-dedup-box-1")).not.toBeInTheDocument(),
    );
    expect(screen.queryByTestId("anchor-ocr-box-1")).not.toBeInTheDocument();
    expect(screen.getByTestId("anchor-1")).toBeInTheDocument();

    fireEvent.click(checkbox);
    await waitFor(() =>
      expect(screen.getByTestId("anchor-dedup-box-1")).toBeInTheDocument(),
    );
  });

  it("H1 反例1：切视频立即解锁分析按钮，旧分析失败静默且不干扰新视频加载态", async () => {
    let rejectFirst!: (reason?: unknown) => void;
    let resolveSecond!: (value: AnalyzeSubtitleAnchorsResult) => void;
    vi.mocked(ipc.analyzeSubtitleAnchors)
      .mockImplementationOnce(
        () =>
          new Promise((_resolve, reject) => {
            rejectFirst = reject;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveSecond = resolve;
          }),
      );

    render(<App />);
    enterAnchorMode();
    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));
    expect(screen.getByRole("button", { name: "分析字幕" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "分析字幕" }),
    ).toHaveAttribute("aria-busy", "true");

    await act(async () => {
      await useProject.getState().selectVideo("/videos/ep2.mkv");
    });
    expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv");
    const analyzeBtn = screen.getByRole("button", { name: "分析字幕" });
    expect(analyzeBtn).toBeEnabled();

    fireEvent.click(analyzeBtn);
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(2));
    expect(screen.getByRole("button", { name: "分析字幕" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "分析字幕" }),
    ).toHaveAttribute("aria-busy", "true");

    await act(async () => {
      rejectFirst(new Error("旧视频分析失败"));
      await Promise.resolve();
    });

    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "分析字幕行失败"),
    ).toBe(false);
    // 旧请求结束不得把视频 B 正在进行的分析加载态关掉。
    expect(screen.getByRole("button", { name: "分析字幕" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "分析字幕" }),
    ).toHaveAttribute("aria-busy", "true");

    await act(async () => {
      resolveSecond(analysisResult([]));
      await Promise.resolve();
    });
  });

  it("H1 反例2：同批次 ABA 切去再切回后旧分析响应不覆盖手动新增锚点", async () => {
    let resolveStale!: (value: AnalyzeSubtitleAnchorsResult) => void;
    vi.mocked(ipc.analyzeSubtitleAnchors).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveStale = resolve;
        }),
    );
    const oldLines = [
      makeAnchor(5, { cy: 0.85 }),
      makeAnchor(6, { cy: 0.75 }),
    ];

    render(<App />);
    enterAnchorMode();
    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));

    await act(async () => {
      const toB = useProject.getState().selectVideo("/videos/ep2.mkv");
      const backToA = useProject.getState().selectVideo("/videos/ep1.mkv");
      await Promise.all([toB, backToA]);
    });
    expect(useProject.getState().video?.path).toBe("/videos/ep1.mkv");

    fireEvent.click(screen.getByRole("button", { name: "+ 字幕行" }));
    expect(useProject.getState().regions.filter((r) => r.anchor)).toHaveLength(1);
    const manualLines = useProject.getState().regions.map((r) => r.anchor);
    const manualRegions = useProject.getState().regions;
    const probeCallsBeforeStale = vi.mocked(ipc.probeFrameAnchors).mock.calls.length;

    await act(async () => {
      resolveStale(analysisResult(oldLines));
      await Promise.resolve();
    });

    expect(useProject.getState().regions.map((r) => r.anchor)).toEqual(manualLines);
    expect(useProject.getState().regions).toEqual(manualRegions);
    expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(probeCallsBeforeStale);
    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message.startsWith("分析字幕行完成")),
    ).toBe(false);
  });

  it("H1 反例3：候选行规范化后为空时不探测且不显示完成行数", async () => {
    let resolveAnalysis!: (value: AnalyzeSubtitleAnchorsResult) => void;
    vi.mocked(ipc.analyzeSubtitleAnchors).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveAnalysis = resolve;
        }),
    );

    render(<App />);
    enterAnchorMode();
    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));

    await act(async () => {
      resolveAnalysis(analysisResult([makeAnchor(0)], { regions: [] }));
      await Promise.resolve();
    });

    expect(useProject.getState().regions).toEqual([]);
    expect(ipc.probeFrameAnchors).not.toHaveBeenCalled();
    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "分析字幕行完成：1 行"),
    ).toBe(false);
    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "分析字幕行未检测到字幕行"),
    ).toBe(true);
  });

  it("H2 反例1：同代次并发探测乱序返回时保留最新请求结果", async () => {
    let resolveP1!: (value: ProbeFrameAnchorsResult) => void;
    let resolveP2!: (value: ProbeFrameAnchorsResult) => void;
    const ep1Anchor = makeAnchor(1);
    const ep1Regions = anchorLinesToRegions([ep1Anchor]);
    useProject.setState({
      regions: ep1Regions,
      defaultRegions: ep1Regions,
      regionsByVideo: { [video.path]: ep1Regions },
      activeRegionId: "anchor-1",
    });
    vi.mocked(ipc.probeFrameAnchors)
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveP1 = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveP2 = resolve;
          }),
      );

    vi.useFakeTimers();
    try {
      render(<App />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);

      // 同代次移动时间指针触发第二次并发探测（不递增代次）。
      act(() => {
        useProject.getState().setPlaybackTimeMs(6100);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2);

      const probeResult = (x: number): ProbeFrameAnchorsResult => ({
        time_ms: 6000,
        items: [
          {
            anchor_id: 1,
            matched: true,
            dedup_roi: { x, y: 0.88, w: 0.6, h: 0.05 },
            ocr_roi: { x, y: 0.87, w: 0.8, h: 0.07 },
            matched_boxes: [],
          },
        ],
        elapsed_ms: 8,
      });

      await act(async () => {
        resolveP2(probeResult(0.3));
        await Promise.resolve();
      });
      await act(async () => {
        resolveP1(probeResult(0.1));
        await Promise.resolve();
      });

      expect(useProject.getState().frameAnchorProbes[0]?.dedup_roi?.x).toBe(0.3);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("H2 反例2：切视频后旧探测失败静默且不写入新视频探针状态", async () => {
    let rejectP1!: (reason?: unknown) => void;
    vi.mocked(ipc.probeFrameAnchors).mockImplementationOnce(
      () =>
        new Promise((_resolve, reject) => {
          rejectP1 = reject;
        }),
    );
    const ep1Anchor = makeAnchor(1);
    const ep2Anchor = makeAnchor(2, { cy: 0.8 });
    const ep1Regions = anchorLinesToRegions([ep1Anchor]);
    const ep2Regions = anchorLinesToRegions([ep2Anchor]);
    useProject.setState({
      regions: ep1Regions,
      defaultRegions: ep2Regions,
      regionsByVideo: {
        [video.path]: ep1Regions,
        [video2.path]: ep2Regions,
      },
      activeRegionId: "anchor-1",
    });

    render(<App />);
    await waitFor(() => expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1));

    await act(async () => {
      await useProject.getState().selectVideo("/videos/ep2.mkv");
    });
    expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv");

    await act(async () => {
      rejectP1(new Error("旧视频探测失败"));
      await Promise.resolve();
    });

    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "探测当前帧失败"),
    ).toBe(false);
    expect(useProject.getState().frameAnchorProbes).toEqual([]);
  });

  it("H2 反例3：切帧后旧探测失败不弹 Toast 且不阻塞新帧防抖探测", async () => {
    let rejectP1!: (reason?: unknown) => void;
    const ep1Anchor = makeAnchor(1);
    const ep1Regions = anchorLinesToRegions([ep1Anchor]);
    useProject.setState({
      regions: ep1Regions,
      defaultRegions: ep1Regions,
      regionsByVideo: { [video.path]: ep1Regions },
      activeRegionId: "anchor-1",
    });
    vi.mocked(ipc.probeFrameAnchors)
      .mockImplementationOnce(
        () =>
          new Promise((_resolve, reject) => {
            rejectP1 = reject;
          }),
      )
      .mockResolvedValueOnce({
        time_ms: 7000,
        items: [
          {
            anchor_id: 1,
            matched: true,
            dedup_roi: { x: 0.3, y: 0.88, w: 0.6, h: 0.05 },
            ocr_roi: { x: 0.3, y: 0.87, w: 0.8, h: 0.07 },
            matched_boxes: [],
          },
        ],
        elapsed_ms: 5,
      });

    vi.useFakeTimers();
    try {
      render(<App />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);

      await act(async () => {
        await useProject.getState().seek(7000);
      });
      expect(useProject.getState().timeMs).toBe(7000);

      // 尚未推进 200ms 防抖，新请求未发出；拒绝旧请求。
      await act(async () => {
        rejectP1(new Error("旧帧探测失败"));
        await Promise.resolve();
      });

      expect(
        useToastStore
          .getState()
          .items.some((item) => item.message === "探测当前帧失败"),
      ).toBe(false);
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2);
      expect(useProject.getState().frameAnchorProbes[0]?.dedup_roi?.x).toBe(0.3);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("H2 反例4：防抖已探测后松手不重复发送，切帧后可重新探测", async () => {
    const ep1Anchor = makeAnchor(1);
    const ep1Regions = anchorLinesToRegions([ep1Anchor]);
    useProject.setState({
      regions: ep1Regions,
      defaultRegions: ep1Regions,
      regionsByVideo: { [video.path]: ep1Regions },
      activeRegionId: "anchor-1",
    });
    const originalPointerEvent = window.PointerEvent;
    class TestPointerEvent extends MouseEvent {
      pointerId: number;

      constructor(type: string, init: PointerEventInit = {}) {
        super(type, init);
        this.pointerId = init.pointerId ?? 0;
      }
    }
    Object.defineProperty(window, "PointerEvent", {
      configurable: true,
      writable: true,
      value: TestPointerEvent,
    });

    vi.useFakeTimers();
    try {
      render(<App />);
      const layer = screen.getByTestId("anchor-layer");
      layer.getBoundingClientRect = () =>
        ({
          left: 0,
          top: 0,
          width: 1000,
          height: 1000,
          right: 1000,
          bottom: 1000,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        }) as DOMRect;
      const center = screen.getByTestId("anchor-center-handle-1");
      fireEvent.pointerDown(center, {
        button: 0,
        pointerId: 7,
        clientX: 500,
        clientY: 250,
      });
      fireEvent.pointerMove(layer, {
        pointerId: 7,
        clientX: 600,
        clientY: 300,
      });
      expect(useProject.getState().regions[0]?.anchor?.cx).toBeCloseTo(0.6);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);

      fireEvent.pointerUp(layer, {
        pointerId: 7,
        clientX: 600,
        clientY: 300,
      });
      await act(async () => {
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);

      await act(async () => {
        await useProject.getState().seek(7000);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
      if (originalPointerEvent === undefined) {
        delete (window as unknown as { PointerEvent?: unknown }).PointerEvent;
      } else {
        Object.defineProperty(window, "PointerEvent", {
          configurable: true,
          writable: true,
          value: originalPointerEvent,
        });
      }
    }
  });

  function configureApi() {
    useSettings.setState({
      settings: {
        ...DEFAULT_SETTINGS,
        api: {
          ...DEFAULT_SETTINGS.api,
          base_url: "https://api.example/v1",
          model: "test-model",
          api_key: "sk-test",
        },
      },
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });
    vi.mocked(ipc.loadSettings).mockImplementation(async () => useSettings.getState().settings);
  }

  it("H3 反例1：删空最后一条锚点后清除幽灵区域并禁用开始提取", async () => {
    render(<App />);
    enterAnchorMode();

    fireEvent.click(screen.getByRole("button", { name: "+ 字幕行" }));
    expect(useProject.getState().regions.filter((r) => r.anchor)).toHaveLength(1);
    const startBtn = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startBtn).toBeEnabled());

    fireEvent.click(screen.getByRole("button", { name: "删除字幕行 1" }));
    expect(useProject.getState().regions.filter((r) => r.anchor)).toEqual([]);
    expect(
      useProject.getState().regions.filter((region) => hasRoi(region.roi)),
    ).toEqual([]);
    expect(screen.getByRole("button", { name: /开始提取/ })).toBeDisabled();
  });

  it("H3 反例2：自由框改动后开始提取同时携带最新锚点区域与自由框 ROI", async () => {
    configureApi();
    const anchor = makeAnchor(1, { cy: 0.85, height: 0.06 });
    const anchorRegions = anchorLinesToRegions([anchor]);
    const box = createRegion({
      id: "box-2",
      slot: 2,
      roi: { x: 0.1, y: 0.7, w: 0.8, h: 0.15 },
      origin: "manual",
    });
    const regions = [...anchorRegions, box];
    useProject.setState({
      regions,
      defaultRegions: regions,
      regionsByVideo: { [video.path]: regions },
      activeRegionId: "anchor-1",
    });

    render(<App />);
    enterBoxMode();
    expect(screen.getByRole("listitem", { name: "字幕行 1" })).toBeInTheDocument();
    expect(screen.getByRole("listitem", { name: "区域框 2" })).toBeInTheDocument();
    act(() => {
      useProject.getState().updateRegion("box-2", {
        roi: { x: 0.1, y: 0.15, w: 0.3, h: 0.1 },
      });
    });
    expect(
      useProject.getState().regions.find((r) => r.id === "box-2")?.roi.y,
    ).toBeCloseTo(0.15);

    returnToAnchorMode();
    const startBtn = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startBtn).toBeEnabled());
    fireEvent.click(startBtn);

    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.regions).toHaveLength(2);
    const anchorReq = req.regions?.find((region) => region.id === "anchor-1");
    const boxReq = req.regions?.find((region) => region.id === "box-2");
    expect(anchorReq?.anchor?.id).toBe(1);
    expect(anchorReq?.roi.y).toBeCloseTo(0.85 - 0.06 * 0.65);
    expect(boxReq?.anchor).toBeUndefined();
    expect(boxReq?.roi).toEqual({ x: 0.1, y: 0.15, w: 0.3, h: 0.1 });
  });

  it("H3 反例3：删空最后有效区域后禁用开始提取且自由框 ROI 保留", async () => {
    configureApi();
    const anchorRegions = anchorLinesToRegions([makeAnchor(1)]);
    const custom = createRegion({
      id: "box-custom",
      slot: 2,
      roi: { x: 0.1, y: 0.7, w: 0.8, h: 0.15 },
      origin: "manual",
    });
    const regions = [...anchorRegions, custom];
    useProject.setState({
      regions,
      defaultRegions: regions,
      regionsByVideo: { [video.path]: regions },
      activeRegionId: "anchor-1",
    });

    render(<App />);
    expect(screen.getByRole("listitem", { name: "字幕行 1" })).toBeInTheDocument();
    expect(screen.getByRole("listitem", { name: "区域框 2" })).toBeInTheDocument();
    const startBtn = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startBtn).toBeEnabled());

    fireEvent.click(screen.getByRole("button", { name: "删除字幕行 1" }));
    expect(useProject.getState().regions.map((region) => region.id)).toEqual([
      custom.id,
    ]);
    expect(useProject.getState().regions[0].roi).toEqual(custom.roi);
    expect(startBtn).toBeEnabled();

    fireEvent.click(screen.getByRole("button", { name: "删除区域框 2" }));
    expect(useProject.getState().regions).toEqual([]);
    expect(startBtn).toBeDisabled();
  });

  it("H3 反例4：延迟分析响应保留自定义自由框 ROI 并与新锚点共存入队", async () => {
    configureApi();
    let resolveAnalysis!: (value: AnalyzeSubtitleAnchorsResult) => void;
    vi.mocked(ipc.analyzeSubtitleAnchors).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveAnalysis = resolve;
        }),
    );
    const custom = createRegion({
      id: "box-custom",
      slot: 1,
      roi: { x: 0.1, y: 0.7, w: 0.8, h: 0.15 },
      origin: "manual",
    });
    useProject.setState({
      regions: [custom],
      defaultRegions: [custom],
      regionsByVideo: { [video.path]: [custom] },
      activeRegionId: custom.id,
    });
    vi.mocked(ipc.probeFrameAnchors).mockResolvedValue({
      time_ms: 6000,
      items: [
        {
          anchor_id: 5,
          matched: true,
          dedup_roi: { x: 0.2, y: 0.85, w: 0.6, h: 0.05 },
          ocr_roi: { x: 0.1, y: 0.84, w: 0.8, h: 0.07 },
          matched_boxes: [],
        },
      ],
      elapsed_ms: 5,
    });

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));

    act(() => {
      useProject.getState().updateRegion(custom.id, {
        roi: { ...custom.roi, y: 0.2 },
      });
    });
    expect(useProject.getState().regions[0]?.roi.y).toBeCloseTo(0.2);

    await act(async () => {
      resolveAnalysis(analysisResult([makeAnchor(5, { cy: 0.9 })]));
      await Promise.resolve();
      await Promise.resolve();
    });

    const state = useProject.getState();
    expect(state.regions).toHaveLength(2);
    const boxRegion = state.regions.find((region) => region.id === custom.id);
    const anchorRegion = state.regions.find((region) => region.anchor?.id === 5);
    expect(boxRegion?.roi).toEqual({ ...custom.roi, y: 0.2 });
    expect(boxRegion?.anchor).toBeUndefined();
    expect(anchorRegion).toBeDefined();
    expect(anchorRegion?.roi.y).toBeCloseTo(0.9 - 0.06 * 0.65);
    expect(ipc.probeFrameAnchors).toHaveBeenCalledWith(
      expect.objectContaining({
        path: video.path,
        anchors: [expect.objectContaining({ id: 5, cy: 0.9 })],
      }),
    );

    const startBtn = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startBtn).toBeEnabled());
    fireEvent.click(startBtn);
    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.regions).toHaveLength(2);
    const reqBox = req.regions?.find((region) => region.id === custom.id);
    const reqAnchor = req.regions?.find((region) => region.anchor?.id === 5);
    expect(reqBox?.roi).toEqual({ ...custom.roi, y: 0.2 });
    expect(reqAnchor?.anchor?.id).toBe(5);
  });

  it("H3 反例5：无有效区域时禁用提取与试识别并提示分析或添加字幕行", async () => {
    render(<App />);
    enterBoxMode();

    const startBtn = screen.getByRole("button", { name: /开始提取/ });
    expect(startBtn).toBeDisabled();
    expect(screen.getByRole("button", { name: "试识别当前帧" })).toBeDisabled();
    await waitFor(() => expect(useProject.getState().ffmpeg?.ok).toBe(true));
    const hint = startBtn.closest("[data-tip]")?.getAttribute("data-tip") ?? "";
    expect(hint).toMatch(/分析字幕/);
    expect(hint).toMatch(/添加字幕行/);
  });

  it("H4 反例1：最小行高偏下锚点生成满足 MIN_ROI 的合法区域", () => {
    const regions = anchorLinesToRegions([
      makeAnchor(1, { cy: 0.2, height: 0.01 }),
    ]);
    expect(regions).toHaveLength(1);
    expect(hasRoi(regions[0].roi)).toBe(true);
    expect(regions[0].roi.h).toBeGreaterThanOrEqual(0.02);
    expect(regions[0].roi.y).toBeGreaterThanOrEqual(0);
    expect(regions[0].roi.y + regions[0].roi.h).toBeLessThanOrEqual(1);
  });

  it("H4 反例2：贴顶贴底与异常参数锚点均生成合法区域且不越界", () => {
    const cases: Array<[number, number]> = [
      [0, 0.01],
      [1, 0.01],
      [Number.NaN, Number.POSITIVE_INFINITY],
    ];
    for (const [cy, height] of cases) {
      const regions = anchorLinesToRegions([makeAnchor(1, { cy, height })]);
      expect(regions).toHaveLength(1);
      const { roi } = regions[0];
      expect(Number.isFinite(roi.x)).toBe(true);
      expect(Number.isFinite(roi.y)).toBe(true);
      expect(Number.isFinite(roi.w)).toBe(true);
      expect(Number.isFinite(roi.h)).toBe(true);
      expect(hasRoi(roi)).toBe(true);
      expect(roi.y).toBeGreaterThanOrEqual(0);
      expect(roi.y + roi.h).toBeLessThanOrEqual(1);
    }
  });

  it("B3c：锚点模式入队透传 region.anchor 且省略 dedup_expand_x/y", async () => {
    configureApi();
    const anchor = makeAnchor(1, {
      cx: 0.42,
      cy: 0.86,
      height: 0.08,
      language: " ZH ",
      vlm_safe_roi: { x: 0.05, y: 0.8, w: 0.9, h: 0.12 },
    });
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [anchor],
      anchorLinesByVideo: { [video.path]: [anchor] },
      activeAnchorId: 1,
      regions: anchorLinesToRegions([anchor]),
      activeRegionId: "anchor-1",
    });

    render(<App />);
    const startButton = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startButton).toBeEnabled());
    fireEvent.click(startButton);

    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.regions).toHaveLength(1);
    expect(req.regions?.[0]?.anchor).toEqual({
      id: 1,
      cx: 0.42,
      cy: 0.86,
      height: 0.08,
      language: "zh",
      vlm_safe_roi: { x: 0.05, y: 0.8, w: 0.9, h: 0.12 },
    });
    expect(req.regions?.[0]?.anchor).not.toHaveProperty("dedup_expand_x");
    expect(req.regions?.[0]?.anchor).not.toHaveProperty("dedup_expand_y");
    const json = JSON.stringify(req.regions);
    expect(json).not.toContain('"dedup_expand_x"');
    expect(json).not.toContain('"dedup_expand_y"');
    expect(json).not.toContain('"dedup_expand_x":null');
  });

  it("B3c：自由框模式入队区域不携带 anchor", async () => {
    configureApi();
    const custom = createRegion({
      slot: 1,
      roi: { x: 0.1, y: 0.7, w: 0.8, h: 0.15 },
      origin: "manual",
    });
    useProject.setState({
      selectionMode: "box",
      regions: [custom],
      defaultRegions: [custom],
      regionsByVideo: { [video.path]: [custom] },
      activeRegionId: custom.id,
      roi: custom.roi,
      dualRoi: false,
      anchorLines: [],
      anchorLinesByVideo: { [video.path]: [] },
    });

    render(<App />);
    const startButton = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startButton).toBeEnabled());
    fireEvent.click(startButton);

    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.regions).toHaveLength(1);
    expect(req.regions?.[0]).not.toHaveProperty("anchor");
    expect(JSON.stringify(req.regions)).not.toContain('"anchor"');
  });

  it("B3c：多视频批量入队按各自锚点组装区域不串用", async () => {
    configureApi();
    const anchor1 = makeAnchor(1, { cy: 0.85, height: 0.06, language: "zh" });
    const anchor2 = makeAnchor(2, { cy: 0.2, height: 0.05, language: "en" });
    const regions1 = anchorLinesToRegions([anchor1]);
    const regions2 = anchorLinesToRegions([anchor2]);
    useProject.setState({
      regions: regions1,
      defaultRegions: [],
      regionsByVideo: {
        [video.path]: regions1,
        [video2.path]: regions2,
      },
      activeRegionId: "anchor-1",
    });

    render(<App />);
    const startButton = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startButton).toBeEnabled());
    fireEvent.click(startButton);

    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(2));
    const requests = vi.mocked(ipc.startTask).mock.calls.map((call) => call[0]);
    const req1 = requests.find((req) => req.paths.includes(video.path));
    const req2 = requests.find((req) => req.paths.includes(video2.path));
    expect(req1?.paths).toEqual([video.path]);
    expect(req1?.regions?.[0]?.anchor?.id).toBe(1);
    expect(req1?.regions?.[0]?.anchor?.language).toBe("zh");
    expect(req2?.paths).toEqual([video2.path]);
    expect(req2?.regions?.[0]?.anchor?.id).toBe(2);
    expect(req2?.regions?.[0]?.anchor?.language).toBe("en");
  });

  it("B3c：实时探测透传设置页锚点拓展系数", async () => {
    const anchor = makeAnchor(1, { dedup_expand_x: 0.1, dedup_expand_y: 0 });
    const regions = anchorLinesToRegions([anchor]);
    useProject.setState({
      regions,
      defaultRegions: regions,
      regionsByVideo: { [video.path]: regions },
      activeRegionId: "anchor-1",
    });
    const base = useSettings.getState().settings;
    useSettings.setState({
      settings: {
        ...base,
        run: {
          ...base.run,
          anchor_expand_x: 0.35,
          anchor_expand_y: 0.2,
        },
      },
    });

    render(<App />);
    await waitFor(() => expect(ipc.probeFrameAnchors).toHaveBeenCalled());
    const req = vi.mocked(ipc.probeFrameAnchors).mock.calls[0][0];
    expect(req.anchors).toEqual([
      { ...anchor, dedup_expand_x: 0.35, dedup_expand_y: 0.2 },
    ]);
  });

  it("B3c：一键分析字幕行透传设置页 VAD 参数并保持 use_vad 引导", async () => {
    const base = useSettings.getState().settings;
    useSettings.setState({
      settings: {
        ...base,
        run: {
          ...base.run,
          vad: {
            enabled: false,
            threshold: 0.62,
            hysteresis: 0.22,
            min_speech_ms: 180,
            min_silence_ms: 140,
            pad_ms: 55,
          },
        },
      },
    });

    render(<App />);
    enterAnchorMode();
    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));

    await waitFor(() =>
      expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        mode: "auto",
        use_vad: true,
        vad: {
          threshold: 0.62,
          hysteresis: 0.22,
          min_speech_ms: 180,
          min_silence_ms: 140,
          pad_ms: 55,
        },
      }),
    );
  });

  it("B3c 批量边界1：当前视频走 PGS 时仍按其他视频自身锚点放行批量入队", async () => {
    configureApi();
    const pgsVideo: VideoMetaDto = {
      ...video,
      subtitle_streams: [
        {
          stream_index: 2,
          subtitle_index: 0,
          codec_name: "hdmv_pgs_subtitle",
          kind: "bitmap_pgs",
          language: "zh",
          title: null,
          is_default: true,
          is_forced: false,
        },
      ],
    };
    const anchorB = makeAnchor(1, { cy: 0.25, height: 0.06, language: "en" });
    const regionsB = anchorLinesToRegions([anchorB]);
    useProject.setState({
      videos: [pgsVideo, video2],
      video: pgsVideo,
      regions: [],
      defaultRegions: [],
      regionsByVideo: { [pgsVideo.path]: [], [video2.path]: regionsB },
      activeRegionId: undefined,
    });

    render(<App />);
    fireEvent.click(
      screen.getByRole("switch", { name: "使用 PGS 直出提取（免画框/极速）" }),
    );
    const startButton = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startButton).toBeEnabled());
    fireEvent.click(startButton);

    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(2));
    const requests = vi.mocked(ipc.startTask).mock.calls.map((call) => call[0]);
    const reqA = requests.find((req) => req.paths.includes(pgsVideo.path));
    const reqB = requests.find((req) => req.paths.includes(video2.path));
    expect(reqA?.pgs_subtitle_index).toBe(0);
    expect(reqA).not.toHaveProperty("regions");
    expect(reqB?.pgs_subtitle_index).toBeUndefined();
    expect(reqB?.regions?.[0]?.anchor).toMatchObject({
      id: 1,
      cx: 0.5,
      cy: 0.25,
      height: 0.06,
      language: "en",
    });
  });

  it("B3c 批量边界2：自由框模式显式占位框视频跳过且不借用其他视频区域", async () => {
    configureApi();
    const video3: VideoMetaDto = { ...video, path: "/videos/ep3.mkv" };
    const a1 = createRegion({
      slot: 1,
      roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.12 },
      origin: "manual",
    });
    const a2 = createRegion({
      slot: 2,
      roi: { x: 0.1, y: 0.1, w: 0.8, h: 0.1 },
      origin: "manual",
    });
    const placeholder = createRegion({
      slot: 1,
      roi: { x: 0, y: 0, w: 0, h: 0 },
      origin: "manual",
    });
    const c1 = createRegion({
      slot: 1,
      roi: { x: 0.2, y: 0.6, w: 0.6, h: 0.14 },
      origin: "manual",
    });
    useProject.setState({
      videos: [video, video2, video3],
      video,
      selectionMode: "box",
      regions: [a1, a2],
      defaultRegions: [a1, a2],
      regionsByVideo: {
        [video.path]: [a1, a2],
        [video2.path]: [placeholder],
        [video3.path]: [c1],
      },
      activeRegionId: a1.id,
      roi: a1.roi,
      dualRoi: true,
      secondaryRoi: a2.roi,
    });

    render(<App />);
    const startButton = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startButton).toBeEnabled());
    fireEvent.click(startButton);
    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(2));

    const requests = vi.mocked(ipc.startTask).mock.calls.map((call) => call[0]);
    expect(requests.some((req) => req.paths.includes(video2.path))).toBe(false);
    const reqA = requests.find((req) => req.paths.includes(video.path));
    const reqC = requests.find((req) => req.paths.includes(video3.path));
    expect(reqA?.regions?.map((region) => region.roi)).toEqual([a1.roi, a2.roi]);
    expect(reqC?.regions?.map((region) => region.roi)).toEqual([c1.roi]);
    expect(JSON.stringify(reqA?.regions)).not.toContain('"anchor"');
    expect(JSON.stringify(reqC?.regions)).not.toContain('"anchor"');
    expect(
      useToastStore
        .getState()
        .items.some(
          (item) =>
            /跳过/.test(item.message) &&
            `${item.message}${item.details ?? ""}`.includes("ep2.mkv"),
        ),
    ).toBe(true);
  });

  it("B3c 探测边界1：修改有效拓展系数后松手立即重测且继续计时不重复发送", async () => {
    const anchor = makeAnchor(1, { dedup_expand_x: 0.1, dedup_expand_y: 0 });
    const regions = anchorLinesToRegions([anchor]);
    useProject.setState({
      regions,
      defaultRegions: regions,
      regionsByVideo: { [video.path]: regions },
      activeRegionId: "anchor-1",
    });
    const base = useSettings.getState().settings;
    useSettings.setState({
      settings: {
        ...base,
        run: { ...base.run, anchor_expand_x: 0.1, anchor_expand_y: 0 },
      },
    });
    const originalPointerEvent = window.PointerEvent;
    class TestPointerEvent extends MouseEvent {
      pointerId: number;

      constructor(type: string, init: PointerEventInit = {}) {
        super(type, init);
        this.pointerId = init.pointerId ?? 0;
      }
    }
    Object.defineProperty(window, "PointerEvent", {
      configurable: true,
      writable: true,
      value: TestPointerEvent,
    });

    vi.useFakeTimers();
    try {
      render(<App />);
      const layer = screen.getByTestId("anchor-layer");
      layer.getBoundingClientRect = () =>
        ({
          left: 0,
          top: 0,
          width: 1000,
          height: 1000,
          right: 1000,
          bottom: 1000,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        }) as DOMRect;
      const center = screen.getByTestId("anchor-center-handle-1");
      fireEvent.pointerDown(center, {
        button: 0,
        pointerId: 7,
        clientX: 500,
        clientY: 250,
      });
      fireEvent.pointerMove(layer, {
        pointerId: 7,
        clientX: 600,
        clientY: 300,
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);
      expect(
        vi.mocked(ipc.probeFrameAnchors).mock.calls[0][0].anchors[0],
      ).toMatchObject({ dedup_expand_x: 0.1, dedup_expand_y: 0 });

      act(() => {
        const current = useSettings.getState().settings;
        useSettings.setState({
          settings: {
            ...current,
            run: { ...current.run, anchor_expand_x: 0.35, anchor_expand_y: 0.2 },
          },
        });
      });

      fireEvent.pointerUp(layer, {
        pointerId: 7,
        clientX: 600,
        clientY: 300,
      });
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2);
      expect(
        vi.mocked(ipc.probeFrameAnchors).mock.calls[1][0].anchors[0],
      ).toMatchObject({ dedup_expand_x: 0.35, dedup_expand_y: 0.2 });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(1000);
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
      if (originalPointerEvent === undefined) {
        delete (window as unknown as { PointerEvent?: unknown }).PointerEvent;
      } else {
        Object.defineProperty(window, "PointerEvent", {
          configurable: true,
          writable: true,
          value: originalPointerEvent,
        });
      }
    }
  });

  it("B3c 探测边界2：修改设置后旧响应在防抖触发前返回也不得写回", async () => {
    let resolveOld!: (value: ProbeFrameAnchorsResult) => void;
    const anchor = makeAnchor(1, { dedup_expand_x: 0.1, dedup_expand_y: 0 });
    const regions = anchorLinesToRegions([anchor]);
    useProject.setState({
      regions,
      defaultRegions: regions,
      regionsByVideo: { [video.path]: regions },
      activeRegionId: "anchor-1",
    });
    const base = useSettings.getState().settings;
    useSettings.setState({
      settings: {
        ...base,
        run: { ...base.run, anchor_expand_x: 0.1, anchor_expand_y: 0 },
      },
    });
    const oldResult: ProbeFrameAnchorsResult = {
      time_ms: 6000,
      items: [
        {
          anchor_id: 1,
          matched: true,
          dedup_roi: { x: 0.1, y: 0.88, w: 0.6, h: 0.05 },
          ocr_roi: { x: 0.1, y: 0.87, w: 0.8, h: 0.07 },
          matched_boxes: [],
        },
      ],
      elapsed_ms: 5,
    };
    const newResult: ProbeFrameAnchorsResult = {
      time_ms: 6000,
      items: [
        {
          anchor_id: 1,
          matched: true,
          dedup_roi: { x: 0.35, y: 0.88, w: 0.6, h: 0.05 },
          ocr_roi: { x: 0.35, y: 0.87, w: 0.8, h: 0.07 },
          matched_boxes: [],
        },
      ],
      elapsed_ms: 5,
    };
    vi.mocked(ipc.probeFrameAnchors)
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveOld = resolve;
          }),
      )
      .mockResolvedValueOnce(newResult);

    vi.useFakeTimers();
    try {
      render(<App />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);
      expect(
        vi.mocked(ipc.probeFrameAnchors).mock.calls[0][0].anchors[0],
      ).toMatchObject({ dedup_expand_x: 0.1, dedup_expand_y: 0 });

      act(() => {
        const current = useSettings.getState().settings;
        useSettings.setState({
          settings: {
            ...current,
            run: { ...current.run, anchor_expand_x: 0.35, anchor_expand_y: 0.2 },
          },
        });
      });

      await act(async () => {
        resolveOld(oldResult);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(useProject.getState().frameAnchorProbes).toEqual([]);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2);
      expect(
        vi.mocked(ipc.probeFrameAnchors).mock.calls[1][0].anchors[0],
      ).toMatchObject({ dedup_expand_x: 0.35, dedup_expand_y: 0.2 });
      expect(useProject.getState().frameAnchorProbes[0]?.dedup_roi?.x).toBe(0.35);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it.each([
    ["成功", "success"],
    ["失败", "failure"],
  ] as const)(
    "B3c 探测边界3：被丢弃的%s探测不占用去重键且改回参数后重新探测",
    async (_label, outcome) => {
      let resolveOld!: (value: ProbeFrameAnchorsResult) => void;
      let rejectOld!: (reason?: unknown) => void;
      const anchor = makeAnchor(1, { dedup_expand_x: 0.1, dedup_expand_y: 0 });
      const regions = anchorLinesToRegions([anchor]);
      useProject.setState({
        regions,
        defaultRegions: regions,
        regionsByVideo: { [video.path]: regions },
        activeRegionId: "anchor-1",
      });
      const base = useSettings.getState().settings;
      useSettings.setState({
        settings: {
          ...base,
          run: { ...base.run, anchor_expand_x: 0.1, anchor_expand_y: 0 },
        },
      });
      const makeProbeResult = (x: number): ProbeFrameAnchorsResult => ({
        time_ms: 6000,
        items: [
          {
            anchor_id: 1,
            matched: true,
            dedup_roi: { x, y: 0.88, w: 0.6, h: 0.05 },
            ocr_roi: { x, y: 0.87, w: 0.8, h: 0.07 },
            matched_boxes: [],
          },
        ],
        elapsed_ms: 5,
      });
      const oldResult = makeProbeResult(0.1);
      const newResult = makeProbeResult(0.22);
      vi.mocked(ipc.probeFrameAnchors)
        .mockImplementationOnce(
          () =>
            new Promise((resolve, reject) => {
              resolveOld = resolve;
              rejectOld = reject;
            }),
        )
        .mockResolvedValueOnce(newResult);

      vi.useFakeTimers();
      try {
        render(<App />);
        await act(async () => {
          await vi.advanceTimersByTimeAsync(200);
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);
        expect(
          vi.mocked(ipc.probeFrameAnchors).mock.calls[0][0].anchors[0],
        ).toMatchObject({ dedup_expand_x: 0.1, dedup_expand_y: 0 });

        act(() => {
          const current = useSettings.getState().settings;
          useSettings.setState({
            settings: {
              ...current,
              run: { ...current.run, anchor_expand_x: 0.35, anchor_expand_y: 0.2 },
            },
          });
        });

        await act(async () => {
          if (outcome === "success") {
            resolveOld(oldResult);
          } else {
            rejectOld(new Error("旧探测失败"));
          }
          await Promise.resolve();
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(useProject.getState().frameAnchorProbes).toEqual([]);
        expect(
          useToastStore
            .getState()
            .items.some((item) => item.message === "探测当前帧失败"),
        ).toBe(false);

        act(() => {
          const current = useSettings.getState().settings;
          useSettings.setState({
            settings: {
              ...current,
              run: { ...current.run, anchor_expand_x: 0.1, anchor_expand_y: 0 },
            },
          });
        });

        await act(async () => {
          await vi.advanceTimersByTimeAsync(200);
          await Promise.resolve();
          await Promise.resolve();
        });
        expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2);
        expect(
          vi.mocked(ipc.probeFrameAnchors).mock.calls[1][0].anchors[0],
        ).toMatchObject({ dedup_expand_x: 0.1, dedup_expand_y: 0 });
        expect(useProject.getState().frameAnchorProbes[0]?.dedup_roi?.x).toBe(
          0.22,
        );
      } finally {
        vi.clearAllTimers();
        vi.useRealTimers();
      }
    },
  );

  it("B3c VAD 边界1：threshold 非法时省略 vad 回退默认且不篡改草稿", async () => {
    const lines = [makeAnchor(1, { cy: 0.86 })];
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue(analysisResult(lines));
    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "打开设置" }));
    await screen.findByRole("button", { name: "关闭设置" });
    fireEvent.click(screen.getByRole("button", { name: "高级" }));
    fireEvent.change(screen.getByLabelText("人声阈值"), {
      target: { value: "0.01" },
    });
    expect(useSettings.getState().settings.run.vad.threshold).toBe(0.01);
    fireEvent.click(screen.getByRole("button", { name: "关闭设置" }));

    enterAnchorMode();
    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.analyzeSubtitleAnchors).mock.calls[0][0];
    expect(req.use_vad).toBe(true);
    expect(req).not.toHaveProperty("vad");
    expect(useSettings.getState().settings.run.vad.threshold).toBe(0.01);
    await waitFor(() =>
      expect(useProject.getState().regions.map((r) => r.anchor)).toEqual(lines),
    );
    expect(
      useToastStore
        .getState()
        .items.some((item) =>
          /VAD/.test(`${item.message}${item.details ?? ""}`),
        ),
    ).toBe(true);
  });

  it("B3c VAD 边界2：min_speech_ms 非整数时省略 vad 回退默认且不篡改草稿", async () => {
    const lines = [makeAnchor(1, { cy: 0.84 })];
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue(analysisResult(lines));
    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "打开设置" }));
    await screen.findByRole("button", { name: "关闭设置" });
    fireEvent.click(screen.getByRole("button", { name: "高级" }));
    fireEvent.change(screen.getByLabelText("最短人声（ms）"), {
      target: { value: "180.5" },
    });
    expect(useSettings.getState().settings.run.vad.min_speech_ms).toBe(180.5);
    fireEvent.click(screen.getByRole("button", { name: "关闭设置" }));

    enterAnchorMode();
    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.analyzeSubtitleAnchors).mock.calls[0][0];
    expect(req.use_vad).toBe(true);
    expect(req).not.toHaveProperty("vad");
    expect(useSettings.getState().settings.run.vad.min_speech_ms).toBe(180.5);
    await waitFor(() =>
      expect(useProject.getState().regions.map((r) => r.anchor)).toEqual(lines),
    );
  });

  it("B3c 锚点边界1：入队保留小行高与合法 f32 安全宽带", async () => {
    configureApi();
    const safeRoi = {
      x: 0.10000000149011612,
      y: 0.8,
      w: 0.9000000357627869,
      h: 0.1,
    };
    const anchor = makeAnchor(1, { height: 0.005, vlm_safe_roi: safeRoi });
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [anchor],
      anchorLinesByVideo: { [video.path]: [anchor] },
      activeAnchorId: 1,
      regions: anchorLinesToRegions([anchor]),
      activeRegionId: "anchor-1",
    });

    render(<App />);
    const startButton = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startButton).toBeEnabled());
    fireEvent.click(startButton);
    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.regions?.[0]?.anchor?.height).toBe(0.005);
    expect(req.regions?.[0]?.anchor?.vlm_safe_roi).toEqual(safeRoi);
    expect(req.regions?.[0]?.roi).toBeDefined();
    expect(hasRoi(req.regions![0].roi)).toBe(true);
    expect(req.regions![0].roi.y + req.regions![0].roi.h).toBeLessThanOrEqual(1);
    expect(req.regions![0].roi.x + req.regions![0].roi.w).toBeLessThanOrEqual(1);
  });

  it("B3c 锚点边界2：f32 下面积归零的安全宽带被省略但锚点仍入队", async () => {
    configureApi();
    const anchor = makeAnchor(1, {
      height: 0.06,
      vlm_safe_roi: { x: 0.1, y: 0.8, w: 1e-50, h: 0.1 },
    });
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [anchor],
      anchorLinesByVideo: { [video.path]: [anchor] },
      activeAnchorId: 1,
      regions: anchorLinesToRegions([anchor]),
      activeRegionId: "anchor-1",
    });

    render(<App />);
    const startButton = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startButton).toBeEnabled());
    fireEvent.click(startButton);
    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.regions?.[0]?.anchor).toBeDefined();
    expect(req.regions?.[0]?.anchor).not.toHaveProperty("vlm_safe_roi");
    expect(hasRoi(req.regions![0].roi)).toBe(true);
  });

  it("B3c 锚点边界3：replaceAnchorLines 写入 height 0.005 锚点后正常入队", async () => {
    configureApi();
    const safeRoi = { x: 0.1, y: 0.8, w: 0.8, h: 0.1 };
    useProject
      .getState()
      .replaceAnchorLines([
        makeAnchor(1, { height: 0.005, vlm_safe_roi: safeRoi }),
      ]);
    const stored = useProject.getState().anchorLines[0];
    expect(stored?.height).toBe(0.005);
    useProject.setState({
      selectionMode: "anchor",
      regions: anchorLinesToRegions([stored]),
      activeRegionId: "anchor-1",
    });

    render(<App />);
    const startButton = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startButton).toBeEnabled());
    fireEvent.click(startButton);
    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.regions?.[0]?.anchor?.height).toBe(0.005);
    expect(req.regions?.[0]?.anchor?.vlm_safe_roi).toEqual(safeRoi);
    expect(hasRoi(req.regions![0].roi)).toBe(true);
  });

  it.each([
    ["恰等于 Rust 上限", "保留", 0.5000001192092896, true],
    ["超过 Rust 上限", "省略", 0.5000002384185791, false],
  ] as const)(
    "B3c 锚点边界4：横向端点%s时%s嵌套安全带，仍保留锚点与合法外层 ROI",
    async (_endpointLabel, _expectation, width, retainSafeRoi) => {
      configureApi();
      const roi = { x: 0.5, y: 0.8, w: width, h: 0.1 };
      const anchor = makeAnchor(1, { height: 0.005, vlm_safe_roi: roi });
      useProject.setState({
        selectionMode: "anchor",
        anchorLines: [anchor],
        anchorLinesByVideo: { [video.path]: [anchor] },
        activeAnchorId: 1,
        regions: anchorLinesToRegions([anchor]),
        activeRegionId: "anchor-1",
      });

      render(<App />);
      const startButton = screen.getByRole("button", { name: /开始提取/ });
      await waitFor(() => expect(startButton).toBeEnabled());
      fireEvent.click(startButton);
      await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
      const req = vi.mocked(ipc.startTask).mock.calls[0][0];
      expect(req.regions?.[0]?.anchor).toBeDefined();
      expect(req.regions?.[0]?.anchor?.height).toBe(0.005);
      if (retainSafeRoi) {
        expect(req.regions?.[0]?.anchor?.vlm_safe_roi).toEqual(roi);
      } else {
        expect(req.regions?.[0]?.anchor).not.toHaveProperty("vlm_safe_roi");
      }
      const outerRoi = req.regions![0].roi;
      expect(hasRoi(outerRoi)).toBe(true);
      expect(outerRoi.x).toBeGreaterThanOrEqual(0);
      expect(outerRoi.y).toBeGreaterThanOrEqual(0);
      expect(outerRoi.x + outerRoi.w).toBeLessThanOrEqual(1);
      expect(outerRoi.y + outerRoi.h).toBeLessThanOrEqual(1);
    },
  );

  it("混合区域端到端：字幕行与区域框共存、成本按 2 区域估算，分析字幕保留既有框且同批入队", async () => {
    configureApi();
    const currentSettings = useSettings.getState().settings;
    useSettings.setState({
      settings: {
        ...currentSettings,
        input_cost_per_million: 2,
        output_cost_per_million: 8,
      },
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });
    vi.mocked(ipc.loadSettings).mockImplementation(
      async () => useSettings.getState().settings,
    );
    useProject.setState({
      videos: [video],
      video,
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
    });
    const lines = [makeAnchor(7, { language: "zh", cy: 0.86, height: 0.06 })];
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue(analysisResult(lines));
    vi.mocked(ipc.probeFrameAnchors).mockResolvedValue({
      time_ms: 6000,
      items: [],
      elapsed_ms: 3,
    });

    render(<App />);
    expectMixedBar();

    // 先保留一个自由区域框，再分析字幕写入锚点区域；既有区域框不得丢失。
    fireEvent.click(screen.getByRole("button", { name: "+ 区域框" }));
    const existingBox = useProject.getState().regions[0];
    expect(existingBox.anchor).toBeUndefined();
    expect(hasRoi(existingBox.roi)).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() => expect(useProject.getState().regions).toHaveLength(2));
    const mixed = useProject.getState();
    const anchorRegion = mixed.regions.find((region) => region.anchor?.id === 7);
    const boxRegion = mixed.regions.find((region) => region.id === existingBox.id);
    expect(anchorRegion).toBeDefined();
    expect(anchorRegion?.slot).toBe(2);
    expect(anchorRegion?.id).toBe("anchor-7");
    expect(boxRegion).toBeDefined();
    expect(boxRegion?.slot).toBe(1);
    expect(boxRegion?.anchor).toBeUndefined();
    expect(boxRegion?.roi).toEqual(existingBox.roi);

    // 同画布渲染字幕行与区域框，无旧模式互斥切换入口；既有自由框优先保留槽位。
    expectMixedBar();
    expect(screen.getByRole("listitem", { name: "区域框 1" })).toBeInTheDocument();
    expect(screen.getByRole("listitem", { name: "字幕行 2" })).toBeInTheDocument();
    expect(screen.getByTestId("anchor-7")).toBeInTheDocument();
    expect(
      screen.getAllByRole("group", { name: /字幕区域（框/ }),
    ).toHaveLength(1);

    // 600s @ 2fps 单区域 113 批；锚点 + 区域框共 2 区域 = 226 批，约 ¥1.08。
    expect(
      screen.getByText(/本集预计约 226 批 · 约 ¥1\.08/),
    ).toBeInTheDocument();

    const startButton = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startButton).toBeEnabled());
    fireEvent.click(startButton);
    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.paths).toEqual([video.path]);
    expect(req.regions).toHaveLength(2);
    const reqAnchor = req.regions?.find((region) => region.anchor?.id === 7);
    const reqBox = req.regions?.find((region) => region.anchor === undefined);
    expect(reqAnchor).toBeDefined();
    expect(reqAnchor?.id).toBe("anchor-7");
    expect(reqAnchor?.anchor).toMatchObject({ id: 7, cy: 0.86, height: 0.06 });
    expect(reqBox).toBeDefined();
    expect(reqBox?.id).toBe(existingBox.id);
    expect(reqBox?.roi).toEqual(existingBox.roi);
  });

  it("任务区域恢复：task.regions 保留窄 vlm_safe_roi 与显式零 dedup_expand，legacy 双框迁为 legacy box", async () => {
    const savedAnchor = makeAnchor(7, {
      cy: 0.8,
      height: 0.01,
      dedup_expand_x: 0,
      dedup_expand_y: 0,
      vlm_safe_roi: { x: 0.1, y: 0.79, w: 0.8, h: 0.01 },
    });
    const savedBox = createRegion({
      id: "saved-box",
      slot: 2,
      roi: { x: 0.2, y: 0.3, w: 0.5, h: 0.1 },
      language: "en",
      alignment: "an5",
      wrap: { prefix: "<", suffix: ">" },
      origin: "manual",
    });
    const savedRegions = [...anchorLinesToRegions([savedAnchor]), savedBox];
    useQueue.setState({
      tasks: [
        doneTask({
          task_id: "t-snapshot",
          path: video.path,
          name: "ep1.mkv",
          regions: savedRegions,
        }),
      ],
      selectedId: undefined,
      busy: false,
    });
    render(<App />);
    const queue = screen.getByRole("complementary", { name: "任务队列" });
    fireEvent.click(within(queue).getByText("ep1.mkv"));
    await waitFor(() =>
      expect(
        useProject.getState().regions.some((region) => region.anchor?.id === 7),
      ).toBe(true),
    );

    let state = useProject.getState();
    const restoredAnchor = state.regions.find((region) => region.anchor?.id === 7);
    expect(restoredAnchor?.anchor).toMatchObject({
      id: 7,
      cx: savedAnchor.cx,
      cy: 0.8,
      height: 0.01,
      dedup_expand_x: 0,
      dedup_expand_y: 0,
      vlm_safe_roi: { x: 0.1, y: 0.79, w: 0.8, h: 0.01 },
    });
    expect(restoredAnchor?.roi).toEqual({ x: 0.1, y: 0.79, w: 0.8, h: 0.01 });
    expect(state.regions.find((region) => region.id === "saved-box")).toMatchObject({
      slot: 2,
      roi: savedBox.roi,
      language: "en",
      alignment: "an5",
      wrap: { prefix: "<", suffix: ">" },
    });

    const legacyRoi = { x: 0.1, y: 0.8, w: 0.8, h: 0.1 };
    const legacySecondary = { x: 0.1, y: 0.08, w: 0.8, h: 0.08 };
    useQueue.setState({
      tasks: [
        doneTask({
          task_id: "t-legacy",
          path: video2.path,
          name: "ep2.mkv",
          roi: legacyRoi,
          secondary_roi: legacySecondary,
          regions: [],
          style_rule: "  排除花体\r\n ",
          primary_alignment: "an2",
          secondary_alignment: "an8",
          primary_wrap: { prefix: "<", suffix: ">" },
          secondary_wrap: { prefix: "[", suffix: "]" },
        }),
      ],
      selectedId: undefined,
      busy: false,
    });
    await waitFor(() => expect(within(queue).getByText("legacy")).toBeInTheDocument());
    fireEvent.click(within(queue).getByText("ep2.mkv"));
    await waitFor(() => expect(useProject.getState().video?.path).toBe(video2.path));
    await waitFor(() => {
      const legacy = useProject.getState().regions;
      expect(legacy).toHaveLength(2);
      expect(legacy.some((region) => region.anchor !== undefined)).toBe(false);
      expect(legacy.every((region) => region.origin === "legacy")).toBe(true);
    });
    state = useProject.getState();
    expect(state.regions.map((region) => region.roi)).toEqual([
      legacyRoi,
      legacySecondary,
    ]);
    expect(state.regions.map((region) => region.alignment)).toEqual(["an2", "an8"]);
    expect(state.regions.map((region) => region.wrap)).toEqual([
      { prefix: "<", suffix: ">" },
      { prefix: "[", suffix: "]" },
    ]);
    expect(state.regions.every((region) => region.anchor === undefined)).toBe(true);
    expect(state.regions[0].styleRule).toBe("排除花体");
    expect(state.regions[1].styleRule).toBeUndefined();
  });

  it("任务区域恢复：PGS 任务跳过区域覆盖", async () => {
    const existing = anchorLinesToRegions([makeAnchor(1, { cy: 0.5 })]);
    useProject.setState({
      videos: [video, video2],
      video,
      regions: existing,
      defaultRegions: existing,
      regionsByVideo: { [video.path]: existing },
      activeRegionId: "anchor-1",
    });
    const pgsRegions = anchorLinesToRegions([makeAnchor(9, { cy: 0.2 })]);
    useQueue.setState({
      tasks: [
        doneTask({
          task_id: "t-pgs",
          path: video.path,
          name: "ep1.mkv",
          pgs_subtitle_index: 0,
          regions: pgsRegions,
        }),
      ],
      selectedId: undefined,
      busy: false,
    });
    render(<App />);
    const queue = screen.getByRole("complementary", { name: "任务队列" });
    fireEvent.click(within(queue).getByText("ep1.mkv"));
    await waitFor(() => expect(ipc.extractPreview).toHaveBeenCalled());
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    const state = useProject.getState();
    expect(state.video?.path).toBe(video.path);
    expect(state.regions).toEqual(existing);
    expect(state.regions.some((region) => region.anchor?.id === 9)).toBe(false);
  });

  it("任务区域恢复：导入 A 挂起时切到 B，放行后恢复 B 且 A 仅写 regionsByVideo", async () => {
    const bAnchor = makeAnchor(1, { cy: 0.5 });
    const bRegions = anchorLinesToRegions([bAnchor]);
    const taskRegions = anchorLinesToRegions([makeAnchor(9, { cy: 0.2 })]);
    useProject.setState({
      videos: [video2],
      video: video2,
      regions: bRegions,
      defaultRegions: [],
      regionsByVideo: { [video2.path]: bRegions },
      activeRegionId: "anchor-1",
    });
    useQueue.setState({
      tasks: [
        doneTask({
          task_id: "t-race-a",
          path: video.path,
          name: "ep1.mkv",
          regions: taskRegions,
        }),
      ],
      selectedId: undefined,
      busy: false,
    });
    let resolveProbeVideo!: (value: VideoMetaDto) => void;
    vi.mocked(ipc.probeVideo).mockImplementationOnce(
      () =>
        new Promise<VideoMetaDto>((resolve) => {
          resolveProbeVideo = resolve;
        }),
    );
    render(<App />);
    const queue = screen.getByRole("complementary", { name: "任务队列" });
    fireEvent.click(within(queue).getByText("ep1.mkv"));
    await waitFor(() =>
      expect(ipc.probeVideo).toHaveBeenCalledWith({ path: video.path }),
    );

    await act(async () => {
      await useProject.getState().selectVideo(video2.path);
    });
    expect(useProject.getState().video?.path).toBe(video2.path);

    await act(async () => {
      resolveProbeVideo(video);
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() => {
      const state = useProject.getState();
      expect(state.video?.path).toBe(video2.path);
      expect(state.regions).toEqual(bRegions);
      expect(
        state.regionsByVideo[video.path]?.some(
          (region) => region.anchor?.id === 9,
        ),
      ).toBe(true);
      expect(state.regionsByVideo[video2.path]).toEqual(bRegions);
    });
    expect(useProject.getState().regions.some((region) => region.anchor?.id === 9)).toBe(false);
  });

  it("任务区域恢复：同路径连点 T1/T2 乱序完成时仅保留最新 T2 区域", async () => {
    const t1Regions = anchorLinesToRegions([makeAnchor(1, { cy: 0.8 })]);
    const t2Regions = anchorLinesToRegions([makeAnchor(2, { cy: 0.6 })]);
    let resolveT1!: (value: { jpeg_base64: string; width: number; height: number; time_ms: number }) => void;
    let resolveT2!: (value: { jpeg_base64: string; width: number; height: number; time_ms: number }) => void;
    vi.mocked(ipc.extractPreview)
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveT1 = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveT2 = resolve;
          }),
      );
    const tasks = [
      doneTask({
        task_id: "t-same-1",
        path: video.path,
        name: "ep1-first.mkv",
        regions: t1Regions,
      }),
      doneTask({
        task_id: "t-same-2",
        path: video.path,
        name: "ep1-second.mkv",
        regions: t2Regions,
      }),
    ];
    vi.mocked(ipc.listTasks).mockResolvedValueOnce(tasks);
    useQueue.setState({
      tasks,
      selectedId: undefined,
      busy: false,
    });

    render(<App />);
    const queue = screen.getByRole("complementary", { name: "任务队列" });
    fireEvent.click(within(queue).getByText("ep1-first.mkv"));
    await waitFor(() => expect(ipc.extractPreview).toHaveBeenCalledTimes(1));
    fireEvent.click(within(queue).getByText("ep1-second.mkv"));
    await waitFor(() => expect(ipc.extractPreview).toHaveBeenCalledTimes(2));

    // T2 先完成预览并写入区域。
    await act(async () => {
      resolveT2({ jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 6000 });
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() =>
      expect(useProject.getState().regions.map((region) => region.anchor?.id)).toEqual([2]),
    );

    // T1 后完成预览也不得覆盖 T2。
    await act(async () => {
      resolveT1({ jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 6000 });
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    const state = useProject.getState();
    expect(state.regions.map((region) => region.anchor?.id)).toEqual([2]);
    expect(state.regionsByVideo[video.path]?.map((region) => region.anchor?.id)).toEqual([2]);
  });

  it("任务区域恢复：未导入 A/B 先完成 A 再完成 B 时保持 B 且快照写入各自路径", async () => {
    const aRegions = anchorLinesToRegions([makeAnchor(1, { cy: 0.2 })]);
    const bRegions = anchorLinesToRegions([makeAnchor(2, { cy: 0.4 })]);
    useProject.setState({
      videos: [],
      video: undefined,
      preview: undefined,
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
      timeMs: 0,
    });
    let resolveA!: (value: VideoMetaDto) => void;
    let resolveB!: (value: VideoMetaDto) => void;
    vi.mocked(ipc.probeVideo)
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveA = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveB = resolve;
          }),
      );
    const tasks = [
      doneTask({
        task_id: "t-import-a",
        path: video.path,
        name: "ep-a.mkv",
        regions: aRegions,
      }),
      doneTask({
        task_id: "t-import-b",
        path: video2.path,
        name: "ep-b.mkv",
        regions: bRegions,
      }),
    ];
    vi.mocked(ipc.listTasks).mockResolvedValueOnce(tasks);
    useQueue.setState({
      tasks,
      selectedId: undefined,
      busy: false,
    });

    render(<App />);
    const queue = screen.getByRole("complementary", { name: "任务队列" });
    fireEvent.click(within(queue).getByText("ep-a.mkv"));
    await waitFor(() => expect(ipc.probeVideo).toHaveBeenCalledWith({ path: video.path }));
    fireEvent.click(within(queue).getByText("ep-b.mkv"));
    await waitFor(() => expect(ipc.probeVideo).toHaveBeenCalledWith({ path: video2.path }));

    // A 先导入完成：仍是旧选择，不得激活 A，只静默写入 A 的快照。
    await act(async () => {
      resolveA(video);
      await Promise.resolve();
    });
    await waitFor(() => {
      const state = useProject.getState();
      expect(state.regionsByVideo[video.path]?.map((region) => region.anchor?.id)).toEqual([1]);
    });
    expect(useProject.getState().video?.path).not.toBe(video.path);

    // B 后导入完成：最新选择 B 激活，且不被恢复逻辑切回 A。
    await act(async () => {
      resolveB(video2);
      await Promise.resolve();
    });
    await waitFor(() => {
      const state = useProject.getState();
      expect(state.video?.path).toBe(video2.path);
      expect(state.regions.map((region) => region.anchor?.id)).toEqual([2]);
      expect(state.regionsByVideo[video.path]?.map((region) => region.anchor?.id)).toEqual([1]);
      expect(state.regionsByVideo[video2.path]?.map((region) => region.anchor?.id)).toEqual([2]);
    });
  });

  it("任务区域恢复：同路径外部重选 A 并编辑后，挂起的旧任务预览返回不覆写也不分叉", async () => {
    const initialRegions = anchorLinesToRegions([makeAnchor(1, { cx: 0.5 })]);
    const taskRegions = anchorLinesToRegions([makeAnchor(1, { cx: 0.3 })]);
    useProject.setState({
      videos: [video],
      video,
      regions: initialRegions,
      defaultRegions: [],
      regionsByVideo: { [video.path]: initialRegions },
      activeRegionId: "anchor-1",
    });
    const task = doneTask({
      task_id: "t-reselect-a",
      path: video.path,
      name: "ep1.mkv",
      regions: taskRegions,
    });
    vi.mocked(ipc.listTasks).mockResolvedValueOnce([task]);
    useQueue.setState({
      tasks: [task],
      selectedId: undefined,
      busy: false,
    });
    let resolveOldPreview!: (value: {
      jpeg_base64: string;
      width: number;
      height: number;
      time_ms: number;
    }) => void;
    vi.mocked(ipc.extractPreview)
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveOldPreview = resolve;
          }),
      )
      .mockResolvedValueOnce({
        jpeg_base64: "frame-new",
        width: 1920,
        height: 1080,
        time_ms: 6000,
      });

    render(<App />);
    const queue = screen.getByRole("complementary", { name: "任务队列" });
    fireEvent.click(within(queue).getByText("ep1.mkv"));
    await waitFor(() => expect(ipc.extractPreview).toHaveBeenCalledTimes(1));

    // 从视频列表重选同一路径 A，完成新预览后将 anchor-1.cx 修改为 0.7。
    await act(async () => {
      await useProject.getState().selectVideo(video.path);
    });
    expect(ipc.extractPreview).toHaveBeenCalledTimes(2);
    act(() => {
      expect(
        useProject.getState().updateAnchorRegion("anchor-1", { cx: 0.7 }),
      ).toBe(true);
    });

    // 释放任务 T 的旧预览（快照中 cx = 0.3）：不得覆写当前 regions 也不得 silent 覆写 regionsByVideo[A]。
    await act(async () => {
      resolveOldPreview({
        jpeg_base64: "frame-old",
        width: 1920,
        height: 1080,
        time_ms: 6000,
      });
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });

    const state = useProject.getState();
    expect(state.video?.path).toBe(video.path);
    expect(state.regions.find((region) => region.id === "anchor-1")?.anchor?.cx).toBe(
      0.7,
    );
    expect(
      state.regionsByVideo[video.path]?.find((region) => region.id === "anchor-1")
        ?.anchor?.cx,
    ).toBe(0.7);
  });

  it("任务区域恢复：旧任务 A 先完成预览时不得替尚未完成比例检查的新任务 B 提前激活", async () => {
    const aRegions = anchorLinesToRegions([makeAnchor(1, { cy: 0.2 })]);
    const bRegions = anchorLinesToRegions([makeAnchor(2, { cy: 0.4 })]);
    useProject.setState({
      videos: [video],
      video,
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
    });
    const tasks = [
      doneTask({
        task_id: "t-old-a",
        path: video.path,
        name: "ep1.mkv",
        regions: aRegions,
      }),
      doneTask({
        task_id: "t-new-b",
        path: video2.path,
        name: "ep2.mkv",
        regions: bRegions,
      }),
    ];
    vi.mocked(ipc.listTasks).mockResolvedValueOnce(tasks);
    useQueue.setState({
      tasks,
      selectedId: undefined,
      busy: false,
    });

    let resolvePreviewA!: (value: {
      jpeg_base64: string;
      width: number;
      height: number;
      time_ms: number;
    }) => void;
    vi.mocked(ipc.extractPreview)
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolvePreviewA = resolve;
          }),
      )
      .mockResolvedValueOnce({
        jpeg_base64: "frame-b",
        width: 1920,
        height: 1080,
        time_ms: 6000,
      });
    vi.mocked(ipc.probeVideo).mockResolvedValueOnce(video2);
    let resolveAspectB!: (value: []) => void;
    vi.mocked(ipc.checkAspectRatios).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveAspectB = resolve;
        }),
    );

    let bActivationCount = 0;
    let lastActivationId = useProject.getState().videoActivationId;
    const unsubscribe = useProject.subscribe((state) => {
      if (state.videoActivationId !== lastActivationId) {
        lastActivationId = state.videoActivationId;
        if (state.video?.path === video2.path) {
          bActivationCount += 1;
        }
      }
    });

    try {
      render(<App />);
      const queue = screen.getByRole("complementary", { name: "任务队列" });
      fireEvent.click(within(queue).getByText("ep1.mkv"));
      await waitFor(() => expect(ipc.extractPreview).toHaveBeenCalledTimes(1));

      fireEvent.click(within(queue).getByText("ep2.mkv"));
      await waitFor(() =>
        expect(ipc.probeVideo).toHaveBeenCalledWith({ path: video2.path }),
      );
      await waitFor(() =>
        expect(
          useProject.getState().videos.some((item) => item.path === video2.path),
        ).toBe(true),
      );
      await waitFor(() => expect(ipc.checkAspectRatios).toHaveBeenCalledTimes(1));

      // 先完成 A 的预览：B 已加入 videos 但比例检查未完，不得由 A 提前激活 B。
      await act(async () => {
        resolvePreviewA({
          jpeg_base64: "frame-a",
          width: 1920,
          height: 1080,
          time_ms: 6000,
        });
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(useProject.getState().video?.path).toBe(video.path);
      expect(bActivationCount).toBe(0);
      expect(
        vi.mocked(ipc.extractPreview).mock.calls.filter(
          ([req]) => req.path === video2.path,
        ),
      ).toHaveLength(0);

      // 完成 B 的比例检查：B 仅激活一次、仅发起一次预览，并最终应用 B 的区域快照。
      await act(async () => {
        resolveAspectB([]);
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
      });
      await waitFor(() =>
        expect(useProject.getState().video?.path).toBe(video2.path),
      );
      await waitFor(() =>
        expect(
          useProject.getState().regions.map((region) => region.anchor?.id),
        ).toEqual([2]),
      );
      expect(
        useProject
          .getState()
          .regionsByVideo[video2.path]?.map((region) => region.anchor?.id),
      ).toEqual([2]);
      expect(bActivationCount).toBe(1);
      expect(
        vi.mocked(ipc.extractPreview).mock.calls.filter(
          ([req]) => req.path === video2.path,
        ),
      ).toHaveLength(1);
    } finally {
      unsubscribe();
    }
  });

  it("分析字幕截断：1 个既有框 + 6 条合法锚点保留框并只写 5 锚点且提示本地截断", async () => {
    const box = createRegion({
      id: "box-keep",
      slot: 1,
      roi: { x: 0.1, y: 0.2, w: 0.6, h: 0.1 },
      origin: "manual",
    });
    useProject.setState({
      regions: [box],
      defaultRegions: [box],
      regionsByVideo: { [video.path]: [box] },
      activeRegionId: box.id,
    });
    const lines = [1, 2, 3, 4, 5, 6].map((id) =>
      makeAnchor(id, { cy: 0.12 + id * 0.1 }),
    );
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue(analysisResult(lines));

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() =>
      expect(useProject.getState().regions.some((region) => region.anchor)).toBe(true),
    );
    const state = useProject.getState();
    expect(state.regions).toHaveLength(6);
    const keptBox = state.regions.find((region) => region.id === box.id);
    expect(keptBox).toMatchObject({ slot: 1, roi: box.roi });
    expect(keptBox?.anchor).toBeUndefined();
    const anchors = state.regions.filter((region) => region.anchor);
    expect(anchors.map((region) => region.anchor?.id)).toEqual([1, 2, 3, 4, 5]);
    expect(anchors.map((region) => region.slot)).toEqual([2, 3, 4, 5, 6]);
    const toastItem = useToastStore
      .getState()
      .items.find((item) => item.message === "分析字幕行完成：5 行");
    expect(toastItem?.kind).toBe("info");
    expect(toastItem?.details).toBe("本地截断 1 条");
  });

  it("分析字幕截断：6 个既有框 + 1 条合法锚点达上限不写入并提示精确文案", async () => {
    const boxes = [1, 2, 3, 4, 5, 6].map((slot) =>
      createRegion({
        id: `box-full-${slot}`,
        slot: slot as RegionSlot,
        roi: { x: 0.05 * slot, y: 0.2, w: 0.5, h: 0.1 },
        origin: "manual",
      }),
    );
    useProject.setState({
      regions: boxes,
      defaultRegions: boxes,
      regionsByVideo: { [video.path]: boxes },
      activeRegionId: boxes[0].id,
    });
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue(
      analysisResult([makeAnchor(1)]),
    );

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some(
            (item) =>
              item.message === "区域数已达上限（6 个），未写入新字幕行",
          ),
      ).toBe(true),
    );
    const state = useProject.getState();
    expect(state.regions).toEqual(boxes);
    expect(state.regions.every((region) => region.anchor === undefined)).toBe(true);
    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message.startsWith("分析字幕行完成")),
    ).toBe(false);
    expect(ipc.probeFrameAnchors).not.toHaveBeenCalled();
  });

  it("锚点探测生命周期：同帧删除并重建同 id 锚点后清理旧叠层并触发新探测", async () => {
    const oldAnchor = makeAnchor(1, { cy: 0.9, height: 0.06 });
    const initial = anchorLinesToRegions([oldAnchor]);
    useProject.setState({
      regions: initial,
      defaultRegions: initial,
      regionsByVideo: { [video.path]: initial },
      activeRegionId: "anchor-1",
      frameAnchorProbes: [
        {
          anchor_id: 1,
          matched: true,
          dedup_roi: { x: 0.1, y: 0.88, w: 0.6, h: 0.05 },
          ocr_roi: { x: 0.05, y: 0.87, w: 0.7, h: 0.07 },
          matched_boxes: [],
        },
      ],
    });
    vi.mocked(ipc.probeFrameAnchors).mockResolvedValue({
      time_ms: 6000,
      items: [
        {
          anchor_id: 1,
          matched: true,
          dedup_roi: { x: 0.25, y: 0.85, w: 0.5, h: 0.06 },
          ocr_roi: { x: 0.2, y: 0.84, w: 0.6, h: 0.08 },
          matched_boxes: [],
        },
      ],
      elapsed_ms: 5,
    });
    vi.useFakeTimers();
    try {
      render(<App />);
      expect(screen.getByTestId("anchor-dedup-box-1")).toBeInTheDocument();

      fireEvent.click(screen.getByRole("button", { name: "删除字幕行 1" }));
      expect(screen.queryByTestId("anchor-1")).not.toBeInTheDocument();
      expect(screen.queryByTestId("anchor-dedup-box-1")).not.toBeInTheDocument();

      fireEvent.click(screen.getByRole("button", { name: "+ 字幕行" }));
      const rebuilt = useProject.getState();
      expect(rebuilt.regions.map((region) => region.anchor?.id)).toEqual([1]);
      expect(rebuilt.frameAnchorProbes).toEqual([]);
      expect(screen.getByTestId("anchor-1")).toBeInTheDocument();
      expect(screen.queryByTestId("anchor-dedup-box-1")).not.toBeInTheDocument();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);
      expect(
        vi.mocked(ipc.probeFrameAnchors).mock.calls[0][0].anchors?.map(
          (anchor) => anchor.id,
        ),
      ).toEqual([1]);
      expect(screen.getByTestId("anchor-dedup-box-1")).toHaveStyle({
        left: "25%",
        width: "50%",
      });
      expect(useProject.getState().frameAnchorProbes).toHaveLength(1);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("锚点探测生命周期：播放中挂起探测返回成功也不写回旧结果", async () => {
    let resolveProbe!: (value: ProbeFrameAnchorsResult) => void;
    const anchor = makeAnchor(1);
    const regions = anchorLinesToRegions([anchor]);
    useProject.setState({
      regions,
      defaultRegions: regions,
      regionsByVideo: { [video.path]: regions },
      activeRegionId: "anchor-1",
    });
    vi.mocked(ipc.probeFrameAnchors).mockImplementationOnce(
      () =>
        new Promise<ProbeFrameAnchorsResult>((resolve) => {
          resolveProbe = resolve;
        }),
    );
    vi.useFakeTimers();
    try {
      render(<App />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);

      await act(async () => {
        useProject.getState().setPlaying(true);
        await Promise.resolve();
      });
      await act(async () => {
        resolveProbe({
          time_ms: 6000,
          items: [
            {
              anchor_id: 1,
              matched: true,
              dedup_roi: { x: 0.3, y: 0.88, w: 0.6, h: 0.05 },
              ocr_roi: { x: 0.3, y: 0.87, w: 0.7, h: 0.07 },
              matched_boxes: [],
            },
          ],
          elapsed_ms: 5,
        });
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(useProject.getState().frameAnchorProbes).toEqual([]);
      expect(screen.queryByTestId("anchor-dedup-box-1")).not.toBeInTheDocument();
      expect(
        useToastStore
          .getState()
          .items.some((item) => item.message === "探测当前帧失败"),
      ).toBe(false);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("锚点探测生命周期：快进 5000ms 后旧探测失败静默且暂停态只接受当前帧结果", async () => {
    let rejectOld!: (reason?: unknown) => void;
    let resolveNew!: (value: ProbeFrameAnchorsResult) => void;
    const anchor = makeAnchor(1);
    const regions = anchorLinesToRegions([anchor]);
    useProject.setState({
      regions,
      defaultRegions: regions,
      regionsByVideo: { [video.path]: regions },
      activeRegionId: "anchor-1",
    });
    vi.mocked(ipc.probeFrameAnchors)
      .mockImplementationOnce(
        () =>
          new Promise<ProbeFrameAnchorsResult>((_resolve, reject) => {
            rejectOld = reject;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise<ProbeFrameAnchorsResult>((resolve) => {
            resolveNew = resolve;
          }),
      );
    vi.useFakeTimers();
    try {
      render(<App />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);

      await act(async () => {
        useProject.getState().setPlaybackTimeMs(11000);
        await Promise.resolve();
      });
      expect(useProject.getState().timeMs).toBe(11000);

      await act(async () => {
        rejectOld(new Error("旧帧探测失败"));
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(
        useToastStore
          .getState()
          .items.some((item) => item.message === "探测当前帧失败"),
      ).toBe(false);
      expect(useProject.getState().frameAnchorProbes).toEqual([]);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2);
      expect(vi.mocked(ipc.probeFrameAnchors).mock.calls[1][0].time_ms).toBe(11000);

      await act(async () => {
        resolveNew({
          time_ms: 11000,
          items: [
            {
              anchor_id: 1,
              matched: true,
              dedup_roi: { x: 0.2, y: 0.88, w: 0.6, h: 0.05 },
              ocr_roi: { x: 0.2, y: 0.87, w: 0.7, h: 0.07 },
              matched_boxes: [],
            },
          ],
          elapsed_ms: 5,
        });
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(useProject.getState().frameAnchorProbes).toHaveLength(1);
      expect(useProject.getState().frameAnchorProbes[0]?.dedup_roi?.x).toBe(0.2);
      expect(screen.getByTestId("anchor-dedup-box-1")).toHaveStyle({
        left: "20%",
        width: "60%",
      });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("锚点探测生命周期：暂停态 6000→11000→6000 往返后旧成功探测不写回且新请求生效", async () => {
    let resolveOld!: (value: ProbeFrameAnchorsResult) => void;
    let resolveNew!: (value: ProbeFrameAnchorsResult) => void;
    const anchor = makeAnchor(1);
    const regions = anchorLinesToRegions([anchor]);
    useProject.setState({
      regions,
      defaultRegions: regions,
      regionsByVideo: { [video.path]: regions },
      activeRegionId: "anchor-1",
      timeMs: 6000,
      isPlaying: false,
    });
    vi.mocked(ipc.probeFrameAnchors)
      .mockImplementationOnce(
        () =>
          new Promise<ProbeFrameAnchorsResult>((resolve) => {
            resolveOld = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise<ProbeFrameAnchorsResult>((resolve) => {
            resolveNew = resolve;
          }),
      );
    vi.useFakeTimers();
    try {
      render(<App />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);
      expect(vi.mocked(ipc.probeFrameAnchors).mock.calls[0][0].time_ms).toBe(6000);

      await act(async () => {
        useProject.getState().setPlaybackTimeMs(11000);
        useProject.getState().setPlaybackTimeMs(6000);
        await Promise.resolve();
      });
      expect(useProject.getState().timeMs).toBe(6000);

      await act(async () => {
        resolveOld({
          time_ms: 6000,
          items: [
            {
              anchor_id: 1,
              matched: true,
              dedup_roi: { x: 0.1, y: 0.88, w: 0.6, h: 0.05 },
              ocr_roi: { x: 0.1, y: 0.87, w: 0.7, h: 0.07 },
              matched_boxes: [],
            },
          ],
          elapsed_ms: 5,
        });
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(useProject.getState().frameAnchorProbes).toEqual([]);
      expect(screen.queryByTestId("anchor-dedup-box-1")).not.toBeInTheDocument();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2);
      expect(vi.mocked(ipc.probeFrameAnchors).mock.calls[1][0].time_ms).toBe(6000);

      await act(async () => {
        resolveNew({
          time_ms: 6000,
          items: [
            {
              anchor_id: 1,
              matched: true,
              dedup_roi: { x: 0.3, y: 0.88, w: 0.6, h: 0.05 },
              ocr_roi: { x: 0.3, y: 0.87, w: 0.7, h: 0.07 },
              matched_boxes: [],
            },
          ],
          elapsed_ms: 5,
        });
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(useProject.getState().frameAnchorProbes).toHaveLength(1);
      expect(useProject.getState().frameAnchorProbes[0]?.dedup_roi?.x).toBe(0.3);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("锚点探测生命周期：探测成功后 6000→11000→6000 往返清空缓存并在防抖后重探", async () => {
    const anchor = makeAnchor(1);
    const regions = anchorLinesToRegions([anchor]);
    useProject.setState({
      regions,
      defaultRegions: regions,
      regionsByVideo: { [video.path]: regions },
      activeRegionId: "anchor-1",
      timeMs: 6000,
      isPlaying: false,
    });
    vi.mocked(ipc.probeFrameAnchors)
      .mockResolvedValueOnce({
        time_ms: 6000,
        items: [
          {
            anchor_id: 1,
            matched: true,
            dedup_roi: { x: 0.1, y: 0.88, w: 0.6, h: 0.05 },
            ocr_roi: { x: 0.1, y: 0.87, w: 0.7, h: 0.07 },
            matched_boxes: [],
          },
        ],
        elapsed_ms: 5,
      })
      .mockResolvedValueOnce({
        time_ms: 6000,
        items: [
          {
            anchor_id: 1,
            matched: true,
            dedup_roi: { x: 0.3, y: 0.88, w: 0.6, h: 0.05 },
            ocr_roi: { x: 0.3, y: 0.87, w: 0.7, h: 0.07 },
            matched_boxes: [],
          },
        ],
        elapsed_ms: 5,
      });
    vi.useFakeTimers();
    try {
      render(<App />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);
      expect(useProject.getState().frameAnchorProbes).toHaveLength(1);
      expect(useProject.getState().frameAnchorProbes[0]?.dedup_roi?.x).toBe(0.1);

      await act(async () => {
        useProject.getState().setPlaybackTimeMs(11000);
        await Promise.resolve();
      });
      expect(useProject.getState().frameAnchorProbes).toEqual([]);
      await act(async () => {
        useProject.getState().setPlaybackTimeMs(6000);
        await Promise.resolve();
      });
      expect(useProject.getState().frameAnchorProbes).toEqual([]);
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2);
      expect(vi.mocked(ipc.probeFrameAnchors).mock.calls[1][0].time_ms).toBe(6000);
      expect(useProject.getState().frameAnchorProbes).toHaveLength(1);
      expect(useProject.getState().frameAnchorProbes[0]?.dedup_roi?.x).toBe(0.3);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("锚点拖动会话：切到也有同 id 锚点的视频后旧 move/up 不改 B 且不清 B 探测计时", async () => {
    const aAnchor = makeAnchor(1, { cx: 0.5, cy: 0.9, height: 0.06 });
    const aRegions = anchorLinesToRegions([aAnchor]);
    const bAnchor = makeAnchor(1, { cx: 0.5, cy: 0.5, height: 0.06 });
    const bRegions = anchorLinesToRegions([bAnchor]);
    useProject.setState({
      videos: [video, video2],
      video,
      regions: aRegions,
      defaultRegions: aRegions,
      regionsByVideo: { [video.path]: aRegions, [video2.path]: bRegions },
      activeRegionId: "anchor-1",
    });
    const originalPointerEvent = window.PointerEvent;
    class TestPointerEvent extends MouseEvent {
      pointerId: number;

      constructor(type: string, init: PointerEventInit = {}) {
        super(type, init);
        this.pointerId = init.pointerId ?? 0;
      }
    }
    Object.defineProperty(window, "PointerEvent", {
      configurable: true,
      writable: true,
      value: TestPointerEvent,
    });
    vi.useFakeTimers();
    try {
      render(<App />);
      const layer = screen.getByTestId("anchor-layer");
      layer.getBoundingClientRect = () =>
        ({
          left: 0,
          top: 0,
          width: 1000,
          height: 1000,
          right: 1000,
          bottom: 1000,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        }) as DOMRect;
      const center = screen.getByTestId("anchor-center-handle-1");
      fireEvent.pointerDown(center, {
        button: 0,
        pointerId: 1,
        clientX: 500,
        clientY: 900,
      });
      fireEvent.pointerMove(layer, {
        pointerId: 1,
        clientX: 600,
        clientY: 900,
      });
      expect(useProject.getState().regions[0].anchor?.cx).toBeCloseTo(0.6);

      await act(async () => {
        await useProject.getState().selectVideo(video2.path);
      });
      expect(useProject.getState().video?.path).toBe(video2.path);
      expect(useProject.getState().regions[0].anchor).toMatchObject({
        id: 1,
        cx: 0.5,
        cy: 0.5,
      });

      fireEvent.pointerMove(layer, {
        pointerId: 1,
        clientX: 800,
        clientY: 900,
      });
      fireEvent.pointerUp(layer, {
        pointerId: 1,
        clientX: 800,
        clientY: 900,
      });
      const bAfter = useProject.getState().regions;
      expect(bAfter).toHaveLength(1);
      expect(bAfter[0].anchor).toMatchObject({ id: 1, cx: 0.5, cy: 0.5 });
      expect(bAfter[0].id).toBe("anchor-1");

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);
      expect(vi.mocked(ipc.probeFrameAnchors).mock.calls[0][0].path).toBe(video2.path);
      expect(
        vi.mocked(ipc.probeFrameAnchors).mock.calls[0][0].anchors?.[0],
      ).toMatchObject({ id: 1, cx: 0.5, cy: 0.5 });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
      if (originalPointerEvent === undefined) {
        delete (window as unknown as { PointerEvent?: unknown }).PointerEvent;
      } else {
        Object.defineProperty(window, "PointerEvent", {
          configurable: true,
          writable: true,
          value: originalPointerEvent,
        });
      }
    }
  });

  it("锚点拖动会话：同视频拖动中删除并重建同 id 锚点后旧 move/up 不改新锚点与同列表框", async () => {
    const oldAnchor = makeAnchor(1, { cx: 0.5, cy: 0.9, height: 0.06 });
    const oldRegions = anchorLinesToRegions([oldAnchor]);
    const box = createRegion({
      id: "box-sibling",
      slot: 2,
      roi: { x: 0.2, y: 0.3, w: 0.5, h: 0.1 },
      origin: "manual",
    });
    const initial = [...oldRegions, box];
    useProject.setState({
      regions: initial,
      defaultRegions: initial,
      regionsByVideo: { [video.path]: initial },
      activeRegionId: "anchor-1",
    });
    const originalPointerEvent = window.PointerEvent;
    class TestPointerEvent extends MouseEvent {
      pointerId: number;

      constructor(type: string, init: PointerEventInit = {}) {
        super(type, init);
        this.pointerId = init.pointerId ?? 0;
      }
    }
    Object.defineProperty(window, "PointerEvent", {
      configurable: true,
      writable: true,
      value: TestPointerEvent,
    });
    try {
      render(<App />);
      const layer = screen.getByTestId("anchor-layer");
      layer.getBoundingClientRect = () =>
        ({
          left: 0,
          top: 0,
          width: 1000,
          height: 1000,
          right: 1000,
          bottom: 1000,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        }) as DOMRect;
      fireEvent.pointerDown(screen.getByTestId("anchor-center-handle-1"), {
        button: 0,
        pointerId: 3,
        clientX: 500,
        clientY: 900,
      });

      await act(async () => {
        useProject.getState().removeRegion("anchor-1");
        const rebuilt = useProject.getState().addAnchorRegion();
        expect(rebuilt?.id).toBe("anchor-1");
      });
      const rebuiltState = useProject.getState();
      expect(rebuiltState.regions.map((region) => region.id)).toEqual([
        "anchor-1",
        "box-sibling",
      ]);
      const newAnchorSnapshot = {
        ...rebuiltState.regions.find((region) => region.id === "anchor-1")!.anchor!,
      };
      expect(newAnchorSnapshot).toMatchObject({
        id: 1,
        cx: 0.5,
        cy: 0.9,
        height: 0.06,
      });
      const boxSnapshot = {
        ...rebuiltState.regions.find((region) => region.id === "box-sibling")!.roi,
      };

      fireEvent.pointerMove(layer, {
        pointerId: 3,
        clientX: 700,
        clientY: 900,
      });
      fireEvent.pointerUp(layer, {
        pointerId: 3,
        clientX: 700,
        clientY: 900,
      });
      const after = useProject.getState();
      expect(after.regions.find((region) => region.id === "anchor-1")?.anchor).toEqual(
        newAnchorSnapshot,
      );
      expect(after.regions.find((region) => region.id === "box-sibling")?.roi).toEqual(
        boxSnapshot,
      );
    } finally {
      if (originalPointerEvent === undefined) {
        delete (window as unknown as { PointerEvent?: unknown }).PointerEvent;
      } else {
        Object.defineProperty(window, "PointerEvent", {
          configurable: true,
          writable: true,
          value: originalPointerEvent,
        });
      }
    }
  });

  it("锚点拖动会话：拖动中同 ID 原子替换后旧 move/up 不改新锚点且新探测正常", async () => {
    const oldAnchor = makeAnchor(1, { cx: 0.5, cy: 0.9, height: 0.06 });
    const oldRegions = anchorLinesToRegions([oldAnchor]);
    useProject.setState({
      regions: oldRegions,
      defaultRegions: oldRegions,
      regionsByVideo: { [video.path]: oldRegions },
      activeRegionId: "anchor-1",
    });
    const originalPointerEvent = window.PointerEvent;
    class TestPointerEvent extends MouseEvent {
      pointerId: number;

      constructor(type: string, init: PointerEventInit = {}) {
        super(type, init);
        this.pointerId = init.pointerId ?? 0;
      }
    }
    Object.defineProperty(window, "PointerEvent", {
      configurable: true,
      writable: true,
      value: TestPointerEvent,
    });
    vi.useFakeTimers();
    try {
      render(<App />);
      const layer = screen.getByTestId("anchor-layer");
      layer.getBoundingClientRect = () =>
        ({
          left: 0,
          top: 0,
          width: 1000,
          height: 1000,
          right: 1000,
          bottom: 1000,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        }) as DOMRect;
      fireEvent.pointerDown(screen.getByTestId("anchor-center-handle-1"), {
        button: 0,
        pointerId: 7,
        clientX: 500,
        clientY: 900,
      });

      await act(async () => {
        useProject
          .getState()
          .replaceAnchorRegions([makeAnchor(1, { cx: 0.7, cy: 0.9, height: 0.06 })]);
      });
      const replaced = useProject
        .getState()
        .regions.find((region) => region.id === "anchor-1");
      expect(replaced?.anchor).toMatchObject({ id: 1, cx: 0.7, cy: 0.9 });
      const replacedAnchorSnapshot = { ...replaced!.anchor! };

      fireEvent.pointerMove(layer, {
        pointerId: 7,
        clientX: 800,
        clientY: 900,
      });
      fireEvent.pointerUp(layer, {
        pointerId: 7,
        clientX: 800,
        clientY: 900,
      });
      const after = useProject
        .getState()
        .regions.find((region) => region.id === "anchor-1");
      expect(after?.anchor).toEqual(replacedAnchorSnapshot);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);
      expect(vi.mocked(ipc.probeFrameAnchors).mock.calls[0][0].anchors?.[0]).toMatchObject({
        id: 1,
        cx: 0.7,
        cy: 0.9,
      });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
      if (originalPointerEvent === undefined) {
        delete (window as unknown as { PointerEvent?: unknown }).PointerEvent;
      } else {
        Object.defineProperty(window, "PointerEvent", {
          configurable: true,
          writable: true,
          value: originalPointerEvent,
        });
      }
    }
  });

  it("锚点拖动会话：不替换实例时连续两次 move 与 up 均生效并正常提交", async () => {
    const anchor = makeAnchor(1, { cx: 0.5, cy: 0.9, height: 0.06 });
    const regions = anchorLinesToRegions([anchor]);
    useProject.setState({
      regions,
      defaultRegions: regions,
      regionsByVideo: { [video.path]: regions },
      activeRegionId: "anchor-1",
    });
    const originalPointerEvent = window.PointerEvent;
    class TestPointerEvent extends MouseEvent {
      pointerId: number;

      constructor(type: string, init: PointerEventInit = {}) {
        super(type, init);
        this.pointerId = init.pointerId ?? 0;
      }
    }
    Object.defineProperty(window, "PointerEvent", {
      configurable: true,
      writable: true,
      value: TestPointerEvent,
    });
    vi.useFakeTimers();
    try {
      render(<App />);
      const layer = screen.getByTestId("anchor-layer");
      layer.getBoundingClientRect = () =>
        ({
          left: 0,
          top: 0,
          width: 1000,
          height: 1000,
          right: 1000,
          bottom: 1000,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        }) as DOMRect;
      fireEvent.pointerDown(screen.getByTestId("anchor-center-handle-1"), {
        button: 0,
        pointerId: 9,
        clientX: 500,
        clientY: 900,
      });
      fireEvent.pointerMove(layer, {
        pointerId: 9,
        clientX: 600,
        clientY: 900,
      });
      expect(
        useProject.getState().regions.find((region) => region.id === "anchor-1")?.anchor?.cx,
      ).toBeCloseTo(0.6);
      fireEvent.pointerMove(layer, {
        pointerId: 9,
        clientX: 700,
        clientY: 900,
      });
      expect(
        useProject.getState().regions.find((region) => region.id === "anchor-1")?.anchor?.cx,
      ).toBeCloseTo(0.7);
      fireEvent.pointerUp(layer, {
        pointerId: 9,
        clientX: 700,
        clientY: 900,
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);
      const committedAnchor = vi.mocked(ipc.probeFrameAnchors).mock.calls[0][0].anchors?.[0];
      expect(committedAnchor).toMatchObject({ id: 1 });
      expect(committedAnchor?.cx).toBeCloseTo(0.7);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
      if (originalPointerEvent === undefined) {
        delete (window as unknown as { PointerEvent?: unknown }).PointerEvent;
      } else {
        Object.defineProperty(window, "PointerEvent", {
          configurable: true,
          writable: true,
          value: originalPointerEvent,
        });
      }
    }
  });
});

describe("App Bug2 代表帧跳转与望言式逐帧白框", () => {
  const video: VideoMetaDto = {
    path: "/videos/ep1.mkv",
    width: 1920,
    height: 1080,
    duration_ms: 600_000,
    fps: 24,
    subtitle_streams: [],
  };

  function emptyRoiResponse(patch: Partial<AutoDetectRoiResponse> = {}): AutoDetectRoiResponse {
    return {
      regions: [],
      bands: [],
      samples: [],
      sampled_frames: 1,
      hit_frames: 0,
      low_confidence: false,
      backend: "tract",
      elapsed_ms: 10,
      fallback_hint: null,
      ...patch,
    };
  }

  function anchorLine(id: number): SubtitleAnchorLineDto {
    return {
      id,
      cx: 0.5,
      cy: 0.9,
      height: 0.06,
      language: "zh",
      dedup_expand_x: 0.1,
      dedup_expand_y: 0,
    };
  }

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(ipc.isTauriRuntime).mockReturnValue(false);
    windowMocks.onCloseRequested.mockResolvedValue(() => {});
    windowMocks.close.mockResolvedValue(undefined);
    windowMocks.destroy.mockResolvedValue(undefined);
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn().mockReturnValue({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }),
    });
    vi.mocked(events.subscribeTaskEvents).mockResolvedValue(() => {});
    vi.mocked(ipc.getMcpStatus).mockResolvedValue(mcpStatus({ state: "disabled" }));
    vi.mocked(events.subscribeMcpStatus).mockResolvedValue(() => {});
    vi.mocked(ipc.listTasks).mockResolvedValue([]);
    vi.mocked(ipc.listResumableTasks).mockResolvedValue([]);
    vi.mocked(ipc.detectFrameRois).mockResolvedValue(emptyRoiResponse({ line_boxes: [] }));
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue({
      lines: [],
      regions: [],
      truncated_line_count: 0,
      sampled_frames: 0,
      used_vad_guidance: false,
      used_high_recall_fallback: false,
      low_confidence: false,
      elapsed_ms: 5,
      fallback_hint: null,
    });
    vi.mocked(ipc.probeFrameAnchors).mockResolvedValue({
      time_ms: 0,
      items: [],
      elapsed_ms: 3,
    });
    useToastStore.setState({ items: [] });
    useProject.setState(
      {
        ...useProject.getInitialState(),
        videos: [video],
        video,
        regions: [],
        defaultRegions: [],
        regionsByVideo: {},
        activeRegionId: undefined,
      },
      true,
    );
    useProof.setState(useProof.getInitialState(), true);
    useQueue.setState({ tasks: [], selectedId: undefined, busy: false });
    useSettings.setState({
      settings: DEFAULT_SETTINGS,
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });
    vi.mocked(ipc.loadSettings).mockImplementation(async () => useSettings.getState().settings);
  });

  afterEach(cleanup);

  it("分析字幕返回代表帧后自动跳转到 283000ms 并提示完成统计", async () => {
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue({
      lines: [anchorLine(1)],
      regions: [],
      truncated_line_count: 0,
      sampled_frames: 12,
      used_vad_guidance: false,
      used_high_recall_fallback: false,
      low_confidence: false,
      elapsed_ms: 20,
      fallback_hint: null,
      representative_time_ms: 283_000,
    });
    vi.mocked(ipc.probeFrameAnchors).mockResolvedValue({
      time_ms: 283_000,
      items: [],
      elapsed_ms: 3,
    });
    render(<App />);
    expect(useProject.getState().timeMs).toBe(0);
    expect(screen.getByRole("region", { name: "字幕区域" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));

    await waitFor(() => expect(useProject.getState().timeMs).toBe(283_000));
    await waitFor(() => expect(useProject.getState().regions).toHaveLength(1));
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some((item) => item.message === "分析字幕行完成：1 行"),
      ).toBe(true),
    );
  });

  it("分析字幕返回代表帧后自动跳转到 283000ms", async () => {
    const line = anchorLine(1);
    vi.mocked(ipc.analyzeSubtitleAnchors).mockResolvedValue({
      lines: [line],
      regions: [
        createRegion({
          id: "anchor-1",
          slot: 1,
          roi: { x: 0, y: 0.86, w: 1, h: 0.078 },
          language: "zh",
          alignment: "an2",
          origin: "auto",
        }),
      ],
      truncated_line_count: 0,
      sampled_frames: 8,
      used_vad_guidance: false,
      used_high_recall_fallback: false,
      low_confidence: false,
      elapsed_ms: 20,
      fallback_hint: null,
      representative_time_ms: 283_000,
    });
    render(<App />);
    expect(useProject.getState().timeMs).toBe(0);
    expect(screen.getByRole("region", { name: "字幕区域" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "分析字幕" }));

    await waitFor(() => expect(useProject.getState().timeMs).toBe(283_000));
    await waitFor(() =>
      expect(useProject.getState().regions.map((region) => region.anchor?.id)).toEqual([
        1,
      ]),
    );
  });

  it("望言式逐帧白框随字幕动态贴合：长句 → 空帧消失 → 短句缩窄", async () => {
    const longBoxes = [
      { x: 0.1, y: 0.8, w: 0.8, h: 0.1 },
      { x: 0.1, y: 0.08, w: 0.8, h: 0.1 },
    ];
    const shortBoxes = [
      { x: 0.3, y: 0.8, w: 0.4, h: 0.1 },
      { x: 0.35, y: 0.08, w: 0.3, h: 0.1 },
    ];
    const boxesByTime: Record<number, { x: number; y: number; w: number; h: number }[]> = {
      0: [],
      1_000: longBoxes,
      2_000: [],
      3_000: shortBoxes,
    };
    vi.mocked(ipc.detectFrameRois).mockImplementation(async (req) =>
      emptyRoiResponse({
        line_boxes: boxesByTime[req.time_ms] ?? [],
      }),
    );
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 },
      timeMs: 0,
    });
    const fixedRegions = useProject.getState().regions;

    vi.useFakeTimers();
    try {
      render(<App />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });

      // 长句帧：2 个宽白框，按画面百分比定位。
      await act(async () => {
        await useProject.getState().seek(1_000);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      let boxes = screen.getAllByTestId("frame-detected-box");
      expect(boxes).toHaveLength(2);
      expect(boxes.map((box) => box.style.width)).toEqual(["80%", "80%"]);
      expect(boxes[0].style.left).toBe("10%");
      expect(boxes[0].style.top).toBe("80%");
      expect(screen.getByTestId("frame-detected-layer")).toBeInTheDocument();
      expect(useProject.getState().regions).toEqual(fixedRegions);

      // 空字幕帧：白框全部消失，固定 regions 与画布框保持不变。
      await act(async () => {
        await useProject.getState().seek(2_000);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);
      expect(useProject.getState().frameDetectedBoxes).toEqual([]);
      expect(useProject.getState().regions).toEqual(fixedRegions);
      expect(screen.getByTestId("anchor-layer")).toBeInTheDocument();
      expect(
        screen.queryAllByRole("group", { name: /字幕区域（框/ }),
      ).toHaveLength(0);

      // 短句帧：重新出现 2 个明显变窄的白框。
      await act(async () => {
        await useProject.getState().seek(3_000);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      boxes = screen.getAllByTestId("frame-detected-box");
      expect(boxes).toHaveLength(2);
      expect(boxes.map((box) => box.style.width)).toEqual(["40%", "30%"]);
      expect(boxes[0].style.left).toBe("30%");
      expect(boxes[1].style.left).toBe("35%");
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("统一混合栏提供隐藏检测框与辅助框开关，隐藏时切帧不触发逐帧探测且保留偏好", async () => {
    vi.mocked(ipc.detectFrameRois).mockResolvedValue(
      emptyRoiResponse({
        line_boxes: [
          { x: 0.1, y: 0.8, w: 0.8, h: 0.1 },
          { x: 0.15, y: 0.08, w: 0.7, h: 0.1 },
        ],
      }),
    );
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 },
      timeMs: 0,
      hideDetections: true,
      hideAnchorDetections: false,
    });

    vi.useFakeTimers();
    try {
      render(<App />);
      expect(screen.getByRole("region", { name: "字幕区域" })).toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: "高级：自由框" }),
      ).not.toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: "返回字幕行" }),
      ).not.toBeInTheDocument();
      const hideCheckbox = screen.getByRole("checkbox", { name: "隐藏检测框" });
      expect(hideCheckbox).toBeChecked();

      // 统一栏提供辅助框显隐开关，且与隐藏检测框互不污染。
      fireEvent.click(screen.getByRole("button", { name: "显示辅助框" }));
      expect(useProject.getState().showAuxiliaryBoxes).toBe(true);
      expect(
        screen.getByRole("button", { name: "隐藏辅助框" }),
      ).toBeInTheDocument();
      expect(useProject.getState().hideDetections).toBe(true);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(400);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).not.toHaveBeenCalled();
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);

      await act(async () => {
        await useProject.getState().seek(1_000);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(400);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).not.toHaveBeenCalled();
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);
      expect(useProject.getState().hideDetections).toBe(true);
      expect(useProject.getState().hideAnchorDetections).toBe(false);
      expect(useProject.getState().showAuxiliaryBoxes).toBe(true);

      // 取消隐藏检测框后按当前帧恢复逐帧探测与白框。
      fireEvent.click(hideCheckbox);
      expect(useProject.getState().hideDetections).toBe(false);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 1_000,
        mode: "auto",
      });
      expect(screen.getAllByTestId("frame-detected-box")).toHaveLength(2);
      expect(useProject.getState().hideAnchorDetections).toBe(false);
      expect(useProject.getState().showAuxiliaryBoxes).toBe(true);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("Medium1 反例1：负宽检测框被丢弃，仅渲染其余合法框", () => {
    render(
      <PreviewCanvas
        preview={{ jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 }}
        video={video}
        loading={false}
        roi={{ x: 0.1, y: 0.8, w: 0.8, h: 0.1 }}
        onRoiChange={vi.fn()}
        onRetry={vi.fn()}
        frameDetectedBoxes={[
          { x: 0.1, y: 0.2, w: -0.3, h: 0.1 },
          { x: 0.2, y: 0.3, w: 0.4, h: 0.1 },
        ]}
      />,
    );

    const boxes = screen.getAllByTestId("frame-detected-box");
    expect(boxes).toHaveLength(1);
    expect(boxes[0].style.left).toBe("20%");
    expect(boxes[0].style.top).toBe("30%");
    expect(boxes[0].style.width).toBe("40%");
    expect(boxes[0].style.height).toBe("10%");
  });

  it("Medium1 反例2：越界框裁剪到右下边界，NaN 框丢弃且不抛异常", () => {
    render(
      <PreviewCanvas
        preview={{ jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 }}
        video={video}
        loading={false}
        roi={{ x: 0.1, y: 0.8, w: 0.8, h: 0.1 }}
        onRoiChange={vi.fn()}
        onRetry={vi.fn()}
        frameDetectedBoxes={[
          { x: 0.8, y: 0.9, w: 0.5, h: 0.4 },
          { x: Number.NaN, y: 0.2, w: 0.2, h: 0.1 },
        ]}
      />,
    );

    const boxes = screen.getAllByTestId("frame-detected-box");
    expect(boxes).toHaveLength(1);
    expect(boxes[0].style.left).toBe("80%");
    expect(boxes[0].style.top).toBe("90%");
    expect(boxes[0].style.width).toBe("20%");
    expect(boxes[0].style.height).toBe("10%");
  });

  it("Medium1 过滤后无合法框时不渲染 detectedLayer", () => {
    render(
      <PreviewCanvas
        preview={{ jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 }}
        video={video}
        loading={false}
        roi={{ x: 0.1, y: 0.8, w: 0.8, h: 0.1 }}
        onRoiChange={vi.fn()}
        onRetry={vi.fn()}
        frameDetectedBoxes={[
          { x: 1, y: 0.2, w: 0.1, h: 0.1 },
          { x: 0.2, y: 0.3, w: 0, h: 0.1 },
        ]}
      />,
    );

    expect(screen.queryByTestId("frame-detected-layer")).not.toBeInTheDocument();
    expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);
  });

  it("Medium2 反例1：1000ms 显示白框后切到 2000ms 且新请求 pending 时立即清空白框", async () => {
    vi.mocked(ipc.detectFrameRois)
      .mockResolvedValueOnce(
        emptyRoiResponse({
          line_boxes: [{ x: 0.2, y: 0.3, w: 0.4, h: 0.1 }],
        }),
      )
      .mockImplementationOnce(
        () =>
          new Promise(() => {
            // 2000ms 新检测请求保持 pending，不返回。
          }),
      );
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
    });

    vi.useFakeTimers();
    try {
      render(<App />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(screen.getAllByTestId("frame-detected-box")).toHaveLength(1);

      await act(async () => {
        await useProject.getState().seek(2_000);
      });
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenLastCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 2_000,
        mode: "auto",
      });
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("Medium2 反例2：1000ms 延迟响应与 2000ms 空响应均不会重新污染显示", async () => {
    let resolveOld!: (value: AutoDetectRoiResponse) => void;
    let resolveNew!: (value: AutoDetectRoiResponse) => void;
    vi.mocked(ipc.detectFrameRois)
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveOld = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveNew = resolve;
          }),
      );
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
    });

    vi.useFakeTimers();
    try {
      render(<App />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 1_000,
        mode: "auto",
      });

      await act(async () => {
        await useProject.getState().seek(2_000);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenLastCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 2_000,
        mode: "auto",
      });
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);

      // 2000ms 返回空帧后，1000ms 的旧请求才延迟返回：不得污染当前画面。
      await act(async () => {
        resolveNew(emptyRoiResponse({ line_boxes: [] }));
        await Promise.resolve();
        await Promise.resolve();
      });
      await act(async () => {
        resolveOld(
          emptyRoiResponse({
            line_boxes: [{ x: 0.2, y: 0.3, w: 0.4, h: 0.1 }],
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);
      expect(useProject.getState().frameDetectedBoxes).toEqual([]);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("Medium2 反例3：切换识别模式进入防抖窗口时立即清空上一模式白框", async () => {
    vi.mocked(ipc.detectFrameRois)
      .mockResolvedValueOnce(
        emptyRoiResponse({
          line_boxes: [{ x: 0.2, y: 0.3, w: 0.4, h: 0.1 }],
        }),
      )
      .mockImplementationOnce(
        () =>
          new Promise(() => {
            // 新模式请求保持 pending。
          }),
      );
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
    });

    vi.useFakeTimers();
    try {
      render(<App />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(screen.getAllByTestId("frame-detected-box")).toHaveLength(1);

      act(() => {
        const current = useSettings.getState().settings;
        useSettings.setState({
          settings: {
            ...current,
            run: { ...current.run, mode: "zh" },
          },
        });
      });

      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenLastCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 1_000,
        mode: "zh",
      });
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("无有效区域时实时白框可见，统一栏隐藏检测框可立即隐藏并停止探测、取消后恢复", async () => {
    vi.mocked(ipc.detectFrameRois).mockResolvedValue(
      emptyRoiResponse({
        line_boxes: [{ x: 0.25, y: 0.35, w: 0.5, h: 0.1 }],
      }),
    );
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
    });

    vi.useFakeTimers();
    try {
      render(<App />);
      expect(screen.getByRole("region", { name: "字幕区域" })).toBeInTheDocument();
      expect(useProject.getState().regions).toEqual([]);
      expect(screen.getByText(/还没有字幕区域/)).toBeInTheDocument();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 1_000,
        mode: "auto",
      });
      expect(screen.getAllByTestId("frame-detected-box")).toHaveLength(1);

      const checkbox = screen.getByRole("checkbox", { name: "隐藏检测框" });
      fireEvent.click(checkbox);
      expect(checkbox).toBeChecked();
      expect(useProject.getState().hideDetections).toBe(true);
      expect(useProject.getState().hideAnchorDetections).toBe(false);
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);

      vi.mocked(ipc.detectFrameRois).mockClear();
      await act(async () => {
        await useProject.getState().seek(2_000);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(400);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).not.toHaveBeenCalled();
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);

      fireEvent.click(checkbox);
      expect(checkbox).not.toBeChecked();
      expect(useProject.getState().hideDetections).toBe(false);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 2_000,
        mode: "auto",
      });
      expect(screen.getAllByTestId("frame-detected-box")).toHaveLength(1);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("混合区域共存回归：空态仅单层白框，字幕行与区域框同屏共存且隐藏/辅助框偏好互不污染，清空后白框恢复", async () => {
    const boxes = [{ x: 0.2, y: 0.7, w: 0.5, h: 0.1 }];
    vi.mocked(ipc.detectFrameRois).mockResolvedValue(
      emptyRoiResponse({ line_boxes: boxes }),
    );
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
      hideDetections: false,
      hideAnchorDetections: false,
      showAuxiliaryBoxes: false,
    });

    vi.useFakeTimers();
    try {
      render(<App />);

      // (a) 空态混合栏：无旧模式切换入口，后台逐帧白框为单层展示。
      expect(screen.getByRole("region", { name: "字幕区域" })).toBeInTheDocument();
      expect(screen.getByText(/还没有字幕区域/)).toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: "高级：自由框" }),
      ).not.toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: "返回字幕行" }),
      ).not.toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: "全片自动框选" }),
      ).not.toBeInTheDocument();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 1_000,
        mode: "auto",
      });
      expect(screen.getAllByTestId("frame-detected-layer")).toHaveLength(1);
      expect(screen.getAllByTestId("frame-detected-box")).toHaveLength(1);
      expect(
        screen.queryAllByRole("group", { name: /字幕区域（框/ }),
      ).toHaveLength(0);

      // (b) 同时添加字幕行与区域框：两种区域同屏共存，白框立即清空并停止后台探测。
      fireEvent.click(screen.getByRole("button", { name: "+ 字幕行" }));
      fireEvent.click(screen.getByRole("button", { name: "+ 区域框" }));
      const mixed = useProject.getState();
      expect(mixed.regions).toHaveLength(2);
      expect(mixed.regions.some((region) => region.anchor?.id === 1)).toBe(true);
      expect(
        mixed.regions.some(
          (region) => region.anchor === undefined && hasRoi(region.roi),
        ),
      ).toBe(true);
      expect(screen.getByRole("listitem", { name: "字幕行 1" })).toBeInTheDocument();
      expect(screen.getByRole("listitem", { name: "区域框 2" })).toBeInTheDocument();
      expect(screen.getByTestId("anchor-1")).toBeInTheDocument();
      expect(
        screen.getAllByRole("group", { name: /字幕区域（框/ }),
      ).toHaveLength(1);
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);
      expect(screen.queryByTestId("frame-detected-layer")).not.toBeInTheDocument();

      vi.mocked(ipc.detectFrameRois).mockClear();
      await act(async () => {
        await useProject.getState().seek(2_000);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(400);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).not.toHaveBeenCalled();
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);

      // 辅助框与隐藏检测框开关互不污染。
      fireEvent.click(screen.getByRole("button", { name: "显示辅助框" }));
      expect(useProject.getState().showAuxiliaryBoxes).toBe(true);
      expect(useProject.getState().hideDetections).toBe(false);
      fireEvent.click(screen.getByRole("checkbox", { name: "隐藏检测框" }));
      expect(useProject.getState().hideDetections).toBe(true);
      expect(useProject.getState().showAuxiliaryBoxes).toBe(true);
      expect(
        screen.getByRole("button", { name: "隐藏辅助框" }),
      ).toBeInTheDocument();
      fireEvent.click(screen.getByRole("button", { name: "隐藏辅助框" }));
      expect(useProject.getState().showAuxiliaryBoxes).toBe(false);
      expect(useProject.getState().hideDetections).toBe(true);
      expect(useProject.getState().hideAnchorDetections).toBe(false);

      // 恢复显示后清空区域：回到空态并重新以当前帧探测单层白框。
      fireEvent.click(screen.getByRole("checkbox", { name: "隐藏检测框" }));
      expect(useProject.getState().hideDetections).toBe(false);
      fireEvent.click(screen.getByRole("button", { name: "清空区域" }));
      expect(screen.getByText(/还没有字幕区域/)).toBeInTheDocument();
      expect(screen.queryByTestId("anchor-1")).not.toBeInTheDocument();
      expect(
        screen.queryAllByRole("group", { name: /字幕区域（框/ }),
      ).toHaveLength(0);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 2_000,
        mode: "auto",
      });
      expect(screen.getAllByTestId("frame-detected-layer")).toHaveLength(1);
      expect(screen.getAllByTestId("frame-detected-box")).toHaveLength(1);
      expect(useProject.getState().hideDetections).toBe(false);
      expect(useProject.getState().showAuxiliaryBoxes).toBe(false);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("Medium3 反例1：混合栏 + 区域框仅追加 regions，不写入逐帧白框", async () => {
    const existing = createRegion({
      id: "box-existing",
      slot: 1,
      roi: { x: 0.1, y: 0.2, w: 0.4, h: 0.1 },
      origin: "manual",
    });
    useProject.setState({
      regions: [existing],
      defaultRegions: [existing],
      regionsByVideo: { [video.path]: [existing] },
      activeRegionId: existing.id,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
      hideDetections: false,
      hideAnchorDetections: false,
    });
    vi.mocked(ipc.detectFrameRois).mockResolvedValue(
      emptyRoiResponse({
        line_boxes: [{ x: 0.2, y: 0.7, w: 0.3, h: 0.1 }],
      }),
    );

    vi.useFakeTimers();
    try {
      render(<App />);
      expect(screen.getByRole("listitem", { name: "区域框 1" })).toBeInTheDocument();
      const beforeIds = useProject.getState().regions.map((region) => region.id);

      fireEvent.click(screen.getByRole("button", { name: "+ 区域框" }));
      const state = useProject.getState();
      expect(state.regions).toHaveLength(2);
      expect(state.regions.slice(0, 1).map((region) => region.id)).toEqual(beforeIds);
      const added = state.regions[1];
      expect(added.slot).toBe(2);
      expect(added.anchor).toBeUndefined();
      expect(hasRoi(added.roi)).toBe(true);
      expect(state.activeRegionId).toBe(added.id);
      expect(screen.getByRole("listitem", { name: "区域框 1" })).toBeInTheDocument();
      expect(screen.getByRole("listitem", { name: "区域框 2" })).toBeInTheDocument();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(400);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).not.toHaveBeenCalled();
      expect(useProject.getState().frameDetectedBoxes).toEqual([]);
      expect(screen.queryByTestId("frame-detected-layer")).not.toBeInTheDocument();
      expect(useProject.getState().regions).toHaveLength(2);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("Medium3 反例2：空区域后台探测挂起时点击 + 区域框，迟到的旧探测响应不写入白框且保留新增区域", async () => {
    const staleBoxes = [{ x: 0.2, y: 0.7, w: 0.5, h: 0.1 }];
    let resolveBackground!: (value: AutoDetectRoiResponse) => void;
    vi.mocked(ipc.detectFrameRois).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveBackground = resolve;
        }),
    );
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
      hideDetections: false,
      hideAnchorDetections: false,
    });

    vi.useFakeTimers();
    try {
      render(<App />);
      expect(screen.getByText(/还没有字幕区域/)).toBeInTheDocument();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenCalledTimes(1);
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 1_000,
        mode: "auto",
      });
      expect(useProject.getState().frameDetectedBoxes).toEqual([]);

      fireEvent.click(screen.getByRole("button", { name: "+ 区域框" }));
      const state = useProject.getState();
      expect(state.regions).toHaveLength(1);
      const box = state.regions[0];
      expect(box.anchor).toBeUndefined();
      expect(hasRoi(box.roi)).toBe(true);
      expect(state.activeRegionId).toBe(box.id);

      // 新增区域框后，迟到的旧后台白框响应必须被丢弃。
      await act(async () => {
        resolveBackground(emptyRoiResponse({ line_boxes: staleBoxes }));
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(useProject.getState().frameDetectedBoxes).toEqual([]);
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);
      expect(screen.queryByTestId("frame-detected-layer")).not.toBeInTheDocument();
      expect(useProject.getState().regions).toHaveLength(1);
      expect(useProject.getState().regions[0].id).toBe(box.id);
      expect(screen.getByRole("listitem", { name: "区域框 1" })).toBeInTheDocument();

      // 有有效区域后继续切帧也不触发后台白框探测。
      vi.mocked(ipc.detectFrameRois).mockClear();
      await act(async () => {
        await useProject.getState().seek(2_000);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(400);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).not.toHaveBeenCalled();
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

});

describe("App 内置音画同步播放器", () => {
  const video: VideoMetaDto = {
    path: "/videos/ep1.mkv",
    width: 1920,
    height: 1080,
    duration_ms: 60_000,
    fps: 24,
    subtitle_streams: [],
  };
  const directSession: PrepareVideoPlaybackResponse = {
    media_id: "media-direct",
    url: "http://127.0.0.1:1420/playback/direct.mp4",
    mode: "direct",
    seekable: true,
    stream_start_ms: 0,
    duration_ms: 60_000,
  };
  const remuxSession: PrepareVideoPlaybackResponse = {
    media_id: "media-remux",
    url: "http://127.0.0.1:1420/playback/remux.mp4",
    mode: "remux",
    seekable: false,
    stream_start_ms: 0,
    duration_ms: 60_000,
  };

  function emptyRoiResponse(
    patch: Partial<AutoDetectRoiResponse> = {},
  ): AutoDetectRoiResponse {
    return {
      regions: [],
      bands: [],
      samples: [],
      sampled_frames: 1,
      hit_frames: 0,
      low_confidence: false,
      backend: "tract",
      elapsed_ms: 10,
      fallback_hint: null,
      ...patch,
    };
  }

  function deferred<T>() {
    let resolve!: (value: T) => void;
    let reject!: (reason?: unknown) => void;
    const promise = new Promise<T>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject };
  }

  let playMock: ReturnType<typeof vi.fn>;
  let pauseMock: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(ipc.isTauriRuntime).mockReturnValue(false);
    windowMocks.onCloseRequested.mockResolvedValue(() => {});
    windowMocks.close.mockResolvedValue(undefined);
    windowMocks.destroy.mockResolvedValue(undefined);
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn().mockReturnValue({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }),
    });
    vi.mocked(events.subscribeTaskEvents).mockResolvedValue(() => {});
    vi.mocked(ipc.getMcpStatus).mockResolvedValue(mcpStatus({ state: "disabled" }));
    vi.mocked(events.subscribeMcpStatus).mockResolvedValue(() => {});
    vi.mocked(ipc.listTasks).mockResolvedValue([]);
    vi.mocked(ipc.listResumableTasks).mockResolvedValue([]);
    vi.mocked(ipc.loadSettings).mockImplementation(async () => useSettings.getState().settings);
    vi.mocked(ipc.extractPreview)
      .mockReset()
      .mockResolvedValue({
        jpeg_base64: "frame",
        width: 1920,
        height: 1080,
        time_ms: 0,
      });
    vi.mocked(ipc.detectFrameRois).mockReset().mockResolvedValue(emptyRoiResponse());
    vi.mocked(ipc.prepareVideoPlayback).mockReset().mockResolvedValue(directSession);
    vi.mocked(ipc.stopVideoPlayback).mockReset().mockResolvedValue(undefined);

    playMock = vi.fn().mockResolvedValue(undefined);
    pauseMock = vi.fn();
    Object.defineProperty(HTMLMediaElement.prototype, "play", {
      configurable: true,
      writable: true,
      value: playMock,
    });
    Object.defineProperty(HTMLMediaElement.prototype, "pause", {
      configurable: true,
      writable: true,
      value: pauseMock,
    });

    useToastStore.setState({ items: [] });
    useProject.setState(
      {
        ...useProject.getInitialState(),
        videos: [video],
        video,
        timeMs: 0,
        preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 },
      },
      true,
    );
    useProof.setState(useProof.getInitialState(), true);
    useQueue.setState({ tasks: [], selectedId: undefined, busy: false });
    useSettings.setState({
      settings: DEFAULT_SETTINGS,
      loaded: true,
      loadFailed: false,
      saving: false,
      error: undefined,
    });
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it("点击播放触发 prepareVideoPlayback 并进入播放态，timeupdate 更新 timeMs 且不探测；暂停同步精调帧", async () => {
    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() =>
      expect(ipc.prepareVideoPlayback).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        start_ms: 0,
        force_transcode: false,
      }),
    );
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    expect(videoEl).toHaveAttribute("src", directSession.url);
    expect(useProject.getState().isPlaying).toBe(true);
    expect(useProject.getState().playbackSession?.media_id).toBe("media-direct");

    fireEvent.loadedMetadata(videoEl);
    await waitFor(() => expect(playMock).toHaveBeenCalledTimes(1));

    videoEl.currentTime = 1.5;
    fireEvent.timeUpdate(videoEl);
    expect(useProject.getState().timeMs).toBe(1500);
    expect(ipc.extractPreview).not.toHaveBeenCalled();
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 250));
    });
    expect(ipc.detectFrameRois).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "暂停" }));
    expect(useProject.getState().isPlaying).toBe(false);
    expect(pauseMock).toHaveBeenCalled();
    expect(useProject.getState().timeMs).toBe(1500);
    await waitFor(() =>
      expect(ipc.extractPreview).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 1500,
        max_width: 1280,
      }),
    );
  });

  it("播放期间画面字幕对照与右侧高亮随播放时间切换，不被旧 viewerIndex 钉死", async () => {
    useProof.setState({
      docGen: 1,
      filePath: "/videos/ep1.srt",
      videoPath: "/videos/ep1.mkv",
      cues: [
        { index: 1, start_ms: 0, end_ms: 1000, text: "第一句" },
        { index: 2, start_ms: 2000, end_ms: 3000, text: "第二句" },
      ],
      comparisonEnabled: true,
      viewerIndex: 1,
    });
    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    await waitFor(() => expect(useProject.getState().isPlaying).toBe(true));
    fireEvent.loadedMetadata(videoEl);

    videoEl.currentTime = 0.5;
    fireEvent.timeUpdate(videoEl);
    expect(screen.getByRole("note", { name: "框1 字幕对照" })).toHaveTextContent("第一句");
    expect(
      screen.getByRole("button", { name: "第 1 条字幕" }).closest("li"),
    ).toHaveAttribute("data-playing-active", "true");
    expect(
      screen.getByRole("button", { name: "第 2 条字幕" }).closest("li"),
    ).not.toHaveAttribute("data-playing-active", "true");

    videoEl.currentTime = 2.5;
    fireEvent.timeUpdate(videoEl);
    const overlay = screen.getByRole("note", { name: "框1 字幕对照" });
    expect(overlay).toHaveTextContent("第二句");
    expect(overlay).not.toHaveTextContent("第一句");
    expect(
      screen.getByRole("button", { name: "第 1 条字幕" }).closest("li"),
    ).not.toHaveAttribute("data-playing-active", "true");
    expect(
      screen.getByRole("button", { name: "第 2 条字幕" }).closest("li"),
    ).toHaveAttribute("data-playing-active", "true");
    expect(useProof.getState().viewerIndex).toBe(1);
  });

  it("暂停态拖动时间轴后字幕对照只显示当前时刻命中的字幕，不叠加旧选中字幕", () => {
    const longVideo: VideoMetaDto = { ...video, duration_ms: 120_000 };
    useProject.setState({
      videos: [longVideo],
      video: longVideo,
      timeMs: 21_600,
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 21_600 },
    });
    useProof.setState({
      docGen: 1,
      filePath: "/videos/ep1.srt",
      videoPath: "/videos/ep1.mkv",
      cues: [
        { index: 6, start_ms: 21_000, end_ms: 22_000, text: "云玄宸" },
        {
          index: 49,
          start_ms: 108_000,
          end_ms: 110_000,
          text: "糯糯会把师兄们都带回来的",
        },
      ],
      comparisonEnabled: true,
      viewerIndex: 6,
    });

    render(<App />);
    expect(useProject.getState().isPlaying).toBe(false);
    expect(screen.getByRole("note", { name: "框1 字幕对照" })).toHaveTextContent("云玄宸");

    // 暂停态拖动时间轴到 #49：仅显示当前时刻命中的 #49，不叠加旧选中的 #6。
    const scrubber = screen.getByLabelText("时间轴");
    fireEvent.change(scrubber, { target: { value: "108000" } });
    expect(useProject.getState().timeMs).toBe(108_000);
    const overlay = screen.getByRole("note", { name: "框1 字幕对照" });
    expect(overlay).toHaveTextContent("糯糯会把师兄们都带回来的");
    expect(overlay).not.toHaveTextContent("云玄宸");

    // 拖到无字幕间隙：不残留旧选中的 #6。
    fireEvent.change(scrubber, { target: { value: "50000" } });
    expect(useProject.getState().timeMs).toBe(50_000);
    expect(screen.queryByRole("note", { name: "框1 字幕对照" })).not.toBeInTheDocument();
  });

  it("播放中 direct 模式拖动时间轴直接更新 video.currentTime 与 timeMs，remux 模式按新 start_ms 重启流", async () => {
    vi.mocked(ipc.prepareVideoPlayback)
      .mockResolvedValueOnce(directSession)
      .mockResolvedValueOnce({ ...remuxSession, stream_start_ms: 20_000 });
    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1));
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    fireEvent.loadedMetadata(videoEl);
    vi.mocked(ipc.extractPreview).mockClear();
    vi.mocked(ipc.stopVideoPlayback).mockClear();

    const scrubber = screen.getByLabelText("时间轴");
    fireEvent.change(scrubber, { target: { value: "12000" } });
    expect(videoEl.currentTime).toBe(12);
    expect(useProject.getState().timeMs).toBe(12_000);
    expect(useProject.getState().isPlaying).toBe(true);
    expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1);
    expect(ipc.extractPreview).not.toHaveBeenCalled();
    expect(ipc.stopVideoPlayback).not.toHaveBeenCalled();

    act(() => {
      useProject.setState({
        playbackSession: { ...remuxSession, stream_start_ms: 12_000 },
      });
    });
    fireEvent.change(scrubber, { target: { value: "20000" } });
    await waitFor(() =>
      expect(ipc.prepareVideoPlayback).toHaveBeenLastCalledWith({
        path: "/videos/ep1.mkv",
        start_ms: 20_000,
        force_transcode: false,
      }),
    );
    await waitFor(() => expect(useProject.getState().timeMs).toBe(20_000));
    expect(useProject.getState().playbackSession?.media_id).toBe("media-remux");
    expect(useProject.getState().isPlaying).toBe(true);
  });

  it("全局 Space 切换播放/暂停，输入框内按 Space 不触发播放", async () => {
    render(<App />);
    fireEvent.keyDown(document.body, { key: " ", code: "Space" });
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(useProject.getState().isPlaying).toBe(true));
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    fireEvent.loadedMetadata(videoEl);

    fireEvent.keyDown(document.body, { key: " ", code: "Space" });
    expect(useProject.getState().isPlaying).toBe(false);
    expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1);

    const volumeInput = screen.getByLabelText("音量");
    volumeInput.focus();
    fireEvent.keyDown(volumeInput, { key: " ", code: "Space" });
    await act(async () => {
      await Promise.resolve();
    });
    expect(useProject.getState().isPlaying).toBe(false);
    expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1);
  });

  it("<video> error 自动尝试一次 force_transcode 兜底，再次失败回退抽帧并提示 toast", async () => {
    const transcodeSession: PrepareVideoPlaybackResponse = {
      media_id: "media-transcode",
      url: "http://127.0.0.1:1420/playback/transcode.mp4",
      mode: "transcode",
      seekable: false,
      stream_start_ms: 0,
      duration_ms: 60_000,
    };
    vi.mocked(ipc.prepareVideoPlayback)
      .mockResolvedValueOnce(directSession)
      .mockResolvedValueOnce(transcodeSession);
    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1));
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    fireEvent.loadedMetadata(videoEl);

    fireEvent.error(videoEl);
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(2));
    expect(ipc.prepareVideoPlayback).toHaveBeenLastCalledWith({
      path: "/videos/ep1.mkv",
      start_ms: 0,
      force_transcode: true,
    });
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.mode).toBe("transcode"),
    );
    fireEvent.error(screen.getByTestId("preview-video"));
    expect(useProject.getState().isPlaying).toBe(false);
    expect(useProject.getState().playbackSession).toBeNull();
    expect(useProject.getState().preview).toEqual({
      jpeg_base64: "frame",
      width: 1920,
      height: 1080,
      time_ms: 0,
    });
    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "当前视频播放失败，已保留抽帧预览"),
    ).toBe(true);
    expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(2);
    expect(screen.getByAltText("视频预览帧")).toBeInTheDocument();
  });

  it("High1 反例1：同路径重选视频会使在途 prepare 失效并停止迟到 media_id", async () => {
    const pending = deferred<PrepareVideoPlaybackResponse>();
    vi.mocked(ipc.prepareVideoPlayback).mockImplementationOnce(() => pending.promise);
    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1));

    const pendingList = screen.getByRole("region", { name: "待开始视频" });
    fireEvent.click(within(pendingList).getByTitle("/videos/ep1.mkv"));
    await waitFor(() => expect(useProject.getState().timeMs).toBe(6000));

    pending.resolve({ ...directSession, media_id: "media-old" });
    await waitFor(() =>
      expect(ipc.stopVideoPlayback).toHaveBeenCalledWith({ media_id: "media-old" }),
    );
    expect(useProject.getState().timeMs).toBe(6000);
    expect(useProject.getState().isPlaying).toBe(false);
    expect(useProject.getState().playbackLoading).toBe(false);
    expect(useProject.getState().playbackSession).toBeNull();
  });

  it("High1 反例2：卸载重挂载后旧 prepare 迟到成功只停止旧 media_id 且新会话可启动", async () => {
    const old = deferred<PrepareVideoPlaybackResponse>();
    const newSession = {
      ...directSession,
      media_id: "media-new",
      url: "http://127.0.0.1:1420/playback/new.mp4",
    };
    vi.mocked(ipc.prepareVideoPlayback)
      .mockImplementationOnce(() => old.promise)
      .mockResolvedValueOnce(newSession);

    const first = render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1));
    expect(useProject.getState().playbackLoading).toBe(true);

    first.unmount();
    expect(useProject.getState().playbackLoading).toBe(false);

    render(<App />);
    const playButton = screen.getByRole("button", { name: "播放" });
    expect(playButton).toBeEnabled();
    fireEvent.click(playButton);
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(2));
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-new"),
    );
    expect(useProject.getState().isPlaying).toBe(true);

    old.resolve({ ...directSession, media_id: "media-old" });
    await waitFor(() =>
      expect(ipc.stopVideoPlayback).toHaveBeenCalledWith({ media_id: "media-old" }),
    );
    expect(useProject.getState().playbackSession?.media_id).toBe("media-new");
    expect(useProject.getState().isPlaying).toBe(true);
  });

  it("High1 反例2：卸载重挂载后旧 prepare 迟到失败不污染新状态也不弹提示", async () => {
    const old = deferred<PrepareVideoPlaybackResponse>();
    const newSession = {
      ...directSession,
      media_id: "media-new",
      url: "http://127.0.0.1:1420/playback/new.mp4",
    };
    vi.mocked(ipc.prepareVideoPlayback)
      .mockImplementationOnce(() => old.promise)
      .mockResolvedValueOnce(newSession);

    const first = render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1));
    first.unmount();
    expect(useProject.getState().playbackLoading).toBe(false);

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(2));
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-new"),
    );
    expect(useProject.getState().isPlaying).toBe(true);
    useToastStore.setState({ items: [] });

    old.reject(new Error("late prepare failure"));
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(useProject.getState().playbackSession?.media_id).toBe("media-new");
    expect(useProject.getState().isPlaying).toBe(true);
    expect(useProject.getState().playbackError).toBeNull();
    expect(useToastStore.getState().items).toHaveLength(0);
  });

  it("High2 反例1：loadedmetadata 后 play() 拒绝恢复暂停态并给出失败反馈且可重试", async () => {
    playMock.mockRejectedValueOnce(
      Object.assign(new Error("play blocked"), { name: "NotAllowedError" }),
    );
    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    await waitFor(() => expect(useProject.getState().isPlaying).toBe(true));

    fireEvent.loadedMetadata(videoEl);
    await waitFor(() => expect(useProject.getState().isPlaying).toBe(false));
    const playButton = screen.getByRole("button", { name: "播放" });
    expect(playButton).toBeEnabled();
    expect(useProject.getState().playbackError).toBe("play blocked");
    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "无法开始播放，请点击播放重试"),
    ).toBe(true);

    playMock.mockResolvedValueOnce(undefined);
    fireEvent.click(playButton);
    await waitFor(() => expect(useProject.getState().isPlaying).toBe(true));
    expect(playMock).toHaveBeenCalledTimes(2);
  });

  it("High2 反例1：direct 恢复播放时 play() 拒绝恢复暂停态并保持会话可重试", async () => {
    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    await waitFor(() => expect(useProject.getState().isPlaying).toBe(true));
    fireEvent.loadedMetadata(videoEl);
    await waitFor(() => expect(playMock).toHaveBeenCalledTimes(1));

    fireEvent.click(screen.getByRole("button", { name: "暂停" }));
    expect(useProject.getState().isPlaying).toBe(false);
    expect(useProject.getState().playbackSession?.media_id).toBe("media-direct");
    playMock.mockClear();
    playMock.mockRejectedValueOnce(
      Object.assign(new Error("resume blocked"), { name: "NotAllowedError" }),
    );

    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() => expect(useProject.getState().playbackError).toBe("resume blocked"));
    expect(useProject.getState().isPlaying).toBe(false);
    expect(useProject.getState().playbackSession?.media_id).toBe("media-direct");
    expect(screen.getByRole("button", { name: "播放" })).toBeEnabled();
    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "无法开始播放，请点击播放重试"),
    ).toBe(true);

    playMock.mockResolvedValueOnce(undefined);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() => expect(useProject.getState().isPlaying).toBe(true));
    expect(playMock).toHaveBeenCalledTimes(2);
  });

  it("High2 反例2：旧会话挂起的 play() 迟到拒绝不覆盖新会话状态也不弹旧提示", async () => {
    const stalePlay = deferred<void>();
    playMock
      .mockImplementationOnce(() => stalePlay.promise)
      .mockResolvedValue(undefined);
    const videoB = { ...video, path: "/videos/ep2.mkv" };
    const sessionA = {
      ...directSession,
      media_id: "media-a",
      url: "http://127.0.0.1:1420/playback/a.mp4",
    };
    const sessionB = {
      ...directSession,
      media_id: "media-b",
      url: "http://127.0.0.1:1420/playback/b.mp4",
    };
    useProject.setState({ videos: [video, videoB], video, timeMs: 0 });
    vi.mocked(ipc.prepareVideoPlayback)
      .mockResolvedValueOnce(sessionA)
      .mockResolvedValueOnce(sessionB);

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1));
    const videoAEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-a"),
    );
    fireEvent.loadedMetadata(videoAEl);
    await waitFor(() => expect(playMock).toHaveBeenCalledTimes(1));

    fireEvent.click(screen.getByTitle("/videos/ep2.mkv"));
    await waitFor(() => expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv"));
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(2));
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-b"),
    );
    const videoBEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    fireEvent.loadedMetadata(videoBEl);
    await waitFor(() => expect(playMock).toHaveBeenCalledTimes(2));
    expect(useProject.getState().isPlaying).toBe(true);
    useToastStore.setState({ items: [] });

    stalePlay.reject(Object.assign(new Error("old blocked"), { name: "NotAllowedError" }));
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv");
    expect(useProject.getState().playbackSession?.media_id).toBe("media-b");
    expect(useProject.getState().isPlaying).toBe(true);
    expect(useProject.getState().playbackError).toBeNull();
    expect(useToastStore.getState().items).toHaveLength(0);
  });

  it("High2 反例3：同路径重定位准备中旧会话 loadedmetadata 迟到 play() 拒绝不误伤新会话", async () => {
    const pendingB = deferred<PrepareVideoPlaybackResponse>();
    const sessionB: PrepareVideoPlaybackResponse = {
      ...remuxSession,
      media_id: "media-remux-b",
      url: "http://127.0.0.1:1420/playback/remux-b.mp4",
      stream_start_ms: 12_000,
    };
    vi.mocked(ipc.prepareVideoPlayback)
      .mockResolvedValueOnce(remuxSession)
      .mockImplementationOnce(() => pendingB.promise);

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-remux"),
    );
    await waitFor(() => expect(useProject.getState().playbackLoading).toBe(false));
    expect(useProject.getState().isPlaying).toBe(true);
    const oldVideoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    expect(oldVideoEl.getAttribute("src")).toBe(remuxSession.url);

    const scrubber = screen.getByLabelText("时间轴");
    fireEvent.change(scrubber, { target: { value: "12000" } });
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(2));
    expect(useProject.getState().playbackLoading).toBe(true);

    playMock.mockRejectedValueOnce(
      Object.assign(new Error("old metadata blocked"), { name: "NotAllowedError" }),
    );
    fireEvent.loadedMetadata(oldVideoEl);
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(playMock).not.toHaveBeenCalled();

    pendingB.resolve(sessionB);
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-remux-b"),
    );
    await waitFor(() => expect(useProject.getState().playbackLoading).toBe(false));
    expect(useProject.getState().isPlaying).toBe(true);
    expect(ipc.stopVideoPlayback).not.toHaveBeenCalledWith({ media_id: sessionB.media_id });

    const newVideoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    expect(newVideoEl.getAttribute("src")).toBe(sessionB.url);
    playMock.mockReset().mockResolvedValue(undefined);
    fireEvent.loadedMetadata(newVideoEl);
    await waitFor(() => expect(playMock).toHaveBeenCalledTimes(1));
    expect(useProject.getState().isPlaying).toBe(true);
    expect(ipc.stopVideoPlayback).not.toHaveBeenCalledWith({ media_id: sessionB.media_id });
  });

  it("High3 反例1：direct 报错后的旧源 error 不打断准备中的强制转码", async () => {
    const transcode = deferred<PrepareVideoPlaybackResponse>();
    const transcodeSession: PrepareVideoPlaybackResponse = {
      media_id: "media-transcode",
      url: "http://127.0.0.1:1420/playback/transcode.mp4",
      mode: "transcode",
      seekable: false,
      stream_start_ms: 0,
      duration_ms: 60_000,
    };
    vi.mocked(ipc.prepareVideoPlayback)
      .mockResolvedValueOnce(directSession)
      .mockImplementationOnce(() => transcode.promise);

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-direct"),
    );

    fireEvent.error(videoEl);
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(2));
    expect(useProject.getState().playbackLoading).toBe(true);

    fireEvent.error(videoEl);
    await act(async () => {
      await Promise.resolve();
    });
    expect(useProject.getState().playbackLoading).toBe(true);
    expect(useProject.getState().playbackSession?.media_id).toBe("media-direct");
    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "当前视频播放失败，已保留抽帧预览"),
    ).toBe(false);
    expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(2);

    transcode.resolve(transcodeSession);
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.mode).toBe("transcode"),
    );
    expect(useProject.getState().isPlaying).toBe(true);
    expect(useProject.getState().playbackLoading).toBe(false);
    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "当前视频播放失败，已保留抽帧预览"),
    ).toBe(false);
  });

  it("High3 反例2：转码会话报错停止对应 media_id 并恢复抽帧，再次手动播放可重新兜底一次", async () => {
    const direct2 = {
      ...directSession,
      media_id: "media-direct-2",
      url: "http://127.0.0.1:1420/playback/direct2.mp4",
    };
    const transcode1: PrepareVideoPlaybackResponse = {
      media_id: "media-transcode-1",
      url: "http://127.0.0.1:1420/playback/transcode1.mp4",
      mode: "transcode",
      seekable: false,
      stream_start_ms: 0,
      duration_ms: 60_000,
    };
    const transcode2: PrepareVideoPlaybackResponse = {
      ...transcode1,
      media_id: "media-transcode-2",
      url: "http://127.0.0.1:1420/playback/transcode2.mp4",
    };
    vi.mocked(ipc.prepareVideoPlayback)
      .mockResolvedValueOnce(directSession)
      .mockResolvedValueOnce(transcode1)
      .mockResolvedValueOnce(direct2)
      .mockResolvedValueOnce(transcode2);

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    const firstVideo = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-direct"),
    );
    fireEvent.loadedMetadata(firstVideo);

    fireEvent.error(firstVideo);
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-transcode-1"),
    );
    await waitFor(() => expect(useProject.getState().playbackLoading).toBe(false));
    vi.mocked(ipc.stopVideoPlayback).mockClear();
    vi.mocked(ipc.extractPreview).mockClear();

    fireEvent.error(screen.getByTestId("preview-video"));
    await waitFor(() =>
      expect(ipc.stopVideoPlayback).toHaveBeenCalledWith({ media_id: "media-transcode-1" }),
    );
    expect(useProject.getState().isPlaying).toBe(false);
    expect(useProject.getState().playbackSession).toBeNull();
    expect(useProject.getState().playbackLoading).toBe(false);
    await waitFor(() =>
      expect(ipc.extractPreview).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 0,
        max_width: 1280,
      }),
    );

    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(3));
    expect(ipc.prepareVideoPlayback).toHaveBeenLastCalledWith({
      path: "/videos/ep1.mkv",
      start_ms: 0,
      force_transcode: false,
    });
    const secondVideo = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-direct-2"),
    );
    fireEvent.loadedMetadata(secondVideo);
    fireEvent.error(secondVideo);
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(4));
    expect(ipc.prepareVideoPlayback).toHaveBeenLastCalledWith({
      path: "/videos/ep1.mkv",
      start_ms: 0,
      force_transcode: true,
    });
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-transcode-2"),
    );

    // 同一轮手动播放最多自动兜底一次。
    fireEvent.error(screen.getByTestId("preview-video"));
    await waitFor(() => expect(useProject.getState().playbackSession).toBeNull());
    expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(4);
  });

  it("High3 反例2：强制转码准备失败时停止旧 direct media_id 并恢复抽帧", async () => {
    vi.mocked(ipc.prepareVideoPlayback)
      .mockResolvedValueOnce(directSession)
      .mockRejectedValueOnce(new Error("force transcode failed"));

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    await waitFor(() =>
      expect(useProject.getState().playbackSession?.media_id).toBe("media-direct"),
    );
    vi.mocked(ipc.stopVideoPlayback).mockClear();
    vi.mocked(ipc.extractPreview).mockClear();

    fireEvent.error(videoEl);
    await waitFor(() =>
      expect(ipc.stopVideoPlayback).toHaveBeenCalledWith({ media_id: "media-direct" }),
    );
    expect(useProject.getState().isPlaying).toBe(false);
    expect(useProject.getState().playbackSession).toBeNull();
    expect(useProject.getState().playbackLoading).toBe(false);
    await waitFor(() =>
      expect(ipc.extractPreview).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 0,
        max_width: 1280,
      }),
    );
    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "当前视频播放失败，已保留抽帧预览"),
    ).toBe(true);
  });

  it("Medium1 反例1：播放视频 B 而字幕绑定视频 A 时不高亮 A 的字幕行", async () => {
    const videoA = { ...video, path: "/videos/ep1.mkv" };
    const videoB = { ...video, path: "/videos/ep2.mkv" };
    useProject.setState({
      videos: [videoA, videoB],
      video: videoB,
      timeMs: 0,
      playbackSession: null,
    });
    useProof.setState({
      docGen: 1,
      filePath: "/videos/ep1.srt",
      videoPath: videoA.path,
      cues: [
        { index: 1, start_ms: 0, end_ms: 1000, text: "第一句" },
        { index: 2, start_ms: 2000, end_ms: 3000, text: "第二句" },
      ],
      comparisonEnabled: true,
      viewerIndex: 1,
    });

    render(<App />);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "第 2 条字幕" })).toBeInTheDocument(),
    );
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    await waitFor(() => expect(useProject.getState().isPlaying).toBe(true));
    fireEvent.loadedMetadata(videoEl);

    videoEl.currentTime = 2.5;
    fireEvent.timeUpdate(videoEl);
    expect(useProject.getState().timeMs).toBe(2500);
    expect(
      screen.getByRole("button", { name: "第 1 条字幕" }).closest("li"),
    ).not.toHaveAttribute("data-playing-active");
    expect(
      screen.getByRole("button", { name: "第 2 条字幕" }).closest("li"),
    ).not.toHaveAttribute("data-playing-active");
    expect(useProof.getState().viewerIndex).toBe(1);
  });

  it("Medium1 反例2：播放推进仅更新第 2 条高亮，不提交第 1 条未保存草稿也不改 viewerIndex", async () => {
    useProof.setState({
      docGen: 1,
      filePath: "/videos/ep1.srt",
      videoPath: video.path,
      cues: [
        { index: 1, start_ms: 0, end_ms: 1000, text: "第一句" },
        { index: 2, start_ms: 2000, end_ms: 3000, text: "第二句" },
      ],
      comparisonEnabled: true,
      viewerIndex: 1,
    });

    render(<App />);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "第 2 条字幕" })).toBeInTheDocument(),
    );
    fireEvent.click(screen.getByRole("button", { name: "播放" }));
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    await waitFor(() => expect(useProject.getState().isPlaying).toBe(true));
    fireEvent.loadedMetadata(videoEl);

    fireEvent.doubleClick(screen.getByRole("button", { name: "第 1 条字幕" }));
    const editor = screen.getByLabelText("编辑第 1 条字幕");
    fireEvent.change(editor, { target: { value: "未提交草稿" } });
    expect(useProof.getState().inlineEditing).toBe(true);

    videoEl.currentTime = 2.5;
    fireEvent.timeUpdate(videoEl);
    expect(useProject.getState().timeMs).toBe(2500);
    expect(
      screen.getByRole("button", { name: "第 2 条字幕" }).closest("li"),
    ).toHaveAttribute("data-playing-active", "true");
    expect(screen.getByLabelText("编辑第 1 条字幕")).toHaveValue("未提交草稿");
    expect(useProof.getState().viewerIndex).toBe(1);
    expect(useProof.getState().cues[0].text).toBe("第一句");
  });

  it("Medium2 反例：聚焦主滑块时重复 Space 不重复切换，新的普通 Space 只暂停一次", async () => {
    render(<App />);
    const scrubber = screen.getByLabelText("时间轴");
    scrubber.focus();
    fireEvent.keyDown(scrubber, { key: " ", code: "Space" });
    await waitFor(() => expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(useProject.getState().isPlaying).toBe(true));
    const videoEl = (await screen.findByTestId("preview-video")) as HTMLVideoElement;
    fireEvent.loadedMetadata(videoEl);

    fireEvent.keyDown(scrubber, { key: " ", code: "Space", repeat: true });
    fireEvent.keyDown(scrubber, { key: " ", code: "Space", repeat: true });
    expect(useProject.getState().isPlaying).toBe(true);
    expect(pauseMock).not.toHaveBeenCalled();
    expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1);

    fireEvent.keyDown(scrubber, { key: " ", code: "Space" });
    await waitFor(() => expect(useProject.getState().isPlaying).toBe(false));
    expect(pauseMock).toHaveBeenCalledTimes(1);
    expect(ipc.prepareVideoPlayback).toHaveBeenCalledTimes(1);
  });
});
