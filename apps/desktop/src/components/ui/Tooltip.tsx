import { useState, type ReactNode } from "react";

import styles from "./Tooltip.module.css";

export interface TooltipProps {
  label: string;
  children: ReactNode;
  side?: "top" | "bottom";
  /** 水平对齐：居中（默认）、靠左或靠右；最右侧按钮用 end 避免超出窗口。 */
  align?: "center" | "start" | "end";
  /** 受控显示；缺省时仅 hover 显示，保证同一时刻只出现一个 Tooltip。 */
  open?: boolean;
  className?: string;
}

/**
 * 轻量 Tooltip。
 *
 * 不再使用 CSS `focus-within`：鼠标点击按钮后焦点停留不会让旧 Tooltip 常驻，
 * 也就不会与相邻按钮的 hover Tooltip 同时出现。需要常显时用 `open` 受控。
 */
export function Tooltip({
  label,
  children,
  side = "bottom",
  align = "center",
  open,
  className,
}: TooltipProps) {
  const [hovered, setHovered] = useState(false);
  const visible = open ?? hovered;

  return (
    <span
      className={className ? `${styles.wrap} ${className}` : styles.wrap}
      data-tip={label}
      data-side={side}
      data-align={align}
      data-visible={visible || undefined}
      onPointerEnter={() => setHovered(true)}
      onPointerLeave={() => setHovered(false)}
      onPointerDown={() => setHovered(false)}
    >
      {children}
      {visible && (
        <span className={styles.tip} role="tooltip">
          {label}
        </span>
      )}
    </span>
  );
}
