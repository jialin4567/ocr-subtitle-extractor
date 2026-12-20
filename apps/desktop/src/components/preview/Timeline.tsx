import { useEffect, useState, type KeyboardEvent } from "react";
import { Loader2, Pause, Play, Volume2, VolumeX } from "lucide-react";

import type { PlaybackMode } from "../../ipc/types";
import { formatDuration } from "../../lib/format";
import { Button } from "../ui/Button";
import styles from "./Timeline.module.css";

const PLAYBACK_RATES = [0.5, 0.75, 1, 1.25, 1.5, 2] as const;

export interface TimelineProps {
  timeMs: number;
  durationMs: number;
  disabled?: boolean;
  onSeek: (timeMs: number) => void;
  /** 当前是否正在播放。 */
  isPlaying?: boolean;
  /** 播放资源准备/缓冲中。 */
  playbackLoading?: boolean;
  /** 本地播放模式，用于在控制栏展示低调徽章。 */
  playbackMode?: PlaybackMode | null;
  /** 当前倍速（默认 1）。 */
  playbackRate?: number;
  /** 当前音量（0~1，默认 1）。 */
  volume?: number;
  /** 当前是否静音。 */
  muted?: boolean;
  onTogglePlay?: () => void;
  onPlaybackRateChange?: (rate: number) => void;
  onVolumeChange?: (volume: number) => void;
  onToggleMute?: () => void;
}

/** 时间轴：滑动 150ms 防抖由 store 负责，快速拖动只保留最后一次请求。 */
export function Timeline({
  timeMs,
  durationMs,
  disabled,
  onSeek,
  isPlaying = false,
  playbackLoading = false,
  playbackMode,
  playbackRate = 1,
  volume = 1,
  muted = false,
  onTogglePlay,
  onPlaybackRateChange,
  onVolumeChange,
  onToggleMute,
}: TimelineProps) {
  const [value, setValue] = useState(timeMs);
  useEffect(() => setValue(timeMs), [timeMs]);

  const safeVolume =
    typeof volume === "number" && Number.isFinite(volume)
      ? Math.min(1, Math.max(0, volume))
      : 1;
  const safePlaybackRate =
    typeof playbackRate === "number" &&
    Number.isFinite(playbackRate) &&
    (PLAYBACK_RATES as readonly number[]).includes(playbackRate)
      ? playbackRate
      : 1;

  const clamp = (ms: number) => Math.max(0, Math.min(durationMs, Math.round(ms)));
  const commit = (ms: number) => {
    const next = clamp(ms);
    setValue(next);
    onSeek(next);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    const target = event.target;
    // 仅处理时间轴容器自身或主时间轴滑块的快捷键；按钮、倍速 select、
    // 音量滑块等交互控件保留原生键盘行为，不拦截也不 preventDefault。
    const isTimelineContainer = target === event.currentTarget;
    const isScrubber =
      target instanceof HTMLInputElement && target.dataset.timelineScrubber === "true";
    if (!isTimelineContainer && !isScrubber) return;

    const step = event.shiftKey ? 10_000 : 1_000;
    if (event.key === "ArrowLeft") {
      event.preventDefault();
      commit(value - step);
    } else if (event.key === "ArrowRight") {
      event.preventDefault();
      commit(value + step);
    } else if (event.key === "Home") {
      event.preventDefault();
      commit(0);
    } else if (event.key === "End") {
      event.preventDefault();
      commit(durationMs);
    } else if (event.key === " " || event.key === "Spacebar") {
      event.preventDefault();
      if (event.repeat || event.ctrlKey || event.metaKey || event.altKey) return;
      if (!onTogglePlay) {
        onSeek(value);
      } else if (!disabled && !playbackLoading) {
        onTogglePlay();
      }
    }
  };

  const playbackModeLabel =
    playbackMode === "remux" ? "换壳播放" : playbackMode === "transcode" ? "转码播放" : null;

  return (
    <div className={styles.timeline} onKeyDown={onKeyDown}>
      <div className={styles.buttons}>
        <Button size="sm" variant="ghost" disabled={disabled} onClick={() => commit(value - 10_000)}>
          −10s
        </Button>
        <Button size="sm" variant="ghost" disabled={disabled} onClick={() => commit(value - 1_000)}>
          −1s
        </Button>
        {onTogglePlay && (
          <Button
            size="sm"
            variant="ghost"
            iconOnly
            icon={
              playbackLoading ? (
                <Loader2 size={14} className={styles.spin} aria-hidden="true" />
              ) : isPlaying ? (
                <Pause size={14} aria-hidden="true" />
              ) : (
                <Play size={14} aria-hidden="true" />
              )
            }
            aria-label={isPlaying ? "暂停" : "播放"}
            title="播放 / 暂停 (Space)"
            disabled={disabled || playbackLoading}
            onClick={onTogglePlay}
          />
        )}
        <Button size="sm" variant="ghost" disabled={disabled} onClick={() => commit(value + 1_000)}>
          +1s
        </Button>
        <Button size="sm" variant="ghost" disabled={disabled} onClick={() => commit(value + 10_000)}>
          +10s
        </Button>
      </div>
      <input
        type="range"
        className={styles.range}
        min={0}
        max={Math.max(0, durationMs)}
        step={500}
        value={Math.min(value, durationMs)}
        disabled={disabled}
        data-timeline-scrubber="true"
        aria-label="时间轴"
        aria-valuetext={`${formatDuration(value)} / ${formatDuration(durationMs)}`}
        onChange={(event) => commit(Number(event.target.value))}
      />
      <span className={styles.time}>
        {formatDuration(value)} / {formatDuration(durationMs)}
      </span>
      {onPlaybackRateChange && (
        <select
          className={styles.rate}
          aria-label="播放倍速"
          value={safePlaybackRate}
          disabled={disabled}
          onChange={(event) => onPlaybackRateChange(Number(event.target.value))}
        >
          {PLAYBACK_RATES.map((rate) => (
            <option key={rate} value={rate}>
              {rate}x
            </option>
          ))}
        </select>
      )}
      {onToggleMute && (
        <Button
          size="sm"
          variant="ghost"
          iconOnly
          icon={
            muted || safeVolume === 0 ? (
              <VolumeX size={14} aria-hidden="true" />
            ) : (
              <Volume2 size={14} aria-hidden="true" />
            )
          }
          aria-label={muted || safeVolume === 0 ? "取消静音" : "静音"}
          title="静音切换 (M)"
          disabled={disabled}
          onClick={onToggleMute}
        />
      )}
      {onVolumeChange && (
        <input
          type="range"
          className={styles.volume}
          min={0}
          max={1}
          step={0.05}
          value={safeVolume}
          disabled={disabled}
          aria-label="音量"
          onChange={(event) => onVolumeChange(Number(event.target.value))}
        />
      )}
      {playbackModeLabel && (
        <span className={styles.modeBadge} data-playback-mode={playbackMode ?? undefined}>
          {playbackModeLabel}
        </span>
      )}
    </div>
  );
}
