import {
  useRef,
  type CSSProperties,
  type KeyboardEvent,
  type PointerEvent as ReactPointerEvent,
} from "react";

import type { RoiDto } from "../../ipc/types";
import { useRoiDrag, type RoiDragTarget } from "../../hooks/useRoiDrag";
import {
  regionCanvasBadgeLabel,
  regionColor,
  type RegionSlot,
  type SubtitleRegion,
} from "../../lib/regions";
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
  /** 旧版单框参数；传入 `regions` 时忽略。 */
  roi?: RoiDto;
  onChange?: (roi: RoiDto) => void;
  /** 旧版副框区：传入时同时渲染框 2，可独立拖拽/缩放。 */
  secondaryRoi?: RoiDto;
  onSecondaryChange?: (roi: RoiDto) => void;
  /** 多字幕框（最多 6 个）：全部渲染并支持选中、拖拽与缩放。 */
  regions?: SubtitleRegion[];
  selectedRegionId?: string;
  onSelectRegion?: (id: string) => void;
  onRegionChange?: (id: string, roi: RoiDto) => void;
  /** 严格按 selectedRegionId 命中：统一画布下不因省略/失效 id 回退首个自由框。 */
  strictSelection?: boolean;
  /** 选中自由框时提升整层叠放优先级，压过置顶锚点层。 */
  elevated?: boolean;
  /** 选中自由框时让空白背景穿透，仅自由框本体与缩放手柄接收指针事件。 */
  backgroundPassthrough?: boolean;
  /** 仅 UI 层：被隐藏的区域叠加层 ID 集合。 */
  hiddenRegionIds?: Readonly<Record<string, true>>;
  /** 仅 UI 层：是否隐藏全部叠加层。 */
  hideAllOverlays?: boolean;
}

type Drag = ReturnType<typeof useRoiDrag>;

interface RoiItem {
  id: string;
  label: string;
  roi: RoiDto;
  tone: "primary" | "secondary" | "slot";
  color?: string;
  onChange: (roi: RoiDto) => void;
  selectable: boolean;
}

interface RoiBoxProps {
  item: RoiItem;
  viewRoi: RoiDto;
  dragging: boolean;
  mode: Drag["mode"];
  selected: boolean;
  masked: boolean;
  onBegin: (mode: Parameters<Drag["begin"]>[0], event: ReactPointerEvent<HTMLElement>) => void;
}

function RoiBox({
  item,
  viewRoi,
  dragging,
  mode,
  selected,
  masked,
  onBegin,
}: RoiBoxProps) {
  const { label, onChange, tone, color } = item;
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

  const slotColor = color
    ? ({ "--region-color": color, borderColor: color } as CSSProperties)
    : undefined;
  const secondary = tone === "secondary";

  return (
    <div
      className={`${styles.box} ${secondary ? styles.boxSecondary : ""} ${
        masked ? "" : styles.boxMuted
      } ${selected && item.selectable ? styles.boxSelected : ""}`}
      style={{
        left: `${viewRoi.x * 100}%`,
        top: `${viewRoi.y * 100}%`,
        width: `${viewRoi.w * 100}%`,
        height: `${viewRoi.h * 100}%`,
        pointerEvents: "auto",
        ...slotColor,
      }}
      data-selected={selected || undefined}
      data-masked={masked ? "true" : undefined}
      onPointerDown={(event) => onBegin("move", event)}
      aria-label={`字幕区域（${label}）`}
      role="group"
    >
      <span
        className={`${styles.label} ${labelBelow ? styles.labelBelow : ""} ${
          secondary ? styles.labelSecondary : ""
        }`}
        style={color ? { borderColor: color } : undefined}
        data-placement={labelBelow ? "below" : "above"}
        aria-hidden="true"
      >
        {label}
      </span>
      {showBubble && (
        <span
          className={`${styles.bubble} ${secondary ? styles.bubbleSecondary : ""}`}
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
          className={`${styles.handle} ${secondary ? styles.handleSecondary : ""}`}
          style={{
            left: handle.left,
            top: handle.top,
            cursor: handle.cursor,
            pointerEvents: "auto",
            ...(color ? ({ "--region-color": color } as CSSProperties) : undefined),
          }}
          onPointerDown={(event) => onBegin(handle.id, event)}
          onKeyDown={(event) => nudge(handle.id, event)}
        />
      ))}
    </div>
  );
}

