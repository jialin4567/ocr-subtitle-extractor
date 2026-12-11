import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../ipc/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ipc/commands")>();
  return {
    ...actual,
    exportTextSubtitle: vi.fn(),
  };
});

import * as ipc from "../../ipc/commands";
import type { SubtitleStreamInfo, VideoMetaDto } from "../../ipc/types";
import { useToastStore } from "../../store/useToast";
import { SubtitleStreamsBanner } from "./SubtitleStreamsBanner";

function stream(patch: Partial<SubtitleStreamInfo>): SubtitleStreamInfo {
  return {
    stream_index: 2,
    subtitle_index: 0,
    codec_name: "ass",
    kind: "text",
    language: "zh",
    title: null,
    is_default: false,
    is_forced: false,
    ...patch,
  };
}

function video(streams: SubtitleStreamInfo[]): VideoMetaDto {
  return {
    path: "/videos/movie.mkv",
    width: 1920,
    height: 1080,
    duration_ms: 120_000,
    fps: 24,
    subtitle_streams: streams,
  };
}

describe("SubtitleStreamsBanner", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    cleanup();
    useToastStore.setState({ items: [] });
  });

  it("展示内封字幕轨标签并一键导出文本软字幕（零 Token）", async () => {
    vi.mocked(ipc.exportTextSubtitle).mockResolvedValue({
      output_path: "/videos/movie.track0.srt",
      elapsed_ms: 42,
    });
    const target = video([stream({ subtitle_index: 0, is_default: true })]);

    render(
      <SubtitleStreamsBanner
        video={target}
        onPgsSubtitleIndexChange={() => {}}
        ffmpegPath="/opt/ffmpeg"
        ffprobePath="/opt/ffprobe"
      />,
    );

    expect(screen.getByText("检测到内封字幕轨")).toBeInTheDocument();
    expect(
      screen.getByRole("option", { name: /#0 · 中文 \(ass\) · 文本软字幕（零 Token）/ }),
    ).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: /一键导出 SRT（零 Token）/ }));

    await waitFor(() =>
      expect(ipc.exportTextSubtitle).toHaveBeenCalledWith({
        video_path: "/videos/movie.mkv",
        subtitle_index: 0,
        ffmpeg_path: "/opt/ffmpeg",
        ffprobe_path: "/opt/ffprobe",
      }),
    );
    expect(await screen.findByText(/已导出 · 42 ms/)).toBeInTheDocument();
    expect(screen.getByText("/videos/movie.track0.srt")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /打开所在文件夹/ })).toBeInTheDocument();
  });

  it("PGS 轨可切换为直出 OCR，并回显当前模式提示", () => {
    const target = video([
      stream({
        stream_index: 3,
        subtitle_index: 1,
        codec_name: "hdmv_pgs_subtitle",
        kind: "bitmap_pgs",
        language: "zh",
      }),
    ]);

    function Harness() {
      const [index, setIndex] = useState<number | undefined>();
      return (
        <SubtitleStreamsBanner
          video={target}
          pgsSubtitleIndex={index}
          onPgsSubtitleIndexChange={setIndex}
        />
      );
    }

    render(<Harness />);
    const toggle = screen.getByRole("switch", { name: "使用 PGS 直出提取（免画框/极速）" });
    expect(toggle).toHaveAttribute("aria-checked", "false");

    fireEvent.click(toggle);

    expect(toggle).toHaveAttribute("aria-checked", "true");
    expect(screen.getByText(/当前将使用 PGS 轨 #1 直出 OCR，无需画 ROI 框/)).toBeInTheDocument();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-checked", "false");
    expect(screen.getByText(/可随时切回按硬字幕 ROI 提取/)).toBeInTheDocument();
  });

  it("其他图形字幕提示暂不支持直出", () => {
    const target = video([
      stream({
        subtitle_index: 2,
        codec_name: "dvd_subtitle",
        kind: "bitmap_other",
        language: "en",
      }),
    ]);

    render(<SubtitleStreamsBanner video={target} onPgsSubtitleIndexChange={() => {}} />);

    expect(screen.getByText(/检测到图形字幕轨（dvd_subtitle），暂不支持直出/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /一键导出 SRT/ })).not.toBeInTheDocument();
  });
});
