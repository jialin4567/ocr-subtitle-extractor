import type { ApiSettings, RunSettings, Settings } from "../ipc/types";

/** AI 审阅并发请求数范围与默认值（与 Rust `Settings` 对齐）。 */
export const REVIEW_CONCURRENCY_MIN = 1;
export const REVIEW_CONCURRENCY_MAX = 32;
export const REVIEW_CONCURRENCY_DEFAULT = 6;
/** AI 审阅每批条数范围与默认值（与 Rust `Settings` 对齐）。 */
export const REVIEW_BATCH_SIZE_MIN = 5;
export const REVIEW_BATCH_SIZE_MAX = 200;
export const REVIEW_BATCH_SIZE_DEFAULT = 20;
/** 预览字幕对照字号范围与默认值（与 Rust `Settings` 对齐）。 */
export const PREVIEW_COMPARISON_FONT_SIZE_MIN = 12;
export const PREVIEW_COMPARISON_FONT_SIZE_MAX = 40;
export const PREVIEW_COMPARISON_FONT_SIZE_DEFAULT = 20;

export type ReviewSettingsErrors = Partial<
  Record<"review_concurrency" | "review_batch_size", string>
>;

function clampInteger(value: number | undefined, min: number, max: number, fallback: number): number {
  if (typeof value !== "number" || !Number.isFinite(value)) return fallback;
  return Math.min(max, Math.max(min, Math.trunc(value)));
}

export function clampReviewConcurrency(value?: number): number {
  return clampInteger(
    value,
    REVIEW_CONCURRENCY_MIN,
    REVIEW_CONCURRENCY_MAX,
    REVIEW_CONCURRENCY_DEFAULT,
  );
}

export function clampReviewBatchSize(value?: number): number {
  return clampInteger(
    value,
    REVIEW_BATCH_SIZE_MIN,
    REVIEW_BATCH_SIZE_MAX,
    REVIEW_BATCH_SIZE_DEFAULT,
  );
}

/** 预览字幕对照字号钳制到 12~40px；非法值回退默认 20。 */
export function clampPreviewComparisonFontSize(value?: number): number {
  return clampInteger(
    value,
    PREVIEW_COMPARISON_FONT_SIZE_MIN,
    PREVIEW_COMPARISON_FONT_SIZE_MAX,
    PREVIEW_COMPARISON_FONT_SIZE_DEFAULT,
  );
}

/** 与后端 `Settings::validate` 对齐的 AI 审阅设置即时校验。 */
export function validateReviewSettings(
  settings: Pick<Settings, "review_concurrency" | "review_batch_size">,
): ReviewSettingsErrors {
  const errors: ReviewSettingsErrors = {};
  if (
    !Number.isInteger(settings.review_concurrency) ||
    settings.review_concurrency < REVIEW_CONCURRENCY_MIN ||
    settings.review_concurrency > REVIEW_CONCURRENCY_MAX
  ) {
    errors.review_concurrency = "AI 审阅并发请求数应在 1~32";
  }
  if (
    !Number.isInteger(settings.review_batch_size) ||
    settings.review_batch_size < REVIEW_BATCH_SIZE_MIN ||
    settings.review_batch_size > REVIEW_BATCH_SIZE_MAX
  ) {
    errors.review_batch_size = "AI 审阅每批条数应在 5~200";
  }
  return errors;
}

/** `en` 单语模式可指定的目标语言；值直接传给后端 Prompt（如“韩语”）。 */
export const TARGET_LANGUAGES = [
  { value: "英语", label: "英语" },
  { value: "日语", label: "日语" },
  { value: "韩语", label: "韩语" },
  { value: "法语", label: "法语" },
  { value: "德语", label: "德语" },
  { value: "西班牙语", label: "西班牙语" },
  { value: "意大利语", label: "意大利语" },
  { value: "俄语", label: "俄语" },
  { value: "泰语", label: "泰语" },
] as const;

/** 目标语言代码 → 展示名；未知值原样返回，空值表示“自动外文（不限）”。 */
export function targetLanguageLabel(value?: string): string {
  const trimmed = value?.trim();
  if (!trimmed) return "自动外文（不限）";
  return TARGET_LANGUAGES.find((item) => item.value === trimmed)?.label ?? trimmed;
}

export type FieldErrors = Partial<Record<keyof RunSettings | keyof ApiSettings, string>>;

