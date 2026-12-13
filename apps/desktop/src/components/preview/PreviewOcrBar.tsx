import { useEffect, useRef, useState } from "react";
import { ScanLine, X } from "lucide-react";

import { previewOcrFrame } from "../../ipc/commands";
import type {
  ApiSettings,
  OcrMode,
  PreviewOcrResultDto,
  RoiDto,
  SubtitleAlignment,
} from "../../ipc/types";
import { formatDuration } from "../../lib/format";
import { Button } from "../ui/Button";
import { Switch } from "../ui/Switch";
import { AlignmentPicker } from "./AlignmentPicker";
import styles from "./PreviewOcrBar.module.css";

export interface PreviewOcrBarProps {
  /** 当前视频路径；缺省时禁用试识别。 */
  path?: string;
  /** 当前播放头位置（毫秒）。 */
  timeMs: number;
  roi: RoiDto;
  mode: OcrMode;
  /** 未框选有效 ROI 时禁用。 */
  hasRoi: boolean;
  /** 当前内存中的 API 设置快照（透传给后端确保立即生效）。 */
  api?: ApiSettings;
  /** 当前内存中的拼图宽度快照。 */
  stitchWidth?: number;
  /** 当前内存中的 ffmpeg 路径快照。 */
  ffmpegPath?: string;
  /** 当前内存中的 ffprobe 路径快照。 */
  ffprobePath?: string;
  /** 试识别前先清空设置防抖队列并等待落盘。 */
  onFlushSettings?: () => Promise<void>;
  /** 双框区开关（主框 + 副框独立识别）。 */
  dualRoi?: boolean;
  onDualRoiChange?: (enabled: boolean) => void;
  /** 主/副框区字幕位置标签。 */
  primaryAlignment?: SubtitleAlignment;
  secondaryAlignment?: SubtitleAlignment;
  onPrimaryAlignmentChange?: (value: SubtitleAlignment) => void;
  onSecondaryAlignmentChange?: (value: SubtitleAlignment) => void;
  /** 是否已有识别结果可做「字幕对照」叠加。 */
  comparisonAvailable?: boolean;
  /** 画面字幕对照叠加开关。 */
  comparisonEnabled?: boolean;
  onComparisonChange?: (enabled: boolean) => void;
}

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string; code?: string };
  const message = e?.message ?? String(err);
  const code = e?.code ? `[${e.code}] ` : "";
  return `${code}${message}${e?.hint ? `（${e.hint}）` : ""}`;
}

/**
 * 单帧试识别：使用当前播放头、ROI 与识别模式调用 `preview_ocr_frame`，
 * 不写入任务队列；结果以紧凑卡片条展示在预览控制区下方。
 */
