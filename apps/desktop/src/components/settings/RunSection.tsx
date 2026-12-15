import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { FolderSearch, RefreshCw } from "lucide-react";

import { isTauriRuntime } from "../../ipc/commands";
import type { OcrMode } from "../../ipc/types";
import { TARGET_LANGUAGES } from "../../lib/settings";
import { useProject } from "../../store/useProject";
import { useSettings } from "../../store/useSettings";
import { toast } from "../../store/useToast";
import { Button } from "../ui/Button";
import { Segmented } from "../ui/Segmented";
import { Select } from "../ui/Select";
import styles from "./settings.module.css";

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string };
  if (e?.hint) return `${e.message ?? "操作失败"}（${e.hint}）`;
  return String(e?.message ?? err);
}

/** 采样间隔 ↔ 底层 fps（1~5）的直观映射；0.2s = 5fps，1s = 1fps。 */
const SAMPLE_INTERVALS: { value: string; label: string }[] = [
  { value: "1", label: "1s" },
  { value: "2", label: "0.5s" },
  { value: "3", label: "0.33s" },
  { value: "4", label: "0.25s" },
  { value: "5", label: "0.2s" },
];

const MODE_NOTES: Record<OcrMode, string> = {
  auto: "自动识别：画面出现什么语言就原样提取，适合语种未知或混排影片。",
  bilingual: "双语：同时提取中文与外语字幕，适合双语对照或中外混排影片。",
  zh: "仅中文：只提取中文字幕，忽略外语台词与画面外文。",
  en: "仅外文：只提取外语字幕，可进一步指定目标语种。",
};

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
            { value: "auto", label: "自动识别", title: "原样识别画面中的任意语言（单语或双语）" },
            { value: "bilingual", label: "双语", title: "同时提取中文与外语字幕" },
            { value: "zh", label: "仅中文", title: "只提取中文字幕" },
            { value: "en", label: "仅外文", title: "只提取外语字幕，可进一步指定目标语种" },
          ]}
          onChange={(mode) => setRun({ mode })}
        />
        <p className={styles.note}>{MODE_NOTES[settings.run.mode]}</p>
      </div>

      {settings.run.mode === "en" && (
        <div className={styles.stack}>
          <span className={styles.rowLabel}>目标语种</span>
          <Select
            aria-label="目标语种"
            value={settings.run.target_language ?? ""}
            options={[
              { value: "", label: "自动外文（不限）" },
              ...TARGET_LANGUAGES.map((item) => ({ value: item.value, label: item.label })),
            ]}
            onChange={(event) =>
              setRun({ target_language: event.target.value || undefined })
            }
          />
          <p className={styles.note}>
            选择具体语种后只提取该语言；保留「自动外文」则提取任意非中文外语。
          </p>
        </div>
      )}

      <div className={styles.stack}>
        <div className={styles.row}>
          <span className={styles.rowLabel}>采样间隔</span>
          <span className={styles.rowHint}>
            当前每秒 {settings.run.fps} 帧
          </span>
        </div>
        <Segmented<string>
          label="采样间隔"
          value={String(settings.run.fps)}
          options={SAMPLE_INTERVALS.map((item) => ({
            value: item.value,
            label: item.label,
            title: `每 ${item.label} 采样 1 帧（${item.value} fps）`,
          }))}
          onChange={(value) => setRun({ fps: Number(value) })}
        />
        <p className={styles.note}>
          底层按 <code>settings.run.fps</code> 保存（1~5 fps）；如 2 fps 即每 0.5 秒采样 1 帧。
        </p>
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
