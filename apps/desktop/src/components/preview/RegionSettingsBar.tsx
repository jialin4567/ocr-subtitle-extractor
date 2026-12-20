import { useEffect, useRef, useState } from "react";
import { ScanSearch, SlidersHorizontal } from "lucide-react";

import type { RoiDto, VideoMetaDto } from "../../ipc/types";
import {
  MAX_REGIONS,
  canAddRegion,
  regionColor,
  regionLabel,
  type SubtitleRegion,
} from "../../lib/regions";
import { roiFromPixels, roiToPixels } from "../../lib/roi";
import type { SelectionMode } from "../../store/useProject";
import { Button } from "../ui/Button";
import { Segmented, type SegmentedOption } from "../ui/Segmented";
import { AlignmentPicker } from "./AlignmentPicker";
import { RoiPresets } from "./RoiPresets";
import { SubtitleWrapPicker } from "./SubtitleWrapPicker";
import styles from "./RegionSettingsBar.module.css";

const SELECTION_MODE_OPTIONS: SegmentedOption<SelectionMode>[] = [
  { value: "box", label: "自由框", title: "自由框选字幕区域" },
  { value: "anchor", label: "工字锚点", title: "按字幕行放置工字锚点" },
];

const FIELDS = [
  { key: "x", label: "X" },
  { key: "y", label: "Y" },
  { key: "w", label: "宽" },
  { key: "h", label: "高" },
] as const;

type FieldKey = (typeof FIELDS)[number]["key"];
type PixelDraft = Record<FieldKey, string>;

interface Pixels {
  x: number;
  y: number;
  w: number;
  h: number;
}

function toDraft(pixels: Pixels): PixelDraft {
  return {
    x: String(pixels.x),
    y: String(pixels.y),
    w: String(pixels.w),
    h: String(pixels.h),
  };
}

function parsePixelField(raw: string): number | undefined {
  const trimmed = raw.trim();
  if (trimmed === "") return undefined;
  const parsed = Number(trimmed);
  return Number.isFinite(parsed) ? parsed : undefined;
}

interface RoiPixelInputsProps {
  label: string;
  roi: RoiDto;
  width: number;
  height: number;
  onChange: (roi: RoiDto) => void;
}

/**
 * 当前选中框的像素微调：随视频原始分辨率显示 X/Y/宽/高 (px)。
 * 有效有限数字实时换算并回写归一化 ROI；编辑中清空（`""`）不提前提交为 0；
 * 失焦或非组合输入回车时统一夹紧，非法/空串则回退当前有效像素值。
 * 拖动框导致 `roi` 变化时数值自动同步（编辑中不打断输入）。
 */
function RoiPixelInputs({ label, roi, width, height, onChange }: RoiPixelInputsProps) {
  const pixels = roiToPixels(roi, width, height);
  const [draft, setDraft] = useState<PixelDraft>(() => toDraft(pixels));
  const editingRef = useRef(false);
  const skipNextBlurCommitRef = useRef(false);

  // 拖动 / 预设 / 换视频时同步像素值；正在输入时不覆盖草稿。
  useEffect(() => {
    if (!editingRef.current) setDraft(toDraft(pixels));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pixels.x, pixels.y, pixels.w, pixels.h, width, height]);

  const commit = (next: PixelDraft, normalize: boolean): boolean => {
    const x = parsePixelField(next.x);
    const y = parsePixelField(next.y);
    const w = parsePixelField(next.w);
    const h = parsePixelField(next.h);
    if (x === undefined || y === undefined || w === undefined || h === undefined) {
      if (normalize) setDraft(toDraft(pixels));
      return false;
    }
    const nextRoi = roiFromPixels({ x, y, w, h }, width, height);
    onChange(nextRoi);
    if (normalize) setDraft(toDraft(roiToPixels(nextRoi, width, height)));
    return true;
  };

  return (
    <div className={styles.pixels}>
      {FIELDS.map((field) => (
        <label key={field.key} className={styles.field}>
          <span className={styles.fieldLabel}>{field.label}</span>
          <input
            className={styles.pixelInput}
            type="number"
            inputMode="numeric"
            min={0}
            step={1}
            aria-label={`${label} ${field.label} (px)`}
            value={draft[field.key]}
            onFocus={() => {
              editingRef.current = true;
              skipNextBlurCommitRef.current = false;
            }}
            onChange={(event) => {
              skipNextBlurCommitRef.current = false;
              const next = { ...draft, [field.key]: event.target.value };
              setDraft(next);
              commit(next, false);
            }}
            onBlur={() => {
              editingRef.current = false;
              if (skipNextBlurCommitRef.current) {
                skipNextBlurCommitRef.current = false;
                return;
              }
              commit(draft, true);
            }}
            onKeyDown={(event) => {
              if (event.key !== "Enter") return;
              if (event.nativeEvent.isComposing || event.keyCode === 229) return;
              event.preventDefault();
              editingRef.current = false;
              skipNextBlurCommitRef.current = true;
              commit(draft, true);
              event.currentTarget.blur();
            }}
          />
        </label>
      ))}
      <span className={styles.unit}>px</span>
    </div>
  );
}

