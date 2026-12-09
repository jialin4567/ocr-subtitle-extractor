import { useEffect, useState } from "react";

import styles from "./ProgressBar.module.css";

export interface ProgressBarProps {
  /** 已完成批次数；续跑恢复时直接传入真实值。 */
  done: number;
  /** 总批次数；抽帧阶段可能为 0，此时用 `indeterminate`。 */
  total: number;
  indeterminate?: boolean;
  label?: string;
}

export function progressPercent(done: number, total: number): number {
  if (total <= 0) return 0;
  return Math.min(100, Math.max(0, (done / total) * 100));
}

/**
 * 准确进度条。首帧或 total 变化后的首帧禁用 width transition，
 * 避免恢复任务出现「从 0 滑到 66.7%」的假动画。
 */
export function ProgressBar({ done, total, indeterminate, label }: ProgressBarProps) {
  const percent = progressPercent(done, total);
  const [animate, setAnimate] = useState(false);

  useEffect(() => {
    setAnimate(false);
    const raf =
      typeof window.requestAnimationFrame === "function"
        ? window.requestAnimationFrame.bind(window)
        : (cb: FrameRequestCallback) => window.setTimeout(() => cb(0), 0);
    const id = raf(() => setAnimate(true));
    return () => {
      if (typeof window.cancelAnimationFrame === "function") window.cancelAnimationFrame(id);
      else window.clearTimeout(id);
    };
  }, [total]);

  const valueText = indeterminate
    ? "正在抽帧"
    : total > 0
      ? `${done} / ${total} 批，${percent.toFixed(1)}%`
      : "等待开始";

  return (
    <div
      className={styles.track}
      role="progressbar"
      aria-label={label ?? "任务进度"}
      aria-valuemin={0}
      aria-valuemax={indeterminate ? undefined : total || 100}
      aria-valuenow={indeterminate ? undefined : total > 0 ? done : 0}
      aria-valuetext={valueText}
      data-indeterminate={indeterminate || undefined}
    >
      {indeterminate ? (
        <span className={styles.indeterminate} data-testid="progress-indeterminate" />
      ) : (
        <span
          className={styles.fill}
          data-testid="progress-fill"
          data-animate={animate || undefined}
          style={{ width: `${percent}%` }}
        />
      )}
    </div>
  );
}
