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

const EMPTY_ROI: RoiDto = { x: 0, y: 0, w: 0, h: 0 };
const noop = () => {};

export interface RoiLayerProps {
  roi: RoiDto;
  onChange: (roi: RoiDto) => void;
  /** 副框区：传入时同时渲染橙色框 2，可独立拖拽/缩放。 */
  secondaryRoi?: RoiDto;
  onSecondaryChange?: (roi: RoiDto) => void;
}

type Drag = ReturnType<typeof useRoiDrag>;

interface RoiBoxProps {
  drag: Drag;
  tone: "primary" | "secondary";
  label: string;
  onChange: (roi: RoiDto) => void;
}

function RoiBox({ drag, tone, label, onChange }: RoiBoxProps) {
  const { viewRoi, dragging, mode, begin } = drag;
  const active = hasRoi(viewRoi);
  if (!active) return null;
  const showBubble = dragging && mode !== "create" ? true : dragging;
  const bubbleStyle =
    viewRoi.y > 0.16 ? { top: "-30px" } : { top: "calc(100% + 8px)" };
  // 靠近画布顶部时把标签放到框外左下角，避免被裁切或压住框内字幕。
  const labelBelow = viewRoi.y < 0.06;

  const nudge = (handle: RoiHandle, event: KeyboardEvent) => {
    const step = event.shiftKey ? 0.02 : 0.005;
    const dx = event.key === "ArrowLeft" ? -step : event.key === "ArrowRight" ? step : 0;
    const dy = event.key === "ArrowUp" ? -step : event.key === "ArrowDown" ? step : 0;
    if (dx === 0 && dy === 0) return;
    event.preventDefault();
    event.stopPropagation();
    onChange(applyRoiDrag(viewRoi, handle, dx, dy));
  };

  return (
    <div
      className={`${styles.box} ${tone === "secondary" ? styles.boxSecondary : ""}`}
      style={{
        left: `${viewRoi.x * 100}%`,
        top: `${viewRoi.y * 100}%`,
        width: `${viewRoi.w * 100}%`,
        height: `${viewRoi.h * 100}%`,
      }}
      onPointerDown={(event) => begin("move", event)}
      aria-label={`字幕区域（${label}）`}
      role="group"
    >
      <span
        className={`${styles.label} ${labelBelow ? styles.labelBelow : ""} ${
          tone === "secondary" ? styles.labelSecondary : ""
        }`}
        data-placement={labelBelow ? "below" : "above"}
        aria-hidden="true"
      >
        {label}
      </span>
      {showBubble && (
        <span
          className={`${styles.bubble} ${tone === "secondary" ? styles.bubbleSecondary : ""}`}
          style={bubbleStyle}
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
          aria-label={`${label}${handle.label}`}
          aria-valuetext={formatRoi(viewRoi)}
          className={`${styles.handle} ${tone === "secondary" ? styles.handleSecondary : ""}`}
          style={{ left: handle.left, top: handle.top, cursor: handle.cursor }}
          onPointerDown={(event) => begin(handle.id, event)}
          onKeyDown={(event) => nudge(handle.id, event)}
        />
      ))}
    </div>
  );
}

/** 暗色遮罩 + 8 个控制点；ROI 使用 0~1 相对比例，缩放窗口不漂移。 */
export function RoiLayer({ roi, onChange, secondaryRoi, onSecondaryChange }: RoiLayerProps) {
  const boundsRef = useRef<HTMLDivElement>(null);
  const primary = useRoiDrag({ roi, onChange, boundsRef });
  const secondary = useRoiDrag({
    roi: secondaryRoi ?? EMPTY_ROI,
    onChange: onSecondaryChange ?? noop,
    boundsRef,
  });
  const primaryActive = hasRoi(primary.viewRoi);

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
        if (!primaryActive) primary.begin("create", event);
      }}
      onPointerMove={(event) => {
        primary.move(event);
        secondary.move(event);
      }}
      onPointerUp={(event) => {
        primary.end(event);
        secondary.end(event);
      }}
      onPointerCancel={(event) => {
        primary.end(event);
        secondary.end(event);
      }}
      onLostPointerCapture={(event) => {
        primary.end(event);
        secondary.end(event);
      }}
      onKeyDown={moveWhole}
    >
      {!primaryActive && (
        <p className={styles.hint}>在画面上拖拽，框选字幕区域</p>
      )}
      <RoiBox drag={primary} tone="primary" label="框1" onChange={onChange} />
      {secondaryRoi && onSecondaryChange && (
        <RoiBox
          drag={secondary}
          tone="secondary"
          label="框2"
          onChange={onSecondaryChange}
        />
      )}
    </div>
  );
}
