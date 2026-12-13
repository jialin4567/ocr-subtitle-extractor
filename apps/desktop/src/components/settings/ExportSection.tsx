import type { Encoding, ExportMode, OutputPolicy } from "../../ipc/types";
import { targetLanguageLabel } from "../../lib/settings";
import { useSettings } from "../../store/useSettings";
import { Segmented } from "../ui/Segmented";
import styles from "./settings.module.css";

export function ExportSection() {
  const settings = useSettings((s) => s.settings);
  const setExport = useSettings((s) => s.setExport);
  const setOutputPolicy = useSettings((s) => s.setOutputPolicy);
  const targetLanguage =
    settings.run.mode === "en" ? settings.run.target_language?.trim() : undefined;
  const foreignLabel = targetLanguage ? `仅外文（${targetLanguageLabel(targetLanguage)}）` : "仅外文";

  return (
    <>
      <div className={styles.stack}>
        <span className={styles.rowLabel}>导出语言</span>
        <Segmented<ExportMode>
          label="导出语言"
          value={settings.export.mode}
          options={[
            { value: "bilingual", label: "全部（原样/双语）", title: "原样导出识别到的中文与外语字幕" },
            { value: "zh", label: "仅主语言（中文）", title: "只导出中文主字幕" },
            { value: "en", label: foreignLabel, title: "只导出外语字幕" },
          ]}
          onChange={(mode) => setExport({ mode })}
        />
        <p className={styles.note}>
          导出「仅外文」时按其实际识别语言输出；识别模式为「仅外文」且指定语种时，将使用对应语种。
        </p>
      </div>

      <div className={styles.stack}>
        <span className={styles.rowLabel}>编码</span>
        <Segmented<Encoding>
          label="字幕编码"
          value={settings.export.encoding}
          options={[
            { value: "utf8", label: "UTF-8" },
            { value: "utf8bom", label: "UTF-8 BOM" },
          ]}
          onChange={(encoding) => setExport({ encoding })}
        />
      </div>

      <div className={styles.stack}>
        <span className={styles.rowLabel}>默认输出位置</span>
        <Segmented<OutputPolicy>
          label="默认输出位置"
          value={settings.output_policy}
          options={[
            { value: "video_dir", label: "视频同目录" },
            { value: "task_dir", label: "任务目录" },
          ]}
          onChange={(output_policy) => setOutputPolicy(output_policy)}
        />
        <p className={styles.note}>
          视频同目录：与视频同名的 .srt；任务目录：写入任务目录的 output.srt。
        </p>
      </div>
    </>
  );
}
