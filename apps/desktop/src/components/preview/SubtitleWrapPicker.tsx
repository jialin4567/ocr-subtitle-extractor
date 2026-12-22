import { useEffect, useRef, useState } from "react";
import { ChevronDown } from "lucide-react";

import type { SubtitleWrap } from "../../ipc/types";
import {
  normalizeSubtitleWrap,
  SUBTITLE_WRAP_PRESETS,
  subtitleWrapLabel,
  subtitleWrapPresetId,
  subtitleWrapPreview,
} from "../../lib/subtitleWrap";
import styles from "./SubtitleWrapPicker.module.css";

export interface SubtitleWrapPickerProps {
  /** 用途标签，如「主语」「副语」。 */
  label: string;
  value: SubtitleWrap;
  onChange: (value: SubtitleWrap) => void;
  /** 可选：禁用时按钮原生 disabled、不打开弹层，已打开弹层自动关闭。 */
  disabled?: boolean;
}

/**
 * 紧凑的首尾包装选择器：触发按钮回显当前预设或自定义前后缀，
 * 弹层提供「无 / () / （） / [] / 【】 / 「」」预设与自定义前缀/后缀输入。
 * 选择预设后收起；编辑自定义前后缀时保持展开，点击外部或 Esc 收起。
 */
export function SubtitleWrapPicker({
  label,
  value,
  onChange,
  disabled = false,
}: SubtitleWrapPickerProps) {
  const [open, setOpen] = useState(false);
  const wrapRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const current = normalizeSubtitleWrap(value);
  const display = subtitleWrapLabel(current);
  const activePreset = subtitleWrapPresetId(current);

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

  const selectPreset = (prefix: string, suffix: string) => {
    if (disabled) return;
    onChange({ prefix, suffix });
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
        aria-label={`${label}首尾包装：${display}`}
        title={`${label}首尾包装：${display}`}
        disabled={disabled}
        onClick={() => {
          if (disabled) return;
          setOpen((currentOpen) => !currentOpen);
        }}
      >
        <span className={styles.triggerLabel}>{label}</span>
        <span className={styles.triggerValue}>{display}</span>
        <ChevronDown
          size={12}
          className={open ? styles.chevOpen : styles.chev}
          aria-hidden="true"
        />
      </button>

      {open && (
        <div className={styles.popover} role="dialog" aria-label={`${label}首尾包装设置`}>
          <span className={styles.title}>首尾包装 · 预设</span>
          <div
            className={styles.grid}
            role="group"
            aria-label={`${label}首尾包装预设`}
          >
            {SUBTITLE_WRAP_PRESETS.map((preset) => {
              const active = preset.id === activePreset;
              return (
                <button
                  key={preset.id}
                  type="button"
                  aria-pressed={active}
                  aria-label={`${label}预设：${preset.label}`}
                  title={preset.label}
                  className={styles.preset}
                  data-active={active || undefined}
                  disabled={disabled}
                  onClick={() => selectPreset(preset.prefix, preset.suffix)}
                >
                  {preset.label}
                </button>
              );
            })}
          </div>

          <span className={styles.title}>自定义前后缀</span>
          <div className={styles.inputs}>
            <label className={styles.field}>
              <span className={styles.fieldLabel}>前缀</span>
              <input
                className={styles.input}
                type="text"
                aria-label={`${label}自定义前缀`}
                placeholder="（无）"
                value={current.prefix}
                disabled={disabled}
                onChange={(event) => {
                  if (disabled) return;
                  onChange({ ...current, prefix: event.target.value });
                }}
              />
            </label>
            <label className={styles.field}>
              <span className={styles.fieldLabel}>后缀</span>
              <input
                className={styles.input}
                type="text"
                aria-label={`${label}自定义后缀`}
                placeholder="（无）"
                value={current.suffix}
                disabled={disabled}
                onChange={(event) => {
                  if (disabled) return;
                  onChange({ ...current, suffix: event.target.value });
                }}
              />
            </label>
          </div>

          <div className={styles.preview} aria-live="polite">
            <span className={styles.previewLabel}>效果</span>
            <span className={styles.previewText}>{subtitleWrapPreview(current)}</span>
          </div>
        </div>
      )}
    </div>
  );
}
