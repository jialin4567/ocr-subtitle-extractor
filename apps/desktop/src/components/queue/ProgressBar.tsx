import { useEffect, useState } from "react";

import styles from "./ProgressBar.module.css";

export interface ProgressBarProps {
  /** 已完成批次数；续跑恢复时直接传入真实值。 */
  done: number;
  /** 总批次数；抽帧阶段可能为 0，此时用 `indeterminate`。 */
  total: number;
  indeterminate?: boolean;
  label?: string;
  /** 失败批次 0-based 索引；优先按真实位置标橙。 */
  failedIndices?: number[];
  /** 没有索引时的失败批次数，用于回退估算橙色段位置。 */
  failedBatches?: number;
}

export function progressPercent(done: number, total: number): number {
  if (total <= 0) return 0;
  return Math.min(100, Math.max(0, (done / total) * 100));
}

/**
 * 计算应标橙的批次位置。优先使用后端给出的 0-based 索引；
 * 老数据只有失败数量时，回退到已完成区间末尾，保证仍能一眼看出异常。
 */
export function failedBatchPositions(
  done: number,
  total: number,
  failedIndices: number[] | undefined,
  failedBatches: number | undefined,
): number[] {
  if (total <= 0) return [];
  const indices = (failedIndices ?? []).filter(
    (index) => Number.isInteger(index) && index >= 0 && index < total,
  );
  if (indices.length > 0) return [...new Set(indices)];

  const count = Math.min(Math.max(failedBatches ?? 0, 0), total);
  if (count === 0) return [];
  const end = Math.min(total, Math.max(done, count));
  const start = Math.max(0, end - count);
  return Array.from({ length: count }, (_, offset) => start + offset);
}

/**
 * 准确进度条。首帧或 total 变化后的首帧禁用 width transition，
 * 避免恢复任务出现「从 0 滑到 66.7%」的假动画。
 *
 * 失败批次按批次位置叠加橙色分段，成功部分保持蓝色。
 */
export function ProgressBar({
  done,
  total,
  indeterminate,
  label,
  failedIndices,
  failedBatches,
}: ProgressBarProps) {
  const percent = progressPercent(done, total);
  const [animate, setAnimate] = useState(false);
  const failedPositions = indeterminate
    ? []
    : failedBatchPositions(done, total, failedIndices, failedBatches);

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

  const baseText = indeterminate
    ? "正在抽帧"
    : total > 0
      ? `${done} / ${total} 批，${percent.toFixed(1)}%`
      : "等待开始";
  const valueText =
    failedPositions.length > 0 ? `${baseText}，${failedPositions.length} 批失败` : baseText;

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
        <>
          <span
            className={styles.fill}
            data-testid="progress-fill"
            data-animate={animate || undefined}
            style={{ width: `${percent}%` }}
          />
          {failedPositions.map((index) => (
            <span
              key={index}
              className={styles.failed}
              data-testid="progress-failed"
              data-batch-index={index}
              style={{
                left: `${(index / total) * 100}%`,
                width: `${(1 / total) * 100}%`,
              }}
            />
          ))}
        </>
      )}
    </div>
  );
}
