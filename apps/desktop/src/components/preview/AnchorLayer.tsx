import {
  Fragment,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type CSSProperties,
  type PointerEvent as ReactPointerEvent,
} from "react";

import type {
  FrameAnchorProbeItemDto,
  RoiDto,
  SubtitleAnchorLineDto,
} from "../../ipc/types";
import styles from "./AnchorLayer.module.css";

export interface AnchorPatch {
  cx?: number;
  cy?: number;
  height?: number;
}

/** 统一拖拽会话上下文：用于父层校验路径/激活代次、区域身份与实例戳。 */
export interface AnchorDragContext {
  sessionKey?: string;
  regionId?: string;
  instanceStamp?: number;
}

export interface AnchorLayerProps {
  anchors: SubtitleAnchorLineDto[];
  activeAnchorId: number | null;
  probes?: FrameAnchorProbeItemDto[];
  hideDetections?: boolean;
  /** 全局显示外层辅助虚框（ocr_roi）；默认仅选中或悬停当前行时淡显。 */
  showAuxiliaryBoxes?: boolean;
  /** 混合同画布模式下容器不拦截指针事件，仅保留手柄等交互主体可命中。 */
  passthroughOverlay?: boolean;
  /** 选中字幕行或未选中自由框时置于自由框层之上。 */
  elevated?: boolean;
  disabled?: boolean;
  onSelectAnchor: (id: number) => void;
  onChangeAnchor: (id: number, patch: AnchorPatch) => void;
  onCommitAnchor?: (id: number) => void;
  /** 统一拖拽会话键（路径/激活组合）；变化时取消活动拖拽且不提交。 */
  dragSessionKey?: string;
  /** 锚点数字 ID → 对应区域实例 ID；拖动期间身份变化即取消会话。 */
  anchorRegionIdByAnchorId?: ReadonlyMap<number, string>;
  /** 锚点数字 ID → 区域实例戳；删除后复用同 ID 时递增以区分新旧实例。 */
  anchorInstanceStampByAnchorId?: ReadonlyMap<number, number>;
  /** 带上下文回调；提供时优先于旧回调，避免旧测试精确参数断言受影响。 */
  onChangeAnchorWithContext?: (
    id: number,
    patch: AnchorPatch,
    context: AnchorDragContext,
  ) => void;
  onCommitAnchorWithContext?: (id: number, context: AnchorDragContext) => void;
  /** 仅 UI 层：被隐藏的区域叠加层 ID 集合。 */
  hiddenRegionIds?: Readonly<Record<string, true>>;
  /** 仅 UI 层：是否隐藏全部叠加层。 */
  hideAllOverlays?: boolean;
}

const ANCHOR_COLORS = [
  "#ef4444",
  "#2563eb",
  "#16a34a",
  "#ea580c",
  "#9333ea",
  "#0891b2",
] as const;

const MIN_HEIGHT = 0.01;

/** 按锚点序号循环分配高对比主色：第 1 行红、第 2 行蓝、第 3 行绿…… */
export function anchorLineColor(index: number): string {
  const safe = Number.isFinite(index) ? Math.max(0, Math.floor(index)) : 0;
  return ANCHOR_COLORS[safe % ANCHOR_COLORS.length];
}

function clamp(value: number, min: number, max: number): number {
  return Math.min(Math.max(value, min), max);
}

function clamp01(value: number): number {
  return clamp(value, 0, 1);
}

function percent(value: number): string {
  return `${Number((value * 100).toFixed(4))}%`;
}

function roiPercentStyle(roi: RoiDto): CSSProperties {
  return {
    left: percent(roi.x),
    top: percent(roi.y),
    width: percent(roi.w),
    height: percent(roi.h),
  };
}

type DragMode = "center" | "top" | "bottom";

interface DragGeometry {
  cx: number;
  cy: number;
  height: number;
}

export interface VerticalInterval {
  top: number;
  bottom: number;
}

export interface HandleIntervals {
  top: VerticalInterval;
  center: VerticalInterval;
  bottom: VerticalInterval;
}

interface DragSession {
  pointerId: number;
  anchorId: number;
  sessionKey?: string;
  regionId?: string;
  instanceStamp?: number;
  baseGeometry: DragGeometry;
  mode: DragMode;
  startX: number;
  startY: number;
  rectWidth: number;
  rectHeight: number;
  captureElement: HTMLElement | null;
  changed: boolean;
  lastGeometry: DragGeometry;
}

