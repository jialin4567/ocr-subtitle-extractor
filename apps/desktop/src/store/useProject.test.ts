import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../ipc/commands", () => ({
  detectFfmpeg: vi.fn(),
  probeVideo: vi.fn(),
  extractPreview: vi.fn(),
  checkAspectRatios: vi.fn(),
}));

import * as ipc from "../ipc/commands";
import type { PreviewFrameDto, SubtitleWrap, VideoMetaDto } from "../ipc/types";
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
