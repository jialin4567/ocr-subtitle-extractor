import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { PreviewFrameDto, VideoMetaDto } from "../../ipc/types";
import { createRegion } from "../../lib/regions";
import { PreviewCanvas } from "./PreviewCanvas";

const preview: PreviewFrameDto = {
  jpeg_base64: "ZmFrZQ==",
  width: 1920,
  height: 1080,
  time_ms: 1000,
};

const video: VideoMetaDto = {
  path: "/videos/movie.mkv",
  width: 1920,
  height: 1080,
  duration_ms: 600_000,
  fps: 24,
  subtitle_streams: [],
};

describe("PreviewCanvas 双框区", () => {
  beforeEach(() => {
    // jsdom 未实现 matchMedia / ResizeObserver。
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn().mockReturnValue({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }),
    });
  });

  afterEach(cleanup);

  it("开启双框区时同时渲染蓝色框1与橙色框2", () => {
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        dualRoi
        secondaryRoi={{ x: 0.05, y: 0.04, w: 0.9, h: 0.1 }}
        onSecondaryRoiChange={() => {}}
        selectionMode="box"
        onRetry={() => {}}
      />,
    );

    expect(screen.getByLabelText("字幕区域（框1）")).toBeInTheDocument();
    expect(screen.getByLabelText("字幕区域（框2）")).toBeInTheDocument();
    expect(screen.getByText("框1")).toBeInTheDocument();
    expect(screen.getByText("框2")).toBeInTheDocument();
    // 每个框各有 8 个缩放控制点。
    expect(screen.getAllByRole("slider")).toHaveLength(16);
  });

  it("关闭双框区时只渲染主框", () => {
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        dualRoi={false}
        secondaryRoi={{ x: 0.05, y: 0.04, w: 0.9, h: 0.1 }}
        onSecondaryRoiChange={() => {}}
        selectionMode="box"
        onRetry={() => {}}
      />,
    );

    expect(screen.queryByLabelText("字幕区域（框2）")).not.toBeInTheDocument();
    expect(screen.getAllByRole("slider")).toHaveLength(8);
  });

  it("框标签位于框外左上角，靠近画布顶部时翻到框外左下角", () => {
    const { rerender } = render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        selectionMode="box"
        onRetry={() => {}}
      />,
    );
    expect(screen.getByText("框1")).toHaveAttribute("data-placement", "above");

    rerender(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.02, w: 0.9, h: 0.1 }}
        onRoiChange={() => {}}
        selectionMode="box"
        onRetry={() => {}}
      />,
    );
    expect(screen.getByText("框1")).toHaveAttribute("data-placement", "below");
  });

  it("画布右上角叠加当前时间戳徽章", () => {
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        timeMs={244_000}
        onRetry={() => {}}
      />,
    );
    expect(screen.getByRole("timer")).toHaveTextContent("04:04 / 10:00");
  });

  it("开启字幕对照时在画面上叠加识别文本，关闭或空文本时不显示", () => {
    const { rerender } = render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        comparisonText="核对用识别字幕"
        comparisonVisible
        onRetry={() => {}}
      />,
    );

    const overlay = screen.getByRole("note", { name: "字幕对照" });
    expect(overlay).toHaveTextContent("核对用识别字幕");

    rerender(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        comparisonText="核对用识别字幕"
        comparisonVisible={false}
        onRetry={() => {}}
      />,
    );
    expect(screen.queryByRole("note", { name: "字幕对照" })).not.toBeInTheDocument();

    rerender(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        comparisonText=""
        comparisonVisible
        onRetry={() => {}}
      />,
    );
    expect(screen.queryByRole("note", { name: "字幕对照" })).not.toBeInTheDocument();
  });

  it("字幕对照叠加层默认 20px，并可按传入字号放大且钳制越界值", () => {
    const { rerender } = render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        comparisonText="核对用识别字幕"
        comparisonVisible
        onRetry={() => {}}
      />,
    );
    expect(screen.getByRole("note", { name: "字幕对照" })).toHaveStyle({
      fontSize: "20px",
    });

    rerender(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        comparisonText="核对用识别字幕"
        comparisonVisible
        comparisonFontSize={28}
        onRetry={() => {}}
      />,
    );
    expect(screen.getByRole("note", { name: "字幕对照" })).toHaveStyle({
      fontSize: "28px",
    });

    rerender(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        comparisonText="核对用识别字幕"
        comparisonVisible
        comparisonFontSize={99}
        onRetry={() => {}}
      />,
    );
    expect(screen.getByRole("note", { name: "字幕对照" })).toHaveStyle({
      fontSize: "40px",
    });
  });
});

