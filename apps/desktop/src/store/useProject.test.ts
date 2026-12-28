import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../ipc/commands", () => ({
  detectFfmpeg: vi.fn(),
  probeVideo: vi.fn(),
  extractPreview: vi.fn(),
  checkAspectRatios: vi.fn(),
}));

import * as ipc from "../ipc/commands";
import type {
  FrameAnchorProbeItemDto,
  PrepareVideoPlaybackResponse,
  PreviewFrameDto,
  SubtitleAnchorLineDto,
  SubtitleWrap,
  VideoMetaDto,
} from "../ipc/types";
import { createAnchorRegion, createRegion } from "../lib/regions";
import { hasRoi } from "../lib/roi";
import { useProject } from "./useProject";

const video: VideoMetaDto = {
  path: "/tmp/movie.mkv",
  width: 1920,
  height: 1080,
  duration_ms: 120_000,
  fps: 24,
  subtitle_streams: [],
};

function preview(tag: string, time = 0): PreviewFrameDto {
  return { jpeg_base64: tag, width: 1920, height: 1080, time_ms: time };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

describe("useProject 预览调度", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllMocks();
    useProject.setState({
      videos: [video],
      video,
      preview: undefined,
      previewLoading: false,
      previewError: undefined,
      timeMs: 0,
      requestId: 0,
    });
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it("双框区默认关闭，副框默认位于顶部，并可独立设置对齐", () => {
    const initial = useProject.getState();
    expect(initial.dualRoi).toBe(false);
    expect(initial.secondaryRoi).toEqual({ x: 0.05, y: 0.04, w: 0.9, h: 0.1 });
    expect(initial.primaryAlignment).toBe("an2");
    expect(initial.secondaryAlignment).toBe("an8");
    expect(initial.primaryWrap).toEqual({ prefix: "", suffix: "" });
    expect(initial.secondaryWrap).toEqual({ prefix: "", suffix: "" });

    initial.setDualRoi(true);
    initial.setSecondaryRoi({ x: 0.1, y: 0.05, w: 0.8, h: 0.1 });
    initial.setPrimaryAlignment("an7");
    initial.setSecondaryAlignment("an9");
    initial.setPrimaryWrap({ prefix: "(", suffix: ")" });
    initial.setSecondaryWrap({ prefix: "【", suffix: "】" });
    const next = useProject.getState();
    expect(next.dualRoi).toBe(true);
    expect(next.secondaryRoi).toEqual({ x: 0.1, y: 0.05, w: 0.8, h: 0.1 });
    expect(next.primaryAlignment).toBe("an7");
    expect(next.secondaryAlignment).toBe("an9");
    expect(next.primaryWrap).toEqual({ prefix: "(", suffix: ")" });
    expect(next.secondaryWrap).toEqual({ prefix: "【", suffix: "】" });

    next.setDualRoi(false);
    next.setPrimaryAlignment("an2");
    next.setSecondaryAlignment("an8");
    next.setPrimaryWrap({ prefix: "", suffix: "" });
    next.setSecondaryWrap({ prefix: "", suffix: "" });
  });

  it("包装 setter 归一化缺省前后缀，避免 undefined 透传", () => {
    useProject
      .getState()
      .setPrimaryWrap({ prefix: undefined, suffix: "》" } as unknown as SubtitleWrap);
    useProject.getState().setSecondaryWrap({} as SubtitleWrap);

    expect(useProject.getState().primaryWrap).toEqual({ prefix: "", suffix: "》" });
    expect(useProject.getState().secondaryWrap).toEqual({ prefix: "", suffix: "" });
  });

  it("快速拖动只发一次请求，取最后一次时间", async () => {
    vi.mocked(ipc.extractPreview).mockResolvedValue(preview("latest"));

    useProject.getState().seek(1_000);
    useProject.getState().seek(2_500);
    await vi.advanceTimersByTimeAsync(149);
    expect(ipc.extractPreview).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(1);
    expect(ipc.extractPreview).toHaveBeenCalledTimes(1);
    expect(vi.mocked(ipc.extractPreview).mock.calls[0][0]).toMatchObject({
      path: video.path,
      time_ms: 2_500,
    });
  });

  it("过期响应被 requestId 丢弃", async () => {
    const first = deferred<PreviewFrameDto>();
    const second = deferred<PreviewFrameDto>();
    vi.mocked(ipc.extractPreview)
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise);

    useProject.getState().seek(1_000);
    await vi.advanceTimersByTimeAsync(150);
    useProject.getState().seek(2_000);
    await vi.advanceTimersByTimeAsync(150);
    expect(ipc.extractPreview).toHaveBeenCalledTimes(2);

    second.resolve(preview("B", 2_000));
    await vi.advanceTimersByTimeAsync(0);
    expect(useProject.getState().preview?.jpeg_base64).toBe("B");

    first.resolve(preview("A", 1_000));
    await vi.advanceTimersByTimeAsync(0);
    expect(useProject.getState().preview?.jpeg_base64).toBe("B");
  });

  it("removeVideos 删除最后一个视频清空预览时递增 requestId、取消待执行 seek 并重置 previewLoading", async () => {
    const inflight = deferred<PreviewFrameDto>();
    vi.mocked(ipc.extractPreview).mockReturnValueOnce(inflight.promise);

    // 1) 发起一次正在请求中的预览 + 一次尚未触发防抖的 seek。
    const retryPromise = useProject.getState().retryPreview();
    expect(useProject.getState().previewLoading).toBe(true);
    void useProject.getState().seek(5_000);
    const prevRequestId = useProject.getState().requestId;

    // 2) 删除最后一个视频，清空预览状态。
    await useProject.getState().removeVideos([video.path]);
    expect(useProject.getState().video).toBeUndefined();
    expect(useProject.getState().preview).toBeUndefined();
    expect(useProject.getState().previewLoading).toBe(false);
    expect(useProject.getState().requestId).toBeGreaterThan(prevRequestId);

    // 3) 推进防抖计时器，已被取消的 seek 不得再发起 extractPreview。
    await vi.advanceTimersByTimeAsync(200);
    expect(ipc.extractPreview).toHaveBeenCalledTimes(1);

    // 4) 旧请求稍后返回时，不得回填已清空的预览状态。
    inflight.resolve(preview("stale", 0));
    await retryPromise;
    expect(useProject.getState().preview).toBeUndefined();
    expect(useProject.getState().previewLoading).toBe(false);
  });
});

describe("useProject 播放控制与抽帧保护", () => {
  const other: VideoMetaDto = { ...video, path: "/tmp/playback-next.mkv" };
  const session: PrepareVideoPlaybackResponse = {
    media_id: "media-1",
    url: "http://127.0.0.1:4321/stream/media-1",
    mode: "direct",
    seekable: true,
    stream_start_ms: 0,
    duration_ms: 120_000,
  };

  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllMocks();
    vi.mocked(ipc.extractPreview).mockResolvedValue(preview("frame"));
    useProject.setState({
      videos: [video, other],
      video,
      preview: undefined,
      previewLoading: false,
      previewError: undefined,
      timeMs: 0,
      requestId: 0,
      regions: [],
      anchorProbeGeneration: 0,
      frameDetectionGeneration: 0,
      isPlaying: false,
      playbackRate: 1,
      volume: 1,
      muted: false,
      playbackSession: null,
      playbackLoading: false,
      playbackError: null,
    });
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it("setPlaybackTimeMs 仅更新时间并夹紧，不抽帧、不清空框组、不递增探测代次", async () => {
    const region = createRegion({ slot: 1, roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 } });
    useProject.setState({
      regions: [region],
      anchorProbeGeneration: 3,
      frameDetectionGeneration: 5,
    });
    const regionsBefore = useProject.getState().regions;
    const requestIdBefore = useProject.getState().requestId;

    useProject.getState().setPlaybackTimeMs(30_000);
    let state = useProject.getState();
    expect(state.timeMs).toBe(30_000);
    expect(state.regions).toBe(regionsBefore);
    expect(state.anchorProbeGeneration).toBe(3);
    expect(state.frameDetectionGeneration).toBe(5);
    expect(state.requestId).toBe(requestIdBefore);

    // 相同值不触发 set。
    let updates = 0;
    const unsubscribe = useProject.subscribe(() => {
      updates += 1;
    });
    useProject.getState().setPlaybackTimeMs(30_000);
    expect(updates).toBe(0);
    unsubscribe();

    useProject.getState().setPlaybackTimeMs(999_999);
    expect(useProject.getState().timeMs).toBe(video.duration_ms);
    useProject.getState().setPlaybackTimeMs(-50);
    expect(useProject.getState().timeMs).toBe(0);

    await vi.advanceTimersByTimeAsync(500);
    expect(ipc.extractPreview).not.toHaveBeenCalled();

    // 无视频时固定回落为 0。
    useProject.setState({ video: undefined, timeMs: 500 });
    useProject.getState().setPlaybackTimeMs(100);
    expect(useProject.getState().timeMs).toBe(0);
  });

  it("暂停态 seek 后进入播放会取消待执行定时器，即使再次暂停也不补发抽帧", async () => {
    useProject.getState().seek(5_000);
    await vi.advanceTimersByTimeAsync(100);
    useProject.getState().setPlaying(true);
    await vi.advanceTimersByTimeAsync(20);
    useProject.getState().setPlaying(false);
    await vi.advanceTimersByTimeAsync(100);
    expect(ipc.extractPreview).toHaveBeenCalledTimes(0);
  });

  it("播放态下 seek 与 retryPreview 直接拦截，不改时间/请求号/检测框/代次也不抽帧", async () => {
    const boxes = [{ x: 0.1, y: 0.2, w: 0.3, h: 0.4 }];
    const probes: FrameAnchorProbeItemDto[] = [
      { anchor_id: 1, matched: true, matched_boxes: [] },
    ];
    useProject.setState({
      isPlaying: true,
      timeMs: 1_000,
      requestId: 7,
      frameAnchorProbes: probes,
      frameDetectedBoxes: boxes,
      anchorProbeGeneration: 3,
      frameDetectionGeneration: 5,
    });

    await useProject.getState().seek(6_000);
    await useProject.getState().retryPreview();
    useProject.getState().setPlaying(false);
    await vi.advanceTimersByTimeAsync(150);

    const state = useProject.getState();
    expect(state.timeMs).toBe(1_000);
    expect(state.requestId).toBe(7);
    expect(state.frameAnchorProbes).toBe(probes);
    expect(state.frameDetectedBoxes).toBe(boxes);
    expect(state.anchorProbeGeneration).toBe(3);
    expect(state.frameDetectionGeneration).toBe(5);
    expect(ipc.extractPreview).toHaveBeenCalledTimes(0);
  });

  it("暂停态 seek 排定时器后直接变为播放态，回调兜底拦截抽帧", async () => {
    useProject.getState().seek(6_000);
    useProject.setState({ isPlaying: true });
    await vi.advanceTimersByTimeAsync(150);
    expect(ipc.extractPreview).toHaveBeenCalledTimes(0);
  });

  it("setPlaybackTimeMs 取整为整数毫秒，暂停后 retryPreview 透传整数 time_ms", async () => {
    useProject.setState({ isPlaying: true, timeMs: 0 });
    useProject.getState().setPlaybackTimeMs(1_234.6);
    expect(useProject.getState().timeMs).toBe(1_235);

    useProject.getState().setPlaying(false);
    await useProject.getState().retryPreview();
    expect(ipc.extractPreview).toHaveBeenCalledTimes(1);
    expect(vi.mocked(ipc.extractPreview).mock.calls[0][0]).toMatchObject({
      path: video.path,
      time_ms: 1_235,
    });
  });

  it("setPlaybackTimeMs 对 NaN 与正负无穷回落 0，且不抽帧、不递增代次、不清框选", async () => {
    const regions = [
      createRegion({ slot: 1, roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 } }),
    ];
    useProject.setState({
      isPlaying: true,
      regions,
      anchorProbeGeneration: 4,
      frameDetectionGeneration: 6,
    });
    for (const bad of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
      useProject.setState({ timeMs: 42_000 });
      useProject.getState().setPlaybackTimeMs(bad);
      const state = useProject.getState();
      expect(state.timeMs).toBe(0);
      expect(state.regions).toBe(regions);
      expect(state.anchorProbeGeneration).toBe(4);
      expect(state.frameDetectionGeneration).toBe(6);
    }
    useProject.getState().setPlaying(false);
    await vi.advanceTimersByTimeAsync(200);
    expect(ipc.extractPreview).toHaveBeenCalledTimes(0);
  });

  it("移除非当前视频时保留播放会话与播放态", async () => {
    useProject.setState({
      videos: [video, other],
      video,
      isPlaying: true,
      playbackSession: session,
    });

    await useProject.getState().removeVideos([other.path]);
    const state = useProject.getState();
    expect(state.videos.map((item) => item.path)).toEqual([video.path]);
    expect(state.isPlaying).toBe(true);
    expect(state.playbackSession).toEqual(session);
  });

  it("播放参数 setter 夹紧边界并忽略非有限值，resetPlayback 保留用户偏好", () => {
    const initial = useProject.getState();
    expect(initial.isPlaying).toBe(false);
    expect(initial.playbackRate).toBe(1);
    expect(initial.volume).toBe(1);
    expect(initial.muted).toBe(false);
    expect(initial.playbackSession).toBeNull();
    expect(initial.playbackLoading).toBe(false);
    expect(initial.playbackError).toBeNull();

    initial.setPlaybackRate(10);
    expect(useProject.getState().playbackRate).toBe(4);
    initial.setPlaybackRate(0.1);
    expect(useProject.getState().playbackRate).toBe(0.25);
    initial.setPlaybackRate(Number.NaN);
    expect(useProject.getState().playbackRate).toBe(0.25);

    initial.setVolume(2);
    expect(useProject.getState().volume).toBe(1);
    initial.setVolume(-0.5);
    expect(useProject.getState().volume).toBe(0);
    initial.setVolume(Number.POSITIVE_INFINITY);
    expect(useProject.getState().volume).toBe(0);

    initial.setMuted(true);
    initial.setPlaybackTimeMs(1_000);
    initial.setPlaybackSession(session);
    initial.setPlaybackLoading(true);
    initial.setPlaybackError("播放失败");
    initial.setPlaying(true);
    initial.resetPlayback();

    const state = useProject.getState();
    expect(state.isPlaying).toBe(false);
    expect(state.playbackSession).toBeNull();
    expect(state.playbackLoading).toBe(false);
    expect(state.playbackError).toBeNull();
    expect(state.playbackRate).toBe(0.25);
    expect(state.volume).toBe(0);
    expect(state.muted).toBe(true);
    expect(state.timeMs).toBe(1_000);
  });

  it("切换视频、移除当前视频与 clear 会自动停止播放并清空会话，同时保留播放偏好", async () => {
    const dirty = () =>
      useProject.setState({
        video,
        videos: [video, other],
        isPlaying: true,
        playbackSession: session,
        playbackLoading: true,
        playbackError: "boom",
        playbackRate: 1.5,
        volume: 0.4,
        muted: true,
      });

    const expectCleared = () => {
      const state = useProject.getState();
      expect(state.isPlaying).toBe(false);
      expect(state.playbackSession).toBeNull();
      expect(state.playbackLoading).toBe(false);
      expect(state.playbackError).toBeNull();
      expect(state.playbackRate).toBe(1.5);
      expect(state.volume).toBe(0.4);
      expect(state.muted).toBe(true);
    };

    dirty();
    await useProject.getState().selectVideo(other.path);
    expectCleared();
    expect(useProject.getState().video?.path).toBe(other.path);

    dirty();
    await useProject.getState().removeVideos([video.path]);
    expectCleared();

    useProject.setState({ video, videos: [video] });
    dirty();
    useProject.setState({ video, videos: [video] });
    await useProject.getState().removeVideos([video.path]);
    expectCleared();
    expect(useProject.getState().video).toBeUndefined();

    dirty();
    useProject.getState().clear();
    expectCleared();
    expect(useProject.getState().video).toBeUndefined();
    expect(useProject.getState().timeMs).toBe(0);
  });
});

