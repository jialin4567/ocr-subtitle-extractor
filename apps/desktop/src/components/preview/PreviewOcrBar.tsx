import { useEffect, useRef, useState } from "react";
import { ScanLine, X } from "lucide-react";

import { previewOcrFrame } from "../../ipc/commands";
import type {
  ApiSettings,
  OcrMode,
  PreviewOcrResultDto,
  RoiDto,
  SubtitleWrap,
} from "../../ipc/types";
import { formatDuration } from "../../lib/format";
import { normalizeSlot, regionColor, type SubtitleRegion } from "../../lib/regions";
import {
  clampPreviewComparisonFontSize,
  PREVIEW_COMPARISON_FONT_SIZE_DEFAULT,
  PREVIEW_COMPARISON_FONT_SIZE_MAX,
  PREVIEW_COMPARISON_FONT_SIZE_MIN,
} from "../../lib/settings";
import { subtitleWrapIsEmpty } from "../../lib/subtitleWrap";
import { Button } from "../ui/Button";
import { Switch } from "../ui/Switch";
import styles from "./PreviewOcrBar.module.css";

export interface PreviewOcrBarProps {
  /** 当前视频路径；缺省时禁用试识别。 */
  path?: string;
  /** 当前播放头位置（毫秒）。 */
  timeMs: number;
  roi: RoiDto;
  mode: OcrMode;
  /** 仅 `en` 单语模式生效的目标语言（如“韩语”）。 */
  targetLanguage?: string;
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
  /** 主框区字幕首尾包装；空包装时不下发。 */
  primaryWrap?: SubtitleWrap;
  /** 当前多字幕框配置；多框时透传给后端并分组展示结果。 */
  regions?: SubtitleRegion[];
  /** 试识别前先清空设置防抖队列并等待落盘。 */
  onFlushSettings?: () => Promise<void>;
  /** 是否已有识别结果可做「字幕对照」叠加。 */
  comparisonAvailable?: boolean;
  /** 画面字幕对照叠加开关。 */
  comparisonEnabled?: boolean;
  onComparisonChange?: (enabled: boolean) => void;
  /** 画面字幕对照字号（px，12~40），默认 20。 */
  comparisonFontSize?: number;
  onComparisonFontSizeChange?: (size: number) => void;
}

/** 字号调节步长（px）。 */
const FONT_SIZE_STEP = 2;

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
  targetLanguage,
  hasRoi,
  api,
  stitchWidth,
  ffmpegPath,
  ffprobePath,
  primaryWrap,
  regions,
  onFlushSettings,
  comparisonAvailable = false,
  comparisonEnabled = false,
  onComparisonChange,
  comparisonFontSize = PREVIEW_COMPARISON_FONT_SIZE_DEFAULT,
  onComparisonFontSizeChange,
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
        ...(targetLanguage ? { target_language: targetLanguage } : {}),
        ...(api ? { api } : {}),
        ...(stitchWidth !== undefined ? { stitch_width: stitchWidth } : {}),
        ...(primaryWrap && !subtitleWrapIsEmpty(primaryWrap)
          ? { primary_wrap: primaryWrap }
          : {}),
        ...(regions && regions.length > 0 ? { regions } : {}),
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

  const fontSize = clampPreviewComparisonFontSize(comparisonFontSize);
  const fontSizeAdjustable = comparisonEnabled && !!onComparisonFontSizeChange;
  const canDecrease = fontSizeAdjustable && fontSize > PREVIEW_COMPARISON_FONT_SIZE_MIN;
  const canIncrease = fontSizeAdjustable && fontSize < PREVIEW_COMPARISON_FONT_SIZE_MAX;
  const adjustFontSize = (delta: number) => {
    if (!fontSizeAdjustable) return;
    onComparisonFontSizeChange?.(
      clampPreviewComparisonFontSize(fontSize + delta),
    );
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
        <span className={styles.hint}>
          {regions && regions.length > 1
            ? `按当前帧与 ${regions.length} 个字幕框试跑一次，不写入任务队列`
            : "按当前帧与 ROI 试跑一次，不写入任务队列"}
        </span>
        {comparisonAvailable && (
          <>
            <span className={styles.divider} aria-hidden="true" />
            <span className={styles.label}>字幕对照</span>
            <Switch
              label="字幕对照"
              checked={comparisonEnabled}
              onChange={(enabled) => onComparisonChange?.(enabled)}
            />
            <div className={styles.fontSize} role="group" aria-label="预览字幕字号">
              <button
                type="button"
                className={styles.sizeBtn}
                aria-label="减小预览字幕字号"
                title="减小预览字幕字号"
                disabled={!canDecrease}
                onClick={() => adjustFontSize(-FONT_SIZE_STEP)}
              >
                A-
              </button>
              <span className={styles.sizeValue} title="当前预览字幕字号">
                {fontSize}px
              </span>
              <button
                type="button"
                className={styles.sizeBtn}
                aria-label="增大预览字幕字号"
                title="增大预览字幕字号"
                disabled={!canIncrease}
                onClick={() => adjustFontSize(FONT_SIZE_STEP)}
              >
                A+
              </button>
            </div>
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
          {result.region_results && result.region_results.length > 1 ? (
            <div className={styles.regionList}>
              {result.region_results.map((region) => {
                const empty =
                  !region.text && !region.secondary_text && !region.parse_error;
                const color = regionColor(normalizeSlot(region.slot) ?? 1);
                return (
                  <div
                    key={region.id}
                    className={styles.regionGroup}
                    data-region-slot={region.slot}
                  >
                    <div className={styles.regionHead}>
                      <span
                        className={styles.regionDot}
                        style={{ background: color }}
                        aria-hidden="true"
                      />
                      <span className={styles.regionName}>框{region.slot}</span>
                    </div>
                    {empty ? (
                      <p className={styles.regionEmpty}>（本框未识别到字幕）</p>
                    ) : (
                      <>
                        {region.text && <p className={styles.text}>{region.text}</p>}
                        {region.secondary_text && (
                          <p className={styles.secondary}>{region.secondary_text}</p>
                        )}
                        {region.parse_error && (
                          <p className={styles.warn}>
                            解析失败：{region.parse_error}
                          </p>
                        )}
                      </>
                    )}
                  </div>
                );
              })}
            </div>
          ) : (
            <>
              <p className={styles.text}>{result.text || "（未识别到主字幕）"}</p>
              {result.secondary_text && (
                <p className={styles.secondary}>{result.secondary_text}</p>
              )}
            </>
          )}
          {result.parse_error && (
            <p className={styles.warn}>解析提示：{result.parse_error}</p>
          )}
        </div>
      )}
    </div>
  );
}
