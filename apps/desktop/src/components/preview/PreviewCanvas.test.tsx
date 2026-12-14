import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { PreviewFrameDto, VideoMetaDto } from "../../ipc/types";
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