/** 按 Rust `f32` 舍入精度校验有限数值是否落在闭区间 `[min, max]` 内。 */
function finiteF32InRange(value: unknown, min: number, max: number): boolean {
  if (typeof value !== "number" || !Number.isFinite(value)) return false;
  const rounded = Math.fround(value);
  return rounded >= Math.fround(min) && rounded <= Math.fround(max);
}

/** 与后端 RunSettings::validate 对齐的前端即时校验。 */
export function validateRun(run: RunSettings): FieldErrors {
  const errors: FieldErrors = {};
  if (!finiteF32InRange(run.fps, 1, 10)) {
    errors.fps = "fps 应在 1~10";
  }
  if (!Number.isInteger(run.batch_size) || run.batch_size < 4 || run.batch_size > 30) {
    errors.batch_size = "每批行数应在 4~30";
  }
  if (!finiteF32InRange(run.iou_threshold, 0.5, 0.99)) {
    errors.iou_threshold = "IoU 阈值应在 0.50~0.99";
  }
  if (!finiteF32InRange(run.mad_threshold, 0, 0.1)) {
    errors.mad_threshold = "MAD 阈值应在 0.000~0.100";
  }
  if (!Number.isInteger(run.stitch_width) || run.stitch_width < 512 || run.stitch_width > 4096) {
    errors.stitch_width = "拼图宽度应在 512~4096";
  }
  if (
    !Number.isInteger(run.pixel_diff_thresh) ||
    run.pixel_diff_thresh < 0 ||
    run.pixel_diff_thresh > 255
  ) {
    errors.pixel_diff_thresh = "像素差阈值应在 0~255";
  }
  if (
    !Number.isInteger(run.min_duration_ms) ||
    run.min_duration_ms < 0 ||
    run.min_duration_ms > 10000
  ) {
    errors.min_duration_ms = "最短字幕时长应在 0~10000 ms";
  }
  if (run.end_time_mode !== "next_frame" && run.end_time_mode !== "last_frame") {
    errors.end_time_mode = "结束时间模式必须为 next_frame 或 last_frame";
  }
  if (!Number.isInteger(run.min_gap_ms) || run.min_gap_ms < 0 || run.min_gap_ms > 5000) {
    errors.min_gap_ms = "相邻字幕最小间隔应在 0~5000 ms";
  }
  if (!finiteF32InRange(run.anchor_expand_x, 0, 5)) {
    errors.anchor_expand_x = "锚点横向拓展系数应在 0~5";
  }
  if (!finiteF32InRange(run.anchor_expand_y, 0, 5)) {
    errors.anchor_expand_y = "锚点纵向拓展系数应在 0~5";
  }
  const vad = run.vad;
  if (!vad || typeof vad !== "object") {
    errors.vad = "缺少 VAD 配置";
  } else {
    if (typeof vad.enabled !== "boolean") {
      errors.vad = "VAD enabled 应为布尔值";
    } else if (!finiteF32InRange(vad.threshold, 0.05, 1)) {
      errors.vad = `VAD threshold 必须在 [0.05, 1.0] 范围内，当前为 ${vad.threshold}`;
    } else if (!finiteF32InRange(vad.hysteresis, 0, 1)) {
      errors.vad = `VAD hysteresis 必须在 [0, 1] 范围内，当前为 ${vad.hysteresis}`;
    } else if (
      !Number.isInteger(vad.min_speech_ms) ||
      vad.min_speech_ms < 0 ||
      vad.min_speech_ms > 60000
    ) {
      errors.vad = "VAD min_speech_ms 应在 0~60000";
    } else if (
      !Number.isInteger(vad.min_silence_ms) ||
      vad.min_silence_ms < 0 ||
      vad.min_silence_ms > 60000
    ) {
      errors.vad = "VAD min_silence_ms 应在 0~60000";
    } else if (!Number.isInteger(vad.pad_ms) || vad.pad_ms < 0 || vad.pad_ms > 10000) {
      errors.vad = "VAD pad_ms 应在 0~10000";
    }
  }
  const filter = run.pre_ocr_filter;
  if (!filter || typeof filter !== "object") {
    errors.pre_ocr_filter = "缺少 OCR 前置过滤配置";
  } else if (
    filter.mode !== "off" &&
    filter.mode !== "observe" &&
    filter.mode !== "enforce"
  ) {
    errors.pre_ocr_filter = "pre_ocr_filter.mode 必须为 off / observe / enforce";
  } else if (
    filter.box_visual_gate !== "off" &&
    filter.box_visual_gate !== "conservative" &&
    filter.box_visual_gate !== "balanced" &&
    filter.box_visual_gate !== "strict"
  ) {
    errors.pre_ocr_filter =
      "pre_ocr_filter.box_visual_gate 必须为 off / conservative / balanced / strict";
  } else {
    const unitFields = [
      ["weak_speech_prob_thresh", filter.weak_speech_prob_thresh],
      ["min_speech_coverage", filter.min_speech_coverage],
      ["strong_det_conf", filter.strong_det_conf],
      ["neg_det_conf_max", filter.neg_det_conf_max],
      ["neg_max_prob_max", filter.neg_max_prob_max],
      ["neg_horizontal_coverage_max", filter.neg_horizontal_coverage_max],
    ] as const;
    for (const [name, value] of unitFields) {
      if (!finiteF32InRange(value, 0, 1)) {
        errors.pre_ocr_filter = `pre_ocr_filter.${name} 必须是 [0.0, 1.0] 内的有限值，当前为 ${value}`;
        break;
      }
    }
    if (!errors.pre_ocr_filter) {
      if (Math.fround(filter.neg_det_conf_max) > Math.fround(filter.strong_det_conf)) {
        errors.pre_ocr_filter = `pre_ocr_filter.neg_det_conf_max (${filter.neg_det_conf_max}) 不得大于 strong_det_conf (${filter.strong_det_conf})`;
      } else if (
        !Number.isInteger(filter.audio_window_margin_ms) ||
        filter.audio_window_margin_ms < 0 ||
        filter.audio_window_margin_ms > 5000
      ) {
        errors.pre_ocr_filter = "pre_ocr_filter.audio_window_margin_ms 应在 0~5000 的整数";
      } else if (
        !Number.isInteger(filter.max_neg_valid_det_frames) ||
        filter.max_neg_valid_det_frames < 0 ||
        filter.max_neg_valid_det_frames > 4294967295
      ) {
        errors.pre_ocr_filter =
          "pre_ocr_filter.max_neg_valid_det_frames 应为 0~4294967295 的整数";
      }
    }
  }
  return errors;
}

