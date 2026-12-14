import { useEffect, useRef, useState } from "react";
import { ImageOff } from "lucide-react";

import { useReducedMotion } from "../../hooks/useReducedMotion";
import type { PreviewFrameDto, RoiDto, VideoMetaDto } from "../../ipc/types";
import { formatDuration } from "../../lib/format";
import {
  clampPreviewComparisonFontSize,
  PREVIEW_COMPARISON_FONT_SIZE_DEFAULT,
} from "../../lib/settings";
import { Button } from "../ui/Button";
import { RoiLayer } from "./RoiLayer";
import styles from "./PreviewCanvas.module.css";

export interface PreviewCanvasProps {
  preview?: PreviewFrameDto;
  video?: VideoMetaDto;
  loading: boolean;
  error?: string;
  roi: RoiDto;
  onRoiChange: (roi: RoiDto) => void;
  /** 当前播放头位置（毫秒），用于画布右上角时间戳徽章。 */
  timeMs?: number;
  /** 双框区开关；开启时同时显示副框区。 */
  dualRoi?: boolean;
  secondaryRoi?: RoiDto;
  onSecondaryRoiChange?: (roi: RoiDto) => void;
  /** 画面「字幕对照」叠加文本（已剥离 ASS 标签）；空串不显示。 */
  comparisonText?: string;
  /** 是否显示字幕对照叠加层。 */
  comparisonVisible?: boolean;
  /** 字幕对照叠加字号（px，12~40），默认 20。 */
  comparisonFontSize?: number;
  onRetry: () => void;
}

interface Box {
  left: number;
  top: number;
  width: number;
  height: number;
}

function fitBox(containerW: number, containerH: number, ratio: number): Box {
  if (containerW <= 0 || containerH <= 0 || !Number.isFinite(ratio) || ratio <= 0) {
    return { left: 0, top: 0, width: 0, height: 0 };
  }
  const width = Math.min(containerW, containerH * ratio);
  const height = width / ratio;
  return {
    left: (containerW - width) / 2,
    top: (containerH - height) / 2,
    width,
    height,
  };
}

/** 恒定深色画布；等比居中显示 JPEG，抽帧期间保留旧帧。 */
export function PreviewCanvas({
  preview,
  video,
  loading,
  error,
  roi,
  onRoiChange,
  timeMs = 0,
  dualRoi,
  secondaryRoi,
  onSecondaryRoiChange,
  comparisonText,
  comparisonVisible = false,
  comparisonFontSize = PREVIEW_COMPARISON_FONT_SIZE_DEFAULT,
  onRetry,
}: PreviewCanvasProps) {
  const containerRef = useRef<HTMLDivElement>(null);
  const reduced = useReducedMotion();
  const [size, setSize] = useState({ width: 0, height: 0 });

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    const update = () => setSize({ width: el.clientWidth, height: el.clientHeight });
    update();
    if (typeof ResizeObserver === "undefined") {
      window.addEventListener("resize", update);
      return () => window.removeEventListener("resize", update);
    }
    const observer = new ResizeObserver(update);
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  const ratio = preview
    ? preview.width / preview.height
    : video
      ? video.width / video.height
      : 16 / 9;
  const box = fitBox(size.width, size.height, ratio);
  // 对照层贴在 ROI 上方/下方：避免完全盖住原字幕，方便逐字肉眼核对。
  const overlayAbove = roi.y + roi.h / 2 > 0.55;
  const fontSize = clampPreviewComparisonFontSize(comparisonFontSize);
  const overlayStyle = {
    ...(overlayAbove
      ? { bottom: `calc(${Math.max(0, 1 - roi.y) * 100}% + 6px)` }
      : { top: `calc(${Math.min(1, roi.y + roi.h) * 100}% + 6px)` }),
    fontSize: `${fontSize}px`,
  };

  return (
    <div className={styles.canvas} ref={containerRef}>
      {preview && (
        <div
          className={styles.frame}
          style={{ left: box.left, top: box.top, width: box.width, height: box.height }}
        >
          <img
            className={styles.image}
            src={`data:image/jpeg;base64,${preview.jpeg_base64}`}
            alt="视频预览帧"
            draggable={false}
          />
          {video && (
            <span
              className={styles.timestamp}
              role="timer"
              aria-label={`当前播放 ${formatDuration(timeMs)} / ${formatDuration(video.duration_ms)}`}
            >
              {formatDuration(timeMs)} / {formatDuration(video.duration_ms)}
            </span>
          )}
          <RoiLayer
            roi={roi}
            onChange={onRoiChange}
            secondaryRoi={dualRoi ? secondaryRoi : undefined}
            onSecondaryChange={dualRoi ? onSecondaryRoiChange : undefined}
          />
          {comparisonVisible && comparisonText && (
            <div
              className={styles.comparison}
              style={overlayStyle}
              role="note"
              aria-label="字幕对照"
            >
              {comparisonText}
            </div>
          )}
        </div>
      )}

      {!preview && !error && (
        <div className={styles.placeholder}>
          <ImageOff size={28} aria-hidden="true" />
          <span>{video ? "正在抽取预览帧…" : "选择视频后在此预览画面"}</span>
        </div>
      )}

      {loading && (
        <div className={styles.loading} role="status" aria-live="polite">
          {reduced ? <span>抽帧中…</span> : <span className="spinner" aria-label="抽帧中" />}
        </div>
      )}

      {error && !loading && (
        <div className={styles.error} role="alert">
          <p className={styles.errorTitle}>此处无法取帧</p>
          <p className={styles.errorText} title={error}>
            {error}
          </p>
          <Button size="sm" variant="secondary" onClick={onRetry}>
            重试
          </Button>
        </div>
      )}
    </div>
  );
}
