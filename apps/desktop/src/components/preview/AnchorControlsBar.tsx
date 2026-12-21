import { useEffect, useRef, useState } from "react";

import type { SubtitleAnchorLineDto } from "../../ipc/types";
import { MAX_REGIONS } from "../../lib/regions";
import type { SelectionMode } from "../../store/useProject";
import { Button } from "../ui/Button";
import { anchorLineColor } from "./AnchorLayer";
import styles from "./AnchorControlsBar.module.css";

const LANGUAGE_OPTIONS = [
  { value: "", label: "自动" },
  { value: "zh", label: "简体中文" },
  { value: "zh-tw", label: "繁体中文" },
  { value: "en", label: "英语" },
  { value: "ja", label: "日语" },
  { value: "ko", label: "韩语" },
] as const;

const EMPTY_HINT =
  "点击「分析字幕行」自动识别双语独立行，或「添加字幕行」手动放置工字锚点";

const MIN_ANCHOR_HEIGHT = 0.01;

interface PixelDraft {
  x: string;
  y: string;
  height: string;
}

function clamp(value: number, min: number, max: number): number {
  return Math.min(Math.max(value, min), max);
}

/** 与画布 AnchorLayer 一致的有效几何：高度夹紧到 [0.01, 1]，cy 保持半高约束。 */
function effectiveGeometry(anchor: SubtitleAnchorLineDto): {
  cy: number;
  height: number;
} {
  const height = clamp(
    Number.isFinite(anchor.height) ? anchor.height : MIN_ANCHOR_HEIGHT,
    MIN_ANCHOR_HEIGHT,
    1,
  );
  const halfH = height / 2;
  const cy = clamp(
    Number.isFinite(anchor.cy) ? anchor.cy : 0.5,
    halfH,
    1 - halfH,
  );
  return { cy, height };
}

function canEditField(
  field: keyof PixelDraft,
  videoWidth: number,
  videoHeight: number,
): boolean {
  if (field === "x") {
    return Number.isFinite(videoWidth) && videoWidth > 0;
  }
  return Number.isFinite(videoHeight) && videoHeight > 0;
}

function parsePixelField(raw: string): number | undefined {
  const trimmed = raw.trim();
  if (trimmed === "") return undefined;
  const parsed = Number(trimmed);
  return Number.isFinite(parsed) ? parsed : undefined;
}

function toPixelDraft(
  anchor: SubtitleAnchorLineDto,
  videoWidth: number,
  videoHeight: number,
): PixelDraft {
  const { cy, height } = effectiveGeometry(anchor);
  return {
    x:
      Number.isFinite(videoWidth) && videoWidth > 0
        ? String(Math.round(anchor.cx * videoWidth))
        : "",
    y:
      Number.isFinite(videoHeight) && videoHeight > 0
        ? String(Math.round(cy * videoHeight))
        : "",
    height:
      Number.isFinite(videoHeight) && videoHeight > 0
        ? String(Math.round(height * videoHeight))
        : "",
  };
}

interface AnchorPixelInputsProps {
  anchor: SubtitleAnchorLineDto;
  index: number;
  videoWidth: number;
  videoHeight: number;
  disabled: boolean;
  onUpdateAnchor: (
    id: number,
    patch: Partial<Omit<SubtitleAnchorLineDto, "id">>,
  ) => void;
}

/**
 * 单个工字锚点行的像素微调：按视频原始分辨率展示 X/Y/高度 (px)，
 * 有效有限数字实时换算为归一化值；空串/NaN/非法输入静默忽略不提交补丁。
 */