describe("useProject 批量导入", () => {
  const other: VideoMetaDto = {
    path: "/tmp/other.mkv",
    width: 640,
    height: 480,
    duration_ms: 60_000,
    fps: 24,
    subtitle_streams: [],
  };

  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllMocks();
    vi.mocked(ipc.extractPreview).mockResolvedValue(preview("frame"));
    vi.mocked(ipc.checkAspectRatios).mockResolvedValue([]);
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
  });

  it("同批重复路径只探测一次并去重", async () => {
    useProject.setState({ videos: [], video: undefined, aspectWarnings: [] });
    vi.mocked(ipc.probeVideo).mockResolvedValue(other);

    const result = await useProject.getState().addVideos([other.path, other.path]);

    expect(ipc.probeVideo).toHaveBeenCalledTimes(1);
    expect(result.added.map((v) => v.path)).toEqual([other.path]);
    expect(useProject.getState().videos.map((v) => v.path)).toEqual([other.path]);
  });

  it("追加导入时以队列首个视频为基准而不是首个新增视频", async () => {
    useProject.setState({ videos: [video], video, aspectWarnings: [] });
    vi.mocked(ipc.probeVideo).mockResolvedValue(other);
    vi.mocked(ipc.checkAspectRatios).mockResolvedValue([
      { path: other.path, deviation_percent: 25 },
    ]);

    await useProject.getState().addVideos([other.path]);

    expect(ipc.checkAspectRatios).toHaveBeenCalledWith({
      reference: video,
      batch: [other],
    });
    expect(useProject.getState().aspectWarnings).toEqual([
      { path: other.path, deviation_percent: 25 },
    ]);
  });

  it("两次并发 addVideos 完成后两批视频全部保留且不互相覆盖", async () => {
    useProject.setState({ videos: [], video: undefined, aspectWarnings: [], importing: false });
    const firstProbe = deferred<VideoMetaDto>();
    const secondProbe = deferred<VideoMetaDto>();
    const thirdProbe = deferred<VideoMetaDto>();
    const ep1: VideoMetaDto = { ...video, path: "/tmp/ep1.mkv" };
    const ep2: VideoMetaDto = { ...other, path: "/tmp/ep2.mkv" };
    const ep3: VideoMetaDto = { ...video, path: "/tmp/ep3.mkv" };

    vi.mocked(ipc.probeVideo).mockImplementation(({ path }) => {
      if (path === ep1.path) return firstProbe.promise;
      if (path === ep2.path) return secondProbe.promise;
      return thirdProbe.promise;
    });

    const p1 = useProject.getState().addVideos([ep1.path]);
    const p2 = useProject.getState().addVideos([ep2.path, ep3.path]);
    expect(useProject.getState().importing).toBe(true);

    // 故意让后发起的第二批先探测完成，再让第一批探测完成。
    secondProbe.resolve(ep2);
    thirdProbe.resolve(ep3);
    const r2 = await p2;
    expect(useProject.getState().importing).toBe(true);
    expect(useProject.getState().videos.map((v) => v.path)).toEqual([ep2.path, ep3.path]);

    firstProbe.resolve(ep1);
    const r1 = await p1;

    expect(useProject.getState().importing).toBe(false);
    expect(r1.added.map((v) => v.path)).toEqual([ep1.path]);
    expect(r2.added.map((v) => v.path)).toEqual([ep2.path, ep3.path]);
    expect(useProject.getState().videos.map((v) => v.path)).toEqual([
      ep2.path,
      ep3.path,
      ep1.path,
    ]);
    expect(useProject.getState().video?.path).toBe(ep1.path);
  });
});

describe("useProject 多字幕框", () => {
  const wide: VideoMetaDto = {
    path: "/tmp/ep01.mkv",
    width: 1920,
    height: 1080,
    duration_ms: 120_000,
    fps: 24,
    subtitle_streams: [],
  };
  const narrow: VideoMetaDto = {
    path: "/tmp/ep02.mkv",
    width: 1440,
    height: 1080,
    duration_ms: 120_000,
    fps: 24,
    subtitle_streams: [],
  };

  beforeEach(() => {
    useProject.setState({
      videos: [wide, narrow],
      video: wide,
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
      roi: { x: 0.05, y: 0.8, w: 0.9, h: 0.12 },
      dualRoi: false,
      secondaryRoi: { x: 0.05, y: 0.04, w: 0.9, h: 0.1 },
      primaryAlignment: "an2",
      secondaryAlignment: "an8",
      primaryWrap: { prefix: "", suffix: "" },
      secondaryWrap: { prefix: "", suffix: "" },
    });
  });

  it("新建框从槽位 1 开始，并自动成为激活框", () => {
    const id = useProject.getState().addRegion();
    expect(id).toBeTruthy();
    const state = useProject.getState();
    expect(state.regions).toHaveLength(1);
    expect(state.regions[0].slot).toBe(1);
    expect(state.regions[0].language).toBe("auto");
    expect(state.activeRegionId).toBe(id);
    // 旧字段同步：主框 = regions[0]。
    expect(state.roi).toEqual(state.regions[0].roi);
    expect(state.primaryAlignment).toBe(state.regions[0].alignment);
  });

  it("addRegion 清理 0×0 空占位框，新框占用槽位 1 且有效", () => {
    const ghost = createRegion({ slot: 1, roi: { x: 0, y: 0, w: 0, h: 0 } });
    useProject.setState({
      regions: [ghost],
      defaultRegions: [ghost],
      activeRegionId: ghost.id,
    });

    const id = useProject.getState().addRegion();
    const state = useProject.getState();
    expect(id).toBeTruthy();
    expect(state.regions).toHaveLength(1);
    expect(state.regions[0].id).toBe(id);
    expect(state.regions[0].id).not.toBe(ghost.id);
    expect(state.regions[0].slot).toBe(1);
    expect(hasRoi(state.regions[0].roi)).toBe(true);
    expect(state.activeRegionId).toBe(id);
  });

  it("resetRegions 从 3 个有效框一键清空为单个 0×0 空白框1", () => {
    useProject.getState().addRegion({ x: 0.1, y: 0.1, w: 0.3, h: 0.1 });
    useProject.getState().addRegion({ x: 0.2, y: 0.4, w: 0.4, h: 0.1 });
    useProject.getState().addRegion({ x: 0.3, y: 0.7, w: 0.5, h: 0.1 });
    expect(useProject.getState().regions).toHaveLength(3);

    useProject.getState().resetRegions();
    const state = useProject.getState();
    expect(state.regions).toHaveLength(1);
    expect(state.regions[0].slot).toBe(1);
    expect(state.regions[0].roi).toEqual({ x: 0, y: 0, w: 0, h: 0 });
    expect(hasRoi(state.regions[0].roi)).toBe(false);
    expect(state.activeRegionId).toBe(state.regions[0].id);
    expect(state.roi).toEqual({ x: 0, y: 0, w: 0, h: 0 });
    expect(state.dualRoi).toBe(false);
  });

  it("删掉框2后新建优先复用空缺的最小槽位 2", () => {
    const state = useProject.getState();
    state.addRegion();
    const second = state.addRegion();
    state.addRegion();
    expect(useProject.getState().regions.map((region) => region.slot)).toEqual([1, 2, 3]);

    useProject.getState().removeRegion(second!);
    expect(useProject.getState().regions.map((region) => region.slot)).toEqual([1, 3]);

    const reused = useProject.getState().addRegion();
    expect(reused).not.toBe(second);
    expect(useProject.getState().regions.map((region) => region.slot)).toEqual([1, 2, 3]);
  });

  it("上限 6 个框，满额后 addRegion 返回 undefined", () => {
    for (let i = 0; i < 6; i += 1) {
      expect(useProject.getState().addRegion()).toBeTruthy();
    }
    expect(useProject.getState().regions).toHaveLength(6);
    expect(useProject.getState().addRegion()).toBeUndefined();
    expect(useProject.getState().regions).toHaveLength(6);
  });

  it("updateRegion / removeRegion / replaceRegions 同步派生旧字段", () => {
    const first = useProject.getState().addRegion();
    const second = useProject.getState().addRegion();

    useProject.getState().updateRegion(second!, { language: "en", wrap: { prefix: "(", suffix: ")" } });
    let state = useProject.getState();
    const updated = state.regions.find((region) => region.id === second)!;
    expect(updated.language).toBe("en");
    expect(state.dualRoi).toBe(true);
    expect(state.secondaryWrap).toEqual({ prefix: "(", suffix: ")" });

    useProject.getState().removeRegion(second!);
    state = useProject.getState();
    expect(state.dualRoi).toBe(false);
    expect(state.activeRegionId).toBeUndefined();

    const snapshot = [
      { ...state.regions[0], id: first!, alignment: "an5" as const },
    ];
    useProject.getState().replaceRegions(snapshot);
    expect(useProject.getState().primaryAlignment).toBe("an5");
    expect(useProject.getState().regions).toHaveLength(1);
  });

  it("replaceRegions 规范化非法槽位并按槽位排序", () => {
    const base = createRegion({ slot: 1, roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.12 } });
    useProject.getState().replaceRegions([
      { ...base, id: "a", slot: 3 },
      { ...base, id: "b", slot: 1 },
    ] as never);
    const state = useProject.getState();
    expect(state.regions.map((region) => region.slot)).toEqual([1, 3]);
  });

  it("应用到其他视频：复制框组、提示宽高比偏差并返回撤销快照", () => {
    useProject.getState().addRegion({ x: 0.1, y: 0.8, w: 0.8, h: 0.12 });
    const source = useProject.getState().regions;

    const result = useProject.getState().applyRegionsToVideos([wide.path, narrow.path, "/tmp/gone.mkv"]);

    expect(result.count).toBe(1);
    expect(result.applied).toEqual([narrow.path]);
    expect(result.aspectWarnings).toEqual([narrow.path]);
    expect(result.missing).toEqual(["/tmp/gone.mkv"]);
    expect(Object.keys(result.previousMap)).toEqual([narrow.path]);

    const copied = useProject.getState().regionsByVideo[narrow.path];
    expect(copied).toHaveLength(source.length);
    expect(copied[0].roi).toEqual(source[0].roi);
    // 跨视频复制必须重新生成 id，避免选中态串台。
    expect(copied[0].id).not.toBe(source[0].id);
    // 来源视频自身不覆盖、不重复计数。
    expect(result.applied).not.toContain(wide.path);
  });

  it("按视频保存：切换视频时装载各自的框组", async () => {
    useProject.getState().addRegion({ x: 0.1, y: 0.8, w: 0.8, h: 0.12 });
    useProject.getState().addRegion({ x: 0.05, y: 0.04, w: 0.9, h: 0.1 });
    expect(useProject.getState().regionsByVideo[wide.path]).toHaveLength(2);

    await useProject.getState().selectVideo(narrow.path);
    // 未单独配置的视频沿用项目默认框组。
    expect(useProject.getState().regions).toHaveLength(2);

    useProject.getState().removeRegion(useProject.getState().regions[1].id);
    expect(useProject.getState().regionsByVideo[narrow.path]).toHaveLength(1);

    await useProject.getState().selectVideo(wide.path);
    expect(useProject.getState().regions).toHaveLength(2);
  });
});

