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
import { createRegion } from "../lib/regions";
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
