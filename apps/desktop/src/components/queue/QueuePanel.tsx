import { useEffect, useMemo, useState } from "react";
import { ChevronDown, Eraser, ListChecks, X } from "lucide-react";

import type { TaskDto, VideoMetaDto } from "../../ipc/types";
import { isEditableTarget } from "../../hooks/useHotkeys";
import { firstWaitingTask, hasRunningTask } from "../../lib/queue";
import { useProject } from "../../store/useProject";
import { useQueue } from "../../store/useQueue";
import { toast } from "../../store/useToast";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { Switch } from "../ui/Switch";
import { AspectDialog } from "./AspectDialog";
import { TaskRow, isResumable } from "./TaskRow";
import styles from "./QueuePanel.module.css";

export interface QueuePanelProps {
  onSelectTask: (task: TaskDto) => void;
  onSelectVideo: (path: string) => void;
  onOpenLogs: () => void;
  /** 加载任务 SRT 并切到字幕校对视图。 */
  onProofread?: (task: TaskDto) => void;
}

function baseName(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

/** 队列面板：宽屏右侧，≤900px 折叠为底部面板。 */
export function QueuePanel({
  onSelectTask,
  onSelectVideo,
  onOpenLogs,
  onProofread,
}: QueuePanelProps) {
  const tasks = useQueue((s) => s.tasks);
  const selectedId = useQueue((s) => s.selectedId);
  const select = useQueue((s) => s.select);
  const pause = useQueue((s) => s.pause);
  const resume = useQueue((s) => s.resume);
  const remove = useQueue((s) => s.remove);
  const openOutput = useQueue((s) => s.openOutput);
  const revealOutput = useQueue((s) => s.revealOutput);
  const dismissCompleted = useQueue((s) => s.dismissCompleted);
  const error = useQueue((s) => s.error);
  const clearError = useQueue((s) => s.clearError);

  const videos = useProject((s) => s.videos);
  const currentVideo = useProject((s) => s.video);
  const removeVideos = useProject((s) => s.removeVideos);
  const aspectWarnings = useProject((s) => s.aspectWarnings);

  const [collapsed, setCollapsed] = useState(false);
  const [removeTarget, setRemoveTarget] = useState<TaskDto | null>(null);
  const [deleteDir, setDeleteDir] = useState(false);
  const [aspectOpen, setAspectOpen] = useState(false);

  const warningMap = useMemo(() => {
    const map = new Map<string, number>();
    for (const item of aspectWarnings) map.set(item.path, item.deviation_percent);
    return map;
  }, [aspectWarnings]);

  const pendingVideos = useMemo(() => {
    const started = new Set(tasks.map((t) => t.path));
    return videos.filter((v) => !started.has(v.path));
  }, [tasks, videos]);

  // 当前预览视频若仍在「待开始」中，Delete / Backspace 直接移除。
  const selectedPendingPath = useMemo(() => {
    if (!currentVideo) return undefined;
    return pendingVideos.some((v) => v.path === currentVideo.path)
      ? currentVideo.path
      : undefined;
  }, [currentVideo, pendingVideos]);

  useEffect(() => {
    if (!selectedPendingPath) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented) return;
      if (event.ctrlKey || event.metaKey || event.altKey) return;
      if (event.key !== "Delete" && event.key !== "Backspace") return;
      // 输入框内保留原生删除行为，不拦截正常打字。
      if (isEditableTarget(event.target)) return;
      event.preventDefault();
      void removeVideos([selectedPendingPath]);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [selectedPendingPath, removeVideos]);

  const completed = tasks.filter((t) => t.status === "done").length;
  const waitingNext = firstWaitingTask(tasks);
  const running = hasRunningTask(tasks);
  const failedAspect = aspectWarnings.filter((w) => w.deviation_percent > 5);

  useEffect(() => {
    if (!error) return;
    toast.error("队列操作失败", error);
    clearError();
  }, [error, clearError]);

  const requestRemove = (task: TaskDto) => {
    if (task.resumable || isResumable(task.status)) {
      setDeleteDir(false);
      setRemoveTarget(task);
      return;
    }
    void remove(task.task_id, false);
  };

  const confirmRemove = async () => {
    if (!removeTarget) return;
    const target = removeTarget;
    setRemoveTarget(null);
    await remove(target.task_id, deleteDir);
    toast.success(deleteDir ? "任务与断点目录已删除" : "已从队列移除，断点仍保留");
  };

  return (
    <aside className={styles.panel} aria-label="任务队列" data-collapsed={collapsed || undefined}>
      <div className={styles.head}>
        <ListChecks size={14} aria-hidden="true" />
        <strong className={styles.title}>任务队列</strong>
        <span className={styles.count}>{tasks.length}</span>
        <span className={styles.spacer} />
        {completed > 0 && (
          <button
            type="button"
            className={styles.headAction}
            onClick={() => dismissCompleted()}
            title="清理已完成任务（保留文件与任务目录）"
          >
            <Eraser size={13} aria-hidden="true" /> 清理已完成
          </button>
        )}
        <button
          type="button"
          className={styles.collapse}
          aria-label={collapsed ? "展开任务队列" : "折叠任务队列"}
          aria-expanded={!collapsed}
          onClick={() => setCollapsed((v) => !v)}
        >
          <ChevronDown
            size={14}
            className={collapsed ? styles.chev : undefined}
            aria-hidden="true"
          />
        </button>
      </div>

      <div className={styles.body}>
        {failedAspect.length > 0 && (
          <button type="button" className={styles.aspectTip} onClick={() => setAspectOpen(true)}>
            {failedAspect.length} 个视频宽高比偏差 &gt;5%，点击查看
          </button>
        )}

        {pendingVideos.length > 0 && (
          <section className={styles.pending} aria-label="待开始视频">
            <div className={styles.pendingHead}>
              <span className={styles.pendingTitle}>待开始</span>
              <span className={styles.pendingCount}>{pendingVideos.length}</span>
              <span className={styles.spacer} />
              <button
                type="button"
                className={styles.headAction}
                onClick={() => void removeVideos(pendingVideos.map((v) => v.path))}
                title="清空所有待开始视频"
              >
                清空
              </button>
            </div>
            <ul className={styles.pendingList}>
              {pendingVideos.map((video: VideoMetaDto) => (
                <li key={video.path} className={styles.pendingRow}>
                  <button
                    type="button"
                    className={styles.pendingItem}
                    data-active={selectedPendingPath === video.path || undefined}
                    title={video.path}
                    onClick={() => onSelectVideo(video.path)}
                  >
                    <span className={styles.pendingName}>{baseName(video.path)}</span>
                    <span className={styles.pendingMeta}>
                      {video.width}×{video.height}
                    </span>
                  </button>
                  <button
                    type="button"
                    className={styles.pendingRemove}
                    aria-label={`移除待开始 ${baseName(video.path)}`}
                    title="移除该待开始视频"
                    onClick={(event) => {
                      event.stopPropagation();
                      void removeVideos([video.path]);
                    }}
                  >
                    <X size={12} aria-hidden="true" />
                  </button>
                </li>
              ))}
            </ul>
          </section>
        )}

        {waitingNext && running && (
          <p className={styles.queueHint}>当前完成后将自动开始：{waitingNext.name}</p>
        )}

        {tasks.length === 0 ? (
          <p className={styles.empty}>还没有任务</p>
        ) : (
          <ul className={styles.list}>
            {tasks.map((task) => (
              <TaskRow
                key={task.task_id}
                task={task}
                selected={task.task_id === selectedId}
                aspectDeviation={warningMap.get(task.path)}
                onSelect={(next) => {
                  select(next.task_id);
                  onSelectTask(next);
                }}
                onPause={(id) => void pause(id)}
                onResume={(id) => void resume(id)}
                onRemove={requestRemove}
                onOpenOutput={(id) => void openOutput(id)}
                onReveal={(id) => void revealOutput(id)}
                onProofread={onProofread}
                onShowAspect={() => setAspectOpen(true)}
                onOpenLogs={onOpenLogs}
              />
            ))}
          </ul>
        )}
      </div>

      <Dialog
        open={removeTarget !== null}
        onClose={() => setRemoveTarget(null)}
        title="移除任务"
        footer={
          <>
            <Button variant="ghost" size="sm" onClick={() => setRemoveTarget(null)}>
              取消
            </Button>
            <Button variant="danger" size="sm" onClick={() => void confirmRemove()}>
              移除
            </Button>
          </>
        }
      >
        <p className={styles.confirmText}>
          确定从队列移除「{removeTarget?.name}」？
        </p>
        <label className={styles.confirmCheck}>
          <Switch
            label="同时删除任务目录"
            checked={deleteDir}
            onChange={setDeleteDir}
          />
          <span>同时删除任务目录（断点进度不可恢复）</span>
        </label>
      </Dialog>

      <AspectDialog
        open={aspectOpen}
        warnings={aspectWarnings}
        onClose={() => setAspectOpen(false)}
      />
    </aside>
  );
}