describe("useProject 工字锚点", () => {
  const wide: VideoMetaDto = {
    path: "/tmp/anchor-ep01.mkv",
    width: 1920,
    height: 1080,
    duration_ms: 120_000,
    fps: 24,
    subtitle_streams: [],
  };
  const narrow: VideoMetaDto = {
    path: "/tmp/anchor-ep02.mkv",
    width: 1440,
    height: 1080,
    duration_ms: 120_000,
    fps: 24,
    subtitle_streams: [],
  };

  const makeLine = (id: number): SubtitleAnchorLineDto => ({
    id,
    cx: 0.5,
    cy: 0.9,
    height: 0.06,
    dedup_expand_x: 0.1,
    dedup_expand_y: 0,
  });

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(ipc.extractPreview).mockResolvedValue(preview("anchor-frame"));
    useProject.setState({
      videos: [wide, narrow],
      video: wide,
      selectionMode: "anchor",
      anchorLines: [],
      anchorLinesByVideo: {},
      activeAnchorId: null,
      frameAnchorProbes: [],
      anchorProbeGeneration: 0,
      hideAnchorDetections: false,
      timeMs: 0,
      requestId: 0,
    });
  });

  it("默认保持工字锚点模式，并可在 anchor / box 间切换", () => {
    const initial = useProject.getState();
    expect(initial.selectionMode).toBe("anchor");
    expect(initial.anchorLines).toEqual([]);
    expect(initial.activeAnchorId).toBeNull();
    expect(initial.frameAnchorProbes).toEqual([]);
    expect(initial.hideAnchorDetections).toBe(false);

    initial.setSelectionMode("box");
    expect(useProject.getState().selectionMode).toBe("box");
    useProject.getState().setSelectionMode("anchor");
    expect(useProject.getState().selectionMode).toBe("anchor");
  });

  it("有检测框时切到自由框会清空检测框并递增代次，但不改动隐藏开关", () => {
    const boxes = [{ x: 0.1, y: 0.2, w: 0.3, h: 0.4 }];
    useProject.setState({
      selectionMode: "anchor",
      frameDetectedBoxes: boxes,
      frameDetectionGeneration: 5,
      hideDetections: true,
      hideAnchorDetections: true,
    });

    useProject.getState().setSelectionMode("box");

    const state = useProject.getState();
    expect(state.selectionMode).toBe("box");
    expect(state.frameDetectedBoxes).toEqual([]);
    expect(state.frameDetectionGeneration).toBe(6);
    expect(state.hideDetections).toBe(true);
    expect(state.hideAnchorDetections).toBe(true);
  });

  it("addAnchorLine 递增分配唯一正整数 ID、默认底部居中并自动上移，满 6 条返回 null", () => {
    const state = useProject.getState();
    const first = state.addAnchorLine();
    expect(first).toBe(1);
    let current = useProject.getState();
    expect(current.anchorLines).toHaveLength(1);
    expect(current.activeAnchorId).toBe(1);
    expect(current.anchorLines[0]).toMatchObject({
      id: 1,
      cx: 0.5,
      cy: 0.9,
      height: 0.06,
      dedup_expand_x: 0.1,
      dedup_expand_y: 0,
    });
    expect(current.anchorLines[0].language).toBeUndefined();

    const second = state.addAnchorLine();
    expect(second).toBe(2);
    current = useProject.getState();
    expect(current.activeAnchorId).toBe(2);
    expect(current.anchorLines[1].cy).toBeLessThan(current.anchorLines[0].cy);
    expect(current.anchorLines[1].cy).toBeGreaterThanOrEqual(0);

    useProject.getState().removeAnchorLine(1);
    const third = state.addAnchorLine();
    expect(third).toBe(3);
    expect(useProject.getState().anchorLines.map((line) => line.id)).toEqual([2, 3]);

    while (useProject.getState().anchorLines.length < 6) {
      expect(state.addAnchorLine()).not.toBeNull();
    }
    expect(useProject.getState().anchorLines).toHaveLength(6);
    expect(state.addAnchorLine()).toBeNull();
    expect(useProject.getState().anchorLines).toHaveLength(6);
  });

  it("addAnchorLine 支持局部字段并对越界值做 clamp", () => {
    const safe = { x: 0.1, y: 0.76, w: 0.9, h: 0.08 };
    const id = useProject.getState().addAnchorLine({
      cx: 2,
      cy: -1,
      height: 0,
      dedup_expand_x: 9,
      dedup_expand_y: -3,
      language: "zh",
      vlm_safe_roi: safe,
    });
    expect(id).toBe(1);
    expect(useProject.getState().anchorLines[0]).toEqual({
      id: 1,
      cx: 1,
      cy: 0,
      height: 0.01,
      dedup_expand_x: 5,
      dedup_expand_y: 0,
      language: "zh",
      vlm_safe_roi: safe,
    });
  });

  it("updateAnchorLine 夹紧边界、忽略非有限数并支持语种/安全宽带", () => {
    const id = useProject.getState().addAnchorLine()!;
    useProject.getState().updateAnchorLine(id, {
      cx: -2,
      cy: 5,
      height: 0,
      dedup_expand_x: 99,
      dedup_expand_y: -1,
    });
    let line = useProject.getState().anchorLines[0];
    expect(line).toMatchObject({
      id,
      cx: 0,
      cy: 1,
      height: 0.01,
      dedup_expand_x: 5,
      dedup_expand_y: 0,
    });

    const safe = { x: 0.1, y: 0.7, w: 0.8, h: 0.1 };
    useProject.getState().updateAnchorLine(id, {
      cx: Number.NaN,
      cy: Number.POSITIVE_INFINITY,
      height: Number.NaN,
      dedup_expand_x: Number.NEGATIVE_INFINITY,
      dedup_expand_y: Number.NaN,
      language: "en",
      vlm_safe_roi: safe,
    });
    line = useProject.getState().anchorLines[0];
    expect(line).toMatchObject({
      id,
      cx: 0,
      cy: 1,
      height: 0.01,
      dedup_expand_x: 5,
      dedup_expand_y: 0,
      language: "en",
      vlm_safe_roi: safe,
    });

    // 更新不存在的 ID 不影响现有锚点。
    useProject.getState().updateAnchorLine(999, { cx: 0.2 });
    expect(useProject.getState().anchorLines[0]).toEqual(line);
  });

  it("removeAnchorLine 同步清理该 ID 的探针并维持合法选中态", () => {
    const first = useProject.getState().addAnchorLine()!;
    const second = useProject.getState().addAnchorLine()!;
    const third = useProject.getState().addAnchorLine()!;
    const probes: FrameAnchorProbeItemDto[] = [
      { anchor_id: first, matched: true, matched_boxes: [] },
      { anchor_id: second, matched: false, matched_boxes: [] },
      { anchor_id: third, matched: true, matched_boxes: [] },
    ];
    useProject.getState().setFrameAnchorProbes(
      probes,
      useProject.getState().anchorProbeGeneration,
    );

    // 删除非当前选中项：选中态不变，仅清理对应探针。
    useProject.getState().removeAnchorLine(first);
    let state = useProject.getState();
    expect(state.activeAnchorId).toBe(third);
    expect(state.frameAnchorProbes.map((probe) => probe.anchor_id)).toEqual([second, third]);

    // 删除当前选中项：回落到剩余首项。
    useProject.getState().removeAnchorLine(third);
    state = useProject.getState();
    expect(state.anchorLines.map((line) => line.id)).toEqual([second]);
    expect(state.activeAnchorId).toBe(second);
    expect(state.frameAnchorProbes.map((probe) => probe.anchor_id)).toEqual([second]);

    // 删除最后一项：选中态归 null。
    useProject.getState().removeAnchorLine(second);
    state = useProject.getState();
    expect(state.anchorLines).toEqual([]);
    expect(state.activeAnchorId).toBeNull();
    expect(state.frameAnchorProbes).toEqual([]);
  });

  it("replaceAnchorLines 按 ID 去重保序、截断 6 条、维持选中并清理全部旧探针", () => {
    useProject.getState().replaceAnchorLines([
      makeLine(1),
      makeLine(2),
      makeLine(1),
      makeLine(3),
      makeLine(4),
      makeLine(5),
      makeLine(6),
      makeLine(7),
    ]);
    let state = useProject.getState();
    expect(state.anchorLines.map((line) => line.id)).toEqual([1, 2, 3, 4, 5, 6]);
    expect(state.activeAnchorId).toBe(1);

    useProject.getState().selectAnchorLine(2);
    useProject.getState().setFrameAnchorProbes(
      [
        { anchor_id: 1, matched: true, matched_boxes: [] },
        { anchor_id: 2, matched: true, matched_boxes: [] },
        { anchor_id: 9, matched: false, matched_boxes: [] },
      ],
      useProject.getState().anchorProbeGeneration,
    );
    useProject.getState().replaceAnchorLines([makeLine(2), makeLine(1), makeLine(9)]);
    state = useProject.getState();
    expect(state.anchorLines.map((line) => line.id)).toEqual([2, 1, 9]);
    expect(state.activeAnchorId).toBe(2);
    expect(state.frameAnchorProbes).toEqual([]);

    // 原选中项被移除时回落首项。
    useProject.getState().replaceAnchorLines([makeLine(4)]);
    state = useProject.getState();
    expect(state.anchorLines.map((line) => line.id)).toEqual([4]);
    expect(state.activeAnchorId).toBe(4);
    expect(state.frameAnchorProbes).toEqual([]);

    useProject.getState().replaceAnchorLines([]);
    state = useProject.getState();
    expect(state.anchorLines).toEqual([]);
    expect(state.activeAnchorId).toBeNull();
  });

  it("selectAnchorLine 仅接受 null 或已存在的 ID", () => {
    const first = useProject.getState().addAnchorLine()!;
    const second = useProject.getState().addAnchorLine()!;

    useProject.getState().selectAnchorLine(first);
    expect(useProject.getState().activeAnchorId).toBe(first);

    useProject.getState().selectAnchorLine(999);
    expect(useProject.getState().activeAnchorId).toBe(first);

    useProject.getState().selectAnchorLine(null);
    expect(useProject.getState().activeAnchorId).toBeNull();

    useProject.getState().selectAnchorLine(second);
    expect(useProject.getState().activeAnchorId).toBe(second);
  });

  it("setFrameAnchorProbes / setHideAnchorDetections 更新实时探测框与隐藏开关", () => {
    const id = useProject.getState().addAnchorLine()!;
    const probes: FrameAnchorProbeItemDto[] = [
      {
        anchor_id: id,
        matched: true,
        dedup_roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.08 },
        ocr_roi: { x: 0.05, y: 0.79, w: 0.9, h: 0.1 },
        matched_boxes: [],
      },
    ];
    useProject
      .getState()
      .setFrameAnchorProbes(probes, useProject.getState().anchorProbeGeneration);
    expect(useProject.getState().frameAnchorProbes).toEqual(probes);
    expect(useProject.getState().frameAnchorProbes).not.toBe(probes);

    useProject.getState().setHideAnchorDetections(true);
    expect(useProject.getState().hideAnchorDetections).toBe(true);
    useProject.getState().setHideAnchorDetections(false);
    expect(useProject.getState().hideAnchorDetections).toBe(false);
  });

  it("切换视频按视频隔离锚点快照与探针，切回恢复锚点但重置选中与探针", async () => {
    useProject.getState().setSelectionMode("anchor");
    const safe = { x: 0.1, y: 0.76, w: 0.9, h: 0.08 };
    const id = useProject.getState().addAnchorLine({ vlm_safe_roi: safe })!;
    useProject.getState().setHideAnchorDetections(true);
    useProject.getState().setFrameAnchorProbes(
      [{ anchor_id: id, matched: true, matched_boxes: [] }],
      useProject.getState().anchorProbeGeneration,
    );
    const genBefore = useProject.getState().anchorProbeGeneration;

    await useProject.getState().selectVideo(narrow.path);
    let state = useProject.getState();
    expect(state.video?.path).toBe(narrow.path);
    expect(state.anchorLines).toEqual([]);
    expect(state.activeAnchorId).toBeNull();
    expect(state.frameAnchorProbes).toEqual([]);
    expect(state.anchorProbeGeneration).toBeGreaterThan(genBefore);

    // 切回 A：恢复 A 的锚点快照，但选中态与实时探针重置。
    await useProject.getState().selectVideo(wide.path);
    state = useProject.getState();
    expect(state.anchorLines).toEqual([
      expect.objectContaining({ id, vlm_safe_roi: safe }),
    ]);
    expect(state.activeAnchorId).toBeNull();
    expect(state.frameAnchorProbes).toEqual([]);

    useProject.getState().setFrameAnchorProbes(
      [{ anchor_id: id, matched: true, matched_boxes: [] }],
      useProject.getState().anchorProbeGeneration,
    );
    useProject.getState().clear();
    state = useProject.getState();
    expect(state.video).toBeUndefined();
    expect(state.selectionMode).toBe("anchor");
    expect(state.anchorLines).toEqual([]);
    expect(state.activeAnchorId).toBeNull();
    expect(state.frameAnchorProbes).toEqual([]);
    expect(state.hideAnchorDetections).toBe(false);
  });

  it("删除 A 自动切到未配置的 B 时 B 锚点为空，删除唯一当前视频清空锚点，删除非当前视频不影响当前编辑", async () => {
    const safe = { x: 0.1, y: 0.76, w: 0.9, h: 0.08 };
    useProject.getState().addAnchorLine({ vlm_safe_roi: safe });
    useProject.getState().setFrameAnchorProbes(
      [{ anchor_id: useProject.getState().activeAnchorId!, matched: true, matched_boxes: [] }],
      useProject.getState().anchorProbeGeneration,
    );

    // 删除非当前视频 B：当前视频 A 的锚点编辑与探针不受影响。
    await useProject.getState().removeVideos([narrow.path]);
    let state = useProject.getState();
    expect(state.video?.path).toBe(wide.path);
    expect(state.anchorLines).toHaveLength(1);
    expect(state.anchorLines[0].vlm_safe_roi).toEqual(safe);
    expect(state.activeAnchorId).toBe(1);
    expect(state.frameAnchorProbes).toHaveLength(1);
    expect(state.videos.map((video) => video.path)).toEqual([wide.path]);

    // 删除当前视频 A 并自动切到 B：B 从未配置，锚点/选中/探针均为空。
    useProject.setState({ videos: [wide, narrow], video: wide });
    await useProject.getState().removeVideos([wide.path]);
    state = useProject.getState();
    expect(state.video?.path).toBe(narrow.path);
    expect(state.anchorLines).toEqual([]);
    expect(state.activeAnchorId).toBeNull();
    expect(state.frameAnchorProbes).toEqual([]);

    // 删除唯一当前视频：无当前视频时清空锚点/选中/探针。
    useProject.setState({
      videos: [narrow],
      video: narrow,
      anchorLines: [makeLine(1)],
      anchorLinesByVideo: { [narrow.path]: [makeLine(1)] },
      activeAnchorId: 1,
      frameAnchorProbes: [{ anchor_id: 1, matched: true, matched_boxes: [] }],
    });
    await useProject.getState().removeVideos([narrow.path]);
    state = useProject.getState();
    expect(state.video).toBeUndefined();
    expect(state.anchorLines).toEqual([]);
    expect(state.activeAnchorId).toBeNull();
    expect(state.frameAnchorProbes).toEqual([]);
  });

  it("replaceAnchorLines 过滤非法 ID、去重并按上限 6 条规范化夹紧数值", () => {
    useProject.getState().replaceAnchorLines([
      makeLine(0),
      makeLine(-1),
      { ...makeLine(1), id: Number.NaN },
      { ...makeLine(1), id: Number.POSITIVE_INFINITY },
      { ...makeLine(1), id: 1.5 },
      makeLine(4294967296),
      { ...makeLine(1), cx: 2, cy: -1, height: 0, dedup_expand_x: 99, dedup_expand_y: -3 },
      makeLine(1),
      makeLine(2),
      makeLine(3),
      makeLine(4),
      makeLine(5),
      makeLine(6),
      makeLine(7),
    ]);
    let state = useProject.getState();
    expect(state.anchorLines.map((line) => line.id)).toEqual([1, 2, 3, 4, 5, 6]);
    expect(state.anchorLines[0]).toMatchObject({
      id: 1,
      cx: 1,
      cy: 0,
      height: 0.01,
      dedup_expand_x: 5,
      dedup_expand_y: 0,
    });

    // 非有限数值不得原样入库，回退到合法默认值。
    useProject.getState().replaceAnchorLines([
      {
        id: 1,
        cx: Number.NaN,
        cy: Number.POSITIVE_INFINITY,
        height: Number.NaN,
        dedup_expand_x: Number.NEGATIVE_INFINITY,
        dedup_expand_y: Number.NaN,
      },
    ]);
    state = useProject.getState();
    expect(state.anchorLines).toEqual([makeLine(1)]);
  });

  it("addAnchorLine 在最大 u32 已占用时扫描分配未占用的正 u32 ID", () => {
    useProject.getState().replaceAnchorLines([makeLine(0xffffffff)]);
    const added = useProject.getState().addAnchorLine();
    expect(added).toBe(1);
    let ids = useProject.getState().anchorLines.map((line) => line.id);
    expect(ids).toEqual([0xffffffff, 1]);
    expect(new Set(ids).size).toBe(ids.length);

    useProject.getState().replaceAnchorLines([makeLine(1), makeLine(0xffffffff)]);
    const next = useProject.getState().addAnchorLine();
    expect(next).toBe(2);
    ids = useProject.getState().anchorLines.map((line) => line.id);
    expect(new Set(ids).size).toBe(ids.length);
  });

  it("vlm_safe_roi 更新时拒绝非有限与退化框、支持 null 清除并按画布裁剪", () => {
    const original = { x: 0.1, y: 0.7, w: 0.8, h: 0.1 };
    const id = useProject.getState().addAnchorLine({ vlm_safe_roi: original })!;
    expect(useProject.getState().anchorLines[0].vlm_safe_roi).toEqual(original);

    useProject
      .getState()
      .updateAnchorLine(id, { vlm_safe_roi: { ...original, x: Number.NaN } });
    expect(useProject.getState().anchorLines[0].vlm_safe_roi).toEqual(original);

    useProject
      .getState()
      .updateAnchorLine(id, { vlm_safe_roi: { ...original, w: Number.POSITIVE_INFINITY } });
    expect(useProject.getState().anchorLines[0].vlm_safe_roi).toEqual(original);

    useProject.getState().updateAnchorLine(id, {
      vlm_safe_roi: { x: 0.75, y: 0.75, w: 0.5, h: 0.5 },
    });
    expect(useProject.getState().anchorLines[0].vlm_safe_roi).toEqual({
      x: 0.75,
      y: 0.75,
      w: 0.25,
      h: 0.25,
    });

    // 裁剪后退化的输入不覆盖旧合法值。
    useProject.getState().updateAnchorLine(id, {
      vlm_safe_roi: { x: 1, y: 0.5, w: 0.2, h: 0.2 },
    });
    expect(useProject.getState().anchorLines[0].vlm_safe_roi).toEqual({
      x: 0.75,
      y: 0.75,
      w: 0.25,
      h: 0.25,
    });

    useProject.getState().updateAnchorLine(id, { vlm_safe_roi: null });
    expect(useProject.getState().anchorLines[0].vlm_safe_roi).toBeNull();

    // 新增/替换遇到退化输入时丢弃。
    const added = useProject.getState().addAnchorLine({
      vlm_safe_roi: { x: 1, y: 0.5, w: 0.2, h: 0.2 },
    });
    expect(
      useProject.getState().anchorLines.find((line) => line.id === added)?.vlm_safe_roi ?? null,
    ).toBeNull();
    useProject
      .getState()
      .replaceAnchorLines([{ ...makeLine(1), vlm_safe_roi: { x: Number.NaN, y: 0, w: 1, h: 1 } }]);
    expect(useProject.getState().anchorLines[0].vlm_safe_roi ?? null).toBeNull();
  });

  it("更新锚点几何时只清理对应 ID 探针，replace 清空旧探针并过滤未知锚点", () => {
    const first = useProject.getState().addAnchorLine()!;
    const second = useProject.getState().addAnchorLine()!;
    useProject.getState().setFrameAnchorProbes(
      [
        { anchor_id: first, matched: true, matched_boxes: [] },
        { anchor_id: second, matched: true, matched_boxes: [] },
      ],
      useProject.getState().anchorProbeGeneration,
    );
    expect(useProject.getState().frameAnchorProbes.map((probe) => probe.anchor_id)).toEqual([
      first,
      second,
    ]);

    const genBefore = useProject.getState().anchorProbeGeneration;
    useProject.getState().updateAnchorLine(first, { cy: 0.5 });
    let state = useProject.getState();
    expect(state.frameAnchorProbes.map((probe) => probe.anchor_id)).toEqual([second]);
    expect(state.anchorProbeGeneration).toBeGreaterThan(genBefore);

    useProject.getState().setFrameAnchorProbes(
      [
        { anchor_id: first, matched: true, matched_boxes: [] },
        { anchor_id: second, matched: true, matched_boxes: [] },
      ],
      state.anchorProbeGeneration,
    );
    expect(useProject.getState().frameAnchorProbes).toHaveLength(2);

    // 同 ID、不同 height 整组替换后旧探针必须清空。
    useProject.getState().replaceAnchorLines(
      useProject
        .getState()
        .anchorLines.map((line) => (line.id === first ? { ...line, height: 0.2 } : line)),
    );
    state = useProject.getState();
    expect(state.frameAnchorProbes).toEqual([]);

    // 未知锚点 ID 的探针不会滞留入库。
    useProject.getState().setFrameAnchorProbes(
      [{ anchor_id: 999, matched: true, matched_boxes: [] }],
      useProject.getState().anchorProbeGeneration,
    );
    expect(useProject.getState().frameAnchorProbes).toEqual([]);
  });

  it("探针写入缺少代次时拒绝，旧代次不覆盖当前结果", () => {
    const id = useProject.getState().addAnchorLine()!;
    const genBefore = useProject.getState().anchorProbeGeneration;
    useProject.getState().updateAnchorLine(id, { cy: 0.5 });
    expect(useProject.getState().anchorProbeGeneration).toBeGreaterThan(genBefore);

    // 模拟旧请求结果在运行时缺失 expectedGeneration 写回。
    // @ts-expect-error expectedGeneration 为必填参数
    useProject.getState().setFrameAnchorProbes([
      { anchor_id: id, matched: true, matched_boxes: [] },
    ]);
    expect(useProject.getState().frameAnchorProbes).toEqual([]);

    const currentGen = useProject.getState().anchorProbeGeneration;
    useProject.getState().setFrameAnchorProbes(
      [
        { anchor_id: id, matched: true, matched_boxes: [] },
        { anchor_id: 999, matched: true, matched_boxes: [] },
      ],
      currentGen,
    );
    let state = useProject.getState();
    expect(state.frameAnchorProbes).toHaveLength(1);
    expect(state.frameAnchorProbes[0]).toMatchObject({ anchor_id: id, matched: true });

    // 修改前旧代次提交的 matched:false 不得覆盖当前 matched:true。
    useProject.getState().setFrameAnchorProbes(
      [{ anchor_id: id, matched: false, matched_boxes: [] }],
      genBefore,
    );
    state = useProject.getState();
    expect(state.frameAnchorProbes).toHaveLength(1);
    expect(state.frameAnchorProbes[0]).toMatchObject({ anchor_id: id, matched: true });
  });

  it("探针过期代次响应在切视频、seek 与 clear 后均被拒绝，当前代次可写回", async () => {
    const id = useProject.getState().addAnchorLine()!;
    const makeProbes = (): FrameAnchorProbeItemDto[] => [
      { anchor_id: id, matched: true, matched_boxes: [] },
    ];

    // 1) A 发起请求后切 B 再切回 A：旧代次响应都必须被拒绝。
    const staleSwitch = deferred<FrameAnchorProbeItemDto[]>();
    const genOnA = useProject.getState().anchorProbeGeneration;
    await useProject.getState().selectVideo(narrow.path);
    expect(useProject.getState().anchorProbeGeneration).toBeGreaterThan(genOnA);
    staleSwitch.resolve(makeProbes());
    useProject.getState().setFrameAnchorProbes(await staleSwitch.promise, genOnA);
    expect(useProject.getState().frameAnchorProbes).toEqual([]);

    await useProject.getState().selectVideo(wide.path);
    expect(useProject.getState().anchorLines.map((line) => line.id)).toEqual([id]);
    const genBackA = useProject.getState().anchorProbeGeneration;
    expect(genBackA).toBeGreaterThan(genOnA);
    useProject.getState().setFrameAnchorProbes(makeProbes(), genOnA);
    expect(useProject.getState().frameAnchorProbes).toEqual([]);
    useProject.getState().setFrameAnchorProbes(makeProbes(), genBackA);
    expect(useProject.getState().frameAnchorProbes.map((probe) => probe.anchor_id)).toEqual([
      id,
    ]);

    // 2) seek 跳到新时间：清空探针并递增代次，旧代次拒绝、当前代次可提交。
    const staleSeek = deferred<FrameAnchorProbeItemDto[]>();
    const genBeforeSeek = useProject.getState().anchorProbeGeneration;
    await useProject.getState().seek(5_000);
    let state = useProject.getState();
    expect(state.timeMs).toBe(5_000);
    expect(state.frameAnchorProbes).toEqual([]);
    expect(state.anchorProbeGeneration).toBeGreaterThan(genBeforeSeek);
    staleSeek.resolve(makeProbes());
    useProject.getState().setFrameAnchorProbes(await staleSeek.promise, genBeforeSeek);
    expect(useProject.getState().frameAnchorProbes).toEqual([]);
    useProject
      .getState()
      .setFrameAnchorProbes(makeProbes(), useProject.getState().anchorProbeGeneration);
    expect(useProject.getState().frameAnchorProbes.map((probe) => probe.anchor_id)).toEqual([
      id,
    ]);

    // 3) clear 后旧代次响应被拒绝且恢复初始锚点状态。
    const staleClear = deferred<FrameAnchorProbeItemDto[]>();
    const genBeforeClear = useProject.getState().anchorProbeGeneration;
    useProject.getState().clear();
    state = useProject.getState();
    expect(state.anchorProbeGeneration).toBeGreaterThan(genBeforeClear);
    staleClear.resolve(makeProbes());
    useProject.getState().setFrameAnchorProbes(await staleClear.promise, genBeforeClear);
    expect(useProject.getState().frameAnchorProbes).toEqual([]);
    expect(useProject.getState().anchorLines).toEqual([]);
  });
});

