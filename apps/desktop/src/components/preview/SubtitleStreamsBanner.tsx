import { useEffect, useMemo, useRef, useState } from "react";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { AlertTriangle, Captions, CheckCircle2, FileText, FolderOpen } from "lucide-react";

import * as ipc from "../../ipc/commands";
import type {
  ExportTextSubtitleResult,
  SubtitleStreamInfo,
  SubtitleStreamKind,
  VideoMetaDto,
} from "../../ipc/types";
import { toast } from "../../store/useToast";
import { Button } from "../ui/Button";
import { Switch } from "../ui/Switch";
import styles from "./SubtitleStreamsBanner.module.css";

export interface SubtitleStreamsBannerProps {
  video: VideoMetaDto;
  /** 当前视频已选中的 PGS 直出字幕轨（0-based）；`undefined` 表示按硬字幕 ROI 提取。 */
  pgsSubtitleIndex?: number;
  /** 切换当前视频的 PGS 直出字幕轨；传 `undefined` 表示切回 ROI 模式。 */
  onPgsSubtitleIndexChange: (index: number | undefined) => void;
  ffmpegPath?: string;
  ffprobePath?: string;
}

const KIND_LABEL: Record<SubtitleStreamKind, string> = {
  text: "文本软字幕（零 Token）",
  bitmap_pgs: "PGS 图形字幕",
  bitmap_other: "其他图形字幕",
};

const LANGUAGE_LABEL: Record<string, string> = {
  zh: "中文",
  chi: "中文",
  zho: "中文",
  cmn: "中文",
  en: "英文",
  eng: "英文",
  ja: "日文",
  jpn: "日文",
  ko: "韩文",
  kor: "韩文",
  fr: "法文",
  fre: "法文",
  fra: "法文",
  de: "德文",
  ger: "德文",
  deu: "德文",
  es: "西班牙文",
  spa: "西班牙文",
  ru: "俄文",
  rus: "俄文",
};

/** 语言码转为易读名称；未知语言保留原值，缺失显示「未知语言」。 */
export function subtitleLanguageLabel(language: string | null | undefined): string {
  const raw = language?.trim();
  if (!raw || raw.toLowerCase() === "und") return "未知语言";
  const key = raw.toLowerCase().split(/[-_]/)[0];
  return LANGUAGE_LABEL[key] ?? raw;
}

/** 单条轨道的紧凑标签，例如 `#0 · 中文 (ass) · 文本软字幕（零 Token）`。 */
export function subtitleTrackLabel(stream: SubtitleStreamInfo): string {
  const flags = [
    stream.is_default ? "默认" : undefined,
    stream.is_forced ? "强制" : undefined,
  ].filter(Boolean);
  const parts = [
    `#${stream.subtitle_index}`,
    `${subtitleLanguageLabel(stream.language)} (${stream.codec_name || "未知编码"})`,
    KIND_LABEL[stream.kind] ?? stream.kind,
  ];
  if (flags.length > 0) parts.push(flags.join(" "));
  if (stream.title) parts.push(stream.title);
  return parts.join(" · ");
}

function pickDefaultStream(streams: SubtitleStreamInfo[]): SubtitleStreamInfo | undefined {
  return streams.find((s) => s.is_default) ?? streams[0];
}

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string; code?: string };
  const message = e?.message ?? String(err);
  const code = e?.code ? `[${e.code}] ` : "";
  return `${code}${message}${e?.hint ? `（${e.hint}）` : ""}`;
}

/**
 * 预览画布上方的内封字幕横幅：文本软字幕可一键导出 SRT（零 Token）；
 * PGS 图形字幕可直接作为当前视频的提取模式（无需框选 ROI）。
 */
