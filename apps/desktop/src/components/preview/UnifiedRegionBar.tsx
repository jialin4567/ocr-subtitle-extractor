import {
  Fragment,
  useEffect,
  useRef,
  useState,
  type CompositionEvent,
} from "react";

import type {
  PreOcrFilterMode,
  RegionAnchorLineDto,
  RoiDto,
  SubtitleAlignment,
  SubtitleWrap,
} from "../../ipc/types";
import {
  MAX_REGIONS,
  REGION_OVERLAP_IOU_THRESHOLD,
  canAddRegion,
  findOverlappingRegions,
  getRegionKind,
  isAnchorRegion,
  isBoxRegion,
  isValidRegionAnchor,
  isValidRegionName,
  normalizeRegionName,
  normalizeRegionRole,
  regionColor,
  regionRoleLabel,
  regionRoleShortLabel,
  sortRegions,
  type RegionLanguage,
  type RegionRole,
  type SubtitleRegion,
} from "../../lib/regions";
import { hasRoi, roiFromPixels, roiToPixels } from "../../lib/roi";
import { Button } from "../ui/Button";
import { AlignmentPicker } from "./AlignmentPicker";
import { RegionStyleRulePanel } from "./RegionStyleRulePanel";
import { RoiPresets } from "./RoiPresets";
import { SubtitleWrapPicker } from "./SubtitleWrapPicker";
import styles from "./UnifiedRegionBar.module.css";

const LANGUAGE_OPTIONS: { value: RegionLanguage; label: string }[] = [
  { value: "auto", label: "自动" },
  { value: "zh", label: "简体中文" },
  { value: "zh-tw", label: "繁体中文" },
  { value: "en", label: "英语" },
  { value: "ja", label: "日语" },
  { value: "ko", label: "韩语" },
];

const LANGUAGE_SHORT_LABELS: Record<RegionLanguage, string> = {
  auto: "自动",
  zh: "中文",
  "zh-tw": "繁中",
  en: "英文",
  ja: "日文",
  ko: "韩文",
};

const ROLE_OPTIONS: { value: RegionRole; label: string }[] = (
  ["general", "dialogue", "note", "ost"] as RegionRole[]
).map((value) => ({ value, label: regionRoleLabel(value) }));

/** 与画布一致的锚点最小行高。 */
const MIN_ANCHOR_HEIGHT = 0.01;

export const EMPTY_REGIONS_HINT =
  "还没有字幕区域：点击「分析字幕」自动识别，或用「+ 字幕行」「+ 区域框」手动添加";

function regionKindLabel(region: Pick<SubtitleRegion, "anchor">): string {
  return getRegionKind(region) === "anchor" ? "字幕行" : "区域框";
}

function regionDisplayName(region: SubtitleRegion): string {
  return `${regionKindLabel(region)} ${region.slot}`;
}

/** 有效混合区域：合法锚点行不看最小 ROI；自由框需具备 hasRoi（排除 0×0 占位框）。 */
function isEffectiveRegion(region: SubtitleRegion): boolean {
  if (getRegionKind(region) === "anchor") {
    return isValidRegionAnchor(region.anchor);
  }
  return hasRoi(region.roi);
}

function clamp(value: number, min: number, max: number): number {
  return Math.min(Math.max(value, min), max);
}

function parsePixelField(raw: string): number | undefined {
  const trimmed = raw.trim();
  if (trimmed === "") return undefined;
  const parsed = Number(trimmed);
  return Number.isFinite(parsed) ? parsed : undefined;
}

function validDimension(value: number): boolean {
  return Number.isFinite(value) && value > 0;
}

interface AnchorPixelDraft {
  x: string;
  y: string;
  height: string;
}

type AnchorPixelField = keyof AnchorPixelDraft;

/** 锚点有效几何与 AnchorLayer 一致：高度夹紧到 [0.01, 1]，cy 保持半高约束。 */
function effectiveAnchorGeometry(anchor: Pick<RegionAnchorLineDto, "cy" | "height">): {
  cy: number;
  height: number;
} {
  const height = clamp(
    Number.isFinite(anchor.height) ? anchor.height : MIN_ANCHOR_HEIGHT,
    MIN_ANCHOR_HEIGHT,
    1,
  );
  const halfH = height / 2;
  const cy = clamp(Number.isFinite(anchor.cy) ? anchor.cy : 0.5, halfH, 1 - halfH);
  return { cy, height };
}

function anchorCanEditField(
  field: AnchorPixelField,
  videoWidth: number,
  videoHeight: number,
): boolean {
  if (field === "x") return validDimension(videoWidth);
  return validDimension(videoHeight);
}

function anchorToPixelDraft(
  anchor: RegionAnchorLineDto,
  videoWidth: number,
  videoHeight: number,
): AnchorPixelDraft {
  const { cy, height } = effectiveAnchorGeometry(anchor);
  return {
    x: validDimension(videoWidth) ? String(Math.round(anchor.cx * videoWidth)) : "",
    y: validDimension(videoHeight) ? String(Math.round(cy * videoHeight)) : "",
    height: validDimension(videoHeight) ? String(Math.round(height * videoHeight)) : "",
  };
}

