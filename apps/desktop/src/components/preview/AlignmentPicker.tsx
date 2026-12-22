import { useEffect, useRef, useState } from "react";
import { ChevronDown } from "lucide-react";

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
  /** 用途标签，如「框1」「框2」，用于无障碍与 title。 */
  label: string;
  /** 可选：禁用时按钮原生 disabled、不打开弹层，已打开弹层自动关闭。 */
  disabled?: boolean;
}

/**
 * 紧凑的位置选择器：默认只显示一个「框1: 下中 ▾」触发按钮，
 * 点击后弹出 3×3 九宫格浮层，选中 / 点击外部 / Esc 自动收起，不再平铺撑高工具栏。
 */
export function AlignmentPicker({
  value,
  onChange,
  label,
  disabled = false,
}: AlignmentPickerProps) {
  const [open, setOpen] = useState(false);
  const wrapRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    if (disabled && open) setOpen(false);
  }, [disabled, open]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: PointerEvent) => {
      if (!wrapRef.current?.contains(event.target as Node)) setOpen(false);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      setOpen(false);
      triggerRef.current?.focus();
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [open]);

  const select = (next: SubtitleAlignment) => {
    if (disabled) return;
    onChange(next);
    setOpen(false);
    triggerRef.current?.focus();
  };

  return (
    <div className={styles.wrap} ref={wrapRef}>
      <button
        ref={triggerRef}
        type="button"
        className={styles.trigger}
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-label={`${label}：${alignmentLabel(value)}`}
        title={`${label}位置：${alignmentLabel(value)}（{\\${value}}）`}
        disabled={disabled}
        onClick={() => {
          if (disabled) return;
          setOpen((current) => !current);
        }}
      >
        <span className={styles.triggerLabel}>{label}</span>
        <span className={styles.triggerValue}>{alignmentLabel(value)}</span>
        <ChevronDown
          size={12}
          className={open ? styles.chevOpen : styles.chev}
          aria-hidden="true"
        />
      </button>

      {open && (
        <div className={styles.popover} role="dialog" aria-label={`${label} 位置选择`}>
          <div className={styles.grid} role="radiogroup" aria-label={label}>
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
                  disabled={disabled}
                  onClick={() => select(cell.value)}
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
      )}
    </div>
  );
}
