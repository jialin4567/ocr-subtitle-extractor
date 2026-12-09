import { formatDuration } from "../../lib/format";
import type { VideoMetaDto } from "../../ipc/types";
import styles from "./VideoInfoBar.module.css";

export interface VideoInfoBarProps {
  video?: VideoMetaDto;
}

/** 一行紧凑显示分辨率、时长、编码、位深；缺失统一显示「—」。 */
export function VideoInfoBar({ video }: VideoInfoBarProps) {
  const items = [
    video ? `${video.width}×${video.height}` : "—",
    video ? formatDuration(video.duration_ms) : "—",
    video?.codec ? video.codec.toUpperCase() : "—",
    video?.bit_depth ? `${video.bit_depth}-bit` : "—",
  ];
  return (
    <div className={styles.bar}>
      {items.map((item, index) => (
        <span key={index} className={styles.item} title={index === 2 ? video?.pix_fmt : undefined}>
          {item}
        </span>
      ))}
    </div>
  );
}
