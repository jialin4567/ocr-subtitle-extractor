import { useEffect, useRef, useState } from "react";
import { ScanSearch, SlidersHorizontal } from "lucide-react";

import type { RoiDto, SubtitleAlignment, SubtitleWrap, VideoMetaDto } from "../../ipc/types";
import { roiFromPixels, roiToPixels } from "../../lib/roi";
import { Button } from "../ui/Button";
import { Switch } from "../ui/Switch";
import { AlignmentPicker } from "./AlignmentPicker";
import { RoiPresets } from "./RoiPresets";
import { SubtitleWrapPicker } from "./SubtitleWrapPicker";
import styles from "./RegionSettingsBar.module.css";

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
  roi: RoiDto;
  width: number;
  height: number;
  onChange: (roi: RoiDto) => void;
}

/**
 * 主框像素微调：随视频原始分辨率显示 X/Y/宽/高 (px)。
 * 有效有限数字实时换算并回写归一化 ROI；编辑中清空（`""`）不提前提交为 0；
 * 失焦或非组合输入回车时统一夹紧，非法/空串则回退当前有效像素值。
 * 拖动框导致 `roi` 变化时数值自动同步（编辑中不打断输入）。
 */
function RoiPixelInputs({ roi, width, height, onChange }: RoiPixelInputsProps) {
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
            aria-label={`主框 ${field.label} (px)`}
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
  roi: RoiDto;
  onRoiChange: (roi: RoiDto) => void;
  /** 双框区开关；开启后显示框1/框2 九宫格位置选择。 */
  dualRoi: boolean;
  onDualRoiChange: (enabled: boolean) => void;
  primaryAlignment: SubtitleAlignment;
  secondaryAlignment: SubtitleAlignment;
  onPrimaryAlignmentChange: (value: SubtitleAlignment) => void;
  onSecondaryAlignmentChange: (value: SubtitleAlignment) => void;
  /** 主框区字幕首尾包装；单个框区也会显示入口。 */
  primaryWrap: SubtitleWrap;
  /** 副框区字幕首尾包装；仅双框区开启时显示入口。 */
  secondaryWrap: SubtitleWrap;
  onPrimaryWrapChange: (value: SubtitleWrap) => void;
  onSecondaryWrapChange: (value: SubtitleWrap) => void;
  /** 自动框选当前视频字幕区；未提供时不显示入口。 */
  onAutoDetect?: () => void;
  /** 自动框选进行中：按钮显示 loading 并禁用。 */
  autoDetecting?: boolean;
}

/**
 * 预览画布上方的紧凑「区域设置」栏：预设、像素微调与双框区设置集中于此，
 * 让底部播放控制栏只保留步进、进度、时间码与试识别。
 */
export function RegionSettingsBar({
  video,
  roi,
  onRoiChange,
  dualRoi,
  onDualRoiChange,
  primaryAlignment,
  secondaryAlignment,
  onPrimaryAlignmentChange,
  onSecondaryAlignmentChange,
  primaryWrap,
  secondaryWrap,
  onPrimaryWrapChange,
  onSecondaryWrapChange,
  onAutoDetect,
  autoDetecting = false,
}: RegionSettingsBarProps) {
  return (
    <section className={styles.bar} aria-label="区域设置">
      <span className={styles.title}>
        <SlidersHorizontal size={12} aria-hidden="true" />
        区域设置
      </span>
      <RoiPresets roi={roi} onChange={onRoiChange} />
      {onAutoDetect && (
        <Button
          size="sm"
          variant="secondary"
          loading={autoDetecting}
          onClick={onAutoDetect}
          icon={<ScanSearch size={12} aria-hidden="true" />}
        >
          自动框选
        </Button>
      )}
      <span className={styles.divider} aria-hidden="true" />
      <span className={styles.dimensions} title="当前视频分辨率">
        {video.width}×{video.height}
      </span>
      <RoiPixelInputs
        roi={roi}
        width={video.width}
        height={video.height}
        onChange={onRoiChange}
      />
      <span className={styles.spacer} />
      <span className={styles.dualToggle}>
        <span className={styles.dualLabel}>双框区</span>
        <Switch label="双框区" checked={dualRoi} onChange={onDualRoiChange} />
      </span>
      {dualRoi && (
        <div className={styles.alignments}>
          <AlignmentPicker
            label="框1"
            value={primaryAlignment}
            onChange={onPrimaryAlignmentChange}
          />
          <AlignmentPicker
            label="框2"
            value={secondaryAlignment}
            onChange={onSecondaryAlignmentChange}
          />
        </div>
      )}
      <div className={styles.wraps}>
        <SubtitleWrapPicker
          label="主语"
          value={primaryWrap}
          onChange={onPrimaryWrapChange}
        />
        {dualRoi && (
          <SubtitleWrapPicker
            label="副语"
            value={secondaryWrap}
            onChange={onSecondaryWrapChange}
          />
        )}
      </div>
    </section>
  );
}
