import type { CacheDirInfoDto } from "../ipc/types";

/** 缓存目录模式标签；与 Rust 端 is_portable / is_custom 的优先级保持一致。 */
export function cacheModeLabel(info?: CacheDirInfoDto): string {
  if (!info) return "未知";
  if (info.is_custom) return "自定义目录";
  if (info.is_portable) return "便携模式";
  return "系统目录";
}
