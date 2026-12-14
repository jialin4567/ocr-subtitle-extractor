import type { SubtitleWrap } from "../ipc/types";

/** 无包装：前缀与后缀均为空，与 Rust `SubtitleWrap::is_empty` 语义一致。 */
export const EMPTY_SUBTITLE_WRAP: SubtitleWrap = { prefix: "", suffix: "" };

export interface SubtitleWrapPreset {
  /** 稳定标识，供测试与无障碍标签使用。 */
  id: string;
  /** 触发按钮与预设格上的短标签。 */
  label: string;
  prefix: string;
  suffix: string;
}

/** 内置首尾包装预设；「无」即前后缀都为空。 */
export const SUBTITLE_WRAP_PRESETS: SubtitleWrapPreset[] = [
  { id: "none", label: "无", prefix: "", suffix: "" },
  { id: "paren", label: "()", prefix: "(", suffix: ")" },
  { id: "fullwidth-paren", label: "（）", prefix: "（", suffix: "）" },
  { id: "square", label: "[]", prefix: "[", suffix: "]" },
  { id: "fullwidth-square", label: "【】", prefix: "【", suffix: "】" },
  { id: "corner", label: "「」", prefix: "「", suffix: "」" },
];

/** 运行时归一化：缺省/空值统一为 `""`，避免把 `undefined` 透传给后端。 */
export function normalizeSubtitleWrap(wrap?: Partial<SubtitleWrap> | null): SubtitleWrap {
  return {
    prefix: wrap?.prefix ?? "",
    suffix: wrap?.suffix ?? "",
  };
}

/** 与 Rust `SubtitleWrap::is_empty` 一致：前后缀都为空才视为未配置。 */
export function subtitleWrapIsEmpty(wrap?: Partial<SubtitleWrap> | null): boolean {
  return !wrap || ((wrap.prefix ?? "") === "" && (wrap.suffix ?? "") === "");
}

/** 命中内置预设时返回预设 id，自定义前后缀返回 `custom`。 */
export function subtitleWrapPresetId(wrap?: Partial<SubtitleWrap> | null): string {
  const prefix = wrap?.prefix ?? "";
  const suffix = wrap?.suffix ?? "";
  return (
    SUBTITLE_WRAP_PRESETS.find((p) => p.prefix === prefix && p.suffix === suffix)?.id ??
    "custom"
  );
}

/** 触发按钮上的回显文本：预设显示短标签，自定义显示「前缀…后缀」。 */
export function subtitleWrapLabel(wrap?: Partial<SubtitleWrap> | null): string {
  if (subtitleWrapIsEmpty(wrap)) return "无";
  const preset = SUBTITLE_WRAP_PRESETS.find(
    (p) => p.prefix === (wrap?.prefix ?? "") && p.suffix === (wrap?.suffix ?? ""),
  );
  if (preset) return preset.label;
  return `${wrap?.prefix ?? ""}…${wrap?.suffix ?? ""}`;
}

/** 弹层内的效果示例，帮助确认空前缀/空后缀的自定义组合。 */
export function subtitleWrapPreview(wrap?: Partial<SubtitleWrap> | null): string {
  return `${wrap?.prefix ?? ""}示例字幕${wrap?.suffix ?? ""}`;
}
