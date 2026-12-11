import type { SubtitleAlignment } from "../../ipc/types";
import styles from "./AlignmentPicker.module.css";

interface AlignmentCell {
  value: SubtitleAlignment;
  label: string;
}

/**
 * 九宫格顺序与 ASS `\an` 编号一致：
 * 上排 an7/an8/an9，中排 an4/an5/an6，下排 an1/an2/an3。
 */
export const ALIGNMENT_CELLS: AlignmentCell[] = [
  { value: "an7", label: "左上" },
  { value: "an8", label: "上中" },
  { value: "an9", label: "右上" },
  { value: "an4", label: "左中" },
  { value: "an5", label: "居中" },
  { value: "an6", label: "右中" },
  { value: "an1", label: "左下" },
  { value: "an2", label: "下中" },
  { value: "an3", label: "右下" },
];

export function alignmentLabel(value: SubtitleAlignment): string {
  return ALIGNMENT_CELLS.find((cell) => cell.value === value)?.label ?? value;
}

export interface AlignmentPickerProps {
  value: SubtitleAlignment;
  onChange: (value: SubtitleAlignment) => void;
  /** 用途标签，如「主框位置」「副框位置」，用于无障碍与 title。 */
  label: string;
}

/** 紧凑的 3×3 位置选择器，带中文位置标签。 */
export function AlignmentPicker({ value, onChange, label }: AlignmentPickerProps) {
  return (
    <div className={styles.wrap} role="radiogroup" aria-label={label}>
      <div className={styles.grid}>
        {ALIGNMENT_CELLS.map((cell) => {
          const checked = cell.value === value;
          return (
            <button
              key={cell.value}
              type="button"
              role="radio"
              aria-checked={checked}
              aria-label={`${label} ${cell.label}`}
              title={`${cell.label}（{\\${cell.value}}）`}
              className={styles.cell}
              data-active={checked || undefined}
              onClick={() => onChange(cell.value)}
            >
              {cell.label}
            </button>
          );
        })}
      </div>
      <span className={styles.value} title={`ASS 标签 {\\${value}}`}>
        {`{\\${value}}`}
      </span>
    </div>
  );
}
