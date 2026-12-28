import {
  useEffect,
  useMemo,
  useRef,
  useState,
  type RefObject,
  type SyntheticEvent,
} from "react";
import { ImageOff } from "lucide-react";

import { useReducedMotion } from "../../hooks/useReducedMotion";
import type {
  FrameAnchorProbeItemDto,
  PreviewFrameDto,
  RoiDto,
  SubtitleAnchorLineDto,
  SubtitleCueDto,
  VideoMetaDto,
} from "../../ipc/types";
import {
  CMP_MARGIN,
  alignmentToTextAlign,
  estimateComparisonHeight,
  estimateComparisonWidth,
  layoutComparisons,
  routeCuesToRegions,
} from "../../lib/comparison";
import { formatDuration } from "../../lib/format";
import {
  isAnchorRegion,
  isBoxRegion,
  regionColor,
  regionLabel,
  type SubtitleRegion,
} from "../../lib/regions";
import { hasRoi, roiToPixels } from "../../lib/roi";
import {
  clampPreviewComparisonFontSize,
  PREVIEW_COMPARISON_FONT_SIZE_DEFAULT,
} from "../../lib/settings";
import type { SelectionMode } from "../../store/useProject";
import { Button } from "../ui/Button";
import {
  AnchorLayer,
  type AnchorDragContext,
  type AnchorPatch,
} from "./AnchorLayer";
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
  /** 当前时间点命中的全部字幕：按框体就近渲染多条对照条。 */
  activeCues?: SubtitleCueDto[];
  /** 字幕框组：有框时全部渲染到画布并支持自由选中、拖拽与缩放；同时用于对照条就近布局。 */
  regions?: SubtitleRegion[];
  selectedRegionId?: string;
  onSelectRegion?: (id: string) => void;
  onRegionChange?: (id: string, roi: RoiDto) => void;
  /** 选择模式：默认 "anchor" 工字锚点行；"box" 时为自由框选。 */
  selectionMode?: SelectionMode;
  /** 混合同画布渲染：忽略 selectionMode 互斥，按 regions 拆分字幕行与自由框并统一单选。 */
  unifiedSelection?: boolean;
  /** 全局显示字幕行外层辅助虚框；统一模式默认关闭，选中/悬停时仍按需淡显。 */
  showAuxiliaryBoxes?: boolean;
  /** 工字锚点行（selectionMode === "anchor" 时渲染）。 */
  anchorLines?: SubtitleAnchorLineDto[];
  activeAnchorId?: number | null;
  frameAnchorProbes?: FrameAnchorProbeItemDto[];
  hideAnchorDetections?: boolean;
  /** 当前帧实时探测到的紧贴行框（望言式白色细实线框数据源）。 */
  frameDetectedBoxes?: RoiDto[];
  /** 是否隐藏实时紧贴行检测框。 */
  hideDetections?: boolean;
  /** 仅 UI 层：被隐藏的区域叠加层 ID 集合。 */
  hiddenRegionIds?: Readonly<Record<string, true>>;
  /** 仅 UI 层：是否隐藏全部区域叠加层。 */
  hideAllRegionOverlays?: boolean;
  onSelectAnchor?: (id: number) => void;
  onUpdateAnchor?: (id: number, patch: AnchorPatch) => void;
  onCommitAnchor?: (id: number) => void;
  /** 统一拖拽会话键（路径/激活代次组合）；缺省回退 video.path。 */
  dragSessionKey?: string;
  /** 当前视频区域实例戳（regionId → stamp），用于拖动失效校验。 */
  anchorInstanceStamps?: Readonly<Record<string, number>>;
  onUpdateAnchorWithContext?: (
    id: number,
    patch: AnchorPatch,
    context: AnchorDragContext,
  ) => void;
  onCommitAnchorWithContext?: (id: number, context: AnchorDragContext) => void;
  onRetry: () => void;
  /** 本地播放 <video> 的 ref。 */
  videoRef?: RefObject<HTMLVideoElement | null>;
  /** 本地播放地址；非空时在画布媒体层挂载 <video>。 */
  playbackUrl?: string | null;
  /** 当前是否处于播放态（播放时 <video> 置上，暂停时优先显示抽帧图）。 */
  isPlaying?: boolean;
  /** 播放资源准备/缓冲中。 */
  playbackLoading?: boolean;
  onVideoTimeUpdate?: (event: SyntheticEvent<HTMLVideoElement>) => void;
  onVideoEnded?: () => void;
  onVideoError?: (event: SyntheticEvent<HTMLVideoElement>) => void;
  onVideoLoadedMetadata?: (event: SyntheticEvent<HTMLVideoElement>) => void;
  onVideoPlaying?: () => void;
  onVideoPause?: () => void;
}