describe("PreviewCanvas 多框渲染与交互", () => {
  beforeEach(() => {
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn().mockReturnValue({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }),
    });
  });

  afterEach(cleanup);

  it("渲染全部 6 个框并支持选中、键盘缩放与拖拽回调", () => {
    const regions = ([1, 2, 3, 4, 5, 6] as const).map((slot) =>
      createRegion({
        slot,
        roi: { x: 0.05, y: 0.05 + (slot - 1) * 0.13, w: 0.4, h: 0.08 },
      }),
    );
    const onSelectRegion = vi.fn();
    const onRegionChange = vi.fn();
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={regions[0].roi}
        onRoiChange={() => {}}
        regions={regions}
        selectedRegionId={regions[1].id}
        onSelectRegion={onSelectRegion}
        onRegionChange={onRegionChange}
        selectionMode="box"
        onRetry={() => {}}
      />,
    );

    for (let slot = 1; slot <= 6; slot += 1) {
      expect(screen.getByText(`框${slot}`)).toBeInTheDocument();
    }
    expect(screen.getAllByRole("slider")).toHaveLength(48);
    expect(screen.getByLabelText("字幕区域（框2）")).toHaveAttribute("data-selected", "true");

    fireEvent.pointerDown(screen.getByLabelText("字幕区域（框3）"), {
      button: 0,
      pointerId: 1,
    });
    expect(onSelectRegion).toHaveBeenCalledWith(regions[2].id);

    fireEvent.keyDown(screen.getByRole("slider", { name: "框4右下角" }), {
      key: "ArrowRight",
    });
    expect(onRegionChange).toHaveBeenCalledTimes(1);
    const [id, nextRoi] = onRegionChange.mock.calls[0] as [string, { w: number }];
    expect(id).toBe(regions[3].id);
    expect(nextRoi.w).toBeCloseTo(0.405);
  });
});

