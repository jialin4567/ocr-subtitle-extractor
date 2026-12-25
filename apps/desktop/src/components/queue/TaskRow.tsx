import {
  Ban,
  Check,
  Clipboard,
  Clock,
  FolderOpen,
  Loader2,
  Pause,
  PauseCircle,
  Play,
  RotateCcw,
  ScanLine,
  ScrollText,
  SpellCheck,
  Trash2,
  TriangleAlert,
  XCircle,
} from "lucide-react";

import * as ipc from "../../ipc/commands";
import type { TaskDto, TaskStatus } from "../../ipc/types";
import {
  calculateActualCost,
  computeActualUsage,
  formatActualUsage,
  formatMoney,
  missingPriceHint,
  resolvePricing,
} from "../../lib/cost";
import { formatTokens } from "../../lib/format";
import { copyText } from "../../lib/clipboard";
import { hasSubtitleOutput } from "../../lib/proof";
import { useSettings } from "../../store/useSettings";
import { toast } from "../../store/useToast";
import { AspectBadge } from "./AspectBadge";
import { ProgressBar } from "./ProgressBar";
import styles from "./TaskRow.module.css";

export interface TaskRowProps {
  task: TaskDto;
  selected?: boolean;
  aspectDeviation?: number;
  onSelect?: (task: TaskDto) => void;
  onPause?: (taskId: string) => void;
  onResume?: (taskId: string) => void;
  onRemove?: (task: TaskDto) => void;
  onOpenOutput?: (taskId: string) => void;
  onOpenTaskDir?: (taskId: string) => void;
  onReveal?: (taskId: string) => void;
  /** 加载该任务的 SRT 并切到字幕校对视图。 */
  onProofread?: (task: TaskDto) => void;
  /** 加载该任务的 SRT 到右侧识别结果并跳帧对照。 */
  onCompare?: (task: TaskDto) => void;
  onShowAspect?: () => void;
  onOpenLogs?: () => void;
}

type Tone = "muted" | "active" | "warn" | "ok" | "danger";

interface StatusMeta {
  label: string;
  tone: Tone;
  Icon: typeof Clock;
  spin?: boolean;
}

export const STATUS_META: Record<TaskStatus, StatusMeta> = {
  waiting: { label: "等待", tone: "muted", Icon: Clock },
  probing: { label: "读取信息", tone: "active", Icon: Loader2, spin: true },
  extracting: { label: "抽帧中", tone: "active", Icon: Loader2, spin: true },
  recognizing: { label: "识别中", tone: "active", Icon: Loader2, spin: true },
  paused: { label: "已暂停", tone: "warn", Icon: PauseCircle },
  partial: { label: "部分失败", tone: "warn", Icon: TriangleAlert },
  done: { label: "完成", tone: "ok", Icon: Check },
  error: { label: "失败", tone: "danger", Icon: XCircle },
  cancelled: { label: "已取消", tone: "muted", Icon: Ban },
};

export function isRunning(status: TaskStatus): boolean {
  return status === "probing" || status === "extracting" || status === "recognizing";
}

export function isResumable(status: TaskStatus): boolean {
  return status === "paused" || status === "partial" || status === "error";
}