interface HoveredAnchorSnapshot {
  anchor: SubtitleAnchorLineDto;
  geometry: DragGeometry;
}

const GEOMETRY_EPSILON = 1e-9;
const SIDE_HANDLE_HEIGHT = 18;
const SIDE_HANDLE_GAP = 6;
const CENTER_HANDLE_HEIGHT = 12;
const MIN_SIDE_HANDLE_HEIGHT = 8;

/** 统一规范化锚点有效几何，确保渲染、拖拽起点与零位移判重口径一致。 */
export function normalizeAnchorGeometry(anchor: SubtitleAnchorLineDto): DragGeometry {
  const height = clamp(
    Number.isFinite(anchor.height) ? anchor.height : MIN_HEIGHT,
    MIN_HEIGHT,
    1,
  );
  const halfH = height / 2;
  const cx = clamp01(Number.isFinite(anchor.cx) ? anchor.cx : 0.5);
  const cy = clamp(
    Number.isFinite(anchor.cy) ? anchor.cy : 0.5,
    halfH,
    1 - halfH,
  );
  return { cx, cy, height };
}

/**
 * 在帧高度 [0, frameHeight] 内分配互不重叠的三手柄纵向热区：
 * - 常规位置保持 [top-24, top-6] / [cy-6, cy+6] / [bottom+6, bottom+24]；
 * - 贴近帧上下边缘时把热区保留在帧内，避免被 .frame { overflow: hidden } 裁切。
 */
export function computeHandleIntervals(
  topEdge: number,
  cy: number,
  bottomEdge: number,
  frameHeight: number,
): HandleIntervals {
  const h = Math.max(1, frameHeight);
  const scale = h < 48 ? h / 48 : 1;
  const sideH = SIDE_HANDLE_HEIGHT * scale;
  const gap = SIDE_HANDLE_GAP * scale;
  const centerH = CENTER_HANDLE_HEIGHT * scale;
  const minSideH = Math.min(MIN_SIDE_HANDLE_HEIGHT * scale, h / 4);

  const tPx = clamp01(topEdge) * h;
  const cPx = clamp01(cy) * h;
  const bPx = clamp01(bottomEdge) * h;

  // 中心热区始终覆盖真实可见圆心 (cPx ∈ [centerTop, centerBottom])，
  // 配合更高 z-index 保证极短贴边时按可见圆心命中中心手柄。
  const centerTop = clamp(cPx - centerH / 2, 0, Math.max(0, h - centerH));
  const centerBottom = Math.min(h, centerTop + centerH);

  // 上横杠热区：常规为 [T-24, T-6]；贴顶或中心挡住时保留在帧内并借助左右分翼独占命中。
  let topTop: number;
  let topBottom: number;
  if (tPx >= sideH + gap) {
    topBottom = Math.min(tPx - gap, centerTop);
    topTop = Math.max(0, topBottom - sideH);
  } else {
    topTop = 0;
    topBottom = Math.min(sideH, Math.max(minSideH, centerTop));
  }

  // 下横杠热区：常规为 [B+6, B+24]；贴底或中心挡住时保留在帧内并借助左右分翼独占命中。
  let bottomTop: number;
  let bottomBottom: number;
  if (h - bPx >= sideH + gap) {
    bottomTop = Math.max(bPx + gap, centerBottom);
    bottomBottom = Math.min(h, bottomTop + sideH);
  } else {
    bottomBottom = h;
    bottomTop = Math.max(h - sideH, Math.min(h - minSideH, centerBottom));
  }

  return {
    top: { top: topTop, bottom: topBottom },
    center: { top: centerTop, bottom: centerBottom },
    bottom: { top: bottomTop, bottom: bottomBottom },
  };
}

function releasePointerCapture(session: DragSession) {
  const element = session.captureElement;
  if (!element) return;
  try {
    element.releasePointerCapture?.(session.pointerId);
  } catch {
    // jsdom 或指针已释放时忽略。
  }
}

function geometryEquals(a: DragGeometry, b: DragGeometry): boolean {
  return (
    Math.abs(a.cx - b.cx) <= GEOMETRY_EPSILON &&
    Math.abs(a.cy - b.cy) <= GEOMETRY_EPSILON &&
    Math.abs(a.height - b.height) <= GEOMETRY_EPSILON
  );
}