interface AnchorPixelInputsProps {
  label: string;
  anchor: RegionAnchorLineDto;
  videoWidth: number;
  videoHeight: number;
  disabled: boolean;
  onUpdateAnchor: (patch: Partial<Omit<RegionAnchorLineDto, "id">>) => void;
}

interface PendingAnchorCommit {
  cx: number;
  cy: number;
  height: number;
  videoWidth: number;
  videoHeight: number;
}

/** 选中字幕行（锚点）的中心 X / 中心 Y / 字高像素微调。 */
function AnchorPixelInputs({
  label,
  anchor,
  videoWidth,
  videoHeight,
  disabled,
  onUpdateAnchor,
}: AnchorPixelInputsProps) {
  const [draft, setDraft] = useState<AnchorPixelDraft>(() =>
    anchorToPixelDraft(anchor, videoWidth, videoHeight),
  );
  const editingFieldRef = useRef<AnchorPixelField | null>(null);
  const lastCommittedRef = useRef<PendingAnchorCommit | null>(null);

  useEffect(() => {
    const next = anchorToPixelDraft(anchor, videoWidth, videoHeight);
    const expected = lastCommittedRef.current;
    const isEcho =
      expected !== null &&
      expected.videoWidth === videoWidth &&
      expected.videoHeight === videoHeight &&
      anchor.cx === expected.cx &&
      anchor.cy === expected.cy &&
      anchor.height === expected.height;
    if (isEcho) {
      // 本组件刚提交的回传：只保留当前正在输入的原始字符串，其余字段吃最新 props。
      lastCommittedRef.current = null;
      const editing = editingFieldRef.current;
      setDraft((prev) => {
        if (!editing || !anchorCanEditField(editing, videoWidth, videoHeight)) {
          return next;
        }
        return { ...next, [editing]: prev[editing] };
      });
      return;
    }
    // 外部几何变化（如画布拖动）：所有字段（包括当前聚焦字段）同步刷新。
    lastCommittedRef.current = null;
    setDraft(next);
  }, [anchor.cx, anchor.cy, anchor.height, videoWidth, videoHeight]);

  const widthEditable = validDimension(videoWidth);
  const heightEditable = validDimension(videoHeight);
  const minHeightPx = heightEditable
    ? Math.max(1, Math.round(videoHeight * MIN_ANCHOR_HEIGHT))
    : 1;

  const handleFocus = (field: AnchorPixelField) => {
    editingFieldRef.current = field;
  };

  const handleBlur = (field: AnchorPixelField) => {
    if (editingFieldRef.current === field) {
      editingFieldRef.current = null;
    }
    lastCommittedRef.current = null;
    const next = anchorToPixelDraft(anchor, videoWidth, videoHeight);
    setDraft((prev) => ({ ...prev, [field]: next[field] }));
  };

  const commit = (field: AnchorPixelField, raw: string) => {
    setDraft((prev) => ({ ...prev, [field]: raw }));
    const px = parsePixelField(raw);
    if (px === undefined) return;

    let patch: Partial<Omit<RegionAnchorLineDto, "id">>;
    if (field === "x") {
      if (!widthEditable) return;
      patch = { cx: clamp(px / videoWidth, 0, 1) };
    } else {
      if (!heightEditable) return;
      if (field === "y") {
        const { height: currentHeight } = effectiveAnchorGeometry(anchor);
        const halfH = currentHeight / 2;
        patch = { cy: clamp(px / videoHeight, halfH, 1 - halfH) };
      } else {
        const nextHeight = clamp(px / videoHeight, MIN_ANCHOR_HEIGHT, 1);
        const nextHalfH = nextHeight / 2;
        const currentCy = Number.isFinite(anchor.cy) ? anchor.cy : 0.5;
        const nextCy = clamp(currentCy, nextHalfH, 1 - nextHalfH);
        patch =
          nextCy !== anchor.cy
            ? { height: nextHeight, cy: nextCy }
            : { height: nextHeight };
      }
    }

    lastCommittedRef.current = {
      cx: patch.cx ?? anchor.cx,
      cy: patch.cy ?? anchor.cy,
      height: patch.height ?? anchor.height,
      videoWidth,
      videoHeight,
    };
    onUpdateAnchor(patch);
  };

  return (
    <div className={styles.pixels} role="group" aria-label={`${label} 像素位置`}>
      <label className={styles.field}>
        <span className={styles.fieldLabel}>中心 X</span>
        <input
          className={styles.pixelInput}
          type="number"
          inputMode="numeric"
          min={0}
          max={widthEditable ? videoWidth : undefined}
          step={1}
          aria-label={`${label} 中心 X (px)`}
          value={draft.x}
          disabled={disabled || !widthEditable}
          onFocus={() => handleFocus("x")}
          onChange={(event) => commit("x", event.target.value)}
          onBlur={() => handleBlur("x")}
        />
      </label>
      <label className={styles.field}>
        <span className={styles.fieldLabel}>中心 Y</span>
        <input
          className={styles.pixelInput}
          type="number"
          inputMode="numeric"
          min={0}
          max={heightEditable ? videoHeight : undefined}
          step={1}
          aria-label={`${label} 中心 Y (px)`}
          value={draft.y}
          disabled={disabled || !heightEditable}
          onFocus={() => handleFocus("y")}
          onChange={(event) => commit("y", event.target.value)}
          onBlur={() => handleBlur("y")}
        />
      </label>
      <label className={styles.field}>
        <span className={styles.fieldLabel}>字高</span>
        <input
          className={styles.pixelInput}
          type="number"
          inputMode="numeric"
          min={minHeightPx}
          max={heightEditable ? videoHeight : undefined}
          step={1}
          aria-label={`${label} 字高 (px)`}
          value={draft.height}
          disabled={disabled || !heightEditable}
          onFocus={() => handleFocus("height")}
          onChange={(event) => commit("height", event.target.value)}
          onBlur={() => handleBlur("height")}
        />
      </label>
      <span className={styles.unit}>px</span>
    </div>
  );
}