describe("useProject 混合区域与辅助框", () => {
  const wide: VideoMetaDto = {
    path: "/tmp/mixed-ep01.mkv",
    width: 1920,
    height: 1080,
    duration_ms: 120_000,
    fps: 24,
    subtitle_streams: [],
  };
  const narrow: VideoMetaDto = {
    path: "/tmp/mixed-ep02.mkv",
    width: 1440,
    height: 1080,
    duration_ms: 120_000,
    fps: 24,
    subtitle_streams: [],
  };

  const makeLine = (
    id: number,
    extra: Partial<SubtitleAnchorLineDto> = {},
  ): SubtitleAnchorLineDto => ({
    id,
    cx: 0.5,
    cy: 0.9,
    height: 0.06,
    dedup_expand_x: 0.1,
    dedup_expand_y: 0,
    ...extra,
  });

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(ipc.extractPreview).mockResolvedValue(preview("mixed-frame"));
    useProject.setState({
      videos: [wide, narrow],
      video: wide,
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
      showAuxiliaryBoxes: false,
      hiddenRegionIds: {},
      hideAllRegionOverlays: false,
      selectionMode: "anchor",
      anchorLines: [],
      anchorLinesByVideo: {},
      activeAnchorId: null,
      frameAnchorProbes: [],
      anchorProbeGeneration: 0,
      frameDetectedBoxes: [],
      frameDetectionGeneration: 0,
      hideAnchorDetections: false,
      hideDetections: false,
      timeMs: 0,
      requestId: 0,
      isPlaying: false,
      playbackRate: 1,
      volume: 1,
      muted: false,
      playbackSession: null,
      playbackLoading: false,
      playbackError: null,
    });
  });

  it("同画布混合添加锚点字幕行与区域框，分配槽位/锚点 ID 且总数不超过 6", () => {
    const first = useProject.getState().addAnchorRegion();
    expect(first).not.toBeNull();
    expect(first!.slot).toBe(1);
    expect(first!.anchor).toMatchObject({
      id: 1,
      cx: 0.5,
      cy: 0.9,
      height: 0.06,
      dedup_expand_x: 0.1,
      dedup_expand_y: 0,
    });
    expect(first!.language).toBe("auto");
    expect(first!.origin).toBe("manual");

    const box = useProject
      .getState()
      .addBoxRegion(
        { x: 0.1, y: 0.2, w: 0.5, h: 0.12 },
        { language: "en", alignment: "an5", wrap: { prefix: "<", suffix: ">" }, origin: "preset" },
      );
    expect(box).not.toBeNull();
    expect(box!.slot).toBe(2);
    expect(box!.anchor).toBeUndefined();
    expect(box!.language).toBe("en");
    expect(box!.alignment).toBe("an5");
    expect(box!.wrap).toEqual({ prefix: "<", suffix: ">" });
    expect(box!.origin).toBe("preset");
    expect(useProject.getState().activeRegionId).toBe(box!.id);

    const second = useProject.getState().addAnchorRegion({
      cy: 0.75,
      language: "zh",
      alignment: "an8",
      wrap: { prefix: "(", suffix: ")" },
      origin: "manual",
    });
    expect(second).not.toBeNull();
    expect(second!.slot).toBe(3);
    expect(second!.anchor).toMatchObject({ id: 2, cy: 0.75, language: "zh" });
    expect(second!.language).toBe("zh");
    expect(second!.alignment).toBe("an8");
    expect(second!.wrap).toEqual({ prefix: "(", suffix: ")" });

    for (let i = 0; i < 3; i += 1) {
      expect(
        useProject.getState().addBoxRegion({ x: 0.1 + i * 0.05, y: 0.3, w: 0.4, h: 0.1 }),
      ).not.toBeNull();
    }
    let state = useProject.getState();
    expect(state.regions).toHaveLength(6);
    expect(new Set(state.regions.map((region) => region.slot)).size).toBe(6);
    expect(new Set(state.regions.map((region) => region.id)).size).toBe(6);
    const anchors = state.regions.filter((region) => region.anchor);
    expect(anchors).toHaveLength(2);
    expect(anchors.map((region) => region.anchor!.id)).toEqual([1, 2]);
    expect(state.regionsByVideo[wide.path]).toEqual(state.regions);
    expect(state.regionsByVideo[wide.path]).not.toBe(state.regions);

    expect(useProject.getState().addAnchorRegion()).toBeNull();
    expect(useProject.getState().addBoxRegion()).toBeNull();
    state = useProject.getState();
    expect(state.regions).toHaveLength(6);
  });

  it("updateAnchorRegion 更新 cy/height 清除旧 vlm_safe_roi 并重算 roi，非法合并拒绝", () => {
    const safe = { x: 0.1, y: 0.7, w: 0.8, h: 0.1 };
    const created = useProject.getState().addAnchorRegion({
      language: "zh",
      vlm_safe_roi: safe,
      alignment: "an8",
      wrap: { prefix: "[", suffix: "]" },
    })!;
    expect(created).not.toBeNull();

    let region = useProject.getState().regions.find((item) => item.id === created.id)!;
    expect(region.language).toBe("zh");
    expect(region.anchor?.vlm_safe_roi).toEqual(safe);
    expect(region.anchor?.vlm_safe_roi).not.toBe(safe);
    expect(region.roi).toEqual(safe);

    expect(useProject.getState().updateAnchorRegion(created.id, { language: null })).toBe(true);
    region = useProject.getState().regions.find((item) => item.id === created.id)!;
    expect(region.language).toBe("auto");
    expect(region.anchor?.vlm_safe_roi).toEqual(safe);

    // cy 变化且未显式提供新安全宽带：清空旧值并重算全宽行带 ROI。
    expect(useProject.getState().updateAnchorRegion(created.id, { cy: 0.5 })).toBe(true);
    region = useProject.getState().regions.find((item) => item.id === created.id)!;
    expect(region.anchor?.cy).toBe(0.5);
    expect(region.anchor?.vlm_safe_roi).toBeUndefined();
    expect(region.roi).not.toEqual(safe);
    expect(region.roi).toMatchObject({ x: 0, w: 1 });
    expect(region.alignment).toBe("an8");
    expect(region.wrap).toEqual({ prefix: "[", suffix: "]" });

    const nextSafe = { x: 0.2, y: 0.3, w: 0.5, h: 0.1 };
    expect(
      useProject.getState().updateAnchorRegion(created.id, {
        height: 0.12,
        vlm_safe_roi: nextSafe,
      }),
    ).toBe(true);
    region = useProject.getState().regions.find((item) => item.id === created.id)!;
    expect(region.anchor?.height).toBe(0.12);
    expect(region.anchor?.vlm_safe_roi).toEqual(nextSafe);
    expect(region.anchor?.vlm_safe_roi).not.toBe(nextSafe);
    expect(region.roi).toEqual(nextSafe);

    // height 变化且未显式提供新安全宽带：同样清空旧值。
    expect(useProject.getState().updateAnchorRegion(created.id, { height: 0.2 })).toBe(true);
    region = useProject.getState().regions.find((item) => item.id === created.id)!;
    expect(region.anchor?.height).toBe(0.2);
    expect(region.anchor?.vlm_safe_roi).toBeUndefined();
    expect(region.roi).toMatchObject({ x: 0, w: 1 });

    // 非法合并结果被拒绝，原状态保持不变。
    const before = structuredClone(region);
    expect(useProject.getState().updateAnchorRegion(created.id, { cx: 2 })).toBe(false);
    expect(useProject.getState().updateAnchorRegion(created.id, { height: 0 })).toBe(false);
    expect(
      useProject.getState().updateAnchorRegion(created.id, { cy: Number.NaN }),
    ).toBe(false);
    expect(
      useProject.getState().updateAnchorRegion(created.id, {
        language: 123 as unknown as string,
      }),
    ).toBe(false);
    expect(
      useProject.getState().updateAnchorRegion(created.id, {
        vlm_safe_roi: { x: Number.NaN, y: 0, w: 1, h: 1 },
      }),
    ).toBe(false);
    const afterInvalid = useProject.getState().regions.find((item) => item.id === created.id)!;
    expect(afterInvalid).toEqual(before);

    const box = useProject.getState().addBoxRegion({ x: 0.1, y: 0.3, w: 0.4, h: 0.1 })!;
    expect(useProject.getState().updateAnchorRegion(box.id, { cy: 0.4 })).toBe(false);
    expect(useProject.getState().updateAnchorRegion("missing-id", { cy: 0.4 })).toBe(false);
  });

  it("replaceAnchorRegions 默认保留自由框、优先新锚点并限制上限且 slot/id 唯一", () => {
    for (let i = 0; i < 5; i += 1) {
      expect(
        useProject.getState().addBoxRegion({ x: 0.05 + i * 0.02, y: 0.2, w: 0.5, h: 0.1 }),
      ).not.toBeNull();
    }
    const existingBoxes = useProject.getState().regions;
    expect(existingBoxes).toHaveLength(5);

    const result = useProject.getState().replaceAnchorRegions([
      makeLine(1, { cy: 0.85 }),
      makeLine(2, { cy: 0.75 }),
    ]);
    expect(result).toHaveLength(6);
    const anchors = result.filter((region) => region.anchor);
    const boxes = result.filter((region) => !region.anchor);
    expect(anchors).toHaveLength(2);
    expect(boxes).toHaveLength(4);
    expect(anchors.map((region) => region.anchor!.id)).toEqual([1, 2]);
    // 新锚点优先占槽位，既有 box 按原序填充剩余槽位，第 5 个 box 受 6 上限裁剪。
    expect(boxes.map((region) => region.id)).toEqual(
      existingBoxes.slice(0, 4).map((region) => region.id),
    );
    expect(result.map((region) => region.slot)).toEqual([1, 2, 3, 4, 5, 6]);
    expect(new Set(result.map((region) => region.id)).size).toBe(6);

    let state = useProject.getState();
    expect(state.regions).toEqual(result);
    expect(state.regionsByVideo[wide.path]).toEqual(result);
    expect(state.activeRegionId && state.regions.some((r) => r.id === state.activeRegionId)).toBe(
      true,
    );

    const pure = useProject
      .getState()
      .replaceAnchorRegions([makeLine(5, { cy: 0.8 }), makeLine(6, { cy: 0.7 })], {
        preserveBoxRegions: false,
      });
    expect(pure).toHaveLength(2);
    expect(pure.every((region) => region.anchor)).toBe(true);
    expect(pure.map((region) => region.slot)).toEqual([1, 2]);
    state = useProject.getState();
    expect(state.regions).toEqual(pure);
    expect(state.regions.every((region) => region.anchor)).toBe(true);

    // 指定非当前视频时只更新其存档，不影响当前视频。
    const beforeCurrent = useProject.getState().regions;
    const forNarrow = useProject
      .getState()
      .replaceAnchorRegions([makeLine(9, { cy: 0.6 })], { videoPath: narrow.path });
    expect(forNarrow).toHaveLength(1);
    expect(useProject.getState().regions).toEqual(beforeCurrent);
    expect(useProject.getState().regionsByVideo[narrow.path]).toEqual(forNarrow);
  });

  it("replaceAnchorRegions preferExistingBoxes 优先保留既有 box 并仅用剩余槽位接纳锚点", () => {
    const box = useProject.getState().addBoxRegion(
      { x: 0.12, y: 0.34, w: 0.56, h: 0.12 },
      {
        language: "en",
        alignment: "an5",
        wrap: { prefix: "<", suffix: ">" },
        origin: "preset",
      },
    )!;
    expect(box).not.toBeNull();

    const sixLines = [1, 2, 3, 4, 5, 6].map((id) =>
      makeLine(id, { cy: 0.1 + id * 0.1 }),
    );
    const result = useProject.getState().replaceAnchorRegions(sixLines, {
      preserveBoxRegions: true,
      preferExistingBoxes: true,
    });
    expect(result).toHaveLength(6);
    const boxes = result.filter((region) => !region.anchor);
    expect(boxes).toHaveLength(1);
    expect(boxes[0]).toMatchObject({
      id: box.id,
      roi: box.roi,
      language: "en",
      alignment: "an5",
      wrap: { prefix: "<", suffix: ">" },
      origin: "preset",
    });
    const anchors = result.filter((region) => region.anchor);
    expect(anchors).toHaveLength(5);
    expect(anchors.map((region) => region.anchor!.id)).toEqual([1, 2, 3, 4, 5]);
    expect(result.map((region) => region.slot)).toEqual([1, 2, 3, 4, 5, 6]);
    expect(new Set(result.map((region) => region.id)).size).toBe(6);
    expect(new Set(anchors.map((region) => region.anchor!.id)).size).toBe(5);
    expect(useProject.getState().regions).toEqual(result);
    expect(useProject.getState().regionsByVideo[wide.path]).toEqual(result);

    // 6 个有效 box + 1 条合法锚点：保留全部 6 个 box，不新增锚点。
    useProject.setState({
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
    });
    for (let i = 0; i < 6; i += 1) {
      expect(
        useProject
          .getState()
          .addBoxRegion({ x: 0.05 + i * 0.02, y: 0.2, w: 0.5, h: 0.1 }),
      ).not.toBeNull();
    }
    const fullBoxes = useProject.getState().regions;
    expect(fullBoxes).toHaveLength(6);

    const unchanged = useProject.getState().replaceAnchorRegions(
      [makeLine(1, { cy: 0.85 })],
      { preserveBoxRegions: true, preferExistingBoxes: true },
    );
    expect(unchanged).toEqual(fullBoxes);
    expect(unchanged.every((region) => !region.anchor)).toBe(true);
    expect(useProject.getState().regions).toEqual(fullBoxes);
    expect(useProject.getState().regionsByVideo[wide.path]).toEqual(fullBoxes);
  });

  it("混合区域删除锚点并复用同一数字 ID 时清理探测缓存并推进代次", () => {
    const box = useProject
      .getState()
      .addBoxRegion({ x: 0.1, y: 0.2, w: 0.5, h: 0.1 })!;
    const anchor = useProject.getState().addAnchorRegion()!;
    expect(box).not.toBeNull();
    expect(anchor).not.toBeNull();
    expect(anchor.anchor?.id).toBe(1);

    useProject.getState().setFrameAnchorProbes(
      [{ anchor_id: 1, matched: true, matched_boxes: [] }],
      useProject.getState().anchorProbeGeneration,
    );
    expect(useProject.getState().frameAnchorProbes).toHaveLength(1);

    const genBeforeRemove = useProject.getState().anchorProbeGeneration;
    useProject.getState().removeRegion(anchor.id);
    let state = useProject.getState();
    expect(state.regions).toHaveLength(1);
    expect(state.regions[0].id).toBe(box.id);
    expect(state.frameAnchorProbes).toEqual([]);
    expect(state.anchorProbeGeneration).toBeGreaterThan(genBeforeRemove);

    // 同帧立刻新增同数字 anchor.id = 1 的新锚点：旧缓存不得复活。
    const replacement = useProject.getState().addAnchorRegion();
    expect(replacement?.anchor?.id).toBe(1);
    state = useProject.getState();
    expect(state.frameAnchorProbes).toEqual([]);
    expect(state.frameAnchorProbes.some((probe) => probe.anchor_id === 1)).toBe(false);
    expect(state.anchorProbeGeneration).toBeGreaterThan(genBeforeRemove + 1);

    // 旧代次响应不得写回新锚点。
    useProject.getState().setFrameAnchorProbes(
      [{ anchor_id: 1, matched: true, matched_boxes: [] }],
      genBeforeRemove,
    );
    expect(useProject.getState().frameAnchorProbes).toEqual([]);
  });

  it("migrateLegacySelection 兼容旧 anchor 模式与 box 模式并写入目标视频", () => {
    const lines = [makeLine(2, { cy: 0.8 }), makeLine(5, { cy: 0.7 })];
    const migratedAnchor = useProject.getState().migrateLegacySelection({
      selectionMode: "anchor",
      anchorLines: lines,
    });
    expect(migratedAnchor).toHaveLength(2);
    expect(migratedAnchor.every((region) => region.anchor)).toBe(true);
    expect(migratedAnchor.map((region) => region.anchor!.id)).toEqual([2, 5]);
    expect(useProject.getState().regions).toEqual(migratedAnchor);
    expect(useProject.getState().regionsByVideo[wide.path]).toEqual(migratedAnchor);

    const box = useProject.getState().addBoxRegion({ x: 0.1, y: 0.2, w: 0.6, h: 0.1 })!;
    const contaminated = { ...box, anchor: makeLine(9) };
    const beforeCurrent = useProject.getState().regions;
    const migratedBox = useProject.getState().migrateLegacySelection(
      { selectionMode: "box", regions: [contaminated] },
      narrow.path,
    );
    expect(migratedBox).toHaveLength(1);
    expect(migratedBox[0].anchor).toBeUndefined();
    expect(migratedBox[0].id).toBe(box.id);
    expect(useProject.getState().regionsByVideo[narrow.path]).toEqual(migratedBox);
    expect(useProject.getState().regions).toEqual(beforeCurrent);
  });

  it("replaceAnchorRegions / migrateLegacySelection 遇到重复 anchor.id 保留两行且 anchor.id 唯一", () => {
    const duplicates = [
      makeLine(1, { cx: 0.5, cy: 0.2, height: 0.08, dedup_expand_x: 0.1, dedup_expand_y: 0 }),
      makeLine(1, { cx: 0.5, cy: 0.8, height: 0.08, dedup_expand_x: 0.1, dedup_expand_y: 0 }),
    ];
    const replaced = useProject
      .getState()
      .replaceAnchorRegions(duplicates, { preserveBoxRegions: false });
    expect(replaced).toHaveLength(2);
    expect(replaced.every((region) => region.anchor)).toBe(true);
    expect(new Set(replaced.map((region) => region.id)).size).toBe(2);
    const replacedAnchorIds = replaced.map((region) => region.anchor!.id);
    expect(new Set(replacedAnchorIds).size).toBe(2);
    for (const anchorId of replacedAnchorIds) {
      expect(Number.isInteger(anchorId)).toBe(true);
      expect(anchorId).toBeGreaterThanOrEqual(1);
      expect(anchorId).toBeLessThanOrEqual(0xffffffff);
    }
    expect([...replacedAnchorIds].sort((a, b) => a - b)).toEqual([1, 2]);
    expect(useProject.getState().regions).toEqual(replaced);

    const migrated = useProject.getState().migrateLegacySelection({
      anchorLines: duplicates,
    });
    expect(migrated).toHaveLength(2);
    expect(new Set(migrated.map((region) => region.id)).size).toBe(2);
    const migratedAnchorIds = migrated.map((region) => region.anchor!.id);
    expect(new Set(migratedAnchorIds).size).toBe(2);
    for (const anchorId of migratedAnchorIds) {
      expect(Number.isInteger(anchorId)).toBe(true);
      expect(anchorId).toBeGreaterThanOrEqual(1);
      expect(anchorId).toBeLessThanOrEqual(0xffffffff);
    }
    expect([...migratedAnchorIds].sort((a, b) => a - b)).toEqual([1, 2]);
    expect(useProject.getState().regions).toEqual(migrated);
  });

  it("切换视频、修改字段、复制到全部视频与删除区域时 anchor 完整深拷贝保留", async () => {
    const safe = { x: 0.1, y: 0.7, w: 0.8, h: 0.1 };
    const created = useProject.getState().addAnchorRegion({
      language: "zh",
      vlm_safe_roi: safe,
      alignment: "an8",
      wrap: { prefix: "(", suffix: ")" },
    })!;
    const box = useProject.getState().addBoxRegion({ x: 0.1, y: 0.3, w: 0.5, h: 0.1 })!;
    expect(useProject.getState().regions[0].anchor?.vlm_safe_roi).toEqual(safe);
    expect(useProject.getState().regions[0].anchor?.vlm_safe_roi).not.toBe(safe);
    expect(useProject.getState().regions[0].anchor?.vlm_safe_roi).not.toBe(
      useProject.getState().regionsByVideo[wide.path][0].anchor?.vlm_safe_roi,
    );

    // 修改对齐 / 语言 / 首尾包装：anchor 完整保留。
    useProject.getState().updateRegion(created.id, {
      alignment: "an5",
      language: "en",
      wrap: { prefix: "[", suffix: "]" },
    });
    let region = useProject.getState().regions.find((item) => item.id === created.id)!;
    expect(region.alignment).toBe("an5");
    expect(region.language).toBe("en");
    expect(region.wrap).toEqual({ prefix: "[", suffix: "]" });
    expect(region.anchor).toEqual(
      expect.objectContaining({ id: 1, cy: 0.9, height: 0.06, language: "zh" }),
    );
    expect(region.anchor?.vlm_safe_roi).toEqual(safe);

    // 切换视频：重新装载深拷贝，anchor 不丢且不共享引用。
    const wideBefore = useProject.getState().regions;
    const wideStoredBefore = useProject.getState().regionsByVideo[wide.path];
    await useProject.getState().selectVideo(narrow.path);
    const narrowAnchor = useProject.getState().regions.find((item) => item.anchor)!;
    const wideAnchor = wideBefore.find((item) => item.anchor)!;
    expect(narrowAnchor.anchor).toEqual(wideAnchor.anchor);
    expect(narrowAnchor.anchor).not.toBe(wideAnchor.anchor);
    expect(narrowAnchor.anchor?.vlm_safe_roi).not.toBe(wideAnchor.anchor?.vlm_safe_roi);

    await useProject.getState().selectVideo(wide.path);
    const restored = useProject.getState().regions.find((item) => item.id === created.id)!;
    expect(restored.anchor).toEqual(region.anchor);
    expect(restored.anchor?.vlm_safe_roi).toEqual(safe);
    expect(restored.anchor?.vlm_safe_roi).not.toBe(
      wideStoredBefore.find((item) => item.id === created.id)?.anchor?.vlm_safe_roi,
    );

    // 应用到其他视频：混合区域连同 anchor 深拷贝且重新生成 id，无引用共享。
    const applied = useProject.getState().applyRegionsToVideos([narrow.path]);
    expect(applied.count).toBe(1);
    const copied = useProject.getState().regionsByVideo[narrow.path];
    expect(copied).toHaveLength(2);
    const sourceAnchorRegion = useProject.getState().regions.find((item) => item.anchor)!;
    const copiedAnchorRegion = copied.find((item) => item.anchor)!;
    expect(copiedAnchorRegion.anchor).toEqual(sourceAnchorRegion.anchor);
    expect(copiedAnchorRegion.id).not.toBe(sourceAnchorRegion.id);
    expect(copiedAnchorRegion.anchor).not.toBe(sourceAnchorRegion.anchor);
    expect(copiedAnchorRegion.anchor?.vlm_safe_roi).not.toBe(
      sourceAnchorRegion.anchor?.vlm_safe_roi,
    );
    expect(copiedAnchorRegion.roi).not.toBe(sourceAnchorRegion.roi);
    expect(copiedAnchorRegion.wrap).not.toBe(sourceAnchorRegion.wrap);

    // 移除单个框区域：剩余锚点区域保留并深拷贝。
    useProject.getState().removeRegion(box.id);
    const afterRemove = useProject.getState().regions.find((item) => item.anchor)!;
    expect(afterRemove.anchor).toEqual(sourceAnchorRegion.anchor);
    expect(afterRemove.anchor).not.toBe(
      useProject.getState().regionsByVideo[wide.path].find((item) => item.anchor)?.anchor,
    );
    expect(afterRemove.anchor?.vlm_safe_roi).toEqual(safe);
  });

  it("addAnchorRegion 清理 resetRegions 的 0x0 占位框并正确计算容量与槽位", () => {
    useProject.getState().resetRegions();
    expect(useProject.getState().regions).toHaveLength(1);
    expect(hasRoi(useProject.getState().regions[0].roi)).toBe(false);

    const created = useProject.getState().addAnchorRegion();
    expect(created).not.toBeNull();
    expect(created!.slot).toBe(1);
    const afterOne = useProject.getState();
    expect(afterOne.regions).toHaveLength(1);
    expect(afterOne.regions[0].anchor).toBeTruthy();
    expect(afterOne.regions.some((region) => !hasRoi(region.roi) && !region.anchor)).toBe(false);

    useProject.getState().resetRegions();
    for (let i = 0; i < 6; i += 1) {
      expect(useProject.getState().addAnchorRegion()).not.toBeNull();
    }
    const afterSix = useProject.getState();
    expect(afterSix.regions).toHaveLength(6);
    expect(afterSix.regions.every((region) => region.anchor)).toBe(true);
    expect(afterSix.regions.map((region) => region.slot)).toEqual([1, 2, 3, 4, 5, 6]);
    expect(useProject.getState().addAnchorRegion()).toBeNull();
  });

  it("replaceAnchorRegions 保留 box 时排除 0x0 占位框且空结果清理 activeRegionId", () => {
    useProject.getState().resetRegions();
    const result = useProject.getState().replaceAnchorRegions([makeLine(1)]);
    expect(result).toHaveLength(1);
    expect(result[0].slot).toBe(1);
    expect(result[0].anchor).toBeTruthy();
    expect(result.some((region) => region.roi.w === 0 || region.roi.h === 0)).toBe(false);

    const beforeEmpty = useProject.getState().activeRegionId;
    expect(beforeEmpty).toBe(result[0].id);
    const empty = useProject
      .getState()
      .replaceAnchorRegions([], { preserveBoxRegions: false });
    expect(empty).toEqual([]);
    expect(useProject.getState().regions).toEqual([]);
    expect(useProject.getState().activeRegionId).toBeUndefined();
  });

  it("addBoxRegion 不会误删合法窄锚点区域并同步保留在 regionsByVideo", () => {
    const anchor = useProject.getState().addAnchorRegion({
      vlm_safe_roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.01 },
    });
    expect(anchor).not.toBeNull();
    expect(hasRoi(anchor!.roi)).toBe(false);

    const box = useProject.getState().addBoxRegion({ x: 0.1, y: 0.2, w: 0.5, h: 0.1 });
    expect(box).not.toBeNull();
    const state = useProject.getState();
    expect(state.regions.some((region) => region.id === anchor!.id)).toBe(true);
    expect(
      (state.regionsByVideo[wide.path] ?? []).some((region) => region.id === anchor!.id),
    ).toBe(true);
    expect(state.regions.find((region) => region.id === anchor!.id)?.anchor?.vlm_safe_roi).toEqual({
      x: 0.1,
      y: 0.8,
      w: 0.8,
      h: 0.01,
    });
  });

  it("addAnchorRegion 生成区域 id 时协调整组唯一性，避免与既有 box id 冲突", () => {
    useProject.getState().replaceRegions([
      createRegion({
        id: "anchor-1",
        slot: 1,
        roi: { x: 0.1, y: 0.2, w: 0.5, h: 0.1 },
      }),
    ]);
    const anchor = useProject.getState().addAnchorRegion();
    expect(anchor).not.toBeNull();
    expect(anchor!.id).not.toBe("anchor-1");
    expect(anchor!.anchor?.id).toBe(1);
    const state = useProject.getState();
    const ids = state.regions.map((region) => region.id);
    expect(new Set(ids).size).toBe(ids.length);
    expect(ids).toContain("anchor-1");
    expect(state.regions.some((region) => region.id === anchor!.id && region.anchor)).toBe(true);
    expect(
      (state.regionsByVideo[wide.path] ?? []).map((region) => region.id).sort(),
    ).toEqual([...ids].sort());
  });

  it("showAuxiliaryBoxes 默认 false，可显隐切换并在 clear 时重置", () => {
    expect(useProject.getState().showAuxiliaryBoxes).toBe(false);
    useProject.getState().setShowAuxiliaryBoxes(true);
    expect(useProject.getState().showAuxiliaryBoxes).toBe(true);
    useProject.getState().toggleAuxiliaryBoxes();
    expect(useProject.getState().showAuxiliaryBoxes).toBe(false);
    useProject.getState().toggleAuxiliaryBoxes();
    expect(useProject.getState().showAuxiliaryBoxes).toBe(true);

    useProject.getState().clear();
    expect(useProject.getState().showAuxiliaryBoxes).toBe(false);
  });

  it("hiddenRegionIds 与 hideAllRegionOverlays 仅影响 UI 显隐，可切换并在删除/clear 时清理", () => {
    const anchor = useProject.getState().addAnchorRegion();
    const box = useProject
      .getState()
      .addBoxRegion({ x: 0.1, y: 0.2, w: 0.5, h: 0.1 });
    expect(anchor).not.toBeNull();
    expect(box).not.toBeNull();
    const idsBefore = useProject
      .getState()
      .regions.map((region) => region.id)
      .sort();
    const regionsSnapshot = structuredClone(useProject.getState().regions);

    useProject.getState().toggleRegionHidden(box!.id);
    expect(useProject.getState().hiddenRegionIds).toEqual({ [box!.id]: true });
    useProject.getState().toggleRegionHidden(box!.id);
    expect(useProject.getState().hiddenRegionIds).toEqual({});

    useProject.getState().setRegionHidden(anchor!.id, true);
    expect(useProject.getState().hiddenRegionIds).toEqual({ [anchor!.id]: true });
    expect(useProject.getState().regions).toEqual(regionsSnapshot);
    expect(
      useProject
        .getState()
        .regions.map((region) => region.id)
        .sort(),
    ).toEqual(idsBefore);

    useProject.getState().setHideAllRegionOverlays(true);
    expect(useProject.getState().hideAllRegionOverlays).toBe(true);
    useProject.getState().toggleHideAllRegionOverlays();
    expect(useProject.getState().hideAllRegionOverlays).toBe(false);

    useProject.getState().removeRegion(anchor!.id);
    expect(useProject.getState().hiddenRegionIds).toEqual({});
    expect(
      useProject.getState().regions.map((region) => region.id),
    ).toContain(box!.id);

    useProject.getState().setRegionHidden(box!.id, true);
    useProject.getState().setHideAllRegionOverlays(true);
    useProject.getState().clear();
    expect(useProject.getState().hiddenRegionIds).toEqual({});
    expect(useProject.getState().hideAllRegionOverlays).toBe(false);
  });

  it("切换视频会清理隐藏状态，另一视频的同名 anchor-1 保持可见", async () => {
    const anchor = useProject.getState().addAnchorRegion();
    expect(anchor).not.toBeNull();
    expect(anchor!.id).toBe("anchor-1");

    useProject.getState().setRegionHidden("anchor-1", true);
    expect(useProject.getState().hiddenRegionIds).toEqual({ "anchor-1": true });

    await useProject.getState().selectVideo(narrow.path);
    expect(useProject.getState().video?.path).toBe(narrow.path);
    expect(useProject.getState().regions.some((region) => region.id === "anchor-1")).toBe(true);
    expect(useProject.getState().hiddenRegionIds["anchor-1"]).toBeFalsy();
    expect(useProject.getState().hiddenRegionIds).toEqual({});
  });

  it("普通单区域更新保留显隐，resetRegions 清理隐藏状态后重建同名 anchor-1 可见", () => {
    const anchor = useProject.getState().addAnchorRegion();
    expect(anchor).not.toBeNull();
    useProject.getState().setRegionHidden("anchor-1", true);

    useProject.getState().updateRegion("anchor-1", {
      roi: { x: 0.2, y: 0.6, w: 0.5, h: 0.12 },
    });
    expect(useProject.getState().hiddenRegionIds).toEqual({ "anchor-1": true });

    useProject.getState().resetRegions();
    expect(useProject.getState().hiddenRegionIds).toEqual({});

    const recreated = useProject.getState().addAnchorRegion();
    expect(recreated).not.toBeNull();
    expect(recreated!.id).toBe("anchor-1");
    expect(useProject.getState().hiddenRegionIds["anchor-1"]).toBeFalsy();
    expect(useProject.getState().hiddenRegionIds).toEqual({});
  });

  it("replaceRegions 整体替换时清理隐藏状态", () => {
    const anchor = useProject.getState().addAnchorRegion();
    expect(anchor).not.toBeNull();
    useProject.getState().setRegionHidden("anchor-1", true);

    const replacement = createRegion({
      slot: 1,
      roi: { x: 0.1, y: 0.2, w: 0.5, h: 0.1 },
    });
    useProject.getState().replaceRegions([replacement]);
    expect(useProject.getState().hiddenRegionIds).toEqual({});
  });
});

