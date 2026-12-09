import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../ipc/commands", () => ({
  detectFfmpeg: vi.fn(),
  probeVideo: vi.fn(),
  extractPreview: vi.fn(),
  checkAspectRatios: vi.fn(),
}));

import * as ipc from "../ipc/commands";
import type { PreviewFrameDto, VideoMetaDto } from "../ipc/types";
import { useProject } from "./useProject";

const video: VideoMetaDto = {
  path: "/tmp/movie.mkv",
  width: 1920,
  height: 1080,
  duration_ms: 120_000,
  fps: 24,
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
});

describe("useProject 批量导入", () => {
  const other: VideoMetaDto = {
    path: "/tmp/other.mkv",
    width: 640,
    height: 480,
    duration_ms: 60_000,
    fps: 24,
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
});
