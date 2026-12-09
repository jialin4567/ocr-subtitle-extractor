import { writeText as tauriWriteText } from "@tauri-apps/plugin-clipboard-manager";

import { isTauriRuntime } from "../ipc/commands";

/** 优先使用 Tauri 剪贴板插件；浏览器预览回退到 navigator.clipboard。 */
export async function copyText(text: string): Promise<boolean> {
  try {
    if (isTauriRuntime()) {
      await tauriWriteText(text);
      return true;
    }
    await navigator.clipboard?.writeText(text);
    return true;
  } catch {
    return false;
  }
}
