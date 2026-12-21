import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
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
    listResumableTasks: vi.fn().mockResolvedValue([]),
    listLogs: vi.fn().mockResolvedValue([]),
    loadSettings: vi.fn().mockResolvedValue(undefined),
    saveSettings: vi.fn(async (s) => s),
    listTasks: vi.fn().mockResolvedValue([]),
    startTask: vi.fn().mockResolvedValue([]),
    probeVideo: vi.fn(),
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
}));

import * as ipc from "./ipc/commands";
import * as events from "./ipc/events";
import type {
  AnalyzeSubtitleAnchorsResult,
  AutoDetectRoiResponse,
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
    useQueue.setState({ tasks: [doneTask()], selectedId: undefined, busy: false });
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

  it("画布上方显示区域设置栏，技术元数据收进视频信息徽章，可在像素级改框", () => {
    render(<App />);

    expect(screen.getByRole("region", { name: "区域设置" })).toBeInTheDocument();
    expect(screen.getByText("底部双语区")).toBeInTheDocument();
    expect(screen.getByText("底部单行")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "重置" })).toBeInTheDocument();

    // 技术参数不再平铺在底部，而是收进一个可悬停的「视频信息」徽章。
    expect(screen.getByText("视频信息")).toBeInTheDocument();

    // 1920 宽视频中把当前选中框宽度微调到 480px → 归一化 w = 0.25。
    const widthInput = screen.getByLabelText("框1 宽 (px)");
    fireEvent.change(widthInput, { target: { value: "480" } });
    fireEvent.blur(widthInput);
    expect(useProject.getState().roi.w).toBeCloseTo(0.25);
  });

  it("存在 3 个有效框时点击重置：全部框清空、画布无框且 X/Y/宽/高归零", () => {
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
    fireEvent.click(screen.getByRole("button", { name: "重置" }));

    const state = useProject.getState();
    expect(state.regions.filter((region) => hasRoi(region.roi))).toHaveLength(0);
    expect(state.regions).toHaveLength(1);
    expect(state.regions[0].slot).toBe(1);
    expect(state.regions[0].roi).toEqual({ x: 0, y: 0, w: 0, h: 0 });
    expect(state.activeRegionId).toBe(state.regions[0].id);
    expect(state.roi).toEqual({ x: 0, y: 0, w: 0, h: 0 });

    expect(screen.queryAllByRole("group", { name: /字幕区域（框/ })).toHaveLength(0);
    expect(screen.queryByRole("button", { name: "框2" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "框3" })).not.toBeInTheDocument();
    expect(screen.getByLabelText("框1 X (px)")).toHaveValue(0);
    expect(screen.getByLabelText("框1 Y (px)")).toHaveValue(0);
    expect(screen.getByLabelText("框1 宽 (px)")).toHaveValue(0);
    expect(screen.getByLabelText("框1 高 (px)")).toHaveValue(0);
  });

  it("自动框选成功后替换当前 regions 并选中首个区域", async () => {
    vi.mocked(ipc.autoDetectRoi).mockResolvedValue({
      regions: [
        {
          id: "auto-1",
          slot: 1,
          roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 },
          language: "zh",
          detectedLanguage: "zh",
          alignment: "an2",
          wrap: { prefix: "", suffix: "" },
          origin: "auto",
        },
        {
          id: "auto-2",
          slot: 2,
          roi: { x: 0.1, y: 0.08, w: 0.8, h: 0.1 },
          language: "en",
          alignment: "an8",
          wrap: { prefix: "", suffix: "" },
          origin: "auto",
        },
      ],
      bands: [],
      samples: [],
      sampled_frames: 12,
      hit_frames: 10,
      low_confidence: false,
      backend: "tract",
      elapsed_ms: 50,
      fallback_hint: null,
    });
    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "全片自动框选" }));

    await waitFor(() =>
      expect(ipc.autoDetectRoi).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        mode: "auto",
      }),
    );
    await waitFor(() => expect(useProject.getState().regions).toHaveLength(2));
    expect(useProject.getState().regions.map((r) => r.id)).toEqual(["auto-1", "auto-2"]);
    expect(useProject.getState().activeRegionId).toBe("auto-1");
  });

  it("自动框选返回 fallback_hint 或空框时展示提示且不阻塞手动框选", async () => {
    vi.mocked(ipc.autoDetectRoi).mockResolvedValue({
      regions: [],
      bands: [],
      samples: [],
      sampled_frames: 8,
      hit_frames: 0,
      low_confidence: true,
      backend: "tract",
      elapsed_ms: 30,
      fallback_hint: "未检测到字幕区，请手动框选",
    });
    render(<App />);
    const before = useProject.getState().regions;

    fireEvent.click(screen.getByRole("button", { name: "全片自动框选" }));

    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some(
            (item) =>
              item.message === "自动框选未完成" &&
              item.details === "未检测到字幕区，请手动框选",
          ),
      ).toBe(true),
    );
    expect(useProject.getState().regions).toEqual(before);
  });

  it("zh 模式下全片自动框选与补框当前帧透传 mode 并对 0 框给出明确提示", async () => {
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
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 5_000 },
      timeMs: 5_000,
    });
    const emptyResponse = {
      regions: [],
      bands: [],
      samples: [],
      sampled_frames: 4,
      hit_frames: 0,
      low_confidence: true,
      backend: "tract",
      elapsed_ms: 12,
      fallback_hint: "未检测到字幕区，请手动框选",
    };
    vi.mocked(ipc.autoDetectRoi).mockResolvedValue(emptyResponse);
    vi.mocked(ipc.detectFrameRois).mockResolvedValue(emptyResponse);
    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "全片自动框选" }));
    await waitFor(() =>
      expect(ipc.autoDetectRoi).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        mode: "zh",
      }),
    );
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some(
            (item) =>
              item.message === "自动框选未检测到符合当前识别模式的字幕区" &&
              item.details?.includes("仅中文") &&
              item.details?.includes("切换识别模式") &&
              item.details?.includes("手动框选"),
          ),
      ).toBe(true),
    );

    fireEvent.click(screen.getByRole("button", { name: "+ 补框当前帧" }));
    await waitFor(() =>
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 5_000,
        mode: "zh",
      }),
    );
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some(
            (item) =>
              item.message === "框选当前帧未检测到符合当前识别模式的字幕框" &&
              item.details?.includes("仅中文") &&
              item.details?.includes("切换识别模式") &&
              item.details?.includes("手动框选"),
          ),
      ).toBe(true),
    );
  });

  it("en 模式下成功框选会透传 mode 并在 toast 标出已按仅外文过滤", async () => {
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
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 8_000 },
      timeMs: 8_000,
    });
    vi.mocked(ipc.autoDetectRoi).mockResolvedValue({
      regions: [
        createRegion({
          slot: 1,
          roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 },
          language: "en",
          detectedLanguage: "en",
          alignment: "an2",
          wrap: { prefix: "", suffix: "" },
          origin: "auto",
        }),
      ],
      bands: [],
      samples: [],
      sampled_frames: 4,
      hit_frames: 4,
      low_confidence: false,
      backend: "tract",
      elapsed_ms: 15,
      fallback_hint: null,
    });
    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "全片自动框选" }));
    await waitFor(() =>
      expect(ipc.autoDetectRoi).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        mode: "en",
      }),
    );
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some((item) => item.message === "自动框选完成：1 个字幕框（已按「仅外文」过滤）"),
      ).toBe(true),
    );
  });

  it("预估成本药丸位于开始提取附近，并随添加第二个框实时刷新", () => {
    render(<App />);

    // 600s × 2fps × 75% 去重 / 每批 8 行 = 113 批（多框区翻倍为 226 批）。
    expect(screen.getByText(/本集预计约 113 批/)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /添加框/ }));
    expect(useProject.getState().regions).toHaveLength(2);
    expect(screen.getByText(/本集预计约 226 批/)).toBeInTheDocument();

    // 开始提取按钮仍在成本药丸右侧，二者同处顶部工具栏。
    expect(screen.getByRole("button", { name: /开始提取/ })).toBeInTheDocument();
  });

  it("框选当前帧调用 detect_frame_rois，按 IoU 去重并追加新框到 regions", async () => {
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 12_500 },
      timeMs: 12_500,
    });
    const existing = useProject.getState().regions[0];
    vi.mocked(ipc.detectFrameRois).mockResolvedValue({
      regions: [
        createRegion({
          slot: 1,
          roi: { ...existing.roi },
          language: "zh",
          detectedLanguage: "zh",
          alignment: "an2",
          wrap: { prefix: "", suffix: "" },
          origin: "auto",
        }),
        createRegion({
          slot: 2,
          roi: { x: 0.1, y: 0.05, w: 0.8, h: 0.1 },
          language: "en",
          detectedLanguage: "en",
          alignment: "an8",
          wrap: { prefix: "", suffix: "" },
          origin: "auto",
        }),
        createRegion({
          slot: 3,
          roi: { x: 0.1, y: 0.4, w: 0.8, h: 0.1 },
          language: "ja",
          detectedLanguage: "ja",
          alignment: "an5",
          wrap: { prefix: "", suffix: "" },
          origin: "auto",
        }),
      ],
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

    fireEvent.click(screen.getByRole("button", { name: "+ 补框当前帧" }));

    await waitFor(() =>
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 12_500,
        mode: "auto",
      }),
    );
    await waitFor(() => expect(useProject.getState().regions).toHaveLength(3));
    // 与已有框 IoU=1 的重复框被跳过，新框占用后续槽位。
    expect(useProject.getState().regions.map((region) => region.slot)).toEqual([1, 2, 3]);
    expect(
      useToastStore.getState().items.some((item) => item.message === "框选当前帧完成：新增 2 个字幕框"),
    ).toBe(true);
  });

  it("初始仅有 0×0 空占位框1 时，框选当前帧替换为有效框1/框2 并选中框1", async () => {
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
    vi.mocked(ipc.detectFrameRois).mockResolvedValue({
      regions: [
        createRegion({
          slot: 1,
          roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 },
          language: "zh",
          detectedLanguage: "zh",
          alignment: "an2",
          wrap: { prefix: "", suffix: "" },
          origin: "auto",
        }),
        createRegion({
          slot: 2,
          roi: { x: 0.1, y: 0.08, w: 0.8, h: 0.1 },
          language: "en",
          detectedLanguage: "en",
          alignment: "an8",
          wrap: { prefix: "", suffix: "" },
          origin: "auto",
        }),
      ],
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

    fireEvent.click(screen.getByRole("button", { name: "+ 补框当前帧" }));

    await waitFor(() => expect(useProject.getState().regions).toHaveLength(2));
    const state = useProject.getState();
    expect(state.regions.map((region) => region.slot)).toEqual([1, 2]);
    expect(state.regions.every((region) => hasRoi(region.roi))).toBe(true);
    expect(state.regions[0].roi).toEqual({ x: 0.1, y: 0.8, w: 0.8, h: 0.1 });
    expect(state.regions[1].roi).toEqual({ x: 0.1, y: 0.08, w: 0.8, h: 0.1 });
    expect(state.regions.some((region) => region.id === ghost.id)).toBe(false);
    expect(state.activeRegionId).toBe(state.regions[0].id);
    expect(hasRoi(state.roi)).toBe(true);
  });

  it("框选当前帧未检出或全部重复时用 toast 提示且不改变 regions", async () => {
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 0 },
      timeMs: 0,
    });
    const before = useProject.getState().regions;
    vi.mocked(ipc.detectFrameRois).mockResolvedValue({
      regions: [],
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

    fireEvent.click(screen.getByRole("button", { name: "+ 补框当前帧" }));

    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some(
            (item) =>
              item.message === "框选当前帧未检测到字幕框" &&
              item.details === "未检测到字幕区",
          ),
      ).toBe(true),
    );
    expect(useProject.getState().regions).toEqual(before);
  });

  it("手动单帧检测响应返回前切帧时丢弃旧响应（不污染检测框与 regions）", async () => {
    useProject.setState({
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

    fireEvent.click(screen.getByRole("button", { name: "+ 补框当前帧" }));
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
        regions: [
          createRegion({
            slot: 2,
            roi: { x: 0.1, y: 0.3, w: 0.4, h: 0.1 },
            language: "zh",
            detectedLanguage: "zh",
            alignment: "an2",
            wrap: { prefix: "", suffix: "" },
            origin: "auto",
          }),
        ],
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

  it("手动单帧检测响应返回前切到其他视频再切回同路径时按代次丢弃旧响应", async () => {
    const videoB: VideoMetaDto = { ...video, path: "/videos/ep2.mkv" };
    useProject.setState({
      videos: [video, videoB],
      video,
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

    fireEvent.click(screen.getByRole("button", { name: "+ 补框当前帧" }));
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
        regions: [
          createRegion({
            slot: 2,
            roi: { x: 0.1, y: 0.3, w: 0.4, h: 0.1 },
            language: "zh",
            detectedLanguage: "zh",
            alignment: "an2",
            wrap: { prefix: "", suffix: "" },
            origin: "auto",
          }),
        ],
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

  it("zh 模式下全片自动框选与补框当前帧透传 mode 并对 0 框给出明确提示", async () => {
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
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 5_000 },
      timeMs: 5_000,
    });
    const emptyResponse = {
      regions: [],
      bands: [],
      samples: [],
      sampled_frames: 4,
      hit_frames: 0,
      low_confidence: true,
      backend: "tract",
      elapsed_ms: 12,
      fallback_hint: "未检测到字幕区，请手动框选",
    };
    vi.mocked(ipc.autoDetectRoi).mockResolvedValue(emptyResponse);
    vi.mocked(ipc.detectFrameRois).mockResolvedValue(emptyResponse);
    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "全片自动框选" }));
    await waitFor(() =>
      expect(ipc.autoDetectRoi).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        mode: "zh",
      }),
    );
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some(
            (item) =>
              item.message === "自动框选未检测到符合当前识别模式的字幕区" &&
              item.details?.includes("仅中文") &&
              item.details?.includes("切换识别模式") &&
              item.details?.includes("手动框选"),
          ),
      ).toBe(true),
    );

    fireEvent.click(screen.getByRole("button", { name: "+ 补框当前帧" }));
    await waitFor(() =>
      expect(ipc.detectFrameRois).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        time_ms: 5_000,
        mode: "zh",
      }),
    );
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some(
            (item) =>
              item.message === "框选当前帧未检测到符合当前识别模式的字幕框" &&
              item.details?.includes("仅中文") &&
              item.details?.includes("切换识别模式") &&
              item.details?.includes("手动框选"),
          ),
      ).toBe(true),
    );
  });

  it("en 模式下成功框选会透传 mode 并在 toast 标出已按仅外文过滤", async () => {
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
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 8_000 },
      timeMs: 8_000,
    });
    vi.mocked(ipc.autoDetectRoi).mockResolvedValue({
      regions: [
        createRegion({
          slot: 1,
          roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 },
          language: "en",
          detectedLanguage: "en",
          alignment: "an2",
          wrap: { prefix: "", suffix: "" },
          origin: "auto",
        }),
      ],
      bands: [],
      samples: [],
      sampled_frames: 4,
      hit_frames: 4,
      low_confidence: false,
      backend: "tract",
      elapsed_ms: 15,
      fallback_hint: null,
    });
    render(<App />);

    fireEvent.click(screen.getByRole("button", { name: "全片自动框选" }));
    await waitFor(() =>
      expect(ipc.autoDetectRoi).toHaveBeenCalledWith({
        path: "/videos/ep1.mkv",
        mode: "en",
      }),
    );
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some((item) => item.message === "自动框选完成：1 个字幕框（已按「仅外文」过滤）"),
      ).toBe(true),
    );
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

  function enterAnchorMode() {
    expect(useProject.getState().selectionMode).toBe("anchor");
    expect(screen.getByRole("region", { name: "工字锚点" })).toBeInTheDocument();
    expect(
      screen.queryByRole("radio", { name: "工字锚点" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("radio", { name: "自由框" }),
    ).not.toBeInTheDocument();
  }

  function enterBoxMode() {
    fireEvent.click(screen.getByRole("button", { name: "高级：自由框" }));
    expect(useProject.getState().selectionMode).toBe("box");
    expect(screen.getByRole("region", { name: "区域设置" })).toBeInTheDocument();
    expect(screen.getByText("高级：自由框")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "返回字幕行" }),
    ).toBeInTheDocument();
  }

  function returnToAnchorMode() {
    fireEvent.click(screen.getByRole("button", { name: "返回字幕行" }));
    expect(useProject.getState().selectionMode).toBe("anchor");
    expect(screen.getByRole("region", { name: "工字锚点" })).toBeInTheDocument();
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
    fireEvent.click(screen.getByRole("button", { name: "分析字幕行" }));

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
    await waitFor(() => expect(useProject.getState().anchorLines).toEqual(lines));
    expect(useProject.getState().regions.map((region) => region.id)).toEqual([
      "anchor-1",
      "anchor-2",
    ]);
    expect(useProject.getState().activeAnchorId).toBe(1);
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
    fireEvent.click(screen.getByRole("button", { name: "分析字幕行" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));

    await act(async () => {
      await useProject.getState().selectVideo("/videos/ep2.mkv");
    });
    expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv");
    const ep2Regions = useProject.getState().regions;
    expect(useProject.getState().anchorLines).toEqual([]);

    await act(async () => {
      resolveAnalysis(analysisResult(staleLines));
      await Promise.resolve();
    });

    expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv");
    expect(useProject.getState().anchorLines).toEqual([]);
    expect(useProject.getState().regions).toEqual(ep2Regions);
    expect(useProject.getState().activeAnchorId).toBeNull();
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
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [ep1Anchor],
      anchorLinesByVideo: { [video.path]: [ep1Anchor] },
      activeAnchorId: 1,
    });

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "探测当前帧" }));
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

    fireEvent.click(screen.getByRole("button", { name: "添加字幕行 (0/6)" }));
    fireEvent.click(screen.getByRole("button", { name: "添加字幕行 (1/6)" }));

    let state = useProject.getState();
    expect(state.anchorLines.map((line) => line.id)).toEqual([1, 2]);
    expect(state.regions.map((region) => region.id)).toEqual(["anchor-1", "anchor-2"]);
    expect(state.regions.map((region) => region.slot)).toEqual([1, 2]);
    expect(state.regions[0].roi.x).toBe(0);
    expect(state.regions[0].roi.w).toBe(1);
    expect(state.regions[0].roi.y).toBeCloseTo(0.9 - 0.06 * 0.65);
    expect(state.regions[0].roi.h).toBeCloseTo(0.06 * 1.3);

    fireEvent.click(screen.getByRole("button", { name: "删除字幕行 2" }));
    state = useProject.getState();
    expect(state.anchorLines.map((line) => line.id)).toEqual([1]);
    expect(state.regions.map((region) => region.id)).toEqual(["anchor-1"]);

    // 删除最后一条锚点不崩溃，页面保持可用。
    fireEvent.click(screen.getByRole("button", { name: "删除字幕行 1" }));
    expect(useProject.getState().anchorLines).toEqual([]);
    expect(screen.getByRole("button", { name: "添加字幕行 (0/6)" })).toBeEnabled();
  });

  it("修改锚点纵坐标后清空旧 vlm_safe_roi，提取区域跟随锚点新位置", async () => {
    const anchorWithSafe = makeAnchor(1, {
      cy: 0.9,
      height: 0.06,
      vlm_safe_roi: { x: 0.1, y: 0.85, w: 0.8, h: 0.1 },
    });
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [anchorWithSafe],
      anchorLinesByVideo: { [video.path]: [anchorWithSafe] },
      activeAnchorId: 1,
      regions: [
        createRegion({
          id: "anchor-1",
          slot: 1,
          roi: { x: 0.1, y: 0.85, w: 0.8, h: 0.1 },
          language: "zh",
          alignment: "an2",
          origin: "auto",
        }),
      ],
    });

    render(<App />);
    const yInput = screen.getByLabelText("字幕行 1 Y (px)");
    fireEvent.focus(yInput);
    fireEvent.change(yInput, { target: { value: "540" } });

    const state = useProject.getState();
    expect(state.anchorLines[0].vlm_safe_roi).toBeNull();
    expect(state.anchorLines[0].cy).toBeCloseTo(0.5);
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
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [ep1Anchor],
      anchorLinesByVideo: { [video.path]: [ep1Anchor] },
      activeAnchorId: 1,
    });

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "探测当前帧" }));
    await waitFor(() =>
      expect(screen.getByTestId("anchor-dedup-box-1")).toBeInTheDocument(),
    );
    expect(screen.getByTestId("anchor-ocr-box-1")).toBeInTheDocument();
    expect(screen.getByTestId("anchor-1")).toBeInTheDocument();

    const checkbox = screen.getByRole("checkbox", { name: "隐藏检测框" });
    fireEvent.click(checkbox);
    expect(checkbox).toBeChecked();
    expect(useProject.getState().hideAnchorDetections).toBe(true);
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
    fireEvent.click(screen.getByRole("button", { name: "分析字幕行" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));
    expect(screen.getByRole("button", { name: "分析中…" })).toBeDisabled();

    await act(async () => {
      await useProject.getState().selectVideo("/videos/ep2.mkv");
    });
    expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv");
    const analyzeBtn = screen.getByRole("button", { name: "分析字幕行" });
    expect(analyzeBtn).toBeEnabled();

    fireEvent.click(analyzeBtn);
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(2));
    expect(screen.getByRole("button", { name: "分析中…" })).toBeDisabled();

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
    expect(screen.getByRole("button", { name: "分析中…" })).toBeDisabled();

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
    fireEvent.click(screen.getByRole("button", { name: "分析字幕行" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));

    await act(async () => {
      const toB = useProject.getState().selectVideo("/videos/ep2.mkv");
      const backToA = useProject.getState().selectVideo("/videos/ep1.mkv");
      await Promise.all([toB, backToA]);
    });
    expect(useProject.getState().video?.path).toBe("/videos/ep1.mkv");

    fireEvent.click(screen.getByRole("button", { name: "添加字幕行 (0/6)" }));
    expect(useProject.getState().anchorLines).toHaveLength(1);
    const manualLines = useProject.getState().anchorLines;
    const manualRegions = useProject.getState().regions;
    const probeCallsBeforeStale = vi.mocked(ipc.probeFrameAnchors).mock.calls.length;

    await act(async () => {
      resolveStale(analysisResult(oldLines));
      await Promise.resolve();
    });

    expect(useProject.getState().anchorLines).toEqual(manualLines);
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
    fireEvent.click(screen.getByRole("button", { name: "分析字幕行" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));

    await act(async () => {
      resolveAnalysis(analysisResult([makeAnchor(0)], { regions: [] }));
      await Promise.resolve();
    });

    expect(useProject.getState().anchorLines).toEqual([]);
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
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [ep1Anchor],
      anchorLinesByVideo: { [video.path]: [ep1Anchor] },
      activeAnchorId: 1,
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

    render(<App />);
    const probeBtn = screen.getByRole("button", {
      name: "探测当前帧",
    }) as HTMLButtonElement;
    act(() => {
      probeBtn.click();
      probeBtn.click();
    });
    await waitFor(() => expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2));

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
  });

  it("H2 反例2：切视频立即解锁探测按钮，旧探测失败静默", async () => {
    let rejectP1!: (reason?: unknown) => void;
    vi.mocked(ipc.probeFrameAnchors).mockImplementationOnce(
      () =>
        new Promise((_resolve, reject) => {
          rejectP1 = reject;
        }),
    );
    const ep1Anchor = makeAnchor(1);
    const ep2Anchor = makeAnchor(2, { cy: 0.8 });
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [ep1Anchor],
      anchorLinesByVideo: {
        [video.path]: [ep1Anchor],
        [video2.path]: [ep2Anchor],
      },
      activeAnchorId: 1,
    });

    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "探测当前帧" }));
    await waitFor(() => expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1));
    expect(screen.getByRole("button", { name: "探测中…" })).toBeDisabled();

    await act(async () => {
      await useProject.getState().selectVideo("/videos/ep2.mkv");
    });
    expect(useProject.getState().video?.path).toBe("/videos/ep2.mkv");
    expect(screen.getByRole("button", { name: "探测当前帧" })).toBeEnabled();

    await act(async () => {
      rejectP1(new Error("旧视频探测失败"));
      await Promise.resolve();
    });

    expect(
      useToastStore
        .getState()
        .items.some((item) => item.message === "探测当前帧失败"),
    ).toBe(false);
  });

  it("H2 反例3：切帧后旧探测失败不弹 Toast 且不锁死探测按钮", async () => {
    let rejectP1!: (reason?: unknown) => void;
    const ep1Anchor = makeAnchor(1);
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [ep1Anchor],
      anchorLinesByVideo: { [video.path]: [ep1Anchor] },
      activeAnchorId: 1,
    });
    vi.mocked(ipc.probeFrameAnchors).mockImplementationOnce(
      () =>
        new Promise((_resolve, reject) => {
          rejectP1 = reject;
        }),
    );

    vi.useFakeTimers();
    try {
      render(<App />);
      fireEvent.click(screen.getByRole("button", { name: "探测当前帧" }));
      await act(async () => {
        await Promise.resolve();
      });
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);
      expect(screen.getByRole("button", { name: "探测中…" })).toBeDisabled();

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
      expect(screen.getByRole("button", { name: "探测当前帧" })).toBeEnabled();
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(1);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("H2 反例4：防抖已探测后松手不重复发送，手动点击可强制重测", async () => {
    const ep1Anchor = makeAnchor(1);
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [ep1Anchor],
      anchorLinesByVideo: { [video.path]: [ep1Anchor] },
      activeAnchorId: 1,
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
      expect(useProject.getState().anchorLines[0]?.cx).toBeCloseTo(0.6);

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

      fireEvent.click(screen.getByRole("button", { name: "探测当前帧" }));
      expect(ipc.probeFrameAnchors).toHaveBeenCalledTimes(2);
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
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

    fireEvent.click(screen.getByRole("button", { name: "添加字幕行 (0/6)" }));
    expect(useProject.getState().anchorLines).toHaveLength(1);
    const startBtn = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startBtn).toBeEnabled());

    fireEvent.click(screen.getByRole("button", { name: "删除字幕行 1" }));
    expect(useProject.getState().anchorLines).toEqual([]);
    expect(
      useProject.getState().regions.filter((region) => hasRoi(region.roi)),
    ).toEqual([]);
    expect(screen.getByRole("button", { name: /开始提取/ })).toBeDisabled();
  });

  it("H3 反例2：自由框改动后切回工字锚点开始提取走最新锚点区域", async () => {
    configureApi();
    const anchor = makeAnchor(1, { cy: 0.85, height: 0.06 });
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [anchor],
      anchorLinesByVideo: { [video.path]: [anchor] },
      activeAnchorId: 1,
      regions: anchorLinesToRegions([anchor]),
      activeRegionId: "anchor-1",
    });

    render(<App />);
    enterBoxMode();
    act(() => {
      useProject.getState().updateRegion("anchor-1", {
        roi: { x: 0.1, y: 0.15, w: 0.3, h: 0.1 },
      });
    });
    expect(useProject.getState().regions[0]?.roi.y).toBeCloseTo(0.15);

    returnToAnchorMode();
    const startBtn = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startBtn).toBeEnabled());
    fireEvent.click(startBtn);

    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.regions).toHaveLength(1);
    expect(req.regions?.[0]?.id).toBe("anchor-1");
    expect(req.regions?.[0]?.roi.y).toBeCloseTo(0.85 - 0.06 * 0.65);
  });

  it("H3 反例3：空锚点模式不可开始提取且切回自由框保留自定义 ROI", async () => {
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
      activeRegionId: custom.id,
      roi: custom.roi,
      dualRoi: false,
      anchorLines: [],
      anchorLinesByVideo: { [video.path]: [] },
    });

    render(<App />);
    const boxStartBtn = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(boxStartBtn).toBeEnabled());

    returnToAnchorMode();
    expect(screen.getByRole("button", { name: /开始提取/ })).toBeDisabled();

    enterBoxMode();
    expect(useProject.getState().regions).toEqual([custom]);
    expect(screen.getByRole("button", { name: /开始提取/ })).toBeEnabled();
  });

  it("H3 反例4：切回自由框后延迟分析不覆盖自定义框且入队使用自由框 ROI", async () => {
    configureApi();
    let resolveAnalysis!: (value: AnalyzeSubtitleAnchorsResult) => void;
    vi.mocked(ipc.analyzeSubtitleAnchors).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveAnalysis = resolve;
        }),
    );
    const custom = createRegion({
      slot: 1,
      roi: { x: 0.1, y: 0.7, w: 0.8, h: 0.15 },
      origin: "manual",
    });
    useProject.setState({
      selectionMode: "box",
      regions: [custom],
      defaultRegions: [custom],
      activeRegionId: custom.id,
      roi: custom.roi,
      dualRoi: false,
      anchorLines: [],
      anchorLinesByVideo: { [video.path]: [] },
    });

    render(<App />);
    returnToAnchorMode();
    fireEvent.click(screen.getByRole("button", { name: "分析字幕行" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));

    enterBoxMode();
    act(() => {
      useProject.getState().updateRegion(custom.id, {
        roi: { ...custom.roi, y: 0.2 },
      });
    });
    expect(useProject.getState().regions[0]?.roi.y).toBeCloseTo(0.2);

    await act(async () => {
      resolveAnalysis(analysisResult([makeAnchor(5, { cy: 0.9 })]));
      await Promise.resolve();
    });

    const state = useProject.getState();
    expect(state.regions).toHaveLength(1);
    expect(state.regions[0]?.id).toBe(custom.id);
    expect(state.regions[0]?.roi).toEqual({ ...custom.roi, y: 0.2 });
    expect(ipc.probeFrameAnchors).not.toHaveBeenCalled();

    const startBtn = screen.getByRole("button", { name: /开始提取/ });
    await waitFor(() => expect(startBtn).toBeEnabled());
    fireEvent.click(startBtn);
    await waitFor(() => expect(ipc.startTask).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.startTask).mock.calls[0][0];
    expect(req.regions).toHaveLength(1);
    expect(req.regions?.[0]?.id).toBe(custom.id);
    expect(req.regions?.[0]?.roi).toEqual({ ...custom.roi, y: 0.2 });
  });

  it("H3 反例5：空锚点模式禁用提取与试识别并提示分析或添加字幕行", async () => {
    const custom = createRegion({
      slot: 1,
      roi: { x: 0.1, y: 0.7, w: 0.8, h: 0.15 },
      origin: "manual",
    });
    useProject.setState({
      selectionMode: "box",
      regions: [custom],
      defaultRegions: [custom],
      activeRegionId: custom.id,
      roi: custom.roi,
      dualRoi: false,
      anchorLines: [],
      anchorLinesByVideo: { [video.path]: [] },
    });

    render(<App />);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: /开始提取/ })).toBeEnabled(),
    );
    returnToAnchorMode();

    const startBtn = screen.getByRole("button", { name: /开始提取/ });
    expect(startBtn).toBeDisabled();
    expect(screen.getByRole("button", { name: "试识别当前帧" })).toBeDisabled();
    const hint = startBtn.closest("[data-tip]")?.getAttribute("data-tip") ?? "";
    expect(hint).toMatch(/分析字幕行/);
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
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [anchor1],
      anchorLinesByVideo: {
        [video.path]: [anchor1],
        [video2.path]: [anchor2],
      },
      activeAnchorId: 1,
      regions: anchorLinesToRegions([anchor1]),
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
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [anchor],
      anchorLinesByVideo: { [video.path]: [anchor] },
      activeAnchorId: 1,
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
    fireEvent.click(screen.getByRole("button", { name: "探测当前帧" }));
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
    fireEvent.click(screen.getByRole("button", { name: "分析字幕行" }));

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
    useProject.setState({
      videos: [pgsVideo, video2],
      video: pgsVideo,
      selectionMode: "anchor",
      anchorLines: [],
      anchorLinesByVideo: { [pgsVideo.path]: [], [video2.path]: [anchorB] },
      activeAnchorId: null,
      regions: [],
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
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [anchor],
      anchorLinesByVideo: { [video.path]: [anchor] },
      activeAnchorId: 1,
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
    useProject.setState({
      selectionMode: "anchor",
      anchorLines: [anchor],
      anchorLinesByVideo: { [video.path]: [anchor] },
      activeAnchorId: 1,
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
      fireEvent.click(screen.getByRole("button", { name: "探测当前帧" }));
      await act(async () => {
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
      useProject.setState({
        selectionMode: "anchor",
        anchorLines: [anchor],
        anchorLinesByVideo: { [video.path]: [anchor] },
        activeAnchorId: 1,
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
        fireEvent.click(screen.getByRole("button", { name: "探测当前帧" }));
        await act(async () => {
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
    fireEvent.click(screen.getByRole("button", { name: "分析字幕行" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.analyzeSubtitleAnchors).mock.calls[0][0];
    expect(req.use_vad).toBe(true);
    expect(req).not.toHaveProperty("vad");
    expect(useSettings.getState().settings.run.vad.threshold).toBe(0.01);
    await waitFor(() => expect(useProject.getState().anchorLines).toEqual(lines));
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
    fireEvent.click(screen.getByRole("button", { name: "分析字幕行" }));
    await waitFor(() => expect(ipc.analyzeSubtitleAnchors).toHaveBeenCalledTimes(1));
    const req = vi.mocked(ipc.analyzeSubtitleAnchors).mock.calls[0][0];
    expect(req.use_vad).toBe(true);
    expect(req).not.toHaveProperty("vad");
    expect(useSettings.getState().settings.run.vad.min_speech_ms).toBe(180.5);
    await waitFor(() => expect(useProject.getState().anchorLines).toEqual(lines));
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
      { ...useProject.getInitialState(), videos: [video], video },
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

  it("全片自动框选返回代表帧后自动跳转到 283000ms 并提示代表帧时间", async () => {
    vi.mocked(ipc.autoDetectRoi).mockResolvedValue(
      emptyRoiResponse({
        regions: [
          createRegion({
            id: "auto-1",
            slot: 1,
            roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 },
            language: "zh",
            alignment: "an2",
            origin: "auto",
          }),
        ],
        samples: [],
        sampled_frames: 12,
        hit_frames: 10,
        representative_time_ms: 283_000,
      }),
    );
    render(<App />);
    expect(useProject.getState().timeMs).toBe(0);

    fireEvent.click(screen.getByRole("button", { name: "高级：自由框" }));
    expect(useProject.getState().selectionMode).toBe("box");
    fireEvent.click(screen.getByRole("button", { name: "全片自动框选" }));

    await waitFor(() => expect(useProject.getState().timeMs).toBe(283_000));
    await waitFor(() =>
      expect(
        useToastStore
          .getState()
          .items.some(
            (item) =>
              item.message.startsWith("自动框选完成：") &&
              item.details?.includes("已跳转到代表帧 04:43"),
          ),
      ).toBe(true),
    );
  });

  it("分析字幕行返回代表帧后自动跳转到 283000ms", async () => {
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
    expect(screen.getByRole("region", { name: "工字锚点" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "分析字幕行" }));

    await waitFor(() => expect(useProject.getState().timeMs).toBe(283_000));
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

  it("自由框栏不再提供隐藏检测框开关，自由框切帧不触发逐帧探测且保留隐藏偏好", async () => {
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
      fireEvent.click(screen.getByRole("button", { name: "高级：自由框" }));
      expect(useProject.getState().selectionMode).toBe("box");
      expect(screen.getByText("高级：自由框")).toBeInTheDocument();
      expect(
        screen.getByRole("button", { name: "返回字幕行" }),
      ).toBeInTheDocument();
      expect(
        screen.queryByRole("checkbox", { name: "隐藏检测框" }),
      ).not.toBeInTheDocument();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(400);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).not.toHaveBeenCalled();
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);

      // 自由框模式切帧也不触发自动逐帧探测。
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

  it("默认进入工字锚点模式且无锚点时实时白框可见，锚点栏隐藏开关可立即隐藏并停止探测、取消后恢复", async () => {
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
      expect(useProject.getState().selectionMode).toBe("anchor");
      expect(useProject.getState().anchorLines).toEqual([]);
      expect(
        screen.getByRole("region", { name: "工字锚点" }),
      ).toBeInTheDocument();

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
      expect(useProject.getState().hideAnchorDetections).toBe(true);
      expect(useProject.getState().hideDetections).toBe(false);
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
      expect(useProject.getState().hideAnchorDetections).toBe(false);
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

  it("模式互斥回归：默认空锚点仅单层白框，切入自由框清空白框且停止探测，返回字幕行恢复且不污染隐藏偏好", async () => {
    const boxes = [{ x: 0.2, y: 0.7, w: 0.5, h: 0.1 }];
    vi.mocked(ipc.detectFrameRois).mockResolvedValue(
      emptyRoiResponse({ line_boxes: boxes }),
    );
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
      hideDetections: true,
      hideAnchorDetections: false,
    });

    vi.useFakeTimers();
    try {
      render(<App />);

      // (a) 默认字幕行模式且无锚点：自动逐帧探测，仅显示单层白框（无自由框/锚点框）。
      expect(useProject.getState().selectionMode).toBe("anchor");
      expect(useProject.getState().anchorLines).toEqual([]);
      expect(
        screen.getByRole("region", { name: "工字锚点" }),
      ).toBeInTheDocument();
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
        time_ms: 1_000,
        mode: "auto",
      });
      expect(screen.getAllByTestId("frame-detected-layer")).toHaveLength(1);
      expect(screen.getAllByTestId("frame-detected-box")).toHaveLength(1);
      expect(
        screen.queryAllByRole("group", { name: /字幕区域（框/ }),
      ).toHaveLength(0);
      expect(screen.queryByTestId("anchor-1")).not.toBeInTheDocument();

      // (b) 点击「高级：自由框」：白框立即清空，仅渲染自由框；切帧不再自动探测。
      fireEvent.click(screen.getByRole("button", { name: "高级：自由框" }));
      expect(useProject.getState().selectionMode).toBe("box");
      expect(screen.getByText("高级：自由框")).toBeInTheDocument();
      expect(
        screen.getByRole("button", { name: "返回字幕行" }),
      ).toBeInTheDocument();
      expect(
        screen.queryByRole("checkbox", { name: "隐藏检测框" }),
      ).not.toBeInTheDocument();
      expect(screen.queryAllByTestId("frame-detected-layer")).toHaveLength(0);
      expect(screen.queryAllByTestId("frame-detected-box")).toHaveLength(0);
      expect(screen.queryByTestId("anchor-layer")).not.toBeInTheDocument();
      expect(
        screen.getAllByRole("group", { name: /字幕区域（框/ }),
      ).toHaveLength(1);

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
      expect(
        screen.getAllByRole("group", { name: /字幕区域（框/ }),
      ).toHaveLength(1);
      expect(useProject.getState().hideDetections).toBe(true);
      expect(useProject.getState().hideAnchorDetections).toBe(false);

      // (c) 点击「返回字幕行」：恢复逐帧探测与单层白框，且不污染既有隐藏偏好。
      fireEvent.click(screen.getByRole("button", { name: "返回字幕行" }));
      expect(useProject.getState().selectionMode).toBe("anchor");
      expect(
        screen.getByRole("region", { name: "工字锚点" }),
      ).toBeInTheDocument();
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
      expect(useProject.getState().hideDetections).toBe(true);
      expect(useProject.getState().hideAnchorDetections).toBe(false);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("Medium3 反例1：自由框模式下 + 补框当前帧仅追加 regions，不写入逐帧白框", async () => {
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
      hideDetections: false,
      hideAnchorDetections: false,
    });
    const newRoi = { x: 0.1, y: 0.2, w: 0.4, h: 0.1 };
    vi.mocked(ipc.detectFrameRois).mockResolvedValue(
      emptyRoiResponse({
        regions: [
          createRegion({
            slot: 2,
            roi: newRoi,
            language: "zh",
            detectedLanguage: "zh",
            alignment: "an2",
            wrap: { prefix: "", suffix: "" },
            origin: "auto",
          }),
        ],
        line_boxes: [{ x: 0.2, y: 0.7, w: 0.3, h: 0.1 }],
      }),
    );
    render(<App />);
    fireEvent.click(screen.getByRole("button", { name: "高级：自由框" }));
    expect(useProject.getState().selectionMode).toBe("box");
    const beforeIds = useProject.getState().regions.map((region) => region.id);

    fireEvent.click(screen.getByRole("button", { name: "+ 补框当前帧" }));

    await waitFor(() =>
      expect(useProject.getState().regions).toHaveLength(beforeIds.length + 1),
    );
    const state = useProject.getState();
    const added = state.regions[state.regions.length - 1];
    expect(state.regions.slice(0, beforeIds.length).map((region) => region.id)).toEqual(
      beforeIds,
    );
    expect(added.roi).toEqual(newRoi);
    expect(state.activeRegionId).toBe(added.id);
    expect(screen.getAllByRole("group", { name: /字幕区域（框/ })).toHaveLength(
      beforeIds.length + 1,
    );
    expect(state.frameDetectedBoxes).toEqual([]);
    expect(screen.queryByTestId("frame-detected-layer")).not.toBeInTheDocument();
  });

  it("Medium3 反例2：手动补框挂起后返回字幕行，后台白框 A 不被迟到的旧手动响应 B 覆盖", async () => {
    const boxesA = [{ x: 0.2, y: 0.7, w: 0.5, h: 0.1 }];
    const boxesB = [{ x: 0.55, y: 0.3, w: 0.2, h: 0.08 }];
    let resolveManual!: (value: AutoDetectRoiResponse) => void;
    vi.mocked(ipc.detectFrameRois)
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveManual = resolve;
          }),
      )
      .mockResolvedValueOnce(emptyRoiResponse({ line_boxes: boxesA }));
    useProject.setState({
      preview: { jpeg_base64: "frame", width: 1920, height: 1080, time_ms: 1_000 },
      timeMs: 1_000,
      hideDetections: false,
      hideAnchorDetections: false,
    });

    vi.useFakeTimers();
    try {
      render(<App />);
      fireEvent.click(screen.getByRole("button", { name: "高级：自由框" }));
      expect(useProject.getState().selectionMode).toBe("box");

      fireEvent.click(screen.getByRole("button", { name: "+ 补框当前帧" }));
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenCalledTimes(1);
      expect(useProject.getState().frameDetectedBoxes).toEqual([]);

      fireEvent.click(screen.getByRole("button", { name: "返回字幕行" }));
      expect(useProject.getState().selectionMode).toBe("anchor");

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(ipc.detectFrameRois).toHaveBeenCalledTimes(2);
      expect(useProject.getState().frameDetectedBoxes).toEqual(boxesA);
      expect(screen.getAllByTestId("frame-detected-layer")).toHaveLength(1);
      let rendered = screen.getAllByTestId("frame-detected-box");
      expect(rendered).toHaveLength(1);
      expect(rendered[0].style.left).toBe("20%");
      expect(rendered[0].style.top).toBe("70%");

      await act(async () => {
        resolveManual(
          emptyRoiResponse({
            regions: [],
            line_boxes: boxesB,
          }),
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      // 旧手动补框响应不得覆盖字幕行后台检测写入的白框 A。
      expect(useProject.getState().frameDetectedBoxes).toEqual(boxesA);
      rendered = screen.getAllByTestId("frame-detected-box");
      expect(rendered).toHaveLength(1);
      expect(rendered[0].style.left).toBe("20%");
      expect(rendered[0].style.top).toBe("70%");
      expect(useProject.getState().hideDetections).toBe(false);
      expect(useProject.getState().hideAnchorDetections).toBe(false);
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
