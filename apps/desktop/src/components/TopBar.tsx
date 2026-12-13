import {
  Coins,
  Cpu,
  Monitor,
  Moon,
  Play,
  Plus,
  ScrollText,
  Settings,
  Sun,
} from "lucide-react";

import type { Appearance, VideoMetaDto } from "../ipc/types";
import { Button } from "./ui/Button";
import { Segmented } from "./ui/Segmented";
import { Tooltip } from "./ui/Tooltip";
import styles from "./TopBar.module.css";

/** 工作台视图：字幕提取（原有流程） / 字幕校对（3B 新增）。 */
export type WorkbenchView = "extract" | "proof";

export interface TopBarProps {
  appearance: Appearance;
  onCycleAppearance: () => void;
  onAdd: () => void;
  addDisabled?: boolean;
  addHint?: string;
  onOpenLogs: () => void;
  onOpenSettings: () => void;
  onStart: () => void;
  canStart: boolean;
  startHint?: string;
  starting?: boolean;
  selected?: VideoMetaDto;
  /** 环境/硬件检测：FFmpeg 是否就绪与最近一次检测结果。 */
  environmentReady?: boolean;
  environmentLabel?: string;
  environmentBusy?: boolean;
  onCheckEnvironment?: () => void;
  /** 当前集的预估成本药丸（如「本集预计约 50 批 · 约 ¥0.24」）。 */
  costLabel?: string;
  /** 预估依据说明，悬停药丸时展示。 */
  costDetail?: string;
  view: WorkbenchView;
  onViewChange: (view: WorkbenchView) => void;
}

function baseName(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

const APPEARANCE_LABEL: Record<Appearance, string> = {
  system: "跟随系统",
  light: "浅色",
  dark: "深色",
};

export function TopBar({
  appearance,
  onCycleAppearance,
  onAdd,
  addDisabled,
  addHint,
  onOpenLogs,
  onOpenSettings,
  onStart,
  canStart,
  startHint,
  starting,
  selected,
  environmentReady,
  environmentLabel,
  environmentBusy,
  onCheckEnvironment,
  costLabel,
  costDetail,
  view,
  onViewChange,
}: TopBarProps) {
  const AppearanceIcon = appearance === "system" ? Monitor : appearance === "light" ? Sun : Moon;

  return (
    <header className={styles.bar}>
      <img
        className={styles.brandIcon}
        src="/app-icon.svg"
        alt=""
        width={22}
        height={22}
        draggable={false}
      />
      <strong className={styles.brand}>OCR 字幕</strong>

      <div className={styles.viewSwitch}>
        <Segmented<WorkbenchView>
          label="切换工作台视图"
          value={view}
          onChange={onViewChange}
          options={[
            { value: "extract", label: "提取", title: "字幕提取 · Ctrl/⌘ + 1" },
            { value: "proof", label: "字幕校对", title: "字幕校对 · Ctrl/⌘ + 2" },
          ]}
        />
      </div>

      <Tooltip label={addHint ?? "添加视频 · Ctrl/⌘ + O"}>
        <Button
          size="sm"
          variant="secondary"
          icon={<Plus size={14} aria-hidden="true" />}
          onClick={onAdd}
          disabled={addDisabled}
        >
          添加视频
        </Button>
      </Tooltip>

      <span className={styles.video} title={selected?.path}>
        {selected ? baseName(selected.path) : "未选择"}
      </span>

      <Tooltip label={`外观：${APPEARANCE_LABEL[appearance]} · 点击切换`}>
        <Button
          size="sm"
          variant="ghost"
          iconOnly
          aria-label={`切换外观，当前${APPEARANCE_LABEL[appearance]}`}
          onClick={onCycleAppearance}
          icon={<AppearanceIcon size={15} aria-hidden="true" />}
        />
      </Tooltip>

      <span className={styles.spacer} />

      {/* 右上角三个图标：环境/硬件检测、日志、设置。靠右对齐，避免 Tooltip 被窗口右边界裁切。 */}
      <Tooltip label={environmentLabel ?? "环境/硬件检测"} align="end">
        <Button
          size="sm"
          variant="ghost"
          iconOnly
          aria-label="环境与硬件检测"
          className={
            environmentReady === undefined
              ? undefined
              : environmentReady
                ? styles.envOk
                : styles.envBad
          }
          loading={environmentBusy}
          disabled={!onCheckEnvironment || environmentBusy}
          onClick={onCheckEnvironment}
          icon={<Cpu size={15} aria-hidden="true" />}
        />
      </Tooltip>
      <Tooltip label="日志 · Ctrl/⌘ + L" align="end">
        <Button
          size="sm"
          variant="ghost"
          iconOnly
          aria-label="打开日志"
          onClick={onOpenLogs}
          icon={<ScrollText size={15} aria-hidden="true" />}
        />
      </Tooltip>
      <Tooltip label="设置 · Ctrl/⌘ + ," align="end">
        <Button
          size="sm"
          variant="ghost"
          iconOnly
          aria-label="打开设置"
          onClick={onOpenSettings}
          icon={<Settings size={15} aria-hidden="true" />}
        />
      </Tooltip>

      {costLabel && (
        <Tooltip label={costDetail ?? costLabel} align="end" className={styles.costWrap}>
          <span
            className={styles.costPill}
            role="note"
            aria-label={costDetail ?? costLabel}
            title={costDetail ?? costLabel}
          >
            <Coins size={12} aria-hidden="true" />
            <span className={styles.costText}>{costLabel}</span>
          </span>
        </Tooltip>
      )}

      <Tooltip
        label={canStart ? "开始提取 · Ctrl/⌘ + Enter" : (startHint ?? "无法开始提取")}
        align="end"
        className={styles.startWrap}
      >
        <Button
          variant="primary"
          size="sm"
          className={styles.startBtn}
          loading={starting}
          onClick={onStart}
          disabled={!canStart}
          icon={<Play size={13} aria-hidden="true" />}
        >
          开始提取
        </Button>
      </Tooltip>
    </header>
  );
}
