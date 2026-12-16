import { useEffect, useMemo, useRef, useState } from "react";
import { save as saveDialog } from "@tauri-apps/plugin-dialog";
import { Download, Search, Trash2 } from "lucide-react";

import { formatLogTime, filterLogs, useLog, type LevelFilter } from "../store/useLog";
import { toast } from "../store/useToast";
import { isTauriRuntime } from "../ipc/commands";
import { Button } from "./ui/Button";
import { Drawer } from "./ui/Drawer";
import { Segmented } from "./ui/Segmented";
import styles from "./LogDrawer.module.css";

export interface LogDrawerProps {
  open: boolean;
  onClose: () => void;
}

const LEVELS: { value: LevelFilter; label: string }[] = [
  { value: "all", label: "全部" },
  { value: "info", label: "Info" },
  { value: "warn", label: "Warn" },
  { value: "error", label: "Error" },
];

/** 实时日志抽屉：自动贴底，向上滚动暂停跟随。 */
export function LogDrawer({ open, onClose }: LogDrawerProps) {
  const entries = useLog((s) => s.entries);
  const level = useLog((s) => s.level);
  const setLevel = useLog((s) => s.setLevel);
  const autoScroll = useLog((s) => s.autoScroll);
  const setAutoScroll = useLog((s) => s.setAutoScroll);
  const clear = useLog((s) => s.clear);
  const exportTo = useLog((s) => s.exportTo);

  const [keyword, setKeyword] = useState("");
  const listRef = useRef<HTMLDivElement>(null);

  const visible = useMemo(() => filterLogs(entries, level, keyword), [entries, level, keyword]);

  useEffect(() => {
    if (!open || !autoScroll) return;
    const el = listRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [autoScroll, open, visible.length]);

  const onScroll = () => {
    const el = listRef.current;
    if (!el) return;
    const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
    if (atBottom !== autoScroll) setAutoScroll(atBottom);
  };

  const exportLogs = async () => {
    if (!isTauriRuntime()) {
      toast.info("浏览器预览模式无法导出日志", "请通过 npm run tauri dev 启动桌面端");
      return;
    }
    try {
      const path = await saveDialog({
        title: "导出日志",
        defaultPath: "ocr-logs.txt",
        filters: [{ name: "日志文件", extensions: ["txt", "log"] }],
      });
      if (!path) return;
      const saved = await exportTo(path);
      if (saved) toast.success("日志已导出", saved);
      else toast.error("导出日志失败", useLog.getState().error);
    } catch (err) {
      toast.error("导出日志失败", String((err as { message?: string })?.message ?? err));
    }
  };

  const handleClearLogs = async () => {
    await clear();
    const err = useLog.getState().error;
    if (err) toast.error("清空日志失败", err);
  };

  return (
    <Drawer
      open={open}
      onClose={onClose}
      title="日志"
      labelledBy="log-title"
      footer={
        <span className={styles.footer}>
          {visible.length} / {entries.length} 条 · {autoScroll ? "跟随最新" : "已暂停跟随"}
        </span>
      }
    >
      <div className={styles.content}>
      <div className={styles.toolbar}>
        <Segmented<LevelFilter>
          label="日志级别"
          value={level}
          options={LEVELS}
          onChange={setLevel}
        />
        <div className={styles.search}>
          <Search size={13} aria-hidden="true" className={styles.searchIcon} />
          <input
            value={keyword}
            onChange={(event) => setKeyword(event.target.value)}
            placeholder="筛选关键词"
            aria-label="筛选日志关键词"
            spellCheck={false}
          />
        </div>
        <div className={styles.actions}>
          <Button
            size="sm"
            variant="ghost"
            iconOnly
            aria-label="清空日志"
            title="清空日志"
            onClick={() => void handleClearLogs()}
            icon={<Trash2 size={13} />}
          />
          <Button
            size="sm"
            variant="ghost"
            iconOnly
            aria-label="导出日志"
            title="导出日志文件"
            onClick={() => void exportLogs()}
            icon={<Download size={13} />}
          />
        </div>
      </div>

      <div
        ref={listRef}
        className={styles.list}
        onScroll={onScroll}
        role="log"
        aria-live="polite"
        aria-label="运行日志"
      >
        {visible.length === 0 ? (
          <p className={styles.empty}>暂无日志</p>
        ) : (
          visible.map((entry, index) => (
            <div key={`${entry.ts}-${index}`} className={styles.line} data-level={entry.level}>
              <span className={styles.time}>{formatLogTime(entry.ts)}</span>
              <span className={styles.level}>{entry.level.toUpperCase()}</span>
              <span className={styles.text}>
                {entry.task_id && <span className={styles.task}>[{entry.task_id}] </span>}
                {entry.stage && <span className={styles.stage}>{entry.stage} </span>}
                {entry.text}
              </span>
            </div>
          ))
        )}
      </div>
      </div>
    </Drawer>
  );
}