export interface RegionSettingsBarProps {
  video: VideoMetaDto;
  /** 当前视频的全部字幕框（最多 6 个）。 */
  regions: SubtitleRegion[];
  /** 当前选中的框 id；缺省回退第一个框。 */
  selectedRegionId?: string;
  onSelectRegion: (id: string) => void;
  /** 新增一个框，自动占用最小空闲槽位；满 6 个时按钮禁用。 */
  onAddRegion: () => void;
  onRemoveRegion: (id: string) => void;
  onUpdateRegion: (
    id: string,
    patch: Partial<Omit<SubtitleRegion, "id" | "slot">>,
  ) => void;
  /** 「重置」：清空全部字幕框并回到单个 0×0 空白框1；未提供时退回仅清空当前框。 */
  onResetRegions?: () => void;
  /** 自动框选当前视频字幕区；未提供时不显示入口。 */
  onAutoDetect?: () => void;
  /** 自动框选进行中：按钮显示 loading 并禁用。 */
  autoDetecting?: boolean;
  /** 框选当前帧：单帧检测并追加新框；未提供时不显示入口。 */
  onDetectFrame?: () => void;
  /** 框选当前帧进行中：按钮显示 loading 并禁用。 */
  frameDetecting?: boolean;
  /** 选择模式：默认 "box" 自由框；"anchor" 工字锚点。 */
  selectionMode?: SelectionMode;
  /** 切换选择模式；未提供时不渲染模式切换入口。 */
  onSelectionModeChange?: (mode: SelectionMode) => void;
  /** 是否隐藏当前帧实时探测白框。 */
  hideDetections?: boolean;
  /** 切换隐藏检测框；未提供时不渲染该开关。 */
  onToggleHideDetections?: (hide: boolean) => void;
}

/**
 * 预览画布上方的紧凑「区域设置」栏：多框管理、预设、像素微调与
 * 当前选中框的对齐/首尾包装集中于此；单框/多框逻辑统一。
 */