const ROI_FIELDS = [
  { key: "x", label: "X" },
  { key: "y", label: "Y" },
  { key: "w", label: "宽" },
  { key: "h", label: "高" },
] as const;

type RoiFieldKey = (typeof ROI_FIELDS)[number]["key"];
type RoiPixelDraft = Record<RoiFieldKey, string>;
const ROI_FIELD_KEYS: RoiFieldKey[] = ["x", "y", "w", "h"];

function sameRoiGeometry(a: RoiDto, b: RoiDto): boolean {
  const epsilon = 1e-9;
  return (
    Math.abs(a.x - b.x) < epsilon &&
    Math.abs(a.y - b.y) < epsilon &&
    Math.abs(a.w - b.w) < epsilon &&
    Math.abs(a.h - b.h) < epsilon
  );
}

function toRoiDraft(pixels: { x: number; y: number; w: number; h: number }): RoiPixelDraft {
  return {
    x: String(pixels.x),
    y: String(pixels.y),
    w: String(pixels.w),
    h: String(pixels.h),
  };
}

function roiPixelSnapshot(roi: RoiDto, width: number, height: number) {
  if (!validDimension(width) || !validDimension(height)) {
    return { x: 0, y: 0, w: 0, h: 0 };
  }
  return roiToPixels(roi, width, height);
}

interface RoiPixelInputsProps {
  label: string;
  roi: RoiDto;
  width: number;
  height: number;
  disabled: boolean;
  onChange: (roi: RoiDto) => void;
}

interface PendingRoiCommit {
  roi: RoiDto;
  width: number;
  height: number;
}

/** 选中区域框的 X / Y / 宽 / 高像素微调。 */
function RoiPixelInputs({
  label,
  roi,
  width,
  height,
  disabled,
  onChange,
}: RoiPixelInputsProps) {
  const editable = validDimension(width) && validDimension(height);
  const pixels = roiPixelSnapshot(roi, width, height);
  const [draft, setDraftState] = useState<RoiPixelDraft>(() => toRoiDraft(pixels));
  const draftRef = useRef(draft);
  const focusedFieldRef = useRef<RoiFieldKey | null>(null);
  const skipNextBlurCommitRef = useRef(false);
  const dirtyPixelsRef = useRef<Partial<Record<RoiFieldKey, number>>>({});
  const lastCommittedRef = useRef<PendingRoiCommit | null>(null);

  const setDraft = (next: RoiPixelDraft) => {
    draftRef.current = next;
    setDraftState(next);
  };

  useEffect(() => {
    const next = toRoiDraft(roiPixelSnapshot(roi, width, height));
    const expected = lastCommittedRef.current;
    const isEcho =
      expected !== null &&
      expected.width === width &&
      expected.height === height &&
      sameRoiGeometry(expected.roi, roi);
    if (isEcho) {
      // 本组件刚提交的回传：只保留当前聚焦字段的原始输入，其余字段吃最新 props。
      lastCommittedRef.current = null;
      dirtyPixelsRef.current = {};
      const focused = focusedFieldRef.current;
      setDraft(
        focused ? { ...next, [focused]: draftRef.current[focused] } : next,
      );
      return;
    }
    // 外部几何变化（如画布拖动）：清掉本地待回传标记并刷新所有字段草稿。
    lastCommittedRef.current = null;
    dirtyPixelsRef.current = {};
    setDraft(next);
  }, [roi.x, roi.y, roi.w, roi.h, width, height]);

  const buildBasePixels = () => {
    const base = roiPixelSnapshot(roi, width, height);
    for (const key of ROI_FIELD_KEYS) {
      const dirty = dirtyPixelsRef.current[key];
      if (dirty !== undefined) base[key] = dirty;
    }
    return base;
  };

  const resetDraft = () => {
    lastCommittedRef.current = null;
    dirtyPixelsRef.current = {};
    setDraft(toRoiDraft(roiPixelSnapshot(roi, width, height)));
  };

  const commitField = (
    field: RoiFieldKey,
    raw: string,
    normalize: boolean,
  ): boolean => {
    if (!editable) {
      if (normalize) resetDraft();
      return false;
    }
    const px = parsePixelField(raw);
    if (px === undefined) {
      if (normalize) resetDraft();
      return false;
    }
    // 以最新 props 为基底，只叠加本组件尚未回传的本地字段，避免旧 draft 覆盖外部最新几何。
    const base = buildBasePixels();
    base[field] = px;
    const nextRoi = roiFromPixels(base, width, height);
    const nextPixels = roiPixelSnapshot(nextRoi, width, height);
    const nextDirty: Partial<Record<RoiFieldKey, number>> = {
      ...dirtyPixelsRef.current,
    };
    nextDirty[field] = nextPixels[field];
    for (const key of ROI_FIELD_KEYS) {
      if (nextDirty[key] !== undefined) nextDirty[key] = nextPixels[key];
    }
    dirtyPixelsRef.current = nextDirty;
    lastCommittedRef.current = { roi: nextRoi, width, height };
    onChange(nextRoi);
    if (normalize) setDraft(toRoiDraft(nextPixels));
    return true;
  };

  return (
    <div className={styles.pixels} role="group" aria-label={`${label} 像素范围`}>
      {ROI_FIELDS.map((field) => (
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
            disabled={disabled || !editable}
            onFocus={() => {
              focusedFieldRef.current = field.key;
              skipNextBlurCommitRef.current = false;
            }}
            onChange={(event) => {
              skipNextBlurCommitRef.current = false;
              const raw = event.target.value;
              setDraft({ ...draftRef.current, [field.key]: raw });
              commitField(field.key, raw, false);
            }}
            onBlur={() => {
              if (focusedFieldRef.current === field.key) {
                focusedFieldRef.current = null;
              }
              lastCommittedRef.current = null;
              if (skipNextBlurCommitRef.current) {
                skipNextBlurCommitRef.current = false;
                return;
              }
              commitField(field.key, draftRef.current[field.key], true);
            }}
            onKeyDown={(event) => {
              if (event.key !== "Enter") return;
              if (event.nativeEvent.isComposing || event.keyCode === 229) return;
              event.preventDefault();
              focusedFieldRef.current = null;
              skipNextBlurCommitRef.current = true;
              commitField(field.key, draftRef.current[field.key], true);
              event.currentTarget.blur();
            }}
          />
        </label>
      ))}
      <span className={styles.unit}>px</span>
    </div>
  );
}

