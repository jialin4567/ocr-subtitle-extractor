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

/** 与后端 RunSettings::validate 对齐的前端即时校验。 */
export function validateRun(run: RunSettings): FieldErrors {
  const errors: FieldErrors = {};
  if (!Number.isFinite(run.fps) || run.fps < 1 || run.fps > 5) {
    errors.fps = "fps 应在 1~5";
  }
  if (!Number.isInteger(run.batch_size) || run.batch_size < 4 || run.batch_size > 30) {
    errors.batch_size = "每批行数应在 4~30";
  }
  if (!Number.isFinite(run.iou_threshold) || run.iou_threshold < 0.5 || run.iou_threshold > 0.99) {
    errors.iou_threshold = "IoU 阈值应在 0.50~0.99";
  }
  if (!Number.isFinite(run.mad_threshold) || run.mad_threshold < 0 || run.mad_threshold > 0.1) {
    errors.mad_threshold = "MAD 阈值应在 0.000~0.100";
  }
  if (!Number.isInteger(run.stitch_width) || run.stitch_width < 512 || run.stitch_width > 4096) {
    errors.stitch_width = "拼图宽度应在 512~4096";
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