function AnchorPixelInputs({
  anchor,
  index,
  videoWidth,
  videoHeight,
  disabled,
  onUpdateAnchor,
}: AnchorPixelInputsProps) {
  const label = `字幕行 ${index + 1}`;
  const [draft, setDraft] = useState<PixelDraft>(() =>
    toPixelDraft(anchor, videoWidth, videoHeight),
  );
  const editingFieldRef = useRef<keyof PixelDraft | null>(null);

  useEffect(() => {
    const next = toPixelDraft(anchor, videoWidth, videoHeight);
    setDraft((prev) => {
      const editing = editingFieldRef.current;
      if (!editing || !canEditField(editing, videoWidth, videoHeight)) {
        return next;
      }
      // 仅保留当前正在编辑的字段草稿，其余字段始终跟随最新有效 props。
      return { ...next, [editing]: prev[editing] };
    });
  }, [anchor.cx, anchor.cy, anchor.height, videoWidth, videoHeight]);

  const widthEditable = Number.isFinite(videoWidth) && videoWidth > 0;
  const heightEditable = Number.isFinite(videoHeight) && videoHeight > 0;
  const minHeightPx = heightEditable
    ? Math.max(1, Math.round(videoHeight * 0.01))
    : 1;

  const handleFocus = (field: keyof PixelDraft) => {
    editingFieldRef.current = field;
  };

  const handleBlur = (field: keyof PixelDraft) => {
    if (editingFieldRef.current === field) {
      editingFieldRef.current = null;
    }
    const next = toPixelDraft(anchor, videoWidth, videoHeight);
    setDraft((prev) => ({ ...prev, [field]: next[field] }));
  };

  const commit = (field: keyof PixelDraft, raw: string) => {
    setDraft((prev) => ({ ...prev, [field]: raw }));
    const px = parsePixelField(raw);
    if (px === undefined) return;

    if (field === "x") {
      if (!widthEditable) return;
      onUpdateAnchor(anchor.id, { cx: clamp(px / videoWidth, 0, 1) });
      return;
    }
    if (!heightEditable) return;

    const { height: currentHeight } = effectiveGeometry(anchor);
    if (field === "y") {
      const halfH = currentHeight / 2;
      onUpdateAnchor(anchor.id, {
        cy: clamp(px / videoHeight, halfH, 1 - halfH),
      });
      return;
    }

    const nextHeight = clamp(px / videoHeight, MIN_ANCHOR_HEIGHT, 1);
    const nextHalfH = nextHeight / 2;
    const currentCy = Number.isFinite(anchor.cy) ? anchor.cy : 0.5;
    const nextCy = clamp(currentCy, nextHalfH, 1 - nextHalfH);
    if (nextCy !== anchor.cy) {
      onUpdateAnchor(anchor.id, { height: nextHeight, cy: nextCy });
      return;
    }
    onUpdateAnchor(anchor.id, { height: nextHeight });
  };

  return (
    <div className={styles.pixels}>
      <label className={styles.field}>
        <span className={styles.fieldLabel}>X</span>
        <input
          className={styles.pixelInput}
          type="number"
          inputMode="numeric"
          min={0}
          max={widthEditable ? videoWidth : undefined}
          step={1}
          aria-label={`${label} X (px)`}
          value={draft.x}
          disabled={disabled || !widthEditable}
          onFocus={() => handleFocus("x")}
          onChange={(event) => commit("x", event.target.value)}
          onBlur={() => handleBlur("x")}
        />
      </label>
      <label className={styles.field}>
        <span className={styles.fieldLabel}>Y</span>
        <input
          className={styles.pixelInput}
          type="number"
          inputMode="numeric"
          min={0}
          max={heightEditable ? videoHeight : undefined}
          step={1}
          aria-label={`${label} Y (px)`}
          value={draft.y}
          disabled={disabled || !heightEditable}
          onFocus={() => handleFocus("y")}
          onChange={(event) => commit("y", event.target.value)}
          onBlur={() => handleBlur("y")}
        />
      </label>
      <label className={styles.field}>
        <span className={styles.fieldLabel}>高度</span>
        <input
          className={styles.pixelInput}
          type="number"
          inputMode="numeric"
          min={minHeightPx}
          max={heightEditable ? videoHeight : undefined}
          step={1}
          aria-label={`${label} 高度 (px)`}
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

export interface AnchorControlsBarProps {
  anchors: SubtitleAnchorLineDto[];
  activeAnchorId: number | null;
  videoWidth: number;
  videoHeight: number;
  hideDetections: boolean;
  analyzing?: boolean;
  probing?: boolean;
  disabled?: boolean;
  /** 当前选择模式：默认 "anchor"（工字锚点主路径）。 */
  selectionMode?: SelectionMode;
  /** 切换到其他选择模式（如自由框）；未提供时不渲染兜底入口。 */
  onSelectMode?: (mode: SelectionMode) => void;
  /** `onSelectMode` 的兼容别名。 */
  onSelectionModeChange?: (mode: SelectionMode) => void;
  onAnalyzeAnchors: () => void;
  onAddAnchor: () => void;
  onProbeFrame: () => void;
  onToggleHideDetections: (hide: boolean) => void;
  onSelectAnchor: (id: number) => void;
  onUpdateAnchor: (
    id: number,
    patch: Partial<Omit<SubtitleAnchorLineDto, "id">>,
  ) => void;
  onRemoveAnchor: (id: number) => void;
}

interface AnchorRowProps {
  anchor: SubtitleAnchorLineDto;
  index: number;
  active: boolean;
  videoWidth: number;
  videoHeight: number;
  disabled: boolean;
  onSelectAnchor: (id: number) => void;
  onUpdateAnchor: (
    id: number,
    patch: Partial<Omit<SubtitleAnchorLineDto, "id">>,
  ) => void;
  onRemoveAnchor: (id: number) => void;
}

function AnchorRow({
  anchor,
  index,
  active,
  videoWidth,
  videoHeight,
  disabled,
  onSelectAnchor,
  onUpdateAnchor,
  onRemoveAnchor,
}: AnchorRowProps) {
  const rowLabel = `字幕行 ${index + 1}`;
  const language = anchor.language ?? "";
  const languageKnown = LANGUAGE_OPTIONS.some(
    (option) => option.value === language,
  );

  return (
    <div
      className={styles.row}
      data-active={active || undefined}
      role="group"
      aria-label={rowLabel}
    >
      <button
        type="button"
        className={styles.rowHead}
        aria-pressed={active}
        disabled={disabled}
        title={`选择${rowLabel}`}
        onClick={() => onSelectAnchor(anchor.id)}
      >
        <span
          className={styles.swatch}
          style={{ background: anchorLineColor(index) }}
          aria-hidden="true"
        />
        <span>{rowLabel}</span>
      </button>

      <AnchorPixelInputs
        anchor={anchor}
        index={index}
        videoWidth={videoWidth}
        videoHeight={videoHeight}
        disabled={disabled}
        onUpdateAnchor={onUpdateAnchor}
      />

      <select
        className={styles.select}
        aria-label={`${rowLabel} 语言`}
        value={language}
        disabled={disabled}
        onChange={(event) => {
          const value = event.target.value;
          onUpdateAnchor(anchor.id, { language: value === "" ? null : value });
        }}
      >
        {LANGUAGE_OPTIONS.map((option) => (
          <option key={option.value} value={option.value}>
            {option.label}
          </option>
        ))}
        {language !== "" && !languageKnown && (
          <option value={language} disabled>
            {language}
          </option>
        )}
      </select>

      <span className={styles.spacer} />

      <button
        type="button"
        className={styles.remove}
        disabled={disabled}
        aria-label={`删除${rowLabel}`}
        title={`删除${rowLabel}`}
        onClick={() => onRemoveAnchor(anchor.id)}
      >
        删除
      </button>
    </div>
  );
}

/**
 * 工字锚点控制面板：分析字幕行 / 添加字幕行 / 探测当前帧 / 隐藏检测框，
 * 以及逐行的像素微调（X/Y/高度）、语言选择与删除。
 */
export function AnchorControlsBar({
  anchors,
  activeAnchorId,
  videoWidth,
  videoHeight,
  hideDetections,
  analyzing = false,
  probing = false,
  disabled = false,
  selectionMode = "anchor",
  onSelectMode,
  onSelectionModeChange,
  onAnalyzeAnchors,
  onAddAnchor,
  onProbeFrame,
  onToggleHideDetections,
  onSelectAnchor,
  onUpdateAnchor,
  onRemoveAnchor,
}: AnchorControlsBarProps) {
  const canAdd = anchors.length < MAX_REGIONS && !disabled;
  const canProbe = anchors.length > 0 && !probing && !disabled;
  const showDimensions =
    Number.isFinite(videoWidth) &&
    Number.isFinite(videoHeight) &&
    videoWidth > 0 &&
    videoHeight > 0;
  const handleModeChange = onSelectMode ?? onSelectionModeChange;

  return (
    <section className={styles.wrap} aria-label="工字锚点">
      <div className={styles.toolbar}>
        <Button
          size="sm"
          variant="secondary"
          loading={analyzing}
          disabled={disabled || analyzing}
          onClick={onAnalyzeAnchors}
          title="自动识别双语独立字幕行并生成工字锚点"
        >
          {analyzing ? "分析中…" : "分析字幕行"}
        </Button>
        <Button
          size="sm"
          variant="secondary"
          disabled={!canAdd}
          onClick={onAddAnchor}
          title="手动添加一条字幕行工字锚点"
        >
          {`添加字幕行 (${anchors.length}/${MAX_REGIONS})`}
        </Button>
        <Button
          size="sm"
          variant="secondary"
          loading={probing}
          disabled={!canProbe}
          onClick={onProbeFrame}
          title="在当前预览帧探测各字幕行锚点的紧贴文字框"
        >
          {probing ? "探测中…" : "探测当前帧"}
        </Button>
        <label className={styles.checkbox}>
          <input
            type="checkbox"
            checked={hideDetections}
            disabled={disabled}
            onChange={(event) => onToggleHideDetections(event.target.checked)}
          />
          <span>隐藏检测框</span>
        </label>
        {showDimensions && (
          <span className={styles.dimensions} title="当前视频分辨率">
            {videoWidth}×{videoHeight}
          </span>
        )}
        {handleModeChange && selectionMode === "anchor" && (
          <Button
            size="sm"
            variant="ghost"
            disabled={disabled}
            onClick={() => handleModeChange("box")}
            title="切换到传统矩形自由框模式，手动设置 ROI 区域和坐标"
          >
            高级：自由框
          </Button>
        )}
      </div>

      {anchors.length === 0 ? (
        <p className={styles.empty}>{EMPTY_HINT}</p>
      ) : (
        <div className={styles.list} role="list" aria-label="字幕行列表">
          {anchors.map((anchor, index) => (
            <AnchorRow
              key={anchor.id}
              anchor={anchor}
              index={index}
              active={activeAnchorId === anchor.id}
              videoWidth={videoWidth}
              videoHeight={videoHeight}
              disabled={disabled}
              onSelectAnchor={onSelectAnchor}
              onUpdateAnchor={onUpdateAnchor}
              onRemoveAnchor={onRemoveAnchor}
            />
          ))}
        </div>
      )}
    </section>
  );
}
