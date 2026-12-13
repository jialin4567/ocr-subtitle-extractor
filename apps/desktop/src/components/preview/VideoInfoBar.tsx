import { Info } from "lucide-react";

import { formatDuration } from "../../lib/format";
import type { VideoMetaDto } from "../../ipc/types";
import { Tooltip } from "../ui/Tooltip";
import styles from "./VideoInfoBar.module.css";

export interface VideoInfoBarProps {
  video?: VideoMetaDto;
}

/** 底部紧凑「视频信息」徽章：技术参数收进悬浮提示，不再平铺长串文本。 */
export function VideoInfoBar({ video }: VideoInfoBarProps) {
  const items = [
    video ? `${video.width}×${video.height}` : "—",
    video ? formatDuration(video.duration_ms) : "—",
    video?.codec ? video.codec.toUpperCase() : "—",
    video?.bit_depth ? `${video.bit_depth}-bit` : "—",
  ];
  const detail = items.join(" · ");

  return (
    <Tooltip label={`视频信息：${detail}`} side="top" align="start">
      <span
        className={styles.badge}
        tabIndex={0}
        role="note"
        title={detail}
        aria-label={`视频信息：${detail}`}
      >
        <Info size={12} aria-hidden="true" />
        视频信息
      </span>
    </Tooltip>
  );
}
