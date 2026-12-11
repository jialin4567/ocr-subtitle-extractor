import { save as saveDialog } from "@tauri-apps/plugin-dialog";

import { isTauriRuntime } from "../ipc/commands";
import type { SubtitleFormat } from "../ipc/types";
import { ASS_OVERWRITE_MESSAGE, useProof } from "../store/useProof";
import { toast } from "../store/useToast";
import { formatFromPath, replaceExtension } from "./proof";

export function baseFileName(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

function safeAssSaveAsDefault(sourcePath: string, currentPath?: string): string {
  const candidate = replaceExtension(sourcePath, "ass");
  if (currentPath && candidate.toLowerCase() === currentPath.toLowerCase()) {
    return sourcePath.replace(/(\.[^./\\]+)$/, ".edited$1");
  }
  return candidate;
}

export async function saveProofAsWithDialog(
  format: SubtitleFormat,
  flushEditor?: () => void,
): Promise<boolean> {
  flushEditor?.();
  if (!isTauriRuntime()) {
    toast.info("浏览器预览模式无法选择保存路径", "请通过 npm run tauri dev 启动桌面端");
    return false;
  }
  const state = useProof.getState();
  const sourcePath = state.filePath ?? `subtitle.${format}`;
  const defaultPath =
    format === "ass"
      ? safeAssSaveAsDefault(sourcePath, state.filePath)
      : replaceExtension(sourcePath, format);
  try {
    const picked = await saveDialog({
      title: `另存为 ${format.toUpperCase()}`,
      defaultPath,
      filters: [{ name: `${format.toUpperCase()} 字幕`, extensions: [format] }],
    });
    if (!picked) return false;
    const ok = await state.saveAs(picked, format);
    if (ok) {
      toast.success("字幕已另存", `${format.toUpperCase()} · ${baseFileName(picked)}`);
    } else {
      toast.error("另存字幕失败", useProof.getState().error);
    }
    return ok;
  } catch (err) {
    toast.error("打开保存对话框失败", String((err as Error)?.message ?? err));
    return false;
  }
}

/**
 * 带 `.ass` 防有损原位覆盖保护的保存入口：
 * - 非 `.ass` 直接原位保存；
 * - `.ass` 禁止原位覆盖并提示用户，自动引导「另存为」。
 */
export async function saveProofWithGuard(flushEditor?: () => void): Promise<boolean> {
  flushEditor?.();
  const state = useProof.getState();
  const filePath = state.filePath;
  if (!filePath) return false;
  if (formatFromPath(filePath) === "ass") {
    toast.info(ASS_OVERWRITE_MESSAGE);
    return await saveProofAsWithDialog("ass", flushEditor);
  }
  const ok = await state.save();
  if (ok) {
    toast.success("字幕已保存", baseFileName(useProof.getState().filePath ?? filePath));
  } else {
    toast.error("保存字幕失败", useProof.getState().error);
  }
  return ok;
}