describe("PreviewCanvas 按框体就近字幕对照", () => {
  beforeEach(() => {
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn().mockReturnValue({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }),
    });
  });

  afterEach(cleanup);

  const regions = [
    createRegion({ slot: 1, roi: { x: 0.1, y: 0.8, w: 0.8, h: 0.1 }, alignment: "an2" }),
    createRegion({ slot: 2, roi: { x: 0.1, y: 0.04, w: 0.8, h: 0.1 }, alignment: "an8" }),
  ];
  const cues = [
    { index: 1, start_ms: 0, end_ms: 1_000, text: "{\\an2}底部对白" },
    { index: 2, start_ms: 0, end_ms: 1_000, text: "{\\an8}顶部标题" },
  ];

  it("双框同一时间点的字幕按各自框体同时展示，且不再走底部兜底", () => {
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        comparisonText="兜底文本"
        comparisonVisible
        activeCues={cues}
        regions={regions}
        onRetry={() => {}}
      />,
    );

    const top = screen.getByRole("note", { name: "框2 字幕对照" });
    const bottom = screen.getByRole("note", { name: "框1 字幕对照" });
    expect(top).toHaveTextContent("顶部标题");
    expect(bottom).toHaveTextContent("底部对白");
    // 贴在各自框体旁：顶部框的对照条在上方，底部框的在下方。
    expect(parseFloat(top.style.top)).toBeLessThan(parseFloat(bottom.style.top));
    expect(screen.queryByRole("note", { name: "字幕对照" })).not.toBeInTheDocument();
  });

  it("只有一条命中字幕时仍然只渲染一条对照条", () => {
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        comparisonVisible
        activeCues={[cues[0]]}
        regions={regions}
        onRetry={() => {}}
      />,
    );

    const overlay = screen.getByRole("note", { name: "框1 字幕对照" });
    expect(overlay).toHaveTextContent("底部对白");
  });

  it("没有框时退回底部居中的兜底对照", () => {
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        comparisonText="仅导入视频与 SRT 的兜底"
        comparisonVisible
        activeCues={cues}
        regions={[]}
        onRetry={() => {}}
      />,
    );

    expect(screen.getByRole("note", { name: "字幕对照" })).toHaveTextContent(
      "仅导入视频与 SRT 的兜底",
    );
  });

  it("每条对照条都跟随 comparisonFontSize 字号", () => {
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        comparisonVisible
        comparisonFontSize={28}
        activeCues={cues}
        regions={regions}
        onRetry={() => {}}
      />,
    );

    expect(screen.getByRole("note", { name: "框1 字幕对照" })).toHaveStyle({
      fontSize: "28px",
    });
    expect(screen.getByRole("note", { name: "框2 字幕对照" })).toHaveStyle({
      fontSize: "28px",
    });
  });

  it("贴近画布底边的框，对照条自动翻到框体正上方", () => {
    const bottomRegion = [
      createRegion({ slot: 1, roi: { x: 0.1, y: 0.9, w: 0.8, h: 0.08 }, alignment: "an2" }),
    ];
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={bottomRegion[0].roi}
        onRoiChange={() => {}}
        comparisonVisible
        activeCues={[{ index: 1, start_ms: 0, end_ms: 1_000, text: "贴底字幕" }]}
        regions={bottomRegion}
        onRetry={() => {}}
      />,
    );

    const overlay = screen.getByRole("note", { name: "框1 字幕对照" });
    // 框在画面底部（y = 0.9），对照条必须落在框上方（百分比 < 90）。
    expect(overlay).toHaveAttribute("data-side", "above");
    expect(parseFloat(overlay.style.top)).toBeLessThan(90);
  });

  it("窄居中框匹配 16 字 22px 字幕时可用宽度不被框宽锁死在 40%~50%", () => {
    const narrowCenter = [
      createRegion({ slot: 1, roi: { x: 0.35, y: 0.8, w: 0.3, h: 0.1 }, alignment: "an2" }),
    ];
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={narrowCenter[0].roi}
        onRoiChange={() => {}}
        comparisonVisible
        comparisonFontSize={22}
        activeCues={[
          { index: 1, start_ms: 0, end_ms: 1_000, text: "这是一条十六个汉字长度的测试字幕" },
        ]}
        regions={narrowCenter}
        onRetry={() => {}}
      />,
    );

    const overlay = screen.getByRole("note", { name: "框1 字幕对照" });
    expect(parseFloat(overlay.style.left)).toBeCloseTo(50, 1);
    expect(parseFloat(overlay.style.maxWidth)).toBeCloseTo(92, 1);
  });

  it("靠右窄框展示长字幕时向内夹紧中心点且左右不溢出画布", () => {
    const rightEdge = [
      createRegion({ slot: 1, roi: { x: 0.72, y: 0.88, w: 0.2, h: 0.08 }, alignment: "an3" }),
    ];
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={rightEdge[0].roi}
        onRoiChange={() => {}}
        comparisonVisible
        comparisonFontSize={36}
        activeCues={[
          {
            index: 1,
            start_ms: 0,
            end_ms: 1_000,
            text: "这是一条用于验证靠右窄框时不会溢出画面边界的较长对照字幕",
          },
        ]}
        regions={rightEdge}
        onRetry={() => {}}
      />,
    );

    const overlay = screen.getByRole("note", { name: "框1 字幕对照" });
    const left = parseFloat(overlay.style.left);
    const maxWidth = parseFloat(overlay.style.maxWidth);
    expect(maxWidth).toBeGreaterThan(50);
    expect(maxWidth).toBeLessThanOrEqual(92.001);
    expect(left - maxWidth / 2).toBeGreaterThanOrEqual(0);
    expect(left + maxWidth / 2).toBeLessThanOrEqual(100);
    expect(overlay).toHaveAttribute("data-side", "above");
  });
});

