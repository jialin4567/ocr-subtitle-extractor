import { useCallback, useEffect, useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";

import { EmptyDropzone } from "./components/EmptyDropzone";
import { FfmpegBanner } from "./components/FfmpegBanner";
import { TopBar } from "./components/TopBar";
import { PreviewCanvas } from "./components/preview/PreviewCanvas";
import { RoiPresets } from "./components/preview/RoiPresets";
import { Timeline } from "./components/preview/Timeline";
import { VideoInfoBar } from "./components/preview/VideoInfoBar";
import { SettingsDrawer } from "./components/settings/SettingsDrawer";
import { ToastViewport } from "./components/ui/Toast";
import { isTauriRuntime } from "./ipc/commands";
import { subscribeTaskEvents } from "./ipc/events";
import type { Appearance } from "./ipc/types";
import { formatRoi, hasRoi } from "./lib/roi";
import { firstMissingApiField, validateRun } from "./lib/settings";
import { useLog } from "./store/useLog";
import { useProject } from "./store/useProject";
import { useQueue } from "./store/useQueue";
import { useSettings } from "./store/useSettings";
import { toast } from "./store/useToast";
import styles from "./App.module.css";

const VIDEO_EXTENSIONS = ["mkv", "mp4", "mov", "avi", "webm", "flv", "ts", "m4v"];

type FocusField = "base_url" | "model" | "api_key";

function baseName(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

export default function App() {
  const settings = useSettings((s) => s.settings);
  const loadSettings = useSettings((s) => s.load);
  const saveSettings = useSettings((s) => s.save);
  const setAppearance = useSettings((s) => s.setAppearance);

  const detect = useProject((s) => s.detect);
  const ffmpeg = useProject((s) => s.ffmpeg);
  const videos = useProject((s) => s.videos);
  const video = useProject((s) => s.video);
  const preview = useProject((s) => s.preview);
  const previewLoading = useProject((s) => s.previewLoading);
  const previewError = useProject((s) => s.previewError);
  const importing = useProject((s) => s.importing);
  const roi = useProject((s) => s.roi);
  const timeMs = useProject((s) => s.timeMs);
  const setRoi = useProject((s) => s.setRoi);
  const addVideos = useProject((s) => s.addVideos);
  const selectVideo = useProject((s) => s.selectVideo);
  const seek = useProject((s) => s.seek);
  const retryPreview = useProject((s) => s.retryPreview);

  const startQueue = useQueue((s) => s.start);
  const busy = useQueue((s) => s.busy);
  const loadTasks = useQueue((s) => s.loadTasks);
  const refreshResumables = useQueue((s) => s.refreshResumables);
  const patchProgress = useQueue((s) => s.patchProgress);
  const setStatus = useQueue((s) => s.setStatus);
  const appendLog = useLog((s) => s.append);
  const loadLogs = useLog((s) => s.load);

  const [settingsOpen, setSettingsOpen] = useState(false);
  const [focusField, setFocusField] = useState<FocusField | undefined>();
  const [starting, setStarting] = useState(false);

  useEffect(() => {
    void (async () => {
      // 先读设置，再用已保存的手动 FFmpeg 路径做首次检测。
      await loadSettings();
      const saved = useSettings.getState().settings;
      await detect({ ffmpeg_path: saved.ffmpeg_path, ffprobe_path: saved.ffprobe_path });
    })();
    void loadTasks();
    void refreshResumables();
    void loadLogs();
  }, [loadSettings, detect, loadTasks, refreshResumables, loadLogs]);

  useEffect(() => {
    let unlisten: (() => void) | undefined;
    void subscribeTaskEvents({
      onProgress: (p) => {
        patchProgress(p.task_id, {
          frames_extracted: p.frames_extracted,
          frames_kept: p.frames_kept,
          batches_done: p.batches_done,
          batches_total: p.batches_total,
          tokens: p.tokens,
        });
      },
      onState: (s) => setStatus(s.task_id, s.status),
      onLog: appendLog,
    }).then((off) => {
      unlisten = off;
    });
    return () => unlisten?.();
  }, [patchProgress, setStatus, appendLog]);

  useEffect(() => {
    const root = document.documentElement;
    if (settings.appearance === "system") delete root.dataset.theme;
    else root.dataset.theme = settings.appearance;
  }, [settings.appearance]);

  const ffmpegReady = Boolean(ffmpeg?.ok);
  const roiReady = hasRoi(roi);

  const handlePaths = useCallback(
    async (paths: string[]) => {
      if (paths.length === 0) return;
      const result = await addVideos(paths);
      if (result.failed.length > 0) {
        toast.error(
          `${result.failed.length} 个文件无法读取`,
          result.failed.map((f) => `${baseName(f.path)}：${f.message}`).join("\n"),
        );
      }
      if (result.added.length > 0) toast.success(`已导入 ${result.added.length} 个视频`);
    },
    [addVideos],
  );

  const handleDropPaths = useCallback(
    (paths: string[]) => {
      void handlePaths(paths);
    },
    [handlePaths],
  );

  const browseVideos = useCallback(async () => {
    if (!ffmpegReady) {
      toast.error("请先安装或指定 FFmpeg", "导入视频需要 ffprobe 读取媒体信息");
      return;
    }
    if (!isTauriRuntime()) {
      toast.info("浏览器预览模式无法选择本地文件", "请通过 npm run tauri dev 启动桌面端");
      return;
    }
    try {
      const picked = await openDialog({
        title: "添加视频（可多选）",
        multiple: true,
        directory: false,
        filters: [{ name: "视频文件", extensions: VIDEO_EXTENSIONS }],
      });
      if (!picked) return;
      const paths = Array.isArray(picked) ? picked : [picked];
      await handlePaths(paths);
    } catch (err) {
      toast.error("打开文件选择器失败", String((err as Error)?.message ?? err));
    }
  }, [ffmpegReady, handlePaths]);

  const cycleAppearance = () => {
    const next: Appearance =
      settings.appearance === "system" ? "light" : settings.appearance === "light" ? "dark" : "system";
    setAppearance(next);
    void saveSettings({ ...settings, appearance: next });
  };

  const startHint = !ffmpegReady
    ? "请先安装或指定 FFmpeg"
    : videos.length === 0
      ? "请先添加视频"
      : !roiReady
        ? "请先框选字幕区域"
        : undefined;

  const start = useCallback(async () => {
    if (!ffmpegReady || videos.length === 0 || !roiReady) {
      toast.error("还缺少开始条件", startHint);
      return;
    }
    const missing = firstMissingApiField(settings.api);
    if (missing) {
      setFocusField(missing);
      setSettingsOpen(true);
      toast.error("API 配置不完整", "请补全 Base URL、模型名与 API Key");
      return;
    }
    const runErrors = validateRun(settings.run);
    if (Object.keys(runErrors).length > 0) {
      setSettingsOpen(true);
      toast.error("高级参数不合法", Object.values(runErrors).join("；"));
      return;
    }
    setStarting(true);
    await startQueue(
      videos.map((v) => v.path),
      roi,
      settings.run,
      settings.export,
    );
    setStarting(false);
    const error = useQueue.getState().error;
    if (error) toast.error("开始提取失败", error);
    else toast.success(`已加入队列：${videos.length} 个视频`);
  }, [ffmpegReady, roi, roiReady, settings.api, settings.export, settings.run, startHint, startQueue, videos]);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      const target = event.target as HTMLElement | null;
      if (target && (target.tagName === "INPUT" || target.tagName === "SELECT" || target.tagName === "TEXTAREA" || target.isContentEditable)) {
        return;
      }
      const mod = event.metaKey || event.ctrlKey;
      if (mod && event.key.toLowerCase() === "o") {
        event.preventDefault();
        void browseVideos();
      } else if (mod && event.key === ",") {
        event.preventDefault();
        setFocusField(undefined);
        setSettingsOpen(true);
      } else if (mod && event.key.toLowerCase() === "l") {
        event.preventDefault();
        toast.info("日志抽屉将在下一步接入");
      } else if (mod && event.key === "Enter") {
        event.preventDefault();
        void start();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [browseVideos, start]);

  return (
    <div className={styles.app}>
      <TopBar
        appearance={settings.appearance}
        onCycleAppearance={cycleAppearance}
        onAdd={() => void browseVideos()}
        addDisabled={!ffmpegReady || importing}
        addHint={!ffmpegReady ? "请先安装或指定 FFmpeg" : "导入视频 · Ctrl/⌘ + O"}
        onOpenLogs={() => toast.info("日志抽屉将在下一步接入")}
        onOpenSettings={() => {
          setFocusField(undefined);
          setSettingsOpen(true);
        }}
        onStart={() => void start()}
        canStart={ffmpegReady && videos.length > 0 && roiReady && !starting && !busy}
        startHint={startHint}
        starting={starting}
        selected={video}
      />

      <FfmpegBanner />

      <div className={styles.body}>
        <main className={styles.workspace}>
          {video ? (
            <>
              <PreviewCanvas
                preview={preview}
                video={video}
                loading={previewLoading}
                error={previewError}
                roi={roi}
                onRoiChange={setRoi}
                onRetry={() => void retryPreview()}
              />
              <div className={styles.controls}>
                <Timeline
                  timeMs={timeMs}
                  durationMs={video.duration_ms}
                  disabled={!preview}
                  onSeek={(ms) => void seek(ms)}
                />
                <div className={styles.metaRow}>
                  <VideoInfoBar video={video} />
                  <span className={styles.roiValue} title={formatRoi(roi)}>
                    ROI {formatRoi(roi)}
                  </span>
                  <RoiPresets roi={roi} onChange={setRoi} />
                </div>
              </div>
            </>
          ) : (
            <div className={styles.emptyWrap}>
              <EmptyDropzone
                onPaths={handleDropPaths}
                onBrowse={() => void browseVideos()}
                disabled={!ffmpegReady}
                importing={importing}
              />
            </div>
          )}
        </main>

        <aside className={styles.rail} aria-label="任务队列">
          <div className={styles.railHead}>
            <strong>视频队列</strong>
            <span className={styles.count}>{videos.length}</span>
          </div>
          {videos.length === 0 ? (
            <p className={styles.railEmpty}>还没有视频。导入后可在这里切换预览。</p>
          ) : (
            <ul className={styles.videoList}>
              {videos.map((item) => (
                <li key={item.path}>
                  <button
                    type="button"
                    className={styles.videoItem}
                    data-active={item.path === video?.path || undefined}
                    title={item.path}
                    onClick={() => void selectVideo(item.path)}
                  >
                    <span className={styles.videoName}>{baseName(item.path)}</span>
                    <span className={styles.videoMeta}>
                      {item.width}×{item.height}
                    </span>
                  </button>
                </li>
              ))}
            </ul>
          )}
          <p className={styles.railNote}>完整队列与运行进度将在下一步接入。</p>
        </aside>
      </div>

      <SettingsDrawer
        open={settingsOpen}
        onClose={() => setSettingsOpen(false)}
        focusField={focusField}
      />
      <ToastViewport />
    </div>
  );
}
