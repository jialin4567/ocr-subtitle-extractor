import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../../ipc/commands", () => ({
  previewOcrFrame: vi.fn(),
}));

import { previewOcrFrame } from "../../ipc/commands";
import type { PreviewOcrResultDto } from "../../ipc/types";
import type { SubtitleRegion } from "../../lib/regions";
import { PreviewOcrBar } from "./PreviewOcrBar";

const ROI = { x: 0.05, y: 0.8, w: 0.9, h: 0.12 };

const REGIONS: SubtitleRegion[] = [
  {
    id: "r1",
    slot: 1,
    roi: { x: 0.05, y: 0.8, w: 0.9, h: 0.12 },
    language: "zh",
    alignment: "an2",
    wrap: { prefix: "", suffix: "" },
  },
  {
    id: "r2",
    slot: 2,
    roi: { x: 0.05, y: 0.05, w: 0.9, h: 0.1 },
    language: "en",
    alignment: "an8",
    wrap: { prefix: "", suffix: "" },
  },
];

function renderBar(overrides: Partial<Parameters<typeof PreviewOcrBar>[0]> = {}) {
  return render(
    <PreviewOcrBar
      path="/videos/movie.mkv"
      timeMs={12_345}
      roi={ROI}
      mode="bilingual"
      hasRoi
      {...overrides}
    />,
  );
}

function result(patch: Partial<PreviewOcrResultDto> = {}): PreviewOcrResultDto {
  return {
    text: "你好世界",
    secondary_text: "Hello world",
    elapsed_ms: 1234,
    total_tokens: 456,
    model: "qwen-vl-max",
    ...patch,
  };
}

