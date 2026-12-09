import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { FolderSearch, RefreshCw } from "lucide-react";

import { isTauriRuntime } from "../../ipc/commands";
import type { OcrMode } from "../../ipc/types";
import { useProject } from "../../store/useProject";
import { useSettings } from "../../store/useSettings";
import { toast } from "../../store/useToast";
import { Button } from "../ui/Button";
import { Segmented } from "../ui/Segmented";
import styles from "./settings.module.css";

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string };
  if (e?.hint) return `${e.message ?? "操作失败"}（${e.hint}）`;
  return String(e?.message ?? err);
}

export function RunSection() {
  const settings = useSettings((s) => s.settings);
  const setRun = useSettings((s) => s.setRun);
  const setFfmpegPaths = useSettings((s) => s.setFfmpegPaths);
  const save = useSettings((s) => s.save);
  const ffmpeg = useProject((s) => s.ffmpeg);
  const detecting = useProject((s) => s.detecting);
  const detect = useProject((s) => s.detect);

  const applyPaths = async (patch: { ffmpeg_path?: string; ffprobe_path?: string }) => {
    const next = { ...settings, ...patch };
    const result = await detect({ ffmpeg_path: next.ffmpeg_path, ffprobe_path: next.ffprobe_path });
    if (result?.ok) {
      setFfmpegPaths(patch);
      await save(next);
      toast.success(`FFmpeg 已就绪${result.version ? `（${result.version}）` : ""}`);
    } else {
      toast.error("FFmpeg 路径无效", result?.version ?? "请确认 ffmpeg 与 ffprobe 均可执行");
    }
  };

  const pick = async (kind: "ffmpeg" | "ffprobe") => {
    if (!isTauriRuntime()) {
      toast.info("浏览器预览模式无法选择本地文件", "请通过 npm run tauri dev 启动桌面端");
      return;
    }
    try {
      const picked = await openDialog({
        title: kind === "ffmpeg" ? "选择 ffmpeg 可执行文件" : "选择 ffprobe 可执行文件",
        multiple: false,
        directory: false,
      });
      if (typeof picked !== "string") return;
      await applyPaths(kind === "ffmpeg" ? { ffmpeg_path: picked } : { ffprobe_path: picked });
    } catch (err) {
      toast.error("选择文件失败", errorText(err));
    }
  };

  const redetect = async () => {
    const result = await detect({
      ffmpeg_path: settings.ffmpeg_path,
      ffprobe_path: settings.ffprobe_path,
    });
    if (result?.ok) toast.success(`重新检测成功${result.version ? `（${result.version}）` : ""}`);
    else toast.error("仍无法检测到 FFmpeg", result?.version ?? "请指定可执行文件路径");
  };

  return (
    <>
      <div className={styles.stack}>
        <span className={styles.rowLabel}>识别模式</span>
        <Segmented<OcrMode>
          label="识别模式"
          value={settings.run.mode}
          options={[
            { value: "bilingual", label: "双语" },
            { value: "zh", label: "仅中文" },
            { value: "en", label: "仅英文" },
          ]}
          onChange={(mode) => setRun({ mode })}
        />
      </div>

      <div className={styles.divider} />

      <div className={styles.stack}>
        <div className={styles.row}>
          <span className={styles.rowLabel}>
            FFmpeg
            <span className={styles.rowHint}> {ffmpeg?.version ?? "未检测"}</span>
          </span>
          <Button
            size="sm"
            variant="ghost"
            iconOnly
            aria-label="重新检测 FFmpeg"
            loading={detecting}
            onClick={() => void redetect()}
            icon={<RefreshCw size={13} />}
          />
        </div>
        <div className={styles.row}>
          <span className={styles.path} title={settings.ffmpeg_path ?? ffmpeg?.ffmpeg}>
            {settings.ffmpeg_path ?? ffmpeg?.ffmpeg ?? "—"}
          </span>
          <Button
            size="sm"
            variant="secondary"
            icon={<FolderSearch size={13} />}
            onClick={() => void pick("ffmpeg")}
          >
            选择…
          </Button>
        </div>
        <div className={styles.row}>
          <span className={styles.path} title={settings.ffprobe_path ?? ffmpeg?.ffprobe}>
            {settings.ffprobe_path ?? ffmpeg?.ffprobe ?? "—"}
          </span>
          <Button
            size="sm"
            variant="secondary"
            icon={<FolderSearch size={13} />}
            onClick={() => void pick("ffprobe")}
          >
            选择…
          </Button>
        </div>
        <p className={styles.note}>留空时从 PATH 与常见安装目录自动查找。</p>
      </div>
    </>
  );
}