export function PreviewOcrBar({
  path,
  timeMs,
  roi,
  mode,
  hasRoi,
  api,
  stitchWidth,
  ffmpegPath,
  ffprobePath,
  onFlushSettings,
  dualRoi = false,
  onDualRoiChange,
  primaryAlignment = "an2",
  secondaryAlignment = "an8",
  onPrimaryAlignmentChange,
  onSecondaryAlignmentChange,
  comparisonAvailable = false,
  comparisonEnabled = false,
  onComparisonChange,
}: PreviewOcrBarProps) {
  const [loading, setLoading] = useState(false);
  const [result, setResult] = useState<PreviewOcrResultDto | undefined>();
  const [error, setError] = useState<string | undefined>();
  const [testedTimeMs, setTestedTimeMs] = useState<number | undefined>();
  const requestIdRef = useRef(0);

  // 切换视频时立即作废在途请求并清空旧结果/错误，避免跨视频串写。
  useEffect(() => {
    requestIdRef.current += 1;
    setLoading(false);
    setResult(undefined);
    setError(undefined);
    setTestedTimeMs(undefined);
  }, [path]);

  const run = async () => {
    if (!path) return;
    const reqId = ++requestIdRef.current;
    const targetTimeMs = timeMs;
    setLoading(true);
    setError(undefined);
    try {
      if (onFlushSettings) {
        await onFlushSettings();
        if (requestIdRef.current !== reqId) return;
      }
      const res = await previewOcrFrame({
        path,
        timestamp_sec: Math.round(targetTimeMs) / 1000,
        roi,
        mode,
        ...(api ? { api } : {}),
        ...(stitchWidth !== undefined ? { stitch_width: stitchWidth } : {}),
        ...(ffmpegPath ? { ffmpeg_path: ffmpegPath } : {}),
        ...(ffprobePath ? { ffprobe_path: ffprobePath } : {}),
      });
      if (requestIdRef.current !== reqId) return;
      setResult(res);
      setTestedTimeMs(targetTimeMs);
    } catch (err) {
      if (requestIdRef.current !== reqId) return;
      setResult(undefined);
      setTestedTimeMs(undefined);
      setError(errorText(err));
    } finally {
      if (requestIdRef.current === reqId) {
        setLoading(false);
      }
    }
  };

  const close = () => {
    requestIdRef.current += 1;
    setLoading(false);
    setResult(undefined);
    setError(undefined);
    setTestedTimeMs(undefined);
  };

  return (
    <div className={styles.wrap}>
      <div className={styles.bar}>
        <Button
          size="sm"
          variant="secondary"
          icon={<ScanLine size={13} aria-hidden="true" />}
          loading={loading}
          disabled={!path || !hasRoi}
          onClick={() => void run()}
          title={!hasRoi ? "请先框选字幕区域" : undefined}
        >
          试识别当前帧
        </Button>
        <span className={styles.hint}>按当前帧与 ROI 试跑一次，不写入任务队列</span>
        <span className={styles.divider} aria-hidden="true" />
        <span className={styles.label}>双框区</span>
        <Switch
          label="双框区"
          checked={dualRoi}
          onChange={(enabled) => onDualRoiChange?.(enabled)}
        />
        {/* 单框区默认就是正常字幕位置（an2），不占空间展示九宫格；仅双框区才给框1/框2位置。 */}
        {dualRoi && (
          <>
            <AlignmentPicker
              label="框1"
              value={primaryAlignment}
              onChange={(value) => onPrimaryAlignmentChange?.(value)}
            />
            <AlignmentPicker
              label="框2"
              value={secondaryAlignment}
              onChange={(value) => onSecondaryAlignmentChange?.(value)}
            />
          </>
        )}
        {comparisonAvailable && (
          <>
            <span className={styles.divider} aria-hidden="true" />
            <span className={styles.label}>字幕对照</span>
            <Switch
              label="字幕对照"
              checked={comparisonEnabled}
              onChange={(enabled) => onComparisonChange?.(enabled)}
            />
          </>
        )}
      </div>

      {error && (
        <div className={`${styles.card} ${styles.error}`} role="alert">
          <div className={styles.head}>
            <strong className={styles.title}>试识别失败</strong>
            <Button
              size="sm"
              variant="ghost"
              iconOnly
              aria-label="关闭试识别结果"
              icon={<X size={13} aria-hidden="true" />}
              onClick={close}
            />
          </div>
          <p className={styles.errorText}>{error}</p>
        </div>
      )}

      {result && !error && (
        <div className={styles.card} role="status" aria-live="polite">
          <div className={styles.head}>
            <strong className={styles.title}>试识别结果</strong>
            <span className={styles.meta}>
              {testedTimeMs !== undefined ? `${formatDuration(testedTimeMs)} · ` : ""}
              {Math.round(result.elapsed_ms)} ms · {result.model || "未知模型"} ·{" "}
              {result.total_tokens} tok
            </span>
            <Button
              size="sm"
              variant="ghost"
              iconOnly
              aria-label="关闭试识别结果"
              icon={<X size={13} aria-hidden="true" />}
              onClick={close}
            />
          </div>
          <p className={styles.text}>{result.text || "（未识别到主字幕）"}</p>
          {result.secondary_text && <p className={styles.secondary}>{result.secondary_text}</p>}
          {result.parse_error && (
            <p className={styles.warn}>解析提示：{result.parse_error}</p>
          )}
        </div>
      )}
    </div>
  );
}