/** 校验并裁剪单个实时检测框；非有限或非正/越界起点返回 null。 */
export function sanitizeDetectedBox(box: RoiDto): RoiDto | null {
  const { x, y, w, h } = box;
  if (
    !Number.isFinite(x) ||
    !Number.isFinite(y) ||
    !Number.isFinite(w) ||
    !Number.isFinite(h)
  ) {
    return null;
  }
  if (x < 0 || y < 0 || x >= 1 || y >= 1 || w <= 0 || h <= 0) return null;
  const clampedW = Math.min(w, 1 - x);
  const clampedH = Math.min(h, 1 - y);
  if (clampedW <= 0 || clampedH <= 0) return null;
  return { ...box, w: clampedW, h: clampedH };
}

/** 输出 CSS 百分比时消除 0.8 + 0.2 一类浮点噪声，同时保留合法坐标精度。 */
function formatPercent(value: number): string {
  return `${Number((value * 100).toFixed(10))}%`;
}

/** 校验宽高为有限正值且算出的比例仍然有限为正；否则返回 null。 */
function validAspectRatio(width?: number, height?: number): number | null {
  if (
    typeof width !== "number" ||
    typeof height !== "number" ||
    !Number.isFinite(width) ||
    !Number.isFinite(height) ||
    width <= 0 ||
    height <= 0
  ) {
    return null;
  }
  const ratio = width / height;
  return Number.isFinite(ratio) && ratio > 0 ? ratio : null;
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

interface RegionBar {
  id: string;
  slot: SubtitleRegion["slot"];
  label: string;
  text: string;
  color: string;
  side: "below" | "above";
  /** 相对画面宽度/高度的百分比，避免依赖像素测量。 */
  topPercent: number;
  leftPercent: number;
  maxWidthPercent: number;
  textAlign: "left" | "center" | "right";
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
  activeCues,
  regions,
  selectedRegionId,
  onSelectRegion,
  onRegionChange,
  selectionMode = "anchor",
  unifiedSelection = false,
  showAuxiliaryBoxes,
  anchorLines,
  activeAnchorId = null,
  frameAnchorProbes,
  hideAnchorDetections,
  frameDetectedBoxes,
  hideDetections = false,
  hiddenRegionIds,
  hideAllRegionOverlays = false,
  onSelectAnchor,
  onUpdateAnchor,
  onCommitAnchor,
  dragSessionKey,
  anchorInstanceStamps,
  onUpdateAnchorWithContext,
  onCommitAnchorWithContext,
  onRetry,
  videoRef,
  playbackUrl,
  isPlaying = false,
  playbackLoading = false,
  onVideoTimeUpdate,
  onVideoEnded,
  onVideoError,
  onVideoLoadedMetadata,
  onVideoPlaying,
  onVideoPause,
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

  // 宽高比优先取 video 的元数据（避免抽帧分辨率与视频实际比例不一致时布局抖动），
  // 仅在 video 缺失合法宽高时回退到抽帧尺寸，再否则 16:9。
  const ratio =
    validAspectRatio(video?.width, video?.height) ??
    validAspectRatio(preview?.width, preview?.height) ??
    16 / 9;
  const box = fitBox(size.width, size.height, ratio);
  const normalizedPlaybackUrl = playbackUrl?.trim() ? playbackUrl.trim() : null;
  const hasPlaybackUrl = normalizedPlaybackUrl !== null;
  const showFrame = Boolean(preview || (video && hasPlaybackUrl));
  const showVideoOnTop = Boolean(isPlaying && hasPlaybackUrl);
  const imageZIndex = showVideoOnTop ? 0 : 1;
  const videoZIndex = showVideoOnTop ? 1 : 0;
  // 对照层贴在 ROI 上方/下方：避免完全盖住原字幕，方便逐字肉眼核对。
  const overlayAbove = roi.y + roi.h / 2 > 0.55;
  const sanitizedDetectedBoxes = useMemo(
    () =>
      (frameDetectedBoxes ?? [])
        .map(sanitizeDetectedBox)
        .filter((item): item is RoiDto => item !== null),
    [frameDetectedBoxes],
  );
  const unifiedBoxRegions = useMemo<SubtitleRegion[] | undefined>(() => {
    if (!unifiedSelection) return regions;
    return (regions ?? []).filter(isBoxRegion);
  }, [regions, unifiedSelection]);
  const unifiedAnchorRegions = useMemo<SubtitleRegion[]>(() => {
    if (!unifiedSelection) return [];
    return (regions ?? []).filter(isAnchorRegion);
  }, [regions, unifiedSelection]);
  const effectiveAnchorLines = useMemo<SubtitleAnchorLineDto[]>(() => {
    if (!unifiedSelection) return anchorLines ?? [];
    // 统一模式以混合 regions 为主源；调用方未传 regions 时兼容回退旧 anchorLines。
    if (regions === undefined) return anchorLines ?? [];
    return unifiedAnchorRegions.flatMap((region) => {
      const anchor = region.anchor;
      if (!anchor) return [];
      return [
        {
          ...anchor,
          dedup_expand_x: anchor.dedup_expand_x ?? 0,
          dedup_expand_y: anchor.dedup_expand_y ?? 0,
        },
      ];
    });
  }, [anchorLines, regions, unifiedAnchorRegions, unifiedSelection]);
  const anchorRegionIdByAnchorId = useMemo(() => {
    const map = new Map<number, string>();
    for (const region of unifiedAnchorRegions) {
      if (region.anchor) map.set(region.anchor.id, region.id);
    }
    return map;
  }, [unifiedAnchorRegions]);
  const anchorInstanceStampByAnchorId = useMemo(() => {
    if (!anchorInstanceStamps) return undefined;
    const map = new Map<number, number>();
    for (const region of unifiedAnchorRegions) {
      if (!region.anchor) continue;
      const stamp = anchorInstanceStamps[region.id];
      if (stamp !== undefined) map.set(region.anchor.id, stamp);
    }
    return map;
  }, [anchorInstanceStamps, unifiedAnchorRegions]);
  const unifiedSelectedRegion =
    unifiedSelection && selectedRegionId !== undefined
      ? regions?.find((region) => region.id === selectedRegionId)
      : undefined;
  const effectiveActiveAnchorId = unifiedSelection
    ? selectedRegionId !== undefined
      ? unifiedSelectedRegion && isAnchorRegion(unifiedSelectedRegion)
        ? (unifiedSelectedRegion.anchor?.id ?? null)
        : null
      : (activeAnchorId ?? null)
    : (activeAnchorId ?? null);
  const activeBoxSelected =
    unifiedSelection &&
    selectedRegionId !== undefined &&
    (unifiedBoxRegions ?? []).some(
      (region) => region.id === selectedRegionId && hasRoi(region.roi),
    );
  const hasValidUnifiedBox =
    unifiedBoxRegions?.some((region) => hasRoi(region.roi)) ?? false;
  const hasUnifiedAnchor = effectiveAnchorLines.length > 0;
  const showFrameDetections =
    !hideAllRegionOverlays &&
    (unifiedSelection
      ? !hasValidUnifiedBox &&
        !hasUnifiedAnchor &&
        !hideDetections &&
        sanitizedDetectedBoxes.length > 0
      : selectionMode === "anchor" &&
        (anchorLines?.length ?? 0) === 0 &&
        !hideDetections &&
        sanitizedDetectedBoxes.length > 0);
  // 旧调用方（未启用统一模式）保持外层辅助框默认可见；统一画布默认仅选中/悬停淡显。
  const resolvedShowAuxiliaryBoxes = showAuxiliaryBoxes ?? !unifiedSelection;

  const handleSelectAnchor = (id: number) => {
    if (unifiedSelection) {
      const regionId = anchorRegionIdByAnchorId.get(id);
      if (regionId !== undefined) {
        onSelectRegion?.(regionId);
        return;
      }
    }
    onSelectAnchor?.(id);
  };
  const fontSize = clampPreviewComparisonFontSize(comparisonFontSize);
  const overlayStyle = {
    ...(overlayAbove
      ? { bottom: `calc(${Math.max(0, 1 - roi.y) * 100}% + 6px)` }
      : { top: `calc(${Math.min(1, roi.y + roi.h) * 100}% + 6px)` }),
    fontSize: `${fontSize}px`,
  };

  // 首帧尚未测到画布尺寸时用视频比例推一个等价的布局空间，位置仍以百分比落地。
  const layoutWidth = box.width > 0 ? box.width : 1280;
  const layoutHeight = box.height > 0 ? box.height : Math.round(1280 / ratio);

  const regionBars = useMemo<RegionBar[]>(() => {
    if (!comparisonVisible || !activeCues?.length || !regions?.length) return [];
    const drawable = regions.filter((region) => hasRoi(region.roi));
    if (drawable.length === 0) return [];
    const routed = routeCuesToRegions(activeCues, drawable);
    if (routed.length === 0) return [];

    const byId = new Map(drawable.map((region) => [region.id, region]));
    const maxAllowedWidth = layoutWidth * 0.92;
    const items = routed.map((entry) => {
      const region = byId.get(entry.regionId);
      const rect = region
        ? roiToPixels(region.roi, layoutWidth, layoutHeight)
        : { x: 0, y: 0, w: 0, h: 0 };
      const estimatedWidth = estimateComparisonWidth(entry.text, fontSize);
      return {
        id: entry.regionId,
        slot: entry.slot,
        text: entry.text,
        alignment: entry.alignment,
        rect,
        height: estimateComparisonHeight(entry.text, fontSize),
        width: Math.min(Math.max(rect.w, layoutWidth * 0.4, estimatedWidth), maxAllowedWidth),
      };
    });
    const placements = layoutComparisons(
      items.map((item) => ({
        id: item.id,
        regionRect: item.rect,
        height: item.height,
        width: item.width,
      })),
      { width: layoutWidth, height: layoutHeight },
    );
    const placementById = new Map(placements.map((placement) => [placement.id, placement]));

    return items.map((item) => {
      const placement = placementById.get(item.id);
      const half = item.width / 2;
      const minCenter = CMP_MARGIN + half;
      const maxCenter = Math.max(minCenter, layoutWidth - CMP_MARGIN - half);
      const centerX = Math.min(
        Math.max(placement?.centerX ?? item.rect.x + item.rect.w / 2, minCenter),
        maxCenter,
      );
      // translateX(-50%) 居中后，左右对称可用上限保证不溢出画布安全边距。
      const symmetricMaxWidth = Math.min(
        maxAllowedWidth,
        2 * Math.max(0, Math.min(centerX - CMP_MARGIN, layoutWidth - CMP_MARGIN - centerX)),
      );
      return {
        id: item.id,
        slot: item.slot,
        label: regionLabel(item.slot),
        text: item.text,
        color: regionColor(item.slot),
        side: placement?.side ?? "below",
        topPercent: ((placement?.top ?? 0) / layoutHeight) * 100,
        leftPercent: (centerX / layoutWidth) * 100,
        maxWidthPercent: (symmetricMaxWidth / layoutWidth) * 100,
        textAlign: alignmentToTextAlign(item.alignment),
      };
    });
  }, [activeCues, comparisonVisible, fontSize, layoutHeight, layoutWidth, regions]);

  return (
    <div className={styles.canvas} ref={containerRef}>
      {showFrame && (
        <div
          className={styles.frame}
          style={{ left: box.left, top: box.top, width: box.width, height: box.height }}
        >
          {preview && (
            <img
              className={styles.image}
              style={{ zIndex: imageZIndex, pointerEvents: "none", userSelect: "none" }}
              src={`data:image/jpeg;base64,${preview.jpeg_base64}`}
              alt="视频预览帧"
              draggable={false}
            />
          )}
          {hasPlaybackUrl && (
            <video
              ref={videoRef as RefObject<HTMLVideoElement> | undefined}
              data-testid="preview-video"
              className={styles.video}
              style={{ zIndex: videoZIndex, pointerEvents: "none", userSelect: "none" }}
              src={normalizedPlaybackUrl}
              playsInline
              preload="auto"
              onTimeUpdate={onVideoTimeUpdate}
              onEnded={onVideoEnded}
              onError={onVideoError}
              onLoadedMetadata={onVideoLoadedMetadata}
              onPlaying={onVideoPlaying}
              onPause={onVideoPause}
            />
          )}
          {playbackLoading && (
            <div
              className={styles.buffering}
              data-testid="playback-buffering"
              role="status"
              aria-live="polite"
            >
              正在准备播放…
            </div>
          )}
          {video && (
            <span
              className={styles.timestamp}
              role="timer"
              aria-label={`当前播放 ${formatDuration(timeMs)} / ${formatDuration(video.duration_ms)}`}
            >
              {formatDuration(timeMs)} / {formatDuration(video.duration_ms)}
            </span>
          )}
          {unifiedSelection ? (
            <>
              <RoiLayer
                roi={roi}
                onChange={onRoiChange}
                secondaryRoi={dualRoi ? secondaryRoi : undefined}
                onSecondaryChange={dualRoi ? onSecondaryRoiChange : undefined}
                regions={unifiedBoxRegions}
                selectedRegionId={selectedRegionId}
                onSelectRegion={onSelectRegion}
                onRegionChange={onRegionChange}
                strictSelection
                elevated={activeBoxSelected}
                backgroundPassthrough={activeBoxSelected}
                hiddenRegionIds={hiddenRegionIds}
                hideAllOverlays={hideAllRegionOverlays}
              />
              <AnchorLayer
                anchors={effectiveAnchorLines}
                activeAnchorId={effectiveActiveAnchorId}
                probes={frameAnchorProbes}
                hideDetections={hideAnchorDetections}
                showAuxiliaryBoxes={resolvedShowAuxiliaryBoxes}
                passthroughOverlay
                elevated={!activeBoxSelected}
                onSelectAnchor={handleSelectAnchor}
                onChangeAnchor={onUpdateAnchor ?? (() => {})}
                onCommitAnchor={onCommitAnchor}
                dragSessionKey={dragSessionKey ?? video?.path}
                anchorRegionIdByAnchorId={anchorRegionIdByAnchorId}
                anchorInstanceStampByAnchorId={anchorInstanceStampByAnchorId}
                onChangeAnchorWithContext={onUpdateAnchorWithContext}
                onCommitAnchorWithContext={onCommitAnchorWithContext}
                hiddenRegionIds={hiddenRegionIds}
                hideAllOverlays={hideAllRegionOverlays}
              />
            </>
          ) : selectionMode === "anchor" ? (
            <AnchorLayer
              anchors={anchorLines ?? []}
              activeAnchorId={activeAnchorId}
              probes={frameAnchorProbes}
              hideDetections={hideAnchorDetections}
              showAuxiliaryBoxes={resolvedShowAuxiliaryBoxes}
              onSelectAnchor={onSelectAnchor ?? (() => {})}
              onChangeAnchor={onUpdateAnchor ?? (() => {})}
              onCommitAnchor={onCommitAnchor}
              hiddenRegionIds={hiddenRegionIds}
              hideAllOverlays={hideAllRegionOverlays}
            />
          ) : (
            <RoiLayer
              roi={roi}
              onChange={onRoiChange}
              secondaryRoi={dualRoi ? secondaryRoi : undefined}
              onSecondaryChange={dualRoi ? onSecondaryRoiChange : undefined}
              regions={regions}
              selectedRegionId={selectedRegionId}
              onSelectRegion={onSelectRegion}
              onRegionChange={onRegionChange}
              hiddenRegionIds={hiddenRegionIds}
              hideAllOverlays={hideAllRegionOverlays}
            />
          )}
          {showFrameDetections && (
            <div
              className={styles.detectedLayer}
              data-testid="frame-detected-layer"
              aria-hidden="true"
            >
              {sanitizedDetectedBoxes.map((detectedBox, index) => (
                <div
                  key={index}
                  className={styles.detectedBox}
                  data-testid="frame-detected-box"
                  style={{
                    left: formatPercent(detectedBox.x),
                    top: formatPercent(detectedBox.y),
                    width: formatPercent(detectedBox.w),
                    height: formatPercent(detectedBox.h),
                  }}
                />
              ))}
            </div>
          )}
          {regionBars.map((bar) => (
            <div
              key={bar.id}
              className={`${styles.comparison} ${styles.comparisonBar}`}
              style={{
                top: `${bar.topPercent}%`,
                left: `${bar.leftPercent}%`,
                maxWidth: `${bar.maxWidthPercent}%`,
                fontSize: `${fontSize}px`,
                borderLeftColor: bar.color,
                textAlign: bar.textAlign,
              }}
              data-region-slot={bar.slot}
              data-side={bar.side}
              role="note"
              aria-label={`${bar.label} 字幕对照`}
            >
              {bar.text}
            </div>
          ))}
          {regionBars.length === 0 && comparisonVisible && comparisonText && (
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

      {!showFrame && !error && (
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