/** 暗色遮罩 + 8 个控制点；ROI 使用 0~1 相对比例，缩放窗口不漂移。 */
export function RoiLayer({
  roi,
  onChange,
  secondaryRoi,
  onSecondaryChange,
  regions,
  selectedRegionId,
  onSelectRegion,
  onRegionChange,
  strictSelection = false,
  elevated = false,
  backgroundPassthrough = false,
  hiddenRegionIds,
  hideAllOverlays = false,
}: RoiLayerProps) {
  const boundsRef = useRef<HTMLDivElement>(null);
  const controller = useRoiDrag({ roi: EMPTY_ROI, onChange: noop, boundsRef });
  if (hideAllOverlays) return null;
  const multi = regions !== undefined;

  const items: RoiItem[] = multi
    ? regions.map((region) => ({
        id: region.id,
        label: regionCanvasBadgeLabel(region),
        roi: region.roi,
        tone: "slot",
        color: regionColor(region.slot as RegionSlot),
        onChange: (next) => onRegionChange?.(region.id, next),
        selectable: true,
      }))
    : [
        {
          id: "__primary",
          label: "框1",
          roi: roi ?? EMPTY_ROI,
          tone: "primary",
          onChange: onChange ?? noop,
          selectable: false,
        },
        ...(secondaryRoi && onSecondaryChange
          ? [
              {
                id: "__secondary",
                label: "框2",
                roi: secondaryRoi,
                tone: "secondary" as const,
                onChange: onSecondaryChange,
                selectable: false,
              },
            ]
          : []),
      ];

  // 旧多框模式失配/省略时回退首个自由框；严格模式（统一画布）仅按 ID 命中，
  // 选中字幕行或其他非自由框时不高亮、不投射遮罩。
  const selectedItem = multi
    ? (items.find((item) => item.id === selectedRegionId) ??
      (strictSelection ? undefined : items[0]))
    : items[0];
  // 隐藏的选中框不可作为键盘/空白画布拖拽目标，也不得把遮罩回退给其他未选中框。
  const interactiveSelectedItem =
    selectedItem && !hiddenRegionIds?.[selectedItem.id] ? selectedItem : undefined;
  const hasDrawable = items.some((item) => hasRoi(item.roi));
  const backgroundPassingThrough = backgroundPassthrough && !controller.dragging;

  const beginFor = (item: RoiItem, mode: Parameters<Drag["begin"]>[0], event: ReactPointerEvent<HTMLElement>) => {
    if (item.selectable) onSelectRegion?.(item.id);
    const target: RoiDragTarget = {
      id: item.id,
      roi: item.roi,
      onChange: item.onChange,
    };
    controller.begin(mode, event, target);
  };

  const moveWhole = (event: KeyboardEvent) => {
    if (event.target !== event.currentTarget || !interactiveSelectedItem) return;
    const step = event.shiftKey ? 0.02 : 0.005;
    const dx = event.key === "ArrowLeft" ? -step : event.key === "ArrowRight" ? step : 0;
    const dy = event.key === "ArrowUp" ? -step : event.key === "ArrowDown" ? step : 0;
    if (dx === 0 && dy === 0) return;
    event.preventDefault();
    interactiveSelectedItem.onChange(
      applyRoiDrag(interactiveSelectedItem.roi, "move", dx, dy),
    );
  };

  const createOnBackground = (event: ReactPointerEvent<HTMLElement>) => {
    if (!interactiveSelectedItem || hasRoi(interactiveSelectedItem.roi)) return;
    beginFor(interactiveSelectedItem, "create", event);
  };

  const isDraggingItem = (id: string) =>
    controller.dragging && controller.dragId === id;

  return (
    <div
      ref={boundsRef}
      className={`${styles.layer} ${elevated ? styles.layerElevated : ""} ${
        backgroundPassingThrough ? styles.backgroundPassthrough : ""
      }`}
      style={{
        zIndex: elevated ? 3 : 2,
        pointerEvents: backgroundPassingThrough ? "none" : "auto",
      }}
      data-elevated={elevated ? "true" : undefined}
      data-background-passthrough={backgroundPassingThrough ? "true" : undefined}
      role="application"
      aria-label="字幕区域选择"
      tabIndex={0}
      onPointerDown={(event) => {
        if (event.target === event.currentTarget) createOnBackground(event);
      }}
      onPointerMove={(event) => controller.move(event)}
      onPointerUp={(event) => controller.end(event)}
      onPointerCancel={(event) => controller.end(event)}
      onLostPointerCapture={(event) => controller.end(event)}
      onKeyDown={moveWhole}
    >
      {!hasDrawable && (
        <p className={styles.hint}>在画面上拖拽，框选字幕区域</p>
      )}
      {items
        .filter((item) => !hiddenRegionIds?.[item.id])
        .map((item) => (
          <RoiBox
            key={item.id}
            item={item}
            viewRoi={isDraggingItem(item.id) ? controller.viewRoi : item.roi}
            dragging={isDraggingItem(item.id)}
            mode={isDraggingItem(item.id) ? controller.mode : undefined}
            selected={item.id === interactiveSelectedItem?.id}
            masked={
              multi ? item.id === interactiveSelectedItem?.id : item.id === items[0]?.id
            }
            onBegin={(mode, event) => beginFor(item, mode, event)}
          />
        ))}
    </div>
  );
}