/**
 * 可拖拽彩色「工」字锚点画布层：
 * - 叠加当前帧探测的去重紧贴框（实线）与送 VLM 的安全保宽框（虚线）；
 * - 中心圆点整体拖动 (cx, cy)，上下横杠分别调整上下边缘并同步维护 cy / height。
 */
export function AnchorLayer({
  anchors,
  activeAnchorId,
  probes,
  hideDetections = false,
  showAuxiliaryBoxes = false,
  passthroughOverlay = false,
  elevated = false,
  disabled = false,
  onSelectAnchor,
  onChangeAnchor,
  onCommitAnchor,
  dragSessionKey,
  anchorRegionIdByAnchorId,
  anchorInstanceStampByAnchorId,
  onChangeAnchorWithContext,
  onCommitAnchorWithContext,
  hiddenRegionIds,
  hideAllOverlays = false,
}: AnchorLayerProps) {
  const rootRef = useRef<HTMLDivElement>(null);
  const dragRef = useRef<DragSession | null>(null);
  const [frameHeight, setFrameHeight] = useState(0);
  const [hoveredAnchor, setHoveredAnchor] =
    useState<HoveredAnchorSnapshot | null>(null);

  useLayoutEffect(() => {
    // hideAllOverlays 会卸载根节点，重新显示后必须重新测量并绑定新的 ResizeObserver。
    if (hideAllOverlays) return;
    const element = rootRef.current;
    if (!element) return;
    const updateHeight = () => {
      const nextHeight = element.getBoundingClientRect().height;
      setFrameHeight((prev) =>
        Math.abs(prev - nextHeight) > 0.25 ? nextHeight : prev,
      );
    };
    updateHeight();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(updateHeight);
    observer.observe(element);
    return () => observer.disconnect();
  }, [hideAllOverlays]);

  const cancelDrag = (release = true) => {
    const session = dragRef.current;
    dragRef.current = null;
    if (session && release) releasePointerCapture(session);
  };

  const isDragSessionValid = (session: DragSession): boolean => {
    if (session.sessionKey !== dragSessionKey) return false;
    if (!anchors.some((anchor) => anchor.id === session.anchorId)) return false;
    const currentRegionId = anchorRegionIdByAnchorId?.get(session.anchorId);
    if (session.regionId !== currentRegionId) return false;
    const currentStamp = anchorInstanceStampByAnchorId?.get(session.anchorId);
    if (session.instanceStamp !== currentStamp) return false;
    return true;
  };

  useEffect(() => {
    if (!disabled) return;
    cancelDrag();
  }, [disabled]);

  useEffect(() => {
    const session = dragRef.current;
    if (!session) return;
    if (!isDragSessionValid(session)) cancelDrag();
  }, [
    anchors,
    dragSessionKey,
    anchorRegionIdByAnchorId,
    anchorInstanceStampByAnchorId,
  ]);

  useEffect(() => {
    return () => {
      const session = dragRef.current;
      dragRef.current = null;
      if (session) releasePointerCapture(session);
    };
  }, []);

  useEffect(() => {
    setHoveredAnchor((prev) =>
      prev && anchors.includes(prev.anchor) ? prev : null,
    );
  }, [anchors]);

  if (hideAllOverlays) return null;

  const isAnchorHidden = (anchor: SubtitleAnchorLineDto) => {
    if (!hiddenRegionIds) return false;
    const regionId = anchorRegionIdByAnchorId?.get(anchor.id) ?? anchor.id;
    return Boolean(hiddenRegionIds[regionId]);
  };

  const markAnchorHovered = (anchor: SubtitleAnchorLineDto) => {
    setHoveredAnchor({
      anchor,
      geometry: normalizeAnchorGeometry(anchor),
    });
  };

  const clearAnchorHovered = (anchor: SubtitleAnchorLineDto) => {
    setHoveredAnchor((prev) => (prev?.anchor === anchor ? null : prev));
  };

  const isAnchorHovered = (anchor: SubtitleAnchorLineDto) =>
    hoveredAnchor !== null &&
    hoveredAnchor.anchor === anchor &&
    geometryEquals(hoveredAnchor.geometry, normalizeAnchorGeometry(anchor));

  const probeById = new Map<number, FrameAnchorProbeItemDto>();
  for (const probe of probes ?? []) {
    probeById.set(probe.anchor_id, probe);
  }

  const endDrag = (event?: ReactPointerEvent<HTMLElement>) => {
    const session = dragRef.current;
    if (!session) return;
    if (event && event.pointerId !== session.pointerId) return;
    if (disabled || !isDragSessionValid(session)) {
      cancelDrag();
      return;
    }
    dragRef.current = null;
    releasePointerCapture(session);
    if (!session.changed) return;
    const context: AnchorDragContext = {
      sessionKey: session.sessionKey,
      regionId: session.regionId,
      instanceStamp: session.instanceStamp,
    };
    if (onCommitAnchorWithContext) onCommitAnchorWithContext(session.anchorId, context);
    else onCommitAnchor?.(session.anchorId);
  };

  const beginDrag = (
    anchor: SubtitleAnchorLineDto,
    mode: DragMode,
    event: ReactPointerEvent<HTMLElement>,
  ) => {
    if (Number.isFinite(event.button) && event.button !== 0) return;
    if (dragRef.current) return;
    event.preventDefault();
    event.stopPropagation();
    onSelectAnchor(anchor.id);
    if (disabled) return;
    const root = rootRef.current;
    const rect = root?.getBoundingClientRect();
    if (!rect || rect.width <= 0 || rect.height <= 0) return;
    const element = event.currentTarget as HTMLElement | null;
    try {
      element?.setPointerCapture?.(event.pointerId);
    } catch {
      // jsdom 无 setPointerCapture 时忽略，事件仍可通过冒泡到达画布层。
    }
    const baseGeometry = normalizeAnchorGeometry(anchor);
    dragRef.current = {
      pointerId: event.pointerId,
      anchorId: anchor.id,
      sessionKey: dragSessionKey,
      regionId: anchorRegionIdByAnchorId?.get(anchor.id),
      instanceStamp: anchorInstanceStampByAnchorId?.get(anchor.id),
      baseGeometry,
      mode,
      startX: event.clientX,
      startY: event.clientY,
      rectWidth: rect.width,
      rectHeight: rect.height,
      captureElement: element,
      changed: false,
      lastGeometry: { ...baseGeometry },
    };
  };

  const handlePointerMove = (event: ReactPointerEvent<HTMLElement>) => {
    const session = dragRef.current;
    if (!session || event.pointerId !== session.pointerId) return;
    if (disabled || !isDragSessionValid(session)) {
      cancelDrag();
      return;
    }
    const dx = (event.clientX - session.startX) / session.rectWidth;
    const dy = (event.clientY - session.startY) / session.rectHeight;
    const base = session.baseGeometry;

    const applyIfChanged = (nextGeometry: DragGeometry, patch: AnchorPatch) => {
      if (geometryEquals(session.lastGeometry, nextGeometry)) return;
      session.lastGeometry = nextGeometry;
      session.changed = true;
      const context: AnchorDragContext = {
        sessionKey: session.sessionKey,
        regionId: session.regionId,
        instanceStamp: session.instanceStamp,
      };
      if (onChangeAnchorWithContext) {
        onChangeAnchorWithContext(session.anchorId, patch, context);
      } else {
        onChangeAnchor(session.anchorId, patch);
      }
    };

    if (session.mode === "center") {
      // 按半高限制 cy，保证完整锚点始终留在画布内且画面高度不被缩短。
      const halfH = clamp(base.height / 2, 0, 0.5);
      const cx = clamp01(base.cx + dx);
      const cy = clamp(base.cy + dy, halfH, 1 - halfH);
      applyIfChanged({ cx, cy, height: base.height }, { cx, cy });
      return;
    }

    if (session.mode === "top") {
      // 固定下边缘，仅移动上边缘；高度下限 MIN_HEIGHT 且不越 [0, 1]。
      const bottomEdge = clamp(base.cy + base.height / 2, MIN_HEIGHT, 1);
      const startTop = clamp(base.cy - base.height / 2, 0, bottomEdge - MIN_HEIGHT);
      const maxTop = Math.max(0, bottomEdge - MIN_HEIGHT);
      const nextTop = clamp(startTop + dy, 0, maxTop);
      const nextHeight = Math.max(MIN_HEIGHT, bottomEdge - nextTop);
      const nextCy = bottomEdge - nextHeight / 2;
      applyIfChanged(
        { cx: base.cx, cy: nextCy, height: nextHeight },
        { cy: nextCy, height: nextHeight },
      );
      return;
    }

    // bottom：固定上边缘，仅移动下边缘。
    const topEdge = clamp(base.cy - base.height / 2, 0, 1 - MIN_HEIGHT);
    const startBottom = clamp(base.cy + base.height / 2, topEdge + MIN_HEIGHT, 1);
    const minBottom = Math.min(1, topEdge + MIN_HEIGHT);
    const nextBottom = clamp(startBottom + dy, minBottom, 1);
    const nextHeight = Math.max(MIN_HEIGHT, nextBottom - topEdge);
    const nextCy = topEdge + nextHeight / 2;
    applyIfChanged(
      { cx: base.cx, cy: nextCy, height: nextHeight },
      { cy: nextCy, height: nextHeight },
    );
  };

  return (
    <div
      ref={rootRef}
      className={`${styles.layer} ${disabled ? styles.disabled : ""} ${
        passthroughOverlay ? styles.passthroughOverlay : ""
      } ${elevated ? styles.layerElevated : ""}`}
      style={{
        zIndex: elevated ? 3 : 2,
        ...(passthroughOverlay ? { pointerEvents: "none" as const } : undefined),
      }}
      data-passthrough-overlay={passthroughOverlay ? "true" : undefined}
      data-elevated={elevated ? "true" : undefined}
      role="application"
      aria-label="字幕锚点选择"
      aria-disabled={disabled || undefined}
      data-testid="anchor-layer"
      onPointerMove={handlePointerMove}
      onPointerUp={(event) => endDrag(event)}
      onPointerCancel={(event) => endDrag(event)}
      onLostPointerCapture={(event) => endDrag(event)}
    >
      {!hideDetections &&
        anchors.map((anchor, index) => {
          if (isAnchorHidden(anchor)) return null;
          const probe = probeById.get(anchor.id);
          if (!probe?.matched) return null;
          const color = anchorLineColor(index);
          const colorStyle = { "--anchor-color": color } as CSSProperties;
          const active = activeAnchorId === anchor.id;
          const hovered = isAnchorHovered(anchor);
          const showAuxiliary = active || hovered || showAuxiliaryBoxes;
          return (
            <Fragment key={`detection-${anchor.id}`}>
              {probe.dedup_roi && (
                <div
                  className={`${styles.detection} ${styles.dedupBox}`}
                  data-testid={`anchor-dedup-box-${anchor.id}`}
                  aria-hidden="true"
                  style={
                    {
                      ...roiPercentStyle(probe.dedup_roi),
                      ...colorStyle,
                      border: `2px solid ${color}`,
                      pointerEvents: "none",
                    } as CSSProperties
                  }
                />
              )}
              {probe.ocr_roi && showAuxiliary && (
                <div
                  className={`${styles.detection} ${styles.ocrBox} ${styles.auxiliaryBox}`}
                  data-testid={`anchor-ocr-box-${anchor.id}`}
                  data-auxiliary-box="true"
                  aria-hidden="true"
                  style={
                    {
                      ...roiPercentStyle(probe.ocr_roi),
                      ...colorStyle,
                      border: `1px dashed ${color}`,
                      opacity: 0.72,
                      pointerEvents: "none",
                    } as CSSProperties
                  }
                />
              )}
            </Fragment>
          );
        })}

      {anchors.map((anchor, index) => {
        if (isAnchorHidden(anchor)) return null;
        const color = anchorLineColor(index);
        const active = activeAnchorId === anchor.id;
        const effective = normalizeAnchorGeometry(anchor);
        const halfH = effective.height / 2;
        const topEdge = effective.cy - halfH;
        const bottomEdge = effective.cy + halfH;
        const cxPercent = percent(effective.cx);
        const cyPercent = percent(effective.cy);
        const topPercent = percent(topEdge);
        const bottomPercent = percent(bottomEdge);
        const lineHeightPercent = percent(Math.max(0, bottomEdge - topEdge));
        const centerStyle = { "--anchor-color": color } as CSSProperties;
        const intervals =
          frameHeight > 0
            ? computeHandleIntervals(topEdge, effective.cy, bottomEdge, frameHeight)
            : null;
        const topHandleStyle: CSSProperties = intervals
          ? {
              left: cxPercent,
              top: `${Number(intervals.top.top.toFixed(4))}px`,
              width: "44px",
              height: `${Number((intervals.top.bottom - intervals.top.top).toFixed(4))}px`,
              transform: "translate(-50%, 0%)",
              cursor: "ns-resize",
              zIndex: 1,
              pointerEvents: "auto",
            }
          : {
              left: cxPercent,
              top: `calc(${topPercent} - 6px)`,
              width: "44px",
              height: "18px",
              transform: "translate(-50%, -100%)",
              cursor: "ns-resize",
              pointerEvents: "auto",
            };
        const bottomHandleStyle: CSSProperties = intervals
          ? {
              left: cxPercent,
              top: `${Number(intervals.bottom.top.toFixed(4))}px`,
              width: "44px",
              height: `${Number((intervals.bottom.bottom - intervals.bottom.top).toFixed(4))}px`,
              transform: "translate(-50%, 0%)",
              cursor: "ns-resize",
              zIndex: 1,
              pointerEvents: "auto",
            }
          : {
              left: cxPercent,
              top: `calc(${bottomPercent} + 6px)`,
              width: "44px",
              height: "18px",
              transform: "translate(-50%, 0%)",
              cursor: "ns-resize",
              pointerEvents: "auto",
            };
        const centerHandleStyle: CSSProperties = intervals
          ? {
              left: cxPercent,
              top: `${Number(intervals.center.top.toFixed(4))}px`,
              width: "12px",
              height: `${Number((intervals.center.bottom - intervals.center.top).toFixed(4))}px`,
              transform: "translate(-50%, 0%)",
              cursor: "move",
              zIndex: 2,
              pointerEvents: "auto",
            }
          : {
              left: cxPercent,
              top: cyPercent,
              width: "12px",
              height: "12px",
              transform: "translate(-50%, -50%)",
              cursor: "move",
              pointerEvents: "auto",
            };
        return (
          <div
            key={anchor.id}
            className={`${styles.anchor} ${active ? styles.anchorActive : ""}`}
            style={centerStyle}
            data-testid={`anchor-${anchor.id}`}
            data-active={active || undefined}
            onPointerEnter={() => markAnchorHovered(anchor)}
            onPointerLeave={() => clearAnchorHovered(anchor)}
            onMouseEnter={() => markAnchorHovered(anchor)}
            onMouseLeave={() => clearAnchorHovered(anchor)}
          >
            <span
              className={styles.line}
              aria-hidden="true"
              style={{
                left: cxPercent,
                top: topPercent,
                height: lineHeightPercent,
              }}
            />
            <span
              className={styles.visualBar}
              data-testid={`anchor-top-bar-${anchor.id}`}
              aria-hidden="true"
              style={{ left: cxPercent, top: topPercent }}
            />
            <span
              className={styles.visualBar}
              data-testid={`anchor-bottom-bar-${anchor.id}`}
              aria-hidden="true"
              style={{ left: cxPercent, top: bottomPercent }}
            />
            <span
              className={styles.centerDot}
              data-testid={`anchor-center-dot-${anchor.id}`}
              aria-hidden="true"
              style={{ left: cxPercent, top: cyPercent }}
            />
            <button
              type="button"
              className={`${styles.handle} ${styles.topHandle}`}
              data-testid={`anchor-top-handle-${anchor.id}`}
              aria-label={`锚点 ${anchor.id} 上横杠`}
              style={topHandleStyle}
              onPointerDown={(event) => beginDrag(anchor, "top", event)}
            />
            <button
              type="button"
              className={`${styles.handle} ${styles.bottomHandle}`}
              data-testid={`anchor-bottom-handle-${anchor.id}`}
              aria-label={`锚点 ${anchor.id} 下横杠`}
              style={bottomHandleStyle}
              onPointerDown={(event) => beginDrag(anchor, "bottom", event)}
            />
            <button
              type="button"
              className={`${styles.handle} ${styles.centerHandle}`}
              data-testid={`anchor-center-handle-${anchor.id}`}
              aria-label={`锚点 ${anchor.id} 中心`}
              style={centerHandleStyle}
              onPointerDown={(event) => beginDrag(anchor, "center", event)}
            />
          </div>
        );
      })}
    </div>
  );
}