describe("PreviewOcrBar 单帧试识别", () => {
  afterEach(() => {
    cleanup();
    vi.resetAllMocks();
  });

  it("按当前帧/ROI/模式调用并展示主副字幕、耗时、模型与 token", async () => {
    vi.mocked(previewOcrFrame).mockResolvedValue(result());
    renderBar();

    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));

    expect(await screen.findByText("你好世界")).toBeInTheDocument();
    expect(screen.getByText("Hello world")).toBeInTheDocument();
    expect(screen.getByText(/00:12/)).toBeInTheDocument();
    expect(screen.getByText(/1234 ms/)).toBeInTheDocument();
    expect(screen.getByText(/qwen-vl-max/)).toBeInTheDocument();
    expect(screen.getByText(/456 tok/)).toBeInTheDocument();
    expect(previewOcrFrame).toHaveBeenCalledWith({
      path: "/videos/movie.mkv",
      timestamp_sec: 12.345,
      roi: ROI,
      mode: "bilingual",
    });
  });

  it("自动识别模式与目标语种透传给 preview_ocr_frame", async () => {
    vi.mocked(previewOcrFrame).mockResolvedValue(result());
    renderBar({ mode: "auto" });

    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));
    expect(await screen.findByText("你好世界")).toBeInTheDocument();
    expect(previewOcrFrame).toHaveBeenLastCalledWith({
      path: "/videos/movie.mkv",
      timestamp_sec: 12.345,
      roi: ROI,
      mode: "auto",
    });

    cleanup();
    vi.mocked(previewOcrFrame).mockClear();
    renderBar({ mode: "en", targetLanguage: "韩语" });
    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));
    expect(await screen.findByText("你好世界")).toBeInTheDocument();
    expect(previewOcrFrame).toHaveBeenLastCalledWith({
      path: "/videos/movie.mkv",
      timestamp_sec: 12.345,
      roi: ROI,
      mode: "en",
      target_language: "韩语",
    });
  });

  it("显式透传内存中的设置快照并在调用前先 flush 设置", async () => {    vi.mocked(previewOcrFrame).mockResolvedValue(result());
    const api = {
      base_url: "https://example.com/v1",
      api_key: "sk-live-123456",
      model: "qwen-vl-plus",
      concurrency: 4,
      timeout_secs: 60,
      json_object: true,
      disable_thinking: true,
    };
    const onFlushSettings = vi.fn().mockResolvedValue(undefined);
    renderBar({
      api,
      stitchWidth: 1920,
      ffmpegPath: "/custom/ffmpeg",
      ffprobePath: "/custom/ffprobe",
      onFlushSettings,
    });

    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));

    expect(await screen.findByText("你好世界")).toBeInTheDocument();
    expect(onFlushSettings).toHaveBeenCalledTimes(1);
    expect(previewOcrFrame).toHaveBeenCalledWith({
      path: "/videos/movie.mkv",
      timestamp_sec: 12.345,
      roi: ROI,
      mode: "bilingual",
      api,
      stitch_width: 1920,
      ffmpeg_path: "/custom/ffmpeg",
      ffprobe_path: "/custom/ffprobe",
    });
  });

  it("仅透传主框区首尾包装，空包装不下发", async () => {
    vi.mocked(previewOcrFrame).mockResolvedValue(result());
    renderBar({
      primaryWrap: { prefix: "(", suffix: ")" },
    });

    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));
    expect(await screen.findByText("你好世界")).toBeInTheDocument();
    expect(previewOcrFrame).toHaveBeenLastCalledWith({
      path: "/videos/movie.mkv",
      timestamp_sec: 12.345,
      roi: ROI,
      mode: "bilingual",
      primary_wrap: { prefix: "(", suffix: ")" },
    });

    cleanup();
    vi.mocked(previewOcrFrame).mockClear();
    renderBar({
      primaryWrap: { prefix: "", suffix: "" },
    });
    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));
    expect(await screen.findByText("你好世界")).toBeInTheDocument();
    expect(previewOcrFrame).toHaveBeenLastCalledWith({
      path: "/videos/movie.mkv",
      timestamp_sec: 12.345,
      roi: ROI,
      mode: "bilingual",
    });
  });

  it("多框试识别透传 regions 并按槽位分组展示，空框显示柔和提示", async () => {
    vi.mocked(previewOcrFrame).mockResolvedValue(
      result({
        text: "主字幕",
        secondary_text: "Main subtitle",
        region_results: [
          { id: "r1", slot: 1, text: "中文字幕", secondary_text: "Chinese sub", tokens: 10 },
          { id: "r2", slot: 2, text: "", secondary_text: "", tokens: 2 },
        ],
      }),
    );
    renderBar({ regions: REGIONS });

    expect(screen.getByText(/2 个字幕框/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));

    expect(await screen.findByText("中文字幕")).toBeInTheDocument();
    expect(screen.getByText("Chinese sub")).toBeInTheDocument();
    expect(screen.getByText("框1")).toBeInTheDocument();
    expect(screen.getByText("框2")).toBeInTheDocument();
    expect(screen.getByText("（本框未识别到字幕）")).toBeInTheDocument();
    // 多框时不再回退渲染顶层主字幕文本。
    expect(screen.queryByText("主字幕")).not.toBeInTheDocument();
    expect(previewOcrFrame).toHaveBeenCalledWith({
      path: "/videos/movie.mkv",
      timestamp_sec: 12.345,
      roi: ROI,
      mode: "bilingual",
      regions: REGIONS,
    });
  });

  it("多框分组中某框存在 parse_error 时显示解析失败而非空框提示", async () => {
    vi.mocked(previewOcrFrame).mockResolvedValue(
      result({
        region_results: [
          { id: "r1", slot: 1, text: "中文字幕", secondary_text: "", tokens: 10 },
          {
            id: "r2",
            slot: 2,
            text: "",
            secondary_text: "",
            tokens: 2,
            parse_error: "第 2 行缺少时间戳",
          },
        ],
      }),
    );
    renderBar({ regions: REGIONS });

    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));

    expect(await screen.findByText("解析失败：第 2 行缺少时间戳")).toBeInTheDocument();
    expect(screen.queryByText("（本框未识别到字幕）")).not.toBeInTheDocument();
  });

  it("单框 region_results 保持原有简洁渲染", async () => {
    vi.mocked(previewOcrFrame).mockResolvedValue(
      result({
        text: "单框主字幕",
        secondary_text: "Single sub",
        region_results: [
          { id: "r1", slot: 1, text: "分组文本", secondary_text: "", tokens: 8 },
        ],
      }),
    );
    renderBar({ regions: [REGIONS[0]] });

    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));
    expect(await screen.findByText("单框主字幕")).toBeInTheDocument();
    expect(screen.getByText("Single sub")).toBeInTheDocument();
    expect(screen.queryByText("分组文本")).not.toBeInTheDocument();
  });

  it("忽略过期响应，并在切换视频路径时清空旧结果与作废在途请求", async () => {
    let resolveFirst!: (val: PreviewOcrResultDto) => void;
    let resolveSecond!: (val: PreviewOcrResultDto) => void;
    vi.mocked(previewOcrFrame)
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveFirst = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveSecond = resolve;
          }),
      );

    const { rerender } = render(
      <PreviewOcrBar path="/videos/a.mkv" timeMs={5_000} roi={ROI} mode="bilingual" hasRoi />,
    );

    // 发起第 1 次请求（a.mkv, 5s）
    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));
    expect(previewOcrFrame).toHaveBeenCalledTimes(1);

    // 切换视频到 b.mkv：旧请求立即作废且允许在新视频立即发起第 2 次请求（15s）
    rerender(
      <PreviewOcrBar path="/videos/b.mkv" timeMs={15_000} roi={ROI} mode="bilingual" hasRoi />,
    );
    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));
    expect(previewOcrFrame).toHaveBeenCalledTimes(2);

    // 先返回第 1 次过期响应：必须被忽略，且不解除当前 loading
    resolveFirst(result({ text: "过期字幕" }));
    await Promise.resolve();
    expect(screen.queryByText("过期字幕")).not.toBeInTheDocument();

    // 返回第 2 次最新响应：正常展示并标注 00:15 时间点
    resolveSecond(result({ text: "最新字幕" }));
    expect(await screen.findByText("最新字幕")).toBeInTheDocument();
    expect(screen.getByText(/00:15/)).toBeInTheDocument();

    // 切换到新视频 c.mkv：旧结果立即清空
    rerender(
      <PreviewOcrBar path="/videos/c.mkv" timeMs={2_000} roi={ROI} mode="bilingual" hasRoi />,
    );
    expect(screen.queryByText("最新字幕")).not.toBeInTheDocument();
  });

  it("在 flush 设置期间切换视频时中止发送过期试识别请求", async () => {
    let resolveFlush!: () => void;
    const onFlushSettings = vi.fn(
      () =>
        new Promise<void>((resolve) => {
          resolveFlush = resolve;
        }),
    );

    const { rerender } = render(
      <PreviewOcrBar
        path="/videos/a.mkv"
        timeMs={3_000}
        roi={ROI}
        mode="bilingual"
        hasRoi
        onFlushSettings={onFlushSettings}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));
    rerender(
      <PreviewOcrBar
        path="/videos/b.mkv"
        timeMs={3_000}
        roi={ROI}
        mode="bilingual"
        hasRoi
        onFlushSettings={onFlushSettings}
      />,
    );

    resolveFlush();
    await Promise.resolve();
    expect(previewOcrFrame).not.toHaveBeenCalled();
  });

  it("展示 parse_error 提示，且可关闭结果卡片", async () => {
    vi.mocked(previewOcrFrame).mockResolvedValue(
      result({ parse_error: "第 2 行缺少时间戳" }),
    );
    renderBar();

    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));
    expect(await screen.findByText(/第 2 行缺少时间戳/)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "关闭试识别结果" }));
    expect(screen.queryByText("你好世界")).not.toBeInTheDocument();
  });

  it("请求失败时展示清晰错误，并允许重试", async () => {
    vi.mocked(previewOcrFrame).mockRejectedValue({ code: "api", message: "请求超时" });
    renderBar();

    fireEvent.click(screen.getByRole("button", { name: "试识别当前帧" }));
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("试识别失败");
    expect(alert).toHaveTextContent("请求超时");

    fireEvent.click(screen.getByRole("button", { name: "关闭试识别结果" }));
    expect(screen.queryByText(/请求超时/)).not.toBeInTheDocument();
  });

  it("未框选 ROI 时禁用试识别", () => {
    renderBar({ hasRoi: false });
    expect(screen.getByRole("button", { name: "试识别当前帧" })).toBeDisabled();
  });

  it("有识别结果时提供「字幕对照」开关并可切换", () => {
    const onComparisonChange = vi.fn();
    renderBar({
      comparisonAvailable: true,
      comparisonEnabled: true,
      onComparisonChange,
    });

    const toggle = screen.getByRole("switch", { name: "字幕对照" });
    expect(toggle).toHaveAttribute("aria-checked", "true");
    fireEvent.click(toggle);
    expect(onComparisonChange).toHaveBeenCalledWith(false);
  });

  it("没有识别结果时不显示「字幕对照」开关", () => {
    renderBar();
    expect(screen.queryByRole("switch", { name: "字幕对照" })).not.toBeInTheDocument();
    expect(screen.queryByRole("group", { name: "预览字幕字号" })).not.toBeInTheDocument();
  });

  it("有识别结果时显示字号调节，按 2px 步长增减并上报", () => {
    const onComparisonFontSizeChange = vi.fn();
    renderBar({
      comparisonAvailable: true,
      comparisonEnabled: true,
      comparisonFontSize: 20,
      onComparisonFontSizeChange,
    });

    expect(screen.getByText("20px")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "增大预览字幕字号" }));
    expect(onComparisonFontSizeChange).toHaveBeenLastCalledWith(22);
    fireEvent.click(screen.getByRole("button", { name: "减小预览字幕字号" }));
    expect(onComparisonFontSizeChange).toHaveBeenLastCalledWith(18);
  });

  it("关闭字幕对照时字号按钮置灰但保留，到达上下限时禁用对应按钮", () => {
    const { rerender } = render(
      <PreviewOcrBar
        path="/videos/movie.mkv"
        timeMs={12_345}
        roi={ROI}
        mode="bilingual"
        hasRoi
        comparisonAvailable
        comparisonEnabled={false}
        comparisonFontSize={20}
        onComparisonFontSizeChange={() => {}}
      />,
    );

    // 不隐藏控件，避免工具栏跳动；仅置灰。
    expect(screen.getByText("20px")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "减小预览字幕字号" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "增大预览字幕字号" })).toBeDisabled();

    rerender(
      <PreviewOcrBar
        path="/videos/movie.mkv"
        timeMs={12_345}
        roi={ROI}
        mode="bilingual"
        hasRoi
        comparisonAvailable
        comparisonEnabled
        comparisonFontSize={12}
        onComparisonFontSizeChange={() => {}}
      />,
    );
    expect(screen.getByText("12px")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "减小预览字幕字号" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "增大预览字幕字号" })).toBeEnabled();

    rerender(
      <PreviewOcrBar
        path="/videos/movie.mkv"
        timeMs={12_345}
        roi={ROI}
        mode="bilingual"
        hasRoi
        comparisonAvailable
        comparisonEnabled
        comparisonFontSize={40}
        onComparisonFontSizeChange={() => {}}
      />,
    );
    expect(screen.getByText("40px")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "减小预览字幕字号" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "增大预览字幕字号" })).toBeDisabled();
  });
});
