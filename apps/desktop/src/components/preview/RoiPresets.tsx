import type { RoiDto } from "../../ipc/types";
import { Button } from "../ui/Button";
import styles from "./RoiPresets.module.css";

const PRESETS: { label: string; roi: RoiDto }[] = [
  { label: "底部双语区", roi: { x: 0.05, y: 0.78, w: 0.9, h: 0.18 } },
  { label: "底部单行", roi: { x: 0.1, y: 0.86, w: 0.8, h: 0.1 } },
];

export interface RoiPresetsProps {
  roi: RoiDto;
  onChange: (roi: RoiDto) => void;
  /** 「重置」：一键清空全部字幕框；未提供时退回仅清空当前框 ROI。 */
  onReset?: () => void;
}

export function RoiPresets({ roi, onChange, onReset }: RoiPresetsProps) {
  const same = (a: RoiDto, b: RoiDto) =>
    Math.abs(a.x - b.x) < 0.001 &&
    Math.abs(a.y - b.y) < 0.001 &&
    Math.abs(a.w - b.w) < 0.001 &&
    Math.abs(a.h - b.h) < 0.001;

  return (
    <div className={styles.presets}>
      {PRESETS.map((preset) => (
        <Button
          key={preset.label}
          size="sm"
          variant={same(roi, preset.roi) ? "secondary" : "ghost"}
          aria-pressed={same(roi, preset.roi)}
          onClick={() => onChange(preset.roi)}
        >
          {preset.label}
        </Button>
      ))}
      <Button
        size="sm"
        variant="ghost"
        onClick={() => (onReset ? onReset() : onChange({ x: 0, y: 0, w: 0, h: 0 }))}
      >
        重置
      </Button>
    </div>
  );
}