export interface UnifiedRegionBarProps {
  /** 混合字幕区域（锚点行与自由框），组件内部过滤有效区域并按槽位升序展示。 */
  regions: SubtitleRegion[];
  selectedRegionId?: string;
  videoWidth: number;
  videoHeight: number;
  /** 当前预览视频路径；用于样式分析按当前帧采样。 */
  videoPath?: string;
  /** 当前预览时间戳（秒）；用于样式分析按当前帧采样。 */
  previewTimeSec?: number;
  /** 辅助框叠加层是否显示。 */
  showAuxiliaryBoxes: boolean;
  analyzing?: boolean;
  disabled?: boolean;
  /** 可选：拖拽中的临时 ROI 覆盖，用于重叠提示实时计算。 */
  probeRoisById?: Record<string, RoiDto | undefined>;
  /** 可选：隐藏检测框开关当前值；仅在传入 `onToggleHideDetections` 时渲染。 */
  hideDetections?: boolean;
  /** 可选：被单独隐藏叠加层的区域 id 集合。 */
  hiddenRegionIds?: Readonly<Record<string, true>>;
  /** 可选：是否隐藏全部区域框叠加层（不影响 OCR 区域数据）。 */
  hideAllRegionOverlays?: boolean;
  /** 可选：项目内视频数量，用于决定是否显示「应用到全部」。 */
  videoCount?: number;
  onAnalyzeSubtitles: () => void;
  onAddAnchorRegion: () => void;
  onAddBoxRegion: () => void;
  onToggleAuxiliaryBoxes: (show: boolean) => void;
  onSelectRegion: (id: string) => void;
  onRemoveRegion: (id: string) => void;
  onChangeLanguage: (id: string, language: RegionLanguage) => void;
  onChangeAlignment: (id: string, alignment: SubtitleAlignment) => void;
  onChangeWrap: (id: string, wrap: SubtitleWrap) => void;
  onUpdateAnchorRegion: (
    id: string,
    patch: Partial<Omit<RegionAnchorLineDto, "id">>,
  ) => void;
  onUpdateRegionRoi: (id: string, roi: RoiDto) => void;
  /** 可选：更新指定区域的视觉样式筛选规则；传 `undefined` 表示清空。 */
  onChangeStyleRule?: (id: string, styleRule: string | undefined) => void;
  /** 可选：全局 OCR 前静音帧过滤运行模式；用于注释/OST 角色提示。 */
  preOcrFilterMode?: PreOcrFilterMode;
  /** 可选：更新指定区域的语义角色。 */
  onChangeRole?: (id: string, role: RegionRole) => void;
  /** 可选：更新指定区域的自定义名称；传 `undefined` 表示清空。 */
  onChangeName?: (id: string, name: string | undefined) => void;
  /** 可选：把当前区域应用到其他视频。 */
  onCopyToAll?: () => void;
  /** 可选：清空全部区域。 */
  onClearRegions?: () => void;
  /** 可选：切换隐藏检测框。 */
  onToggleHideDetections?: (hide: boolean) => void;
  /** 可选：切换单个区域叠加层显隐。 */
  onToggleRegionHidden?: (id: string) => void;
  /** 可选：切换隐藏全部区域框叠加层。 */
  onToggleHideAllRegionOverlays?: () => void;
}

