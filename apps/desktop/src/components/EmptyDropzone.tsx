import { useEffect, useState } from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { Film, Upload } from "lucide-react";

import { isTauriRuntime } from "../ipc/commands";
import styles from "./EmptyDropzone.module.css";

export interface EmptyDropzoneProps {
  onPaths: (paths: string[]) => void;
  onBrowse: () => void;
  disabled?: boolean;
  importing?: boolean;
}

const ACCEPT = "mkv / mp4 / mov / avi / webm 等常见视频格式";

/** 空态导入：支持 Tauri 原生拖拽事件与点击选择，多文件批量导入。 */
export function EmptyDropzone({ onPaths, onBrowse, disabled, importing }: EmptyDropzoneProps) {
  const [dragging, setDragging] = useState(false);

  useEffect(() => {
    if (!isTauriRuntime() || disabled) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void getCurrentWebview()
      .onDragDropEvent((event) => {
        if (event.payload.type === "enter") {
          setDragging(true);
        } else if (event.payload.type === "over") {
          setDragging(true);
        } else if (event.payload.type === "leave") {
          setDragging(false);
        } else if (event.payload.type === "drop") {
          setDragging(false);
          if (event.payload.paths.length > 0) onPaths(event.payload.paths);
        }
      })
      .then((off) => {
        if (disposed) off();
        else unlisten = off;
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [disabled, onPaths]);

  const open = () => {
    if (!disabled) onBrowse();
  };

  return (
    <div
      className={styles.zone}
      data-dragging={dragging || undefined}
      data-disabled={disabled || undefined}
      role="button"
      tabIndex={0}
      aria-disabled={disabled || undefined}
      title={disabled ? "请先安装或指定 FFmpeg" : "拖入视频，或点击选择"}
      onClick={open}
      onKeyDown={(event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          open();
        }
      }}
      onDragOver={(event) => {
        event.preventDefault();
        if (!disabled) setDragging(true);
      }}
      onDragLeave={() => setDragging(false)}
      onDrop={(event) => {
        event.preventDefault();
        setDragging(false);
      }}
    >
      <Upload size={30} className={styles.icon} aria-hidden="true" />
      <p className={styles.title}>{importing ? "正在读取视频信息…" : "拖入视频，或点击选择"}</p>
      <p className={styles.hint}>{disabled ? "请先安装 FFmpeg 后继续" : `支持 ${ACCEPT}`}</p>
      <span className={styles.fakeButton}>
        <Film size={14} aria-hidden="true" /> 添加视频
      </span>
    </div>
  );
}
