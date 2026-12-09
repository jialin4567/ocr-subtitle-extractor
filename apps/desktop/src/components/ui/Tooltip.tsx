import type { ReactNode } from "react";

import styles from "./Tooltip.module.css";

export interface TooltipProps {
  label: string;
  children: ReactNode;
  side?: "top" | "bottom";
}

/** 轻量 Tooltip：hover 与键盘聚焦都会显示，文本通过 data-tip 提供。 */
export function Tooltip({ label, children, side = "bottom" }: TooltipProps) {
  return (
    <span className={styles.wrap} data-tip={label} data-side={side}>
      {children}
    </span>
  );
}
