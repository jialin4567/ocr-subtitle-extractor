import { TriangleAlert } from "lucide-react";

import styles from "./AspectBadge.module.css";

export interface AspectBadgeProps {
  deviation: number;
  onClick?: () => void;
}

/** 宽高比偏差徽标：只提示，不打断导入与开始提取。 */
export function AspectBadge({ deviation, onClick }: AspectBadgeProps) {
  return (
    <button
      type="button"
      className={styles.badge}
      onClick={(event) => {
        event.stopPropagation();
        onClick?.();
      }}
      aria-label={`宽高比与基准相差 ${deviation.toFixed(1)}%，查看明细`}
      title={`宽高比与基准视频相差 ${deviation.toFixed(1)}%`}
    >
      <TriangleAlert size={11} aria-hidden="true" />
      <span>{deviation.toFixed(1)}%</span>
    </button>
  );
}