/**
 * 统一混合区域顶栏：分析字幕 / 添加字幕行 / 添加区域框 / 辅助框显隐、
 * 混合对象列表（最多 6 个）、编辑期 IoU > 0.5 非阻塞重叠提示与选中项独立属性编辑。
 */
export function UnifiedRegionBar({
  regions,
  selectedRegionId,
  videoWidth,
  videoHeight,
  videoPath,
  previewTimeSec,
  showAuxiliaryBoxes,
  analyzing = false,
  disabled = false,
  probeRoisById,
  hideDetections = false,
  hiddenRegionIds,
  hideAllRegionOverlays = false,
  videoCount = 1,
  onAnalyzeSubtitles,
  onAddAnchorRegion,
  onAddBoxRegion,
  onToggleAuxiliaryBoxes,
  onSelectRegion,
  onRemoveRegion,
  onChangeLanguage,
  onChangeAlignment,
  onChangeWrap,
  onUpdateAnchorRegion,
  onUpdateRegionRoi,
  onChangeStyleRule,
  preOcrFilterMode,
  onChangeRole,
  onChangeName,
  onCopyToAll,
  onClearRegions,
  onToggleHideDetections,
  onToggleRegionHidden,
  onToggleHideAllRegionOverlays,
}: UnifiedRegionBarProps) {
  const [editorCollapsed, setEditorCollapsed] = useState(false);
  const effectiveRegions = sortRegions(regions.filter(isEffectiveRegion));
  const overlaps = findOverlappingRegions(
    effectiveRegions,
    REGION_OVERLAP_IOU_THRESHOLD,
    probeRoisById,
  );
  const overlapIds = new Set<string>();
  for (const warning of overlaps) {
    overlapIds.add(warning.regionAId);
    overlapIds.add(warning.regionBId);
  }

  const selected = selectedRegionId
    ? effectiveRegions.find((region) => region.id === selectedRegionId)
    : undefined;
  const selectedLabel = selected ? regionDisplayName(selected) : "";
  const selectedRole = selected ? normalizeRegionRole(selected.role) : "general";
  const roleHint =
    selectedRole === "note" || selectedRole === "ost"
      ? preOcrFilterMode === "observe"
        ? "已跳过人声 VAD；当前全局过滤为「观察记录」，切至「启用拦截」后将按视觉门控自动省 Token"
        : preOcrFilterMode === "enforce"
          ? "已跳过人声 VAD，并按纯视觉空帧门控省 Token"
          : undefined
      : undefined;
  const [nameDraft, setNameDraft] = useState(selected?.name ?? "");
  const nameEchoRef = useRef<{ id: string; name: string | undefined } | null>(null);
  const composingSessionRef = useRef<{
    regionId: string;
    target: HTMLInputElement;
  } | null>(null);
  const composingDraftRef = useRef<string | null>(null);
  const lastCommittedNameRef = useRef<{
    id: string;
    name: string | undefined;
    target: HTMLInputElement;
  } | null>(null);
  const lastCompositionCommitRef = useRef<{
    regionId: string;
    target: HTMLInputElement;
    name: string | undefined;
  } | null>(null);
  const suppressedRawRef = useRef<string | null>(null);

  useEffect(() => {
    composingSessionRef.current = null;
    lastCommittedNameRef.current = null;
    lastCompositionCommitRef.current = null;
  }, [selected?.id]);

  useEffect(() => {
    if (!selected) return;
    const echo = nameEchoRef.current;
    nameEchoRef.current = null;
    // 本组件刚提交的回传且父级已同步：保留原始输入，避免中间空格被 trim 后抢光标。
    if (
      echo &&
      echo.id === selected.id &&
      echo.name === normalizeRegionName(selected.name)
    ) {
      return;
    }
    lastCommittedNameRef.current = null;
    setNameDraft(selected.name ?? "");
  }, [selected?.id, selected?.name]);

  const commitNameDraft = (
    raw: string,
    target: HTMLInputElement,
    updateDraft = true,
  ): boolean => {
    if (!selected) return false;
    if (updateDraft) setNameDraft(raw);
    // 超长名称不提交（不截断代理对），失焦时恢复为父级最后一次合法名称。
    if (!isValidRegionName(raw)) return false;
    const normalized = normalizeRegionName(raw);
    if (normalized === normalizeRegionName(selected.name)) return false;
    const last = lastCommittedNameRef.current;
    // 组合结束后浏览器常再补发一次同值 onChange，避免重复提交。
    if (
      last &&
      last.id === selected.id &&
      last.target === target &&
      last.name === normalized
    ) {
      return false;
    }
    lastCommittedNameRef.current = {
      id: selected.id,
      name: normalized,
      target,
    };
    nameEchoRef.current = { id: selected.id, name: normalized };
    onChangeName?.(selected.id, normalized);
    return true;
  };

  const handleNameChange = (
    raw: string,
    nativeIsComposing: boolean,
    target: HTMLInputElement,
  ) => {
    if (!selected) return;
    if (suppressedRawRef.current !== null) {
      const stale = suppressedRawRef.current;
      suppressedRawRef.current = null;
      if (raw === stale) {
        setNameDraft(selected.name ?? "");
        return;
      }
    }
    const session = composingSessionRef.current;
    const isComposing =
      (session !== null &&
        session.regionId === selected.id &&
        session.target === target) ||
      nativeIsComposing;
    if (isComposing) {
      composingDraftRef.current = raw;
      setNameDraft(raw);
      return;
    }
    composingDraftRef.current = null;
    setNameDraft(raw);
    const normalized = normalizeRegionName(raw);
    const lastComposition = lastCompositionCommitRef.current;
    if (
      lastComposition &&
      lastComposition.regionId === selected.id &&
      lastComposition.target === target &&
      lastComposition.name === normalized
    ) {
      return;
    }
    lastCompositionCommitRef.current = null;
    commitNameDraft(raw, target);
  };

  const handleNameCompositionStart = (
    event: CompositionEvent<HTMLInputElement>,
  ) => {
    if (!selected) return;
    composingSessionRef.current = {
      regionId: selected.id,
      target: event.currentTarget,
    };
    composingDraftRef.current = null;
    lastCompositionCommitRef.current = null;
    suppressedRawRef.current = null;
  };

  const handleNameCompositionEnd = (
    raw: string,
    target: HTMLInputElement,
  ) => {
    const session = composingSessionRef.current;
    composingSessionRef.current = null;
    const candidate = composingDraftRef.current;
    composingDraftRef.current = null;
    if (!selected) return;
    if (
      !session ||
      session.regionId !== selected.id ||
      session.target !== target
    ) {
      // 失焦或切换区域后迟到的组合结束事件：不得把候选写回，同时吞掉随之而来的同值 change。
      suppressedRawRef.current = candidate ?? raw;
      setNameDraft(selected.name ?? "");
      return;
    }
    setNameDraft(raw);
    const committed = commitNameDraft(raw, target);
    if (committed) {
      lastCompositionCommitRef.current = {
        regionId: selected.id,
        target,
        name: normalizeRegionName(raw),
      };
    }
  };

  const blurNameDraft = (target: HTMLInputElement) => {
    if (!selected) return;
    const session = composingSessionRef.current;
    const activeComposition =
      session !== null &&
      session.regionId === selected.id &&
      session.target === target;
    composingSessionRef.current = null;
    lastCompositionCommitRef.current = null;
    suppressedRawRef.current = null;
    if (activeComposition) {
      // 组合中取消并失焦：丢弃候选文本，不触发回调。
      setNameDraft(selected.name ?? "");
      return;
    }
    if (!isValidRegionName(nameDraft)) {
      setNameDraft(selected.name ?? "");
      return;
    }
    const normalized = normalizeRegionName(nameDraft);
    setNameDraft(normalized ?? "");
    commitNameDraft(nameDraft, target, false);
  };
  const otherStyleRuleRegions = selected
    ? effectiveRegions
        .filter((region) => region.id !== selected.id)
        .slice()
        .sort((a, b) => a.slot - b.slot)
        .map((region) => ({
          id: region.id,
          slot: region.slot,
          label: regionDisplayName(region),
          hasStyleRule: Boolean(region.styleRule?.trim()),
        }))
    : [];
  const canAdd = !disabled && canAddRegion(effectiveRegions);
  const showCopyToAll =
    onCopyToAll !== undefined &&
    effectiveRegions.length > 0 &&
    videoCount > 1;

  return (
    <section className={styles.wrap} aria-label="字幕区域">
      <div className={styles.toolbar}>
        <Button
          size="sm"
          variant="secondary"
          loading={analyzing}
          disabled={disabled || analyzing}
          onClick={onAnalyzeSubtitles}
          title="自动识别双语独立字幕行"
        >
          分析字幕
        </Button>
        <Button
          size="sm"
          variant="secondary"
          disabled={!canAdd}
          onClick={onAddAnchorRegion}
          title="手动添加一条字幕行工字锚点"
        >
          + 字幕行
        </Button>
        <Button
          size="sm"
          variant="secondary"
          disabled={!canAdd}
          onClick={onAddBoxRegion}
          title="手动添加一个矩形区域框"
        >
          + 区域框
        </Button>
        <Button
          size="sm"
          variant={showAuxiliaryBoxes ? "secondary" : "ghost"}
          aria-pressed={showAuxiliaryBoxes}
          disabled={disabled}
          onClick={() => onToggleAuxiliaryBoxes(!showAuxiliaryBoxes)}
          title={showAuxiliaryBoxes ? "隐藏辅助框叠加层" : "显示辅助框叠加层"}
        >
          {showAuxiliaryBoxes ? "隐藏辅助框" : "显示辅助框"}
        </Button>
        <Button
          size="sm"
          variant={hideAllRegionOverlays ? "secondary" : "ghost"}
          aria-pressed={hideAllRegionOverlays}
          disabled={disabled}
          onClick={() => onToggleHideAllRegionOverlays?.()}
          title={
            hideAllRegionOverlays
              ? "显示全部区域框叠加层（OCR 区域数据保留）"
              : "隐藏全部区域框叠加层（OCR 区域数据保留）"
          }
        >
          {hideAllRegionOverlays ? "显示全部框" : "隐藏全部框"}
        </Button>

        {showCopyToAll && (
          <Button
            size="sm"
            variant="ghost"
            disabled={disabled}
            onClick={onCopyToAll}
            title="将当前区域配置应用到项目内其他视频"
          >
            应用到全部
          </Button>
        )}
        {onClearRegions && (
          <Button
            size="sm"
            variant="ghost"
            disabled={disabled}
            onClick={onClearRegions}
            title="清空全部字幕区域"
          >
            清空区域
          </Button>
        )}
        {onToggleHideDetections && (
          <label className={styles.checkbox}>
            <input
              type="checkbox"
              checked={hideDetections}
              disabled={disabled}
              onChange={(event) => onToggleHideDetections(event.target.checked)}
            />
            <span>隐藏检测框</span>
          </label>
        )}

        <span
          className={styles.capacity}
          title={`有效区域数量 / 上限 ${MAX_REGIONS}`}
        >
          {`${effectiveRegions.length} / ${MAX_REGIONS}`}
        </span>
      </div>

      {overlaps.length > 0 && (
        <div className={styles.overlapBanner} role="status" aria-live="polite">
          {overlaps.map((warning) => {
            const regionA = effectiveRegions.find(
              (region) => region.id === warning.regionAId,
            );
            const regionB = effectiveRegions.find(
              (region) => region.id === warning.regionBId,
            );
            const nameA = regionA
              ? regionDisplayName(regionA)
              : `区域 ${warning.slotA}`;
            const nameB = regionB
              ? regionDisplayName(regionB)
              : `区域 ${warning.slotB}`;
            const percent = Math.round(warning.iou * 100);
            return (
              <p
                key={`${warning.regionAId}-${warning.regionBId}`}
                className={styles.overlapMessage}
              >
                {`${nameA} 与 ${nameB} 重叠度较高（${percent}%），可能产生重复识别成本`}
              </p>
            );
          })}
        </div>
      )}

      {effectiveRegions.length === 0 ? (
        <p className={styles.empty}>{EMPTY_REGIONS_HINT}</p>
      ) : (
        <div className={styles.list} role="list" aria-label="混合区域列表">
          {effectiveRegions.map((region) => {
            const kind = getRegionKind(region);
            const label = regionDisplayName(region);
            const active = selectedRegionId === region.id;
            const hasOverlap = overlapIds.has(region.id);
            const isHidden = Boolean(hiddenRegionIds?.[region.id]);
            const languageLabel =
              LANGUAGE_SHORT_LABELS[region.language] ?? region.language;
            const roleShort = regionRoleShortLabel(region.role);
            const customName = normalizeRegionName(region.name);
            return (
              <div
                key={region.id}
                className={styles.row}
                role="listitem"
                aria-label={label}
                data-active={active || undefined}
                data-kind={kind}
                data-hidden={isHidden || undefined}
                onClick={() => {
                  if (!disabled) onSelectRegion(region.id);
                }}
              >
                <button
                  type="button"
                  className={styles.rowSelect}
                  aria-pressed={active}
                  disabled={disabled}
                  title={`选择${label}`}
                  onClick={(event) => {
                    event.stopPropagation();
                    onSelectRegion(region.id);
                  }}
                >
                  <span
                    className={styles.swatch}
                    style={{ background: regionColor(region.slot) }}
                    aria-hidden="true"
                  />
                  <span className={styles.kind}>
                    {`${kind === "anchor" ? "●" : "■"} ${label}`}
                  </span>
                  {roleShort && (
                    <span className={styles.roleBadge}>{roleShort}</span>
                  )}
                  {customName && (
                    <span className={styles.customName} title={customName}>
                      {customName}
                    </span>
                  )}
                  <span className={styles.lang}>{languageLabel}</span>
                  {hasOverlap && (
                    <span className={styles.overlapBadge}>重叠</span>
                  )}
                  {isHidden && (
                    <span className={styles.hiddenBadge}>已隐藏</span>
                  )}
                </button>
                <button
                  type="button"
                  className={styles.visibility}
                  disabled={disabled}
                  aria-pressed={isHidden}
                  aria-label={`${isHidden ? "显示" : "隐藏"}${label} 叠加层`}
                  title={`${isHidden ? "显示" : "隐藏"}${label} 叠加层`}
                  onClick={(event) => {
                    event.stopPropagation();
                    onToggleRegionHidden?.(region.id);
                  }}
                >
                  {isHidden ? "显示" : "隐藏"}
                </button>
                <button
                  type="button"
                  className={styles.remove}
                  disabled={disabled}
                  aria-label={`删除${label}`}
                  title={`删除${label}`}
                  onClick={(event) => {
                    event.stopPropagation();
                    onRemoveRegion(region.id);
                  }}
                >
                  删除
                </button>
              </div>
            );
          })}
        </div>
      )}

      {selected && (
        <section className={styles.editor} aria-label="选中区域属性">
          <div className={styles.editorHeader}>
            <span className={styles.editorTitle}>{`${selectedLabel} 属性`}</span>
            <select
              className={styles.select}
              aria-label={`${selectedLabel} 语言`}
              value={selected.language}
              disabled={disabled}
              onChange={(event) =>
                onChangeLanguage(selected.id, event.target.value as RegionLanguage)
              }
            >
              {LANGUAGE_OPTIONS.map((option) => (
                <option key={option.value} value={option.value}>
                  {option.label}
                </option>
              ))}
              {!LANGUAGE_OPTIONS.some(
                (option) => option.value === selected.language,
              ) && (
                <option value={selected.language} disabled>
                  {selected.language}
                </option>
              )}
            </select>
            <AlignmentPicker
              label={selectedLabel}
              value={selected.alignment}
              disabled={disabled}
              onChange={(alignment) =>
                onChangeAlignment(selected.id, alignment)
              }
            />
            <SubtitleWrapPicker
              label={selectedLabel}
              value={selected.wrap}
              disabled={disabled}
              onChange={(wrap) => onChangeWrap(selected.id, wrap)}
            />
            <Button
              size="sm"
              variant="ghost"
              className={styles.editorToggle}
              aria-expanded={!editorCollapsed}
              onClick={() => setEditorCollapsed((prev) => !prev)}
              title={
                editorCollapsed
                  ? "展开选中区域配置"
                  : "收起选中区域配置以扩大预览区"
              }
            >
              {editorCollapsed ? "展开配置" : "收起配置"}
            </Button>
          </div>

          {!editorCollapsed && (
            <>
              <div key={`meta-${selected.id}`} className={styles.metaRow}>
                <label className={styles.metaField}>
                  <span className={styles.fieldLabel}>用途</span>
                  <select
                    className={styles.select}
                    aria-label={`${selectedLabel} 用途`}
                    value={selectedRole}
                    disabled={disabled}
                    onChange={(event) =>
                      onChangeRole?.(
                        selected.id,
                        event.target.value as RegionRole,
                      )
                    }
                  >
                    {ROLE_OPTIONS.map((option) => (
                      <option key={option.value} value={option.value}>
                        {option.label}
                      </option>
                    ))}
                  </select>
                </label>
                <label className={styles.metaField}>
                  <span className={styles.fieldLabel}>名称</span>
                  <input
                    className={styles.nameInput}
                    type="text"
                    aria-label={`${selectedLabel} 名称`}
                    placeholder="可选，如顶部注释 / OST"
                    value={nameDraft}
                    disabled={disabled}
                    onChange={(event) =>
                      handleNameChange(
                        event.target.value,
                        (event.nativeEvent as { isComposing?: boolean })
                          .isComposing === true,
                        event.currentTarget,
                      )
                    }
                    onCompositionStart={handleNameCompositionStart}
                    onCompositionEnd={(event) =>
                      handleNameCompositionEnd(
                        event.currentTarget.value,
                        event.currentTarget,
                      )
                    }
                    onBlur={(event) => blurNameDraft(event.currentTarget)}
                  />
                </label>
              </div>
              {roleHint && (
                <p
                  key={`role-hint-${selected.id}`}
                  className={styles.roleHint}
                >
                  {roleHint}
                </p>
              )}

              {isAnchorRegion(selected) && selected.anchor ? (
                <AnchorPixelInputs
                  key={`anchor-${selected.id}`}
                  label={selectedLabel}
                  anchor={selected.anchor}
                  videoWidth={videoWidth}
                  videoHeight={videoHeight}
                  disabled={disabled}
                  onUpdateAnchor={(patch) =>
                    onUpdateAnchorRegion(selected.id, patch)
                  }
                />
              ) : isBoxRegion(selected) ? (
                <Fragment key={`box-${selected.id}`}>
                  <RoiPresets
                    roi={selected.roi}
                    disabled={disabled}
                    onChange={(roi) => onUpdateRegionRoi(selected.id, roi)}
                  />
                  <RoiPixelInputs
                    key={`roi-${selected.id}`}
                    label={selectedLabel}
                    roi={selected.roi}
                    width={videoWidth}
                    height={videoHeight}
                    disabled={disabled}
                    onChange={(roi) => onUpdateRegionRoi(selected.id, roi)}
                  />
                </Fragment>
              ) : null}

              <RegionStyleRulePanel
                key={`style-${selected.id}`}
                regionId={selected.id}
                styleRule={selected.styleRule}
                roi={selected.roi}
                disabled={disabled}
                videoPath={videoPath}
                previewTimeSec={previewTimeSec}
                otherRegions={otherStyleRuleRegions}
                onApplyStyleRuleToRegion={(targetId, rule) =>
                  onChangeStyleRule?.(targetId, rule)
                }
                onChangeStyleRule={(_regionId, styleRule) =>
                  onChangeStyleRule?.(selected.id, styleRule)
                }
              />
            </>
          )}
        </section>
      )}
    </section>
  );
}
