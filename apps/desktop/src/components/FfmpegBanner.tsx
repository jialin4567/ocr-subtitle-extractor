import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import { AlertTriangle, Copy, Download, FolderSearch, RefreshCw } from "lucide-react";

import { isTauriRuntime } from "../ipc/commands";
import { copyText } from "../lib/clipboard";
import { useProject } from "../store/useProject";
import { useSettings } from "../store/useSettings";
import { toast } from "../store/useToast";
import { Button } from "./ui/Button";
import styles from "./FfmpegBanner.module.css";

/** Windows 推荐下载（gyan.dev 提供现成 ffmpeg/ffprobe 构建）。 */
const DOWNLOAD_URL = "https://www.gyan.dev/ffmpeg/builds/";
const WINGET_CMD = "winget install Gyan.FFmpeg";

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string };
  if (e?.hint) return `${e.message ?? "操作失败"}（${e.hint}）`;
  return String(e?.message ?? err);
}

/** FFmpeg/FFprobe 缺失提示；手动指定后立即重检并恢复可用。 */
export function FfmpegBanner() {
  const ffmpeg = useProject((s) => s.ffmpeg);
  const detecting = useProject((s) => s.detecting);
  const detect = useProject((s) => s.detect);
  const setFfmpegPaths = useSettings((s) => s.setFfmpegPaths);
  const save = useSettings((s) => s.save);

  if (ffmpeg?.ok || (!ffmpeg && detecting)) return null;

  const redetect = async (overrides?: { ffmpeg_path?: string; ffprobe_path?: string }) => {
    const result = await detect(overrides);
    if (result?.ok) {
      // 始终合并内存中的最新设置，避免闭包里捕获的旧值覆盖刚修改的路径。
      const current = useSettings.getState().settings;
      const next = {
        ...current,
        ffmpeg_path: result.ffmpeg ?? current.ffmpeg_path,
        ffprobe_path: result.ffprobe ?? current.ffprobe_path,
      };
      setFfmpegPaths({ ffmpeg_path: next.ffmpeg_path, ffprobe_path: next.ffprobe_path });
      await save(next);
      toast.success(`FFmpeg 已就绪${result.version ? `（${result.version}）` : ""}`);
      return true;
    }
    toast.error("仍然无法检测到 FFmpeg", result?.version ?? "请确认 ffmpeg 与 ffprobe 都可用");
    return false;
  };

  const pickFfmpeg = async () => {
    if (!isTauriRuntime()) {
      toast.info("浏览器预览模式无法选择本地文件", "请通过 npm run tauri dev 启动桌面端");
      return;
    }
    try {
      const picked = await openDialog({
        title: "选择 ffmpeg 可执行文件",
        multiple: false,
        directory: false,
      });
      if (typeof picked !== "string") return;
      // 只传 ffmpeg：后端会优先自动推导同目录 ffprobe，避免旧的/无效的
      // ffprobe 设置阻止重新检测。
      await redetect({ ffmpeg_path: picked });
    } catch (err) {
      toast.error("选择文件失败", errorText(err));
    }
  };

  const openGuide = async () => {
    const url = DOWNLOAD_URL;
    try {
      if (isTauriRuntime()) await openUrl(url);
      else window.open(url, "_blank", "noopener,noreferrer");
    } catch {
      toast.info("无法打开下载页", url);
    }
  };

  const copyWinget = async () => {
    const ok = await copyText(WINGET_CMD);
    if (ok) toast.success("已复制安装命令", WINGET_CMD);
    else toast.error("复制失败", "请手动选择命令复制");
  };

  return (
    <div className={styles.banner} role="alert">
      <AlertTriangle size={15} className={styles.icon} aria-hidden="true" />
      <div className={styles.text}>
        <strong className={styles.title}>未检测到 FFmpeg，请先安装后继续</strong>
        <span className={styles.detail} title={ffmpeg?.version}>
          导入视频与开始提取已暂时禁用。Windows 推荐从 gyan.dev 下载解压后选择 ffmpeg.exe；macOS 可执行{" "}
          <code>brew install ffmpeg</code>。
        </span>
        <code className={styles.cmd}>{WINGET_CMD}</code>
      </div>
      <div className={styles.actions}>
        <Button size="sm" variant="ghost" icon={<Download size={13} aria-hidden="true" />} onClick={openGuide}>
          下载指引
        </Button>
        <Button
          size="sm"
          variant="ghost"
          icon={<Copy size={13} aria-hidden="true" />}
          onClick={() => void copyWinget()}
        >
          复制 winget 命令
        </Button>
        <Button
          size="sm"
          variant="secondary"
          icon={<FolderSearch size={13} aria-hidden="true" />}
          onClick={pickFfmpeg}
        >
          手动指定路径…
        </Button>
        <Button
          size="sm"
          variant="ghost"
          iconOnly
          aria-label="重新检测 FFmpeg"
          loading={detecting}
          onClick={() => void redetect()}
          icon={<RefreshCw size={13} aria-hidden="true" />}
        />
      </div>
    </div>
  );
}
