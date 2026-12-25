import {
  Coins,
  Cpu,
  Monitor,
  Moon,
  Play,
  Plus,
  ScrollText,
  Settings,
  Server,
  Sun,
  TriangleAlert,
} from "lucide-react";

import type {
  Appearance,
  McpAccessMode,
  McpStatusDto,
  VideoMetaDto,
} from "../ipc/types";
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
  /** MCP 服务状态：仅 running / failed 时在顶栏展示轻量状态药丸。 */
  mcpStatus?: McpStatusDto | null;
  onOpenMcpSettings?: () => void;
  view: WorkbenchView;
  onViewChange: (view: WorkbenchView) => void;
}

const MCP_ACCESS_LABEL: Record<McpAccessMode, string> = {
  read_only: "仅只读",
  read_write: "可控制",
};

function isLoopbackAddress(address: string): boolean {
  const cleaned = address
    .trim()
    .replace(/^[a-z][a-z0-9+.-]*:\/\//i, "")
    .split("/")[0];
  if (!cleaned) return false;
  let host: string;
  if (cleaned.startsWith("[")) {
    const close = cleaned.indexOf("]");
    if (close <= 0) return false;
    host = cleaned.slice(1, close);
  } else if ((cleaned.match(/:/g) ?? []).length >= 2) {
    // 裸 IPv6：`::1` 可带端口（`::1:37421`），其余多冒号地址保留整段判定。
    const lastColon = cleaned.lastIndexOf(":");
    const suffix = cleaned.slice(lastColon + 1);
    const prefix = cleaned.slice(0, lastColon);
    host = cleaned === "::1" || (/^\d{1,5}$/.test(suffix) && prefix === "::1")
      ? "::1"
      : cleaned;
  } else {
    host = cleaned.split(":")[0];
  }
  return (
    host === "127.0.0.1" ||
    host === "localhost" ||
    host === "::1" ||
    host.startsWith("127.")
  );
}

function isMcpLocalOnly(status: McpStatusDto): boolean {
  const bindMode = status.effective_config?.bind_mode;
  if (bindMode) {
    if (bindMode.kind === "local_only") return true;
    return isLoopbackAddress(bindMode.ip);
  }
  if (status.effective_listen_addr) return isLoopbackAddress(status.effective_listen_addr);
  return true;
}

/** 顶栏 Tooltip 只展示脱敏后的错误摘要，避免误泄露 Token 等凭据。 */
function sanitizeMcpError(message: string | null | undefined): string {
  const raw = (message ?? "").trim();
  if (!raw) return "点击查看详情";
  const sanitized = raw
    .replace(/(Bearer\s+)[A-Za-z0-9._~+/=-]+/gi, "$1***")
    .replace(
      /(\b(?:token|secret|password|api[_-]?key)\b\s*(?:[=:]\s*)?)[A-Za-z0-9._~+/=-]{6,}/gi,
      "$1***",
    );
  return sanitized.length > 160 ? `${sanitized.slice(0, 157)}…` : sanitized;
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
  mcpStatus,
  onOpenMcpSettings,
  view,
  onViewChange,
}: TopBarProps) {
  const AppearanceIcon = appearance === "system" ? Monitor : appearance === "light" ? Sun : Moon;

  let mcpPill: { label: string; tooltip: string; failed: boolean } | null = null;
  if (mcpStatus?.state === "running") {
    const local = isMcpLocalOnly(mcpStatus);
    const accessMode = mcpStatus.effective_config?.access_mode ?? mcpStatus.access_mode;
    const listenAddr = mcpStatus.effective_listen_addr?.trim() || "未提供监听地址";
    mcpPill = {
      label: local ? "MCP · 本机" : "MCP · 远程",
      tooltip: `MCP 服务运行中 · 监听 ${listenAddr} · 权限：${MCP_ACCESS_LABEL[accessMode] ?? accessMode}`,
      failed: false,
    };
  } else if (mcpStatus?.state === "failed") {
    mcpPill = {
      label: "MCP · 异常",
      tooltip: `MCP 服务异常：${sanitizeMcpError(mcpStatus.last_error)}`,
      failed: true,
    };
  }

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

      {mcpPill && (
        <Tooltip label={mcpPill.tooltip} align="end" className={styles.mcpWrap}>
          <button
            type="button"
            className={`${styles.costPill} ${styles.mcpPill}${
              mcpPill.failed ? ` ${styles.mcpPillFailed}` : ""
            }`}
            aria-label={`${mcpPill.label}，打开 MCP 服务设置`}
            onClick={() => onOpenMcpSettings?.()}
          >
            {mcpPill.failed ? (
              <TriangleAlert size={12} aria-hidden="true" />
            ) : (
              <Server size={12} aria-hidden="true" />
            )}
            <span className={styles.costText}>{mcpPill.label}</span>
          </button>
        </Tooltip>
      )}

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