export function validateApi(api: ApiSettings): FieldErrors {
  const errors: FieldErrors = {};
  if (!api.base_url.trim()) {
    errors.base_url = "缺少 API Base URL";
  } else if (!/^https?:\/\//i.test(api.base_url.trim())) {
    errors.base_url = "Base URL 必须以 http(s):// 开头";
  }
  if (!api.model.trim()) errors.model = "缺少模型名";
  if (!api.api_key.trim()) errors.api_key = "缺少 API Key";
  if (!Number.isInteger(api.concurrency) || api.concurrency < 1 || api.concurrency > 32) {
    errors.concurrency = "并发数应在 1~32";
  }
  if (!Number.isInteger(api.timeout_secs) || api.timeout_secs < 1 || api.timeout_secs > 3600) {
    errors.timeout_secs = "请求超时应在 1~3600 秒";
  }
  return errors;
}

/** 开始提取前检查 API 配置，返回第一个缺失字段用于聚焦。 */
export function firstMissingApiField(api: ApiSettings): "base_url" | "model" | "api_key" | undefined {
  const errors = validateApi(api);
  return (["base_url", "model", "api_key"] as const).find((key) => errors[key]);
}

export interface ExtraBodyParseResult {
  value?: Record<string, unknown>;
  error?: string;
}

/**
 * 解析 extra_body JSON 输入：
 * - 留空 → `value: undefined`（保存时置空）；
 * - 合法 JSON 对象 → 原样返回；
 * - 数组/字符串/null/语法错误 → 返回可读错误，避免把脏数据发给后端。
 */
export function parseExtraBody(input: string): ExtraBodyParseResult {
  const text = input.trim();
  if (!text) return {};
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    return { error: `JSON 解析失败：${message}` };
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    return { error: 'extra_body 必须是 JSON 对象，例如 {"enable_thinking": false}' };
  }
  return { value: parsed as Record<string, unknown> };
}

/** settings.extra_body → 输入框文本；空对象/缺省时显示为空。 */
export function formatExtraBody(value?: Record<string, unknown>): string {
  if (!value || Object.keys(value).length === 0) return "";
  return JSON.stringify(value, null, 2);
}
