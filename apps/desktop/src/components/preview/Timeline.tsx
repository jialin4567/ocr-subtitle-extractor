import { useEffect, useState, type KeyboardEvent } from "react";

import { formatDuration } from "../../lib/format";
import { Button } from "../ui/Button";
import styles from "./Timeline.module.css";

export interface TimelineProps {
  timeMs: number;
  durationMs: number;
  disabled?: boolean;
  onSeek: (timeMs: number) => void;
}

/** 时间轴：滑动 150ms 防抖由 store 负责，快速拖动只保留最后一次请求。 */
export function Timeline({ timeMs, durationMs, disabled, onSeek }: TimelineProps) {
  const [value, setValue] = useState(timeMs);
  useEffect(() => setValue(timeMs), [timeMs]);

  const clamp = (ms: number) => Math.max(0, Math.min(durationMs, Math.round(ms)));
  const commit = (ms: number) => {
    const next = clamp(ms);
    setValue(next);
    onSeek(next);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    if (event.target instanceof HTMLButtonElement) return;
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
      onSeek(value);
    }
  };

  return (
    <div className={styles.timeline} onKeyDown={onKeyDown}>
      <div className={styles.buttons}>
        <Button size="sm" variant="ghost" disabled={disabled} onClick={() => commit(value - 10_000)}>
          −10s
        </Button>
        <Button size="sm" variant="ghost" disabled={disabled} onClick={() => commit(value - 1_000)}>
          −1s
        </Button>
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
        aria-label="时间轴"
        aria-valuetext={`${formatDuration(value)} / ${formatDuration(durationMs)}`}
        onChange={(event) => commit(Number(event.target.value))}
      />
      <span className={styles.time}>
        {formatDuration(value)} / {formatDuration(durationMs)}
      </span>
    </div>
  );
}
