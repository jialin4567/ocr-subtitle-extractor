import type { ComponentProps } from "react";
import { cleanup, createEvent, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { Timeline } from "./Timeline";

afterEach(cleanup);

function renderTimeline(props: Partial<ComponentProps<typeof Timeline>> = {}) {
  const onSeek = vi.fn();
  const result = render(
    <Timeline timeMs={10_000} durationMs={60_000} onSeek={onSeek} {...props} />,
  );
  return { onSeek, ...result };
}

describe("Timeline 向后兼容", () => {
  it("未传播放 props 时保持旧按钮，Space 空跳 onSeek", () => {
    const { onSeek } = renderTimeline();

    expect(screen.queryByRole("button", { name: "播放" })).not.toBeInTheDocument();
    expect(screen.queryByLabelText("播放倍速")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("音量")).not.toBeInTheDocument();

    fireEvent.keyDown(screen.getByLabelText("时间轴"), { key: " " });
    expect(onSeek).toHaveBeenCalledWith(10_000);
  });
});

describe("Timeline 播放控制", () => {
  it("渲染播放/暂停按钮并触发 onTogglePlay，加载中禁用", () => {
    const onTogglePlay = vi.fn();
    const { rerender } = renderTimeline({
      onTogglePlay,
      isPlaying: false,
    });

    const playButton = screen.getByRole("button", { name: "播放" });
    expect(playButton).toHaveAttribute("title", "播放 / 暂停 (Space)");
    fireEvent.click(playButton);
    expect(onTogglePlay).toHaveBeenCalledTimes(1);

    rerender(
      <Timeline
        timeMs={10_000}
        durationMs={60_000}
        onSeek={() => {}}
        onTogglePlay={onTogglePlay}
        isPlaying
      />,
    );
    expect(screen.getByRole("button", { name: "暂停" })).toBeInTheDocument();

    rerender(
      <Timeline
        timeMs={10_000}
        durationMs={60_000}
        onSeek={() => {}}
        onTogglePlay={onTogglePlay}
        playbackLoading
      />,
    );
    expect(screen.getByRole("button", { name: "播放" })).toBeDisabled();
  });

  it("按 Space 触发 onTogglePlay 而非 onSeek", () => {
    const onTogglePlay = vi.fn();
    const { onSeek } = renderTimeline({ onTogglePlay });

    fireEvent.keyDown(screen.getByLabelText("时间轴"), { key: " " });
    expect(onTogglePlay).toHaveBeenCalledTimes(1);
    expect(onSeek).not.toHaveBeenCalled();
  });

  it("倍速选择提供 6 档并触发 onPlaybackRateChange", () => {
    const onPlaybackRateChange = vi.fn();
    renderTimeline({ onPlaybackRateChange, playbackRate: 1 });

    const select = screen.getByLabelText("播放倍速");
    expect(select).toHaveValue("1");
    expect(Array.from((select as HTMLSelectElement).options).map((option) => option.text)).toEqual(
      ["0.5x", "0.75x", "1x", "1.25x", "1.5x", "2x"],
    );

    fireEvent.change(select, { target: { value: "1.5" } });
    expect(onPlaybackRateChange).toHaveBeenCalledWith(1.5);
  });

  it("静音按钮与音量滑块触发 onToggleMute / onVolumeChange", () => {
    const onToggleMute = vi.fn();
    const onVolumeChange = vi.fn();
    const { rerender } = renderTimeline({
      onToggleMute,
      onVolumeChange,
      muted: false,
      volume: 0.5,
    });

    fireEvent.click(screen.getByRole("button", { name: "静音" }));
    expect(onToggleMute).toHaveBeenCalledTimes(1);

    const volume = screen.getByLabelText("音量");
    expect(volume).toHaveAttribute("min", "0");
    expect(volume).toHaveAttribute("max", "1");
    expect(volume).toHaveAttribute("step", "0.05");
    expect(volume).toHaveValue("0.5");
    fireEvent.change(volume, { target: { value: "0.25" } });
    expect(onVolumeChange).toHaveBeenCalledWith(0.25);

    rerender(
      <Timeline
        timeMs={10_000}
        durationMs={60_000}
        onSeek={() => {}}
        onToggleMute={onToggleMute}
        onVolumeChange={onVolumeChange}
        muted
        volume={0.5}
      />,
    );
    expect(screen.getByRole("button", { name: "取消静音" })).toBeInTheDocument();
  });

  it("remux 与 transcode 展示低调徽章，direct 不展示", () => {
    const { rerender } = renderTimeline({ playbackMode: "remux" });
    expect(screen.getByText("换壳播放")).toBeInTheDocument();

    rerender(
      <Timeline
        timeMs={10_000}
        durationMs={60_000}
        onSeek={() => {}}
        playbackMode="transcode"
      />,
    );
    expect(screen.getByText("转码播放")).toBeInTheDocument();

    rerender(
      <Timeline timeMs={10_000} durationMs={60_000} onSeek={() => {}} playbackMode="direct" />,
    );
    expect(screen.queryByText("转码播放")).not.toBeInTheDocument();
    expect(screen.queryByText("换壳播放")).not.toBeInTheDocument();
  });

  it("M1：倍速 select 上的 Space 不被时间轴劫持", () => {
    const onTogglePlay = vi.fn();
    const onSeek = vi.fn();
    render(
      <Timeline
        timeMs={10_000}
        durationMs={60_000}
        onSeek={onSeek}
        onTogglePlay={onTogglePlay}
        onPlaybackRateChange={() => {}}
      />,
    );

    const select = screen.getByLabelText("播放倍速");
    const event = createEvent.keyDown(select, { key: " " });
    fireEvent(select, event);

    expect(onTogglePlay).not.toHaveBeenCalled();
    expect(onSeek).not.toHaveBeenCalled();
    expect(event.defaultPrevented).toBe(false);
  });

  it("M1：音量滑块上的方向键与 Home/End 不被时间轴劫持", () => {
    const onSeek = vi.fn();
    render(<Timeline timeMs={10_000} durationMs={60_000} onSeek={onSeek} onVolumeChange={() => {}} />);

    const volume = screen.getByLabelText("音量");
    for (const key of ["ArrowRight", "Home", "End"]) {
      const event = createEvent.keyDown(volume, { key });
      fireEvent(volume, event);
      expect(event.defaultPrevented).toBe(false);
    }
    expect(onSeek).not.toHaveBeenCalled();
  });

  it("M2：playbackLoading=true 时 Space 不触发播放回调，恢复后可触发", () => {
    const onTogglePlay = vi.fn();
    const onSeek = vi.fn();
    const { rerender } = render(
      <Timeline
        timeMs={10_000}
        durationMs={60_000}
        onSeek={onSeek}
        onTogglePlay={onTogglePlay}
        playbackLoading
      />,
    );

    expect(screen.getByRole("button", { name: "播放" })).toBeDisabled();
    const loadingEvent = createEvent.keyDown(screen.getByLabelText("时间轴"), { key: " " });
    fireEvent(screen.getByLabelText("时间轴"), loadingEvent);
    expect(loadingEvent.defaultPrevented).toBe(true);
    expect(onTogglePlay).not.toHaveBeenCalled();

    rerender(
      <Timeline
        timeMs={10_000}
        durationMs={60_000}
        onSeek={onSeek}
        onTogglePlay={onTogglePlay}
        playbackLoading={false}
      />,
    );
    fireEvent.keyDown(screen.getByLabelText("时间轴"), { key: " " });
    expect(onTogglePlay).toHaveBeenCalledTimes(1);
    expect(onSeek).not.toHaveBeenCalled();
  });

  it("M3：主滑块 Space repeat 与修饰键不触发 onTogglePlay 且阻止默认行为", () => {
    const onTogglePlay = vi.fn();
    const onSeek = vi.fn();
    renderTimeline({ onTogglePlay, onSeek });
    const scrubber = screen.getByLabelText("时间轴");

    for (const init of [
      { key: " ", repeat: true },
      { key: " ", ctrlKey: true },
      { key: " ", metaKey: true },
      { key: " ", altKey: true },
    ]) {
      const event = createEvent.keyDown(scrubber, init);
      fireEvent(scrubber, event);
      expect(event.defaultPrevented).toBe(true);
    }
    expect(onTogglePlay).not.toHaveBeenCalled();
    expect(onSeek).not.toHaveBeenCalled();

    const normal = createEvent.keyDown(scrubber, { key: " " });
    fireEvent(scrubber, normal);
    expect(normal.defaultPrevented).toBe(true);
    expect(onTogglePlay).toHaveBeenCalledTimes(1);
  });

  it("M5：非有限音量/倍速规范化回退 1 且不触发回调", () => {
    for (const invalid of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
      const onPlaybackRateChange = vi.fn();
      const onVolumeChange = vi.fn();
      const { unmount } = render(
        <Timeline
          timeMs={10_000}
          durationMs={60_000}
          onSeek={() => {}}
          onPlaybackRateChange={onPlaybackRateChange}
          onVolumeChange={onVolumeChange}
          playbackRate={invalid}
          volume={invalid}
        />,
      );

      expect(screen.getByLabelText("音量")).toHaveValue("1");
      expect(screen.getByLabelText("播放倍速")).toHaveValue("1");
      expect(onPlaybackRateChange).not.toHaveBeenCalled();
      expect(onVolumeChange).not.toHaveBeenCalled();
      unmount();
    }
  });

  it("M5：越界音量夹紧到 0/1，不支持的倍速回退 1", () => {
    const { rerender } = render(
      <Timeline
        timeMs={10_000}
        durationMs={60_000}
        onSeek={() => {}}
        onPlaybackRateChange={() => {}}
        onVolumeChange={() => {}}
        playbackRate={3}
        volume={-0.2}
      />,
    );
    expect(screen.getByLabelText("音量")).toHaveValue("0");
    expect(screen.getByLabelText("播放倍速")).toHaveValue("1");

    rerender(
      <Timeline
        timeMs={10_000}
        durationMs={60_000}
        onSeek={() => {}}
        onPlaybackRateChange={() => {}}
        onVolumeChange={() => {}}
        playbackRate={3}
        volume={1.2}
      />,
    );
    expect(screen.getByLabelText("音量")).toHaveValue("1");
    expect(screen.getByLabelText("播放倍速")).toHaveValue("1");
  });
});