export function TaskRow({
  task,
  selected,
  aspectDeviation,
  onSelect,
  onPause,
  onResume,
  onRemove,
  onOpenOutput,
  onOpenTaskDir,
  onReveal,
  onProofread,
  onCompare,
  onShowAspect,
  onOpenLogs,
}: TaskRowProps) {
  const running = isRunning(task.status);
  const cancelling = Boolean(task.cancelling);
  const meta: StatusMeta =
    running && cancelling
      ? { label: "停止中…", tone: "warn", Icon: Loader2, spin: true }
      : STATUS_META[task.status];
  const Icon = meta.Icon;
  const {
    batches_done,
    batches_total,
    frames_extracted,
    frames_kept,
    tokens,
    resumed_from,
    failed_batches,
    failed_batch_indices,
    model,
    decoder,
    prompt_tokens,
    completion_tokens,
  } = task.progress;
  const indeterminate = task.status === "extracting" || (running && batches_total === 0);
  const resumed = (resumed_from ?? 0) > 0 && task.status !== "done";
  // 抽帧阶段 frames_kept 仍为 0 时，先用已抽帧数，避免状态卡看起来没动静。
  const sampledFrames = frames_kept > 0 ? frames_kept : frames_extracted;
  // 旧任务或事件缺省时回退到 DTO 的 batch_errors，避免部分失败没有橙色段。
  const failedBatches =
    failed_batches && failed_batches > 0 ? failed_batches : (task.batch_errors ?? 0);
  const failedIndices = failed_batch_indices ?? [];
  const settings = useSettings((s) => s.settings);
  const pricing = resolvePricing(settings);
  const settingsModel = settings.api.model;
  const modelName = model ?? settingsModel;
  const spentTokens = (prompt_tokens ?? 0) + (completion_tokens ?? 0) || tokens;
  // 已完成任务展示最终实耗（批数 / Token / 实际费用），运行中仍显示实时估算。
  const actualUsage =
    task.status === "done" ? computeActualUsage(task.progress, pricing) : undefined;
  const actualUsageLabel =
    actualUsage && (actualUsage.batches > 0 || actualUsage.tokens > 0)
      ? formatActualUsage(actualUsage)
      : undefined;
  const actualCostResult =
    task.status !== "done" && spentTokens > 0
      ? calculateActualCost(prompt_tokens, completion_tokens, tokens, pricing)
      : undefined;
  const actualCost = actualCostResult?.cost;
  const actualCostHint = missingPriceHint(actualCostResult?.missingPriceSide);
  const estimatedCost =
    actualCost !== undefined ? formatMoney(actualCost, pricing.currency) : undefined;
  const actualUsageHint = missingPriceHint(actualUsage?.missingPriceSide);

  const copySrt = async () => {
    try {
      const text = await ipc.readOutput({ task_id: task.task_id });
      if (await copyText(text)) toast.success("已复制 SRT 内容");
      else toast.error("复制失败", "请打开字幕文件手动复制");
    } catch (err) {
      toast.error("读取字幕失败", String((err as { message?: string })?.message ?? err));
    }
  };

  return (
    <li
      className={styles.row}
      data-selected={selected || undefined}
      data-tone={meta.tone}
      onClick={() => onSelect?.(task)}
    >
      <div className={styles.head}>
        <span className={styles.status}>
          <Icon
            size={13}
            className={meta.spin ? styles.spin : undefined}
            aria-hidden="true"
          />
          <span>{meta.label}</span>
        </span>
        {aspectDeviation !== undefined && (
          <AspectBadge deviation={aspectDeviation} onClick={onShowAspect} />
        )}
        <span className={styles.name} title={task.path}>
          {task.name}
        </span>
        <span className={styles.id} title={task.task_dir}>
          {task.task_id.split("-").pop()}
        </span>
      </div>

      <ProgressBar
        done={batches_done}
        total={batches_total}
        indeterminate={indeterminate}
        failedIndices={failedIndices}
        failedBatches={failedBatches}
        label={`${task.name} 进度`}
      />

      <div className={styles.meta}>
        <span>已采样 {sampledFrames} 帧</span>
        {task.status !== "done" && (
          <>
            <span>
              批次 {batches_done} / {batches_total || "—"}
            </span>
            <span>本次 Token {formatTokens(tokens)}</span>
          </>
        )}
        {modelName && (
          <span className={styles.model} title={`模型：${modelName}`}>
            {modelName}
          </span>
        )}
        {decoder && (
          <span className={styles.decoder} title={`解码器：${decoder}`}>
            {decoder}
          </span>
        )}
        {task.pgs_subtitle_index !== undefined && (
          <span
            className={styles.pgs}
            title={`内封 PGS 字幕轨 #${task.pgs_subtitle_index} 直出 OCR（无需框选 ROI）`}
          >
            PGS 轨 #{task.pgs_subtitle_index}
          </span>
        )}
        {estimatedCost !== undefined && (
          <span
            className={styles.cost}
            title={
              `${
                task.status === "done"
                  ? "按当前单价与本次 Token 估算（未绑定历史计价快照）"
                  : "按当前单价与已消耗 Token 估算"
              }${actualCostHint ? `（${actualCostHint}）` : ""}`
            }
          >
            约 {estimatedCost}
            {actualCostHint ? `（${actualCostHint}）` : ""}
          </span>
        )}
        {resumed && <span className={styles.resumed}>已从第 {resumed_from} 批续接</span>}
      </div>

      {actualUsageLabel && (
        <p
          className={styles.actualUsage}
          data-testid="actual-usage"
          title={`${actualUsage?.frames ? `保留 ${actualUsage.frames} 帧 · ` : ""}${
            actualUsage?.model ? `模型 ${actualUsage.model} · ` : ""
          }按当前单价与本次 Token 计算实际费用${actualUsageHint ? `（${actualUsageHint}）` : ""}`}
        >
          {actualUsageLabel}
        </p>
      )}

      {task.status === "partial" && (
        <p className={styles.warnLine}>
          失败 {task.failed_rows ?? 0} 行
          {failedBatches > 0 ? ` · ${failedBatches} 批` : ""}，可继续补齐
        </p>
      )}

      {task.status === "error" && task.error && (
        <p className={styles.errorLine} title={task.error.message}>
          <span className={styles.errorText}>{task.error.message}</span>
          {onOpenLogs && (
            <button type="button" className={styles.link} onClick={onOpenLogs}>
              详情
            </button>
          )}
        </p>
      )}

      {task.status === "cancelled" && (
        <p className={styles.cancelLine}>
          <span className={styles.cancelText}>任务已取消，已保留本地产物供诊断</span>
          {onOpenLogs && (
            <button type="button" className={styles.link} onClick={onOpenLogs}>
              详情
            </button>
          )}
        </p>
      )}

      <div className={styles.actions} onClick={(event) => event.stopPropagation()}>
        {running && (
          <button
            type="button"
            className={styles.action}
            disabled={cancelling}
            onClick={() => {
              if (!cancelling) onPause?.(task.task_id);
            }}
          >
            <Pause size={12} aria-hidden="true" /> 暂停
          </button>
        )}
        {isResumable(task.status) && (
          <button
            type="button"
            className={
              task.status === "partial"
                ? `${styles.action} ${styles.resumePrimary}`
                : styles.action
            }
            disabled={cancelling}
            onClick={() => {
              if (!cancelling) onResume?.(task.task_id);
            }}
          >
            {task.status === "error" ? (
              <RotateCcw size={12} aria-hidden="true" />
            ) : (
              <Play size={12} aria-hidden="true" />
            )}
            {task.status === "partial" ? "继续补齐" : "继续"}
          </button>
        )}
        {task.status === "done" && task.srt_path && (
          <>
            <button
              type="button"
              className={styles.action}
              onClick={() => onOpenOutput?.(task.task_id)}
            >
              <ScrollText size={12} aria-hidden="true" /> 打开 SRT
            </button>
            <button type="button" className={styles.action} onClick={() => void copySrt()}>
              <Clipboard size={12} aria-hidden="true" /> 复制
            </button>
            <button
              type="button"
              className={styles.action}
              onClick={() => onReveal?.(task.task_id)}
            >
              <FolderOpen size={12} aria-hidden="true" /> 文件夹
            </button>
          </>
        )}
        {task.status === "cancelled" && (
          <button
            type="button"
            className={styles.action}
            onClick={() => onOpenTaskDir?.(task.task_id)}
          >
            <FolderOpen size={12} aria-hidden="true" /> 打开目录
          </button>
        )}
        {hasSubtitleOutput(task) && (
          <>
            {onCompare && (
              <button
                type="button"
                className={styles.action}
                onClick={() => onCompare(task)}
              >
                <ScanLine size={12} aria-hidden="true" /> 对照
              </button>
            )}
            <button
              type="button"
              className={styles.action}
              onClick={() => onProofread?.(task)}
            >
              <SpellCheck size={12} aria-hidden="true" /> 校对
            </button>
          </>
        )}
        <span className={styles.spacer} />
        <button
          type="button"
          className={styles.iconAction}
          aria-label={`移除 ${task.name}`}
          title="从队列移除"
          onClick={() => onRemove?.(task)}
        >
          <Trash2 size={13} aria-hidden="true" />
        </button>
      </div>
    </li>
  );
}
