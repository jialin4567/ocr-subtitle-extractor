import { writeText as tauriWriteText } from "@tauri-apps/plugin-clipboard-manager";

import { isTauriRuntime, reportClientLog } from "../ipc/commands";

/**
 * 通过隐藏只读 textarea + document.execCommand("copy") 兜底写入剪贴板。
 * 节点创建、挂载、选中、执行与清理全部处于受保护的 try/catch/finally 生命周期内，
 * 且 finally 中每项清理彼此独立，单步失败不跳过后续步骤。
 */
function writeViaExecCommand(text: string): boolean {
  if (
    typeof document === "undefined" ||
    !document.body ||
    typeof document.execCommand !== "function"
  ) {
    return false;
  }

  type FocusTarget = {
    isConnected?: boolean;
    focus?: () => void;
  };

  const activeElement = document.activeElement;
  const previousActive: FocusTarget | null =
    activeElement && typeof activeElement === "object"
      ? (activeElement as unknown as FocusTarget)
      : null;

  let textarea: HTMLTextAreaElement | null = null;
  try {
    textarea = document.createElement("textarea");
    textarea.value = text;
    textarea.setAttribute("readonly", "");
    textarea.style.position = "fixed";
    textarea.style.opacity = "0";
    textarea.style.pointerEvents = "none";
    textarea.style.left = "-9999px";
    document.body.appendChild(textarea);

    textarea.focus();
    textarea.select();
    textarea.setSelectionRange(0, text.length);
    return document.execCommand("copy") === true;
  } catch {
    return false;
  } finally {
    const temporaryNode = textarea;
    if (temporaryNode) {
      try {
        temporaryNode.value = "";
      } catch {
        // 清空失败仍须继续清理 DOM 节点。
      }
      try {
        temporaryNode.remove();
      } catch {
        try {
          temporaryNode.parentNode?.removeChild(temporaryNode);
        } catch {
          // 节点移除失败不得影响后续焦点恢复。
        }
      }
    }
    if (
      previousActive &&
      previousActive.isConnected === true &&
      typeof previousActive.focus === "function"
    ) {
      try {
        previousActive.focus();
      } catch {
        // 恢复焦点失败不影响复制结果，也不得向调用方抛出。
      }
    }
  }
}

/**
 * 多级稳妥写入剪贴板：
 * 1. Tauri 运行时优先用剪贴板插件（tauri_plugin）；
 * 2. 回退到 `navigator.clipboard.writeText`（navigator_clipboard）；
 * 3. 再回退到隐藏 `<textarea>` + `document.execCommand("copy")`（exec_command）；
 * 4. 全部失败时上报仅含静态通道标识的脱敏诊断并返回 `false`。
 *
 * 诊断日志绝不读取异常对象的 name/message/字符串值/对象标签，也不从 text 派生任何字段。
 */
export async function copyText(text: string): Promise<boolean> {
  const inTauri = isTauriRuntime();
  let tauriUnavailable = false;

  if (inTauri) {
    try {
      await tauriWriteText(text);
      return true;
    } catch {
      tauriUnavailable = true;
    }
  }

  if (
    typeof navigator !== "undefined" &&
    navigator.clipboard &&
    typeof navigator.clipboard.writeText === "function"
  ) {
    try {
      await navigator.clipboard.writeText(text);
      if (tauriUnavailable) {
        void reportClientLog(
          "warn",
          "clipboard",
          "通道 tauri_plugin 失败，已由 navigator_clipboard 兜底",
        );
      }
      return true;
    } catch {
      // 浏览器剪贴板失败，继续尝试 exec_command。
    }
  }

  if (writeViaExecCommand(text)) {
    if (tauriUnavailable) {
      void reportClientLog(
        "warn",
        "clipboard",
        "通道 tauri_plugin 失败，已由 exec_command 兜底",
      );
    }
    return true;
  }

  void reportClientLog(
    "warn",
    "clipboard",
    "剪贴板写入全部失败：tauri_plugin/navigator_clipboard/exec_command 均未成功",
  );
  return false;
}
