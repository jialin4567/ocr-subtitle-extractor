import { useEffect } from "react";

import { subscribeTaskEvents } from "./ipc/events";
import { isTauriRuntime } from "./ipc/commands";
import { useLog } from "./store/useLog";
import { useProject } from "./store/useProject";
import { useQueue } from "./store/useQueue";
import { useSettings } from "./store/useSettings";

/**
 * 阶段 2 步骤 1 的可运行骨架：布局/队列/设置/日志组件在后续步骤填充。
 * 这里先确保事件、设置与恢复任务探测链路真实可用。
 */
export default function App() {
  const settings = useSettings((s) => s.settings);
  const loadSettings = useSettings((s) => s.load);
  const detect = useProject((s) => s.detect);
  const ffmpeg = useProject((s) => s.ffmpeg);
  const detecting = useProject((s) => s.detecting);
  const tasks = useQueue((s) => s.tasks);
  const resumables = useQueue((s) => s.resumables);
  const loadTasks = useQueue((s) => s.loadTasks);
  const refreshResumables = useQueue((s) => s.refreshResumables);
  const patchProgress = useQueue((s) => s.patchProgress);
  const setStatus = useQueue((s) => s.setStatus);
  const appendLog = useLog((s) => s.append);
  const loadLogs = useLog((s) => s.load);

  useEffect(() => {
    void loadSettings();
    void detect();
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
    if (settings.appearance === "system") {
      delete root.dataset.theme;
    } else {
      root.dataset.theme = settings.appearance;
    }
  }, [settings.appearance]);

  const missing = ffmpeg && !ffmpeg.ok;

  return (
    <div style={{ display: "flex", flexDirection: "column", height: "100%" }}>
      <header
        style={{
          height: "var(--toolbar-h)",
          display: "flex",
          alignItems: "center",
          gap: "var(--sp-3)",
          padding: "0 var(--sp-4)",
          borderBottom: "1px solid var(--border)",
          background: "var(--bg-surface)",
        }}
      >
        <strong style={{ fontSize: "var(--fs-title)", fontWeight: "var(--fw-title)" }}>
          OCR 字幕提取
        </strong>
        <span className="text-2" style={{ fontSize: "var(--fs-small)" }}>
          {detecting ? "正在检测 FFmpeg…" : missing ? "未检测到 FFmpeg" : ffmpeg?.version ?? "就绪"}
        </span>
        <span style={{ flex: 1 }} />
        {!isTauriRuntime() && (
          <span className="text-2" style={{ fontSize: "var(--fs-small)" }}>
            浏览器预览模式（IPC 不可用）
          </span>
        )}
      </header>

      <div style={{ display: "flex", flex: 1, minHeight: 0 }}>
        <aside
          style={{
            width: "var(--drawer-w)",
            borderRight: "1px solid var(--border)",
            background: "var(--bg-surface)",
            padding: "var(--sp-3)",
            overflowY: "auto",
          }}
        >
          <div className="text-2" style={{ fontSize: "var(--fs-small)" }}>
            队列
          </div>
          {tasks.length === 0 && resumables.length === 0 ? (
            <p className="text-2" style={{ fontSize: "var(--fs-small)" }}>
              还没有任务。后续步骤会在此提供“添加视频”和拖拽导入。
            </p>
          ) : (
            <ul style={{ listStyle: "none", padding: 0, margin: 0 }}>
              {tasks.map((t) => (
                <li key={t.task_id} className="ellipsis" style={{ height: "var(--row-h)", lineHeight: "var(--row-h)" }}>
                  {t.name}
                  <span className="text-2 mono" style={{ marginLeft: "var(--sp-2)", fontSize: "var(--fs-small)" }}>
                    {t.status} {t.progress.batches_done}/{t.progress.batches_total}
                  </span>
                </li>
              ))}
              {resumables.slice(0, 5).map((r) => (
                <li key={r.task_id} className="text-2 ellipsis" style={{ fontSize: "var(--fs-small)" }}>
                  可续跑：{r.name}（{r.batches_done}/{r.batches_total} 批）
                </li>
              ))}
            </ul>
          )}
        </aside>

        <main
          style={{
            flex: 1,
            display: "grid",
            placeItems: "center",
            background: "var(--bg-window)",
            padding: "var(--sp-5)",
          }}
        >
          <div className="card" style={{ padding: "var(--sp-5)", maxWidth: 520 }}>
            <h1 style={{ fontSize: 17, margin: 0 }}>阶段 2 工程骨架已就绪</h1>
            <p className="text-2" style={{ marginBottom: 0 }}>
              Rust IPC 后端、样式 Token、IPC/Store 层已完成；下一步填充预览、ROI、队列与设置组件。
            </p>
          </div>
        </main>
      </div>
    </div>
  );
}