export function SubtitleStreamsBanner({
  video,
  pgsSubtitleIndex,
  onPgsSubtitleIndexChange,
  ffmpegPath,
  ffprobePath,
}: SubtitleStreamsBannerProps) {
  const streams = useMemo(() => video.subtitle_streams ?? [], [video.subtitle_streams]);
  const [selectedIndex, setSelectedIndex] = useState<number | undefined>(
    () => pickDefaultStream(streams)?.subtitle_index,
  );
  const [exporting, setExporting] = useState(false);
  const [exportResult, setExportResult] = useState<ExportTextSubtitleResult | undefined>();
  const [exportError, setExportError] = useState<string | undefined>();
  const exportSeq = useRef(0);

  // 切换视频或轨道时作废在途导出结果，避免把上一条轨道的提示显示到新轨道。
  useEffect(() => {
    exportSeq.current += 1;
    setExporting(false);
    setExportResult(undefined);
    setExportError(undefined);
  }, [video.path, selectedIndex]);

  useEffect(() => {
    setSelectedIndex(pickDefaultStream(streams)?.subtitle_index);
  }, [streams]);

  const stream =
    streams.find((s) => s.subtitle_index === selectedIndex) ?? pickDefaultStream(streams);

  if (!stream) return null;

  const pgsActive = pgsSubtitleIndex === stream.subtitle_index;

  const exportSrt = async () => {
    const seq = ++exportSeq.current;
    setExporting(true);
    setExportResult(undefined);
    setExportError(undefined);
    try {
      const result = await ipc.exportTextSubtitle({
        video_path: video.path,
        subtitle_index: stream.subtitle_index,
        ...(ffmpegPath ? { ffmpeg_path: ffmpegPath } : {}),
        ...(ffprobePath ? { ffprobe_path: ffprobePath } : {}),
      });
      if (exportSeq.current !== seq) return;
      setExportResult(result);
      toast.success("文本字幕已导出（零 Token）", result.output_path);
    } catch (err) {
      if (exportSeq.current !== seq) return;
      const message = errorText(err);
      setExportError(message);
      toast.error("导出文本字幕失败", message);
    } finally {
      if (exportSeq.current === seq) setExporting(false);
    }
  };

  const revealOutput = async () => {
    if (!exportResult) return;
    if (!ipc.isTauriRuntime()) {
      toast.info("浏览器预览模式无法打开文件夹", exportResult.output_path);
      return;
    }
    try {
      await revealItemInDir(exportResult.output_path);
    } catch (err) {
      toast.error("打开文件夹失败", errorText(err));
    }
  };

  return (
    <section className={styles.banner} aria-label="内封字幕轨">
      <div className={styles.head}>
        <Captions size={14} className={styles.icon} aria-hidden="true" />
        <strong className={styles.title}>检测到内封字幕轨</strong>
        <span className={styles.count}>{streams.length}</span>
        <select
          className={styles.select}
          aria-label="选择内封字幕轨"
          value={selectedIndex}
          onChange={(event) => setSelectedIndex(Number(event.target.value))}
        >
          {streams.map((item) => (
            <option key={item.stream_index} value={item.subtitle_index}>
              {subtitleTrackLabel(item)}
            </option>
          ))}
        </select>
      </div>

      <div className={styles.body}>
        {pgsSubtitleIndex !== undefined && pgsSubtitleIndex !== stream.subtitle_index && (
          <p className={styles.pgsActive}>
            当前提取模式：PGS 轨 #{pgsSubtitleIndex} 直出 OCR（无需画 ROI）
          </p>
        )}

        {stream.kind === "text" && (
          <>
            <div className={styles.actionRow}>
              <Button
                size="sm"
                variant="primary"
                icon={<FileText size={13} aria-hidden="true" />}
                loading={exporting}
                onClick={() => void exportSrt()}
              >
                一键导出 SRT（零 Token）
              </Button>
              <span className={styles.hint}>直接抽取内封文本轨，不调用 OCR、不消耗 Token</span>
            </div>
            {exportError && (
              <p className={styles.error} role="alert">
                导出失败：{exportError}
              </p>
            )}
            {exportResult && (
              <div className={styles.success} role="status" aria-live="polite">
                <CheckCircle2 size={13} aria-hidden="true" />
                <span className={styles.successText}>
                  已导出 · {exportResult.elapsed_ms} ms
                </span>
                <code className={styles.path} title={exportResult.output_path}>
                  {exportResult.output_path}
                </code>
                <Button
                  size="sm"
                  variant="ghost"
                  icon={<FolderOpen size={12} aria-hidden="true" />}
                  onClick={() => void revealOutput()}
                >
                  打开所在文件夹
                </Button>
              </div>
            )}
          </>
        )}

        {stream.kind === "bitmap_pgs" && (
          <>
            <div className={styles.actionRow}>
              <Switch
                label="使用 PGS 直出提取（免画框/极速）"
                checked={pgsActive}
                onChange={(next) =>
                  onPgsSubtitleIndexChange(next ? stream.subtitle_index : undefined)
                }
              />
              <span className={styles.switchLabel}>使用 PGS 直出提取（免画框/极速）</span>
            </div>
            <p className={pgsActive ? styles.pgsActive : styles.hint}>
              {pgsActive
                ? `当前将使用 PGS 轨 #${stream.subtitle_index} 直出 OCR，无需画 ROI 框`
                : "开启后直接解码 PGS 图形字幕进行 OCR，无需框选字幕区域；可随时切回按硬字幕 ROI 提取"}
            </p>
          </>
        )}

        {stream.kind === "bitmap_other" && (
          <p className={styles.warning}>
            <AlertTriangle size={13} aria-hidden="true" />
            检测到图形字幕轨（{stream.codec_name || stream.kind}），暂不支持直出，请使用播放器或等待后续版本。
          </p>
        )}
      </div>
    </section>
  );
}