describe("PreviewCanvas 本地播放媒体层", () => {
  beforeEach(() => {
    Object.defineProperty(window, "matchMedia", {
      configurable: true,
      value: vi.fn().mockReturnValue({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }),
    });
  });

  afterEach(cleanup);

  it("播放态渲染无 controls 的 video，默认工字锚点不渲染 RoiLayer 且仅保留单层白框检测层与字幕对照", () => {
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        playbackUrl="http://127.0.0.1:1420/playback/test.mp4"
        isPlaying
        comparisonText="播放中对照字幕"
        comparisonVisible
        frameDetectedBoxes={[{ x: 0.1, y: 0.1, w: 0.2, h: 0.1 }]}
        onRetry={() => {}}
      />,
    );

    const videoEl = screen.getByTestId("preview-video");
    expect(videoEl).toHaveAttribute("src", "http://127.0.0.1:1420/playback/test.mp4");
    expect(videoEl).not.toHaveAttribute("controls");
    expect(videoEl).toHaveStyle({ pointerEvents: "none", zIndex: "1" });
    expect(screen.getByAltText("视频预览帧")).toHaveStyle({ zIndex: "0" });
    expect(screen.queryByLabelText("字幕区域（框1）")).not.toBeInTheDocument();
    expect(screen.getByTestId("anchor-layer")).toBeInTheDocument();
    expect(screen.getAllByTestId("frame-detected-layer")).toHaveLength(1);
    expect(screen.getAllByTestId("frame-detected-box")).toHaveLength(1);
    expect(screen.getByRole("note", { name: "字幕对照" })).toHaveTextContent(
      "播放中对照字幕",
    );
  });

  it("自由框模式即使有检测框且未隐藏，也仅渲染 RoiLayer，不渲染白框检测层", () => {
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        selectionMode="box"
        frameDetectedBoxes={[{ x: 0.1, y: 0.1, w: 0.2, h: 0.1 }]}
        hideDetections={false}
        onRetry={() => {}}
      />,
    );

    expect(screen.getByLabelText("字幕区域（框1）")).toBeInTheDocument();
    expect(screen.queryByTestId("frame-detected-layer")).not.toBeInTheDocument();
    expect(screen.queryByTestId("frame-detected-box")).not.toBeInTheDocument();
    expect(screen.queryByTestId("anchor-layer")).not.toBeInTheDocument();
  });

  it("preview 为 null 时只要有 video 与 playbackUrl 仍渲染 frame 与 video", () => {
    render(
      <PreviewCanvas
        preview={undefined}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        playbackUrl="http://127.0.0.1:1420/playback/test.mp4"
        onRetry={() => {}}
      />,
    );

    const videoEl = screen.getByTestId("preview-video");
    expect(videoEl.parentElement?.className).toMatch(/frame/);
    expect(screen.queryByText("正在抽取预览帧…")).not.toBeInTheDocument();
    expect(screen.queryByText("选择视频后在此预览画面")).not.toBeInTheDocument();
  });

  it("播放态 video 置上、暂停态抽帧图覆盖 video，且宽高比优先取 video 元数据", () => {
    const widthSpy = vi
      .spyOn(HTMLElement.prototype, "clientWidth", "get")
      .mockReturnValue(1000);
    const heightSpy = vi
      .spyOn(HTMLElement.prototype, "clientHeight", "get")
      .mockReturnValue(500);
    const squarePreview: PreviewFrameDto = {
      jpeg_base64: "ZmFrZQ==",
      width: 1000,
      height: 1000,
      time_ms: 1000,
    };

    try {
      const { rerender } = render(
        <PreviewCanvas
          preview={squarePreview}
          video={video}
          loading={false}
          roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
          onRoiChange={() => {}}
          playbackUrl="http://127.0.0.1:1420/playback/test.mp4"
          isPlaying
          onRetry={() => {}}
        />,
      );

      const videoEl = screen.getByTestId("preview-video");
      const imageEl = screen.getByAltText("视频预览帧");
      expect(videoEl).toHaveStyle({ zIndex: "1" });
      expect(imageEl).toHaveStyle({ zIndex: "0" });
      // 容器 1000x500，video 比例 16:9 => 画面宽 888.89；若误用 1:1 抽帧图则为 500。
      expect(parseFloat(videoEl.parentElement?.style.width ?? "0")).toBeCloseTo(888.89, 1);

      rerender(
        <PreviewCanvas
          preview={squarePreview}
          video={video}
          loading={false}
          roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
          onRoiChange={() => {}}
          playbackUrl="http://127.0.0.1:1420/playback/test.mp4"
          isPlaying={false}
          onRetry={() => {}}
        />,
      );

      expect(screen.getByTestId("preview-video")).toHaveStyle({ zIndex: "0" });
      expect(screen.getByAltText("视频预览帧")).toHaveStyle({ zIndex: "1" });
    } finally {
      widthSpy.mockRestore();
      heightSpy.mockRestore();
    }
  });

  it("playbackLoading 时叠加不拦截点击的缓冲提示", () => {
    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        playbackUrl="http://127.0.0.1:1420/playback/test.mp4"
        playbackLoading
        onRetry={() => {}}
      />,
    );

    expect(screen.getByTestId("playback-buffering")).toHaveTextContent("正在准备播放…");
  });

  it("M3：video 宽或高非有限时回退 preview 比例，均非法时回退 16/9", () => {
    const widthSpy = vi
      .spyOn(HTMLElement.prototype, "clientWidth", "get")
      .mockReturnValue(1000);
    const heightSpy = vi
      .spyOn(HTMLElement.prototype, "clientHeight", "get")
      .mockReturnValue(500);
    const squarePreview: PreviewFrameDto = {
      jpeg_base64: "ZmFrZQ==",
      width: 1000,
      height: 1000,
      time_ms: 1000,
    };

    try {
      for (const [width, height] of [
        [Number.POSITIVE_INFINITY, 1080],
        [1920, Number.POSITIVE_INFINITY],
      ] as const) {
        const { unmount } = render(
          <PreviewCanvas
            preview={squarePreview}
            video={{ ...video, width, height }}
            loading={false}
            roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
            onRoiChange={() => {}}
            onRetry={() => {}}
          />,
        );
        const frame = screen.getByAltText("视频预览帧").parentElement;
        expect(parseFloat(frame?.style.width ?? "0")).toBeCloseTo(500, 1);
        expect(parseFloat(frame?.style.height ?? "0")).toBeCloseTo(500, 1);
        unmount();
      }

      render(
        <PreviewCanvas
          preview={{ ...squarePreview, width: 1920, height: Number.POSITIVE_INFINITY }}
          video={{ ...video, width: Number.POSITIVE_INFINITY, height: 1080 }}
          loading={false}
          roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
          onRoiChange={() => {}}
          onRetry={() => {}}
        />,
      );
      const frame = screen.getByAltText("视频预览帧").parentElement;
      expect(parseFloat(frame?.style.width ?? "0")).toBeCloseTo(888.89, 1);
      expect(parseFloat(frame?.style.height ?? "0")).toBeCloseTo(500, 1);
    } finally {
      widthSpy.mockRestore();
      heightSpy.mockRestore();
    }
  });

  it("M4：空白 playbackUrl 按无播放地址处理", () => {
    for (const blankUrl of ["", " \t\n "]) {
      const { unmount } = render(
        <PreviewCanvas
          preview={undefined}
          video={video}
          loading={false}
          roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
          onRoiChange={() => {}}
          playbackUrl={blankUrl}
          onRetry={() => {}}
        />,
      );
      expect(screen.queryByTestId("preview-video")).not.toBeInTheDocument();
      expect(screen.getByText("正在抽取预览帧…")).toBeInTheDocument();
      unmount();
    }

    render(
      <PreviewCanvas
        preview={preview}
        video={video}
        loading={false}
        roi={{ x: 0.05, y: 0.8, w: 0.9, h: 0.12 }}
        onRoiChange={() => {}}
        playbackUrl={" \t\n "}
        onRetry={() => {}}
      />,
    );
    expect(screen.getByAltText("视频预览帧")).toBeInTheDocument();
    expect(screen.queryByTestId("preview-video")).not.toBeInTheDocument();
  });
});
