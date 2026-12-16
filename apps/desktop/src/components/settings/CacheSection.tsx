import { useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { FolderOpen, FolderSearch, RefreshCw, RotateCcw, Trash2 } from "lucide-react";

import {
  clearCompletedCache,
  isTauriRuntime,
  openCacheDir,
} from "../../ipc/commands";
import type { CacheDirInfoDto } from "../../ipc/types";
import { cacheModeLabel } from "../../lib/cache";
import { formatBytes } from "../../lib/format";
import { useSettings } from "../../store/useSettings";
import { toast } from "../../store/useToast";
import { Button } from "../ui/Button";
import { Switch } from "../ui/Switch";
import styles from "./settings.module.css";

export interface CacheSectionProps {
  info?: CacheDirInfoDto;
  loading: boolean;
  error?: string;
  onRefresh: () => void | Promise<void>;
}

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string };
  if (e?.hint) return `${e.message ?? "操作失败"}（${e.hint}）`;
  return String(e?.message ?? err);
}

/** 缓存目录管理：模式/占用、切换自定义目录、打开目录、清理已完成缓存与自动清理开关。 */
export function CacheSection({ info, loading, error, onRefresh }: CacheSectionProps) {
  const customDir = useSettings((s) => s.settings.custom_cache_dir);
  const autoClean = useSettings((s) => s.settings.auto_clean_frames);
  const setCustomCacheDir = useSettings((s) => s.setCustomCacheDir);
  const setAutoCleanFrames = useSettings((s) => s.setAutoCleanFrames);
  const save = useSettings((s) => s.save);
  const [confirmClear, setConfirmClear] = useState(false);
  const [clearing, setClearing] = useState(false);

  const chooseDir = async () => {
    if (!isTauriRuntime()) {
      toast.info("浏览器预览模式无法选择目录", "请通过 npm run tauri dev 启动桌面端");
      return;
    }
    try {
      const picked = await openDialog({
        title: "选择任务缓存目录",
        directory: true,
        multiple: false,
      });
      if (typeof picked !== "string") return;
      setCustomCacheDir(picked);
      await save();
      await onRefresh();
      toast.success("已切换缓存目录", picked);
    } catch (err) {
      toast.error("选择缓存目录失败", errorText(err));
    }
  };

  const restoreDefault = async () => {
    setCustomCacheDir(undefined);
    await save();
    await onRefresh();
    toast.info("已恢复默认缓存目录");
  };

  const openDir = async () => {
    try {
      await openCacheDir();
    } catch (err) {
      toast.error("无法打开缓存目录", errorText(err));
    }
  };

  const clearCompleted = async () => {
    if (clearing) return;
    setClearing(true);
    try {
      const result = await clearCompletedCache();
      await onRefresh();
      toast.success(
        `已清理 ${result.removed_count} 个已完成任务缓存`,
        `释放 ${formatBytes(result.freed_bytes)}`,
      );
    } catch (err) {
      toast.error("清理缓存失败", errorText(err));
    } finally {
      setClearing(false);
      setConfirmClear(false);
    }
  };

  return (
    <>
      <div className={styles.row}>
        <span className={styles.rowLabel}>当前缓存目录</span>
        <span className={styles.badge}>{cacheModeLabel(info)}</span>
        <Button
          size="sm"
          variant="ghost"
          iconOnly
          aria-label="刷新缓存目录信息"
          loading={loading}
          onClick={() => void onRefresh()}
          icon={<RefreshCw size={13} aria-hidden="true" />}
        />
      </div>

      <p className={styles.path} title={info?.path}>
        {info?.path ?? (error ? "读取失败" : loading ? "读取中…" : "—")}
      </p>

      {info && !error && (
        <p className={styles.note}>
          {info.task_count} 个任务目录 · 占用 {formatBytes(info.size_bytes)}
        </p>
      )}
      {error && <p className={styles.errorText}>读取缓存信息失败：{error}</p>}

      <div className={styles.buttonRow}>
        <Button size="sm" variant="secondary" icon={<FolderSearch size={13} />} onClick={() => void chooseDir()}>
          选择目录…
        </Button>
        <Button
          size="sm"
          variant="ghost"
          icon={<RotateCcw size={13} />}
          disabled={!customDir}
          onClick={() => void restoreDefault()}
        >
          恢复默认
        </Button>
        <Button
          size="sm"
          variant="ghost"
          icon={<FolderOpen size={13} />}
          disabled={!info}
          onClick={() => void openDir()}
        >
          打开目录
        </Button>
        <Button
          size="sm"
          variant="ghost"
          icon={<Trash2 size={13} />}
          disabled={!info || info.task_count === 0 || clearing}
          onClick={() => setConfirmClear(true)}
        >
          清理已完成缓存
        </Button>
      </div>

      {confirmClear && info && info.task_count > 0 && (
        <div className={styles.confirmBox} role="region" aria-label="确认清理已完成缓存">
          <p className={styles.confirmText}>
            确定清理已完成任务的中间缓存帧与记录吗？后端会自动保留任务目录内导出的{" "}
            <code>.srt/.ass/.vtt</code> 字幕文件，但缓存清理本身不可逆。
          </p>
          <div className={styles.confirmActions}>
            <Button
              size="sm"
              variant="ghost"
              disabled={clearing}
              onClick={() => setConfirmClear(false)}
            >
              取消
            </Button>
            <Button
              size="sm"
              variant="danger"
              loading={clearing}
              onClick={() => void clearCompleted()}
            >
              确认清理
            </Button>
          </div>
        </div>
      )}

      <p className={styles.note}>
        便携模式在应用目录旁保存任务；自定义目录适合把缓存放到空间更大的磁盘。
      </p>

      <div className={styles.divider} />

      <div className={styles.row}>
        <span className={styles.rowLabel}>
          完成后自动清理关键帧图片
          <span className={styles.rowHint}> · 保留记录，仅删除 frames/</span>
        </span>
        <Switch
          label="完成后自动清理关键帧图片"
          checked={autoClean}
          onChange={setAutoCleanFrames}
        />
      </div>
      <p className={styles.note}>任务完全成功后删除关键帧图片，字幕结果与 manifest 仍保留，便于节省空间。</p>
    </>
  );
}