export function RegionSettingsBar({
  video,
  regions,
  selectedRegionId,
  onSelectRegion,
  onAddRegion,
  onRemoveRegion,
  onUpdateRegion,
  onResetRegions,
  onAutoDetect,
  autoDetecting = false,
  onDetectFrame,
  frameDetecting = false,
  selectionMode = "box",
  onSelectionModeChange,
  hideDetections = false,
  onToggleHideDetections,
}: RegionSettingsBarProps) {
  const selected =
    regions.find((region) => region.id === selectedRegionId) ?? regions[0];
  const selectedLabel = selected ? regionLabel(selected.slot) : "框1";
  const canAdd = canAddRegion(regions);

  return (
    <section className={styles.bar} aria-label="区域设置">
      <span className={styles.title}>
        <SlidersHorizontal size={12} aria-hidden="true" />
        区域设置
      </span>

      {onSelectionModeChange && (
        <Segmented
          value={selectionMode}
          options={SELECTION_MODE_OPTIONS}
          onChange={onSelectionModeChange}
          label="选择模式"
        />
      )}

      <div className={styles.regionTabs} role="group" aria-label="字幕框列表">
        {regions.map((region) => {
          const label = regionLabel(region.slot);
          const active = selected?.id === region.id;
          return (
            <span
              key={region.id}
              className={styles.regionChip}
              data-active={active || undefined}
            >
              <button
                type="button"
                className={styles.regionSelect}
                aria-pressed={active}
                title={`选择${label}`}
                onClick={() => onSelectRegion(region.id)}
              >
                <span
                  className={styles.regionDot}
                  style={{ background: regionColor(region.slot) }}
                  aria-hidden="true"
                />
                <span>{label}</span>
              </button>
              {regions.length > 1 && (
                <button
                  type="button"
                  className={styles.regionRemove}
                  aria-label={`删除${label}`}
                  title={`删除${label}`}
                  onClick={() => onRemoveRegion(region.id)}
                >
                  ×
                </button>
              )}
            </span>
          );
        })}
        <Button
          size="sm"
          variant="secondary"
          disabled={!canAdd}
          onClick={onAddRegion}
        >
          {`+ 添加框 (${regions.length}/${MAX_REGIONS})`}
        </Button>
      </div>

      <span className={styles.divider} aria-hidden="true" />

      {selected && (
        <RoiPresets
          roi={selected.roi}
          onChange={(roi) => onUpdateRegion(selected.id, { roi })}
          onReset={
            onResetRegions
              ? onResetRegions
              : () => onUpdateRegion(selected.id, { roi: { x: 0, y: 0, w: 0, h: 0 } })
          }
        />
      )}

      {onAutoDetect && (
        <Button
          size="sm"
          variant="secondary"
          loading={autoDetecting}
          onClick={onAutoDetect}
          title="扫描整部视频自动找出常驻字幕区（底部对话、左上角歌词/注释等），并替换当前框"
          icon={<ScanSearch size={12} aria-hidden="true" />}
        >
          全片自动框选
        </Button>
      )}
      {onDetectFrame && (
        <Button
          size="sm"
          variant="secondary"
          loading={frameDetecting}
          onClick={onDetectFrame}
          title="仅检测当前预览画面里的文字并追加新框，适合补充漏框或偶发画面标题"
          icon={<ScanSearch size={12} aria-hidden="true" />}
        >
          + 补框当前帧
        </Button>
      )}
      {onToggleHideDetections && (
        <label className={styles.checkbox}>
          <input
            type="checkbox"
            checked={hideDetections}
            onChange={(event) => onToggleHideDetections(event.target.checked)}
          />
          <span>隐藏检测框</span>
        </label>
      )}

      <span className={styles.divider} aria-hidden="true" />
      <span className={styles.dimensions} title="当前视频分辨率">
        {video.width}×{video.height}
      </span>

      {selected && (
        <>
          <RoiPixelInputs
            key={selected.id}
            label={selectedLabel}
            roi={selected.roi}
            width={video.width}
            height={video.height}
            onChange={(roi) => onUpdateRegion(selected.id, { roi })}
          />
          <span className={styles.spacer} />
          <div className={styles.currentControls}>
            <AlignmentPicker
              label={selectedLabel}
              value={selected.alignment}
              onChange={(alignment) =>
                onUpdateRegion(selected.id, { alignment })
              }
            />
            <SubtitleWrapPicker
              label={selectedLabel}
              value={selected.wrap}
              onChange={(wrap) => onUpdateRegion(selected.id, { wrap })}
            />
          </div>
        </>
      )}
    </section>
  );
}
