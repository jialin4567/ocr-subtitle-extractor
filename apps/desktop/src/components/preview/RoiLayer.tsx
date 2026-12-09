import { useRef, type KeyboardEvent } from "react";

import type { RoiDto } from "../../ipc/types";
import { useRoiDrag } from "../../hooks/useRoiDrag";
import { applyRoiDrag, formatRoi, hasRoi, type RoiHandle } from "../../lib/roi";
import styles from "./RoiLayer.module.css";

interface HandleSpec {
  id: RoiHandle;
  left: string;
  top: string;
  cursor: string;
  label: string;
}

const HANDLES: HandleSpec[] = [
  { id: "nw", left: "0%", top: "0%", cursor: "nwse-resize", label: "左上角" },
  { id: "n", left: "50%", top: "0%", cursor: "ns-resize", label: "上边中点" },
  { id: "ne", left: "100%", top: "0%", cursor: "nesw-resize", label: "右上角" },
  { id: "e", left: "100%", top: "50%", cursor: "ew-resize", label: "右边中点" },
  { id: "se", left: "100%", top: "100%", cursor: "nwse-resize", label: "右下角" },
  { id: "s", left: "50%", top: "100%", cursor: "ns-resize", label: "下边中点" },
  { id: "sw", left: "0%", top: "100%", cursor: "nesw-resize", label: "左下角" },
  { id: "w", left: "0%", top: "50%", cursor: "ew-resize", label: "左边中点" },
];

export interface RoiLayerProps {
  roi: RoiDto;
  onChange: (roi: RoiDto) => void;
}

/** 暗色遮罩 + 8 个控制点；ROI 使用 0~1 相对比例，缩放窗口不漂移。 */
export function RoiLayer({ roi, onChange }: RoiLayerProps) {
  const boundsRef = useRef<HTMLDivElement>(null);
  const { viewRoi, dragging, mode, begin, move, end } = useRoiDrag({ roi, onChange, boundsRef });
  const active = hasRoi(viewRoi);
  const showBubble = dragging && mode !== "create" ? true : dragging;

  const nudge = (handle: RoiHandle, event: KeyboardEvent) => {
    const step = event.shiftKey ? 0.02 : 0.005;
    const dx = event.key === "ArrowLeft" ? -step : event.key === "ArrowRight" ? step : 0;
    const dy = event.key === "ArrowUp" ? -step : event.key === "ArrowDown" ? step : 0;
    if (dx === 0 && dy === 0) return;
    event.preventDefault();
    event.stopPropagation();
    onChange(applyRoiDrag(roi, handle, dx, dy));
  };

  const moveWhole = (event: KeyboardEvent) => {
    if (event.target !== event.currentTarget) return;
    const step = event.shiftKey ? 0.02 : 0.005;
    const dx = event.key === "ArrowLeft" ? -step : event.key === "ArrowRight" ? step : 0;
    const dy = event.key === "ArrowUp" ? -step : event.key === "ArrowDown" ? step : 0;
    if (dx === 0 && dy === 0) return;
    event.preventDefault();
    onChange(applyRoiDrag(roi, "move", dx, dy));
  };

  return (
    <div
      ref={boundsRef}
      className={styles.layer}
      role="application"
      aria-label="字幕区域选择"
      tabIndex={0}
      onPointerDown={(event) => {
        if (!active) begin("create", event);
      }}
      onPointerMove={move}
      onPointerUp={end}
      onPointerCancel={end}
      onLostPointerCapture={end}
      onKeyDown={moveWhole}
    >
      {!active && (
        <p className={styles.hint}>在画面上拖拽，框选字幕区域</p>
      )}
      {active && (
        <div
          className={styles.box}
          style={{
            left: `${viewRoi.x * 100}%`,
            top: `${viewRoi.y * 100}%`,
            width: `${viewRoi.w * 100}%`,
            height: `${viewRoi.h * 100}%`,
          }}
          onPointerDown={(event) => begin("move", event)}
          aria-label="字幕区域"
          role="group"
        >
          {showBubble && (
            <span
              className={styles.bubble}
              style={viewRoi.y > 0.16 ? { top: "-30px" } : { top: "calc(100% + 8px)" }}
            >
              {formatRoi(viewRoi)}
            </span>
          )}
          {HANDLES.map((handle) => (
            <button
              key={handle.id}
              type="button"
              role="slider"
              tabIndex={0}
              aria-label={handle.label}
              aria-valuetext={formatRoi(viewRoi)}
              className={styles.handle}
              style={{ left: handle.left, top: handle.top, cursor: handle.cursor }}
              onPointerDown={(event) => begin(handle.id, event)}
              onKeyDown={(event) => nudge(handle.id, event)}
            />
          ))}
        </div>
      )}
    </div>
  );
}