describe("useProject 区域角色与自定义名称", () => {
  const wide: VideoMetaDto = {
    path: "/tmp/role-ep01.mkv",
    width: 1920,
    height: 1080,
    duration_ms: 120_000,
    fps: 24,
    subtitle_streams: [],
  };
  const narrow: VideoMetaDto = {
    path: "/tmp/role-ep02.mkv",
    width: 1440,
    height: 1080,
    duration_ms: 120_000,
    fps: 24,
    subtitle_streams: [],
  };
  const ROI = { x: 0.1, y: 0.2, w: 0.5, h: 0.1 };

  const makeLine = (id: number): SubtitleAnchorLineDto => ({
    id,
    cx: 0.5,
    cy: 0.9,
    height: 0.06,
    dedup_expand_x: 0.1,
    dedup_expand_y: 0,
  });

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(ipc.extractPreview).mockResolvedValue(preview("role-frame"));
    useProject.setState({
      videos: [wide, narrow],
      video: wide,
      regions: [],
      defaultRegions: [],
      regionsByVideo: {},
      activeRegionId: undefined,
      hiddenRegionIds: {},
      frameAnchorProbes: [],
      anchorProbeGeneration: 0,
      frameDetectedBoxes: [],
      frameDetectionGeneration: 0,
      selectionMode: "anchor",
      anchorLines: [],
      anchorLinesByVideo: {},
      activeAnchorId: null,
      timeMs: 0,
      requestId: 0,
      isPlaying: false,
    });
  });

  it("addAnchorRegion 默认 dialogue、addBoxRegion 默认 general，updateRegion 归一化并清理 role/name", () => {
    const anchor = useProject.getState().addAnchorRegion()!;
    const box = useProject.getState().addBoxRegion(ROI)!;
    expect(anchor.role).toBe("dialogue");
    expect(anchor.name).toBeUndefined();
    expect(box.role).toBe("general");
    expect(box.name).toBeUndefined();

    useProject.getState().updateRegion(anchor.id, { role: "note", name: "  场景注释  " });
    let region = useProject.getState().regions.find((item) => item.id === anchor.id)!;
    expect(region.role).toBe("note");
    expect(region.name).toBe("场景注释");
    expect(
      useProject.getState().regionsByVideo[wide.path].find((item) => item.id === anchor.id),
    ).toMatchObject({ role: "note", name: "场景注释" });

    useProject.getState().updateRegion(anchor.id, { name: "  \r\n " });
    region = useProject.getState().regions.find((item) => item.id === anchor.id)!;
    expect(region.name).toBeUndefined();
    expect("name" in region).toBe(false);
    expect(region.role).toBe("note");

    useProject.getState().updateRegion(box.id, { role: "ost", name: "  歌词  " });
    region = useProject.getState().regions.find((item) => item.id === box.id)!;
    expect(region.role).toBe("ost");
    expect(region.name).toBe("歌词");

    useProject.getState().updateRegion(box.id, {
      role: "bad" as never,
      name: "",
    });
    region = useProject.getState().regions.find((item) => item.id === box.id)!;
    expect(region.role).toBe("general");
    expect(region.name).toBeUndefined();
    expect("name" in region).toBe(false);

    useProject.getState().updateRegion(box.id, { role: "general" });
    region = useProject.getState().regions.find((item) => item.id === box.id)!;
    expect(region.role).toBe("general");
  });

  it("updateRegion 拒绝超过 32 个 Unicode 标量值的名称并保留旧值，32 字符边界放行", () => {
    const anchor = useProject.getState().addAnchorRegion()!;
    const tooLong = "😀".repeat(33);
    useProject.getState().updateRegion(anchor.id, { name: tooLong });
    let region = useProject.getState().regions.find((item) => item.id === anchor.id)!;
    expect(region.name).toBeUndefined();
    expect("name" in region).toBe(false);

    useProject.getState().updateRegion(anchor.id, { name: "  旧名  " });
    region = useProject.getState().regions.find((item) => item.id === anchor.id)!;
    expect(region.name).toBe("旧名");

    const maxOk = `  ${"😀".repeat(32)}  `;
    useProject.getState().updateRegion(anchor.id, { name: maxOk });
    region = useProject.getState().regions.find((item) => item.id === anchor.id)!;
    expect(region.name).toBe("😀".repeat(32));

    useProject.getState().updateRegion(anchor.id, { name: tooLong });
    region = useProject.getState().regions.find((item) => item.id === anchor.id)!;
    expect(region.name).toBe("😀".repeat(32));
    expect(
      useProject.getState().regionsByVideo[wide.path].find((item) => item.id === anchor.id)?.name,
    ).toBe("😀".repeat(32));

    useProject.getState().updateRegion(anchor.id, { name: "\u0085新名\u0085" });
    region = useProject.getState().regions.find((item) => item.id === anchor.id)!;
    expect(region.name).toBe("新名");
  });

  it("addAnchorRegion / addBoxRegion 支持显式 role/name 覆盖并归一化名称", () => {
    const anchor = useProject.getState().addAnchorRegion({
      role: "ost",
      name: "  片尾歌词  ",
    })!;
    expect(anchor.role).toBe("ost");
    expect(anchor.name).toBe("片尾歌词");

    const box = useProject.getState().addBoxRegion(ROI, {
      role: "note",
      name: "  场景注释  ",
    })!;
    expect(box.role).toBe("note");
    expect(box.name).toBe("场景注释");

    const blank = useProject.getState().addAnchorRegion({ name: "   " })!;
    expect(blank.role).toBe("dialogue");
    expect(blank.name).toBeUndefined();
    expect("name" in blank).toBe(false);
  });

  it("replaceRegions 恢复 general 锚点不覆盖为 dialogue，切换视频与 replaceAnchorRegions 均保留 role/name", async () => {
    const resumed = createAnchorRegion(makeLine(1), 1, {
      id: "resumed-anchor",
      role: "general",
      name: "通用锚点",
    });
    const resumedBox = createRegion({
      id: "resumed-box",
      slot: 2,
      roi: ROI,
      role: "ost",
      name: "歌词",
    });
    useProject.getState().replaceRegions([resumed, resumedBox]);

    let state = useProject.getState();
    expect(state.regions.find((region) => region.id === "resumed-anchor")).toMatchObject({
      role: "general",
      name: "通用锚点",
    });
    expect(state.regionsByVideo[wide.path].find((region) => region.id === "resumed-anchor")).toMatchObject(
      { role: "general", name: "通用锚点" },
    );
    expect(state.defaultRegions.find((region) => region.id === "resumed-anchor")?.role).toBe(
      "general",
    );

    await useProject.getState().selectVideo(narrow.path);
    expect(
      useProject.getState().regions.find((region) => region.id === "resumed-anchor"),
    ).toMatchObject({ role: "general", name: "通用锚点" });
    await useProject.getState().selectVideo(wide.path);
    expect(
      useProject.getState().regions.find((region) => region.id === "resumed-anchor"),
    ).toMatchObject({ role: "general", name: "通用锚点" });

    const replaced = useProject.getState().replaceAnchorRegions([makeLine(1)]);
    const replacedAnchor = replaced.find((region) => region.anchor)!;
    const replacedBox = replaced.find((region) => !region.anchor)!;
    expect(replacedAnchor).toMatchObject({ role: "general", name: "通用锚点" });
    expect(replacedBox).toMatchObject({ role: "ost", name: "歌词" });

    const fresh = useProject
      .getState()
      .replaceAnchorRegions([makeLine(2)], { preserveBoxRegions: false });
    expect(fresh).toHaveLength(1);
    expect(fresh[0].role).toBe("dialogue");
    expect(fresh[0].name).toBeUndefined();
  });

  it("replaceAnchorRegions 匹配无 role 旧锚点保留隐式 general 与名称，新锚点默认 dialogue 无名称", () => {
    const legacy = createAnchorRegion(makeLine(1), 1, {
      id: "legacy-anchor",
      name: "  旧名  ",
    });
    delete legacy.role;
    useProject.getState().replaceRegions([legacy]);

    const replaced = useProject.getState().replaceAnchorRegions([makeLine(1)]);
    expect(replaced).toHaveLength(1);
    expect(replaced[0].role).toBe("general");
    expect(replaced[0].name).toBe("旧名");
    expect(useProject.getState().regions[0]).toMatchObject({
      role: "general",
      name: "旧名",
    });
    expect(useProject.getState().regionsByVideo[wide.path][0]).toMatchObject({
      role: "general",
      name: "旧名",
    });

    const unmatched = useProject.getState().replaceAnchorRegions([makeLine(2)], {
      preserveBoxRegions: false,
    });
    expect(unmatched).toHaveLength(1);
    expect(unmatched[0].role).toBe("dialogue");
    expect(unmatched[0].name).toBeUndefined();
    expect("name" in unmatched[0]).toBe(false);

    useProject.setState({
      regions: [
        createAnchorRegion(makeLine(3), 1, { id: "dup-a", role: "note", name: "A" }),
        createAnchorRegion(makeLine(3), 2, { id: "dup-b", role: "ost", name: "B" }),
      ],
      defaultRegions: [],
      regionsByVideo: {},
    });
    const ambiguous = useProject.getState().replaceAnchorRegions([makeLine(3)], {
      preserveBoxRegions: false,
    });
    expect(ambiguous).toHaveLength(1);
    expect(ambiguous[0].role).toBe("dialogue");
    expect(ambiguous[0].name).toBeUndefined();
  });

  it("applyRegionsToVideos 跨视频复制保留 role/name 且撤销快照保留原值", () => {
    const anchor = useProject.getState().addAnchorRegion()!;
    const box = useProject.getState().addBoxRegion(ROI)!;
    useProject.getState().updateRegion(anchor.id, { role: "note", name: "注释锚点" });
    useProject.getState().updateRegion(box.id, { role: "ost", name: "歌词框" });

    useProject.setState({
      regionsByVideo: {
        ...useProject.getState().regionsByVideo,
        [narrow.path]: [
          createRegion({
            id: "old-narrow",
            slot: 1,
            roi: ROI,
            role: "dialogue",
            name: "旧名称",
          }),
        ],
      },
    });

    const applied = useProject.getState().applyRegionsToVideos([narrow.path]);
    expect(applied.count).toBe(1);
    expect(applied.previousMap[narrow.path][0]).toMatchObject({
      role: "dialogue",
      name: "旧名称",
    });
    const copied = useProject.getState().regionsByVideo[narrow.path];
    const copiedAnchor = copied.find((region) => region.anchor)!;
    const copiedBox = copied.find((region) => !region.anchor)!;
    expect(copiedAnchor).toMatchObject({ role: "note", name: "注释锚点" });
    expect(copiedBox).toMatchObject({ role: "ost", name: "歌词框" });
    expect(copiedAnchor.id).not.toBe(anchor.id);
    expect(copiedBox.id).not.toBe(box.id);
  });
});
