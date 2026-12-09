import type { ApiSettings, RunSettings } from "../ipc/types";

export type FieldErrors = Partial<Record<keyof RunSettings | keyof ApiSettings, string>>;

/** 与后端 RunSettings::validate 对齐的前端即时校验。 */
export function validateRun(run: RunSettings): FieldErrors {
  const errors: FieldErrors = {};
  if (!Number.isFinite(run.fps) || run.fps < 1 || run.fps > 5) {
    errors.fps = "fps 应在 1~5";
  }
  if (!Number.isInteger(run.batch_size) || run.batch_size < 15 || run.batch_size > 20) {
    errors.batch_size = "每批行数应在 15~20";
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
  if (!Number.isInteger(api.concurrency) || api.concurrency < 3 || api.concurrency > 5) {
    errors.concurrency = "并发数应在 3~5";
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
