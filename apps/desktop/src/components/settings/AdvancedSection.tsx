import type { DedupMode } from "../../ipc/types";
import { validateApi, validateRun } from "../../lib/settings";
import { useSettings } from "../../store/useSettings";
import { toast } from "../../store/useToast";
import { Button } from "../ui/Button";
import { Field } from "../ui/Field";
import { Segmented } from "../ui/Segmented";
import { Switch } from "../ui/Switch";
import styles from "./settings.module.css";

export function AdvancedSection() {
  const settings = useSettings((s) => s.settings);
  const setRun = useSettings((s) => s.setRun);
  const setApi = useSettings((s) => s.setApi);
  const resetRun = useSettings((s) => s.resetRun);
  const run = settings.run;
  const errors = { ...validateRun(run), ...validateApi(settings.api) };

  const restore = () => {
    resetRun();
    setApi({ concurrency: 12, timeout_secs: 120 });
    toast.info("已恢复高级参数默认值");
  };

  return (
    <>
      <Field label="抽帧帧率 fps" htmlFor="settings-fps" error={errors.fps} hint="默认 2，范围 1~5">
        <input
          id="settings-fps"
          className={styles.range}
          type="range"
          min={1}
          max={5}
          step={1}
          value={run.fps}
          onChange={(event) => setRun({ fps: Number(event.target.value) })}
        />
        <span className={styles.value}>{run.fps}</span>
      </Field>

      <div className={styles.stack}>
        <span className={styles.rowLabel}>去重算法</span>
        <Segmented<DedupMode>
          label="去重算法"
          value={run.dedup_mode}
          options={[
            { value: "iou", label: "IoU" },
            { value: "mad", label: "MAD" },
          ]}
          onChange={(dedup_mode) => setRun({ dedup_mode })}
        />
      </div>

      <div className={styles.row}>
        <span className={styles.rowLabel}>
          本地模型辅助去重
          <span className={styles.rowHint}>
            {" "}
            · 先用内置小模型过滤无字幕帧并在文字区局部去重，防止静止背景吞掉短字幕并节省 Token（快语速短剧建议 fps=3）
          </span>
        </span>
        <Switch
          label="本地模型辅助去重"
          checked={run.text_det_dedup ?? true}
          onChange={(text_det_dedup) => setRun({ text_det_dedup })}
        />
      </div>

      <div className={styles.controlRow}>
        <Field label="IoU 阈值" htmlFor="settings-iou" error={errors.iou_threshold}>
          <input
            id="settings-iou"
            className={styles.number}
            type="number"
            min={0.5}
            max={0.99}
            step={0.01}
            value={run.iou_threshold}
            disabled={run.dedup_mode !== "iou"}
            onChange={(event) => {
              const value = Number(event.target.value);
              if (Number.isFinite(value)) setRun({ iou_threshold: value });
            }}
          />
        </Field>
        <Field label="MAD 阈值" htmlFor="settings-mad" error={errors.mad_threshold}>
          <input
            id="settings-mad"
            className={styles.number}
            type="number"
            min={0}
            max={0.1}
            step={0.005}
            value={run.mad_threshold}
            disabled={run.dedup_mode !== "mad"}
            onChange={(event) => {
              const value = Number(event.target.value);
              if (Number.isFinite(value)) setRun({ mad_threshold: value });
            }}
          />
        </Field>
      </div>

      <div className={styles.stack}>
        <span className={styles.rowLabel}>拼图宽度</span>
        <Segmented<string>
          label="拼图宽度"
          value={String(run.stitch_width)}
          options={[
            { value: "1024", label: "1024" },
            { value: "1280", label: "1280" },
          ]}
          onChange={(value) => setRun({ stitch_width: Number(value) })}
        />
        {errors.stitch_width && <p className={styles.errorText}>{errors.stitch_width}</p>}
      </div>

      <Field
        label="每批行数"
        htmlFor="settings-batch"
        error={errors.batch_size}
        hint="范围 4~30，默认 12（行数越小单批越快，行数越大越省输入 Token）"
      >
        <input
          id="settings-batch"
          className={styles.range}
          type="range"
          min={4}
          max={30}
          step={1}
          value={run.batch_size}
          onChange={(event) => setRun({ batch_size: Number(event.target.value) })}
        />
        <span className={styles.value}>{run.batch_size}</span>
      </Field>

      <Field
        label="并发请求"
        htmlFor="settings-concurrency"
        error={errors.concurrency}
        hint="范围 1~32，默认 12（建议配合 RPM 限速按服务商配额调节）"
      >
        <input
          id="settings-concurrency"
          className={styles.range}
          type="range"
          min={1}
          max={32}
          step={1}
          value={settings.api.concurrency}
          onChange={(event) => setApi({ concurrency: Number(event.target.value) })}
        />
        <span className={styles.value}>{settings.api.concurrency}</span>
      </Field>

      <Field
        label="请求超时（秒）"
        htmlFor="settings-timeout"
        error={errors.timeout_secs}
        hint="默认 120"
      >
        <input
          id="settings-timeout"
          className={styles.number}
          type="number"
          min={1}
          max={3600}
          step={10}
          value={settings.api.timeout_secs}
          onChange={(event) => {
            const value = Number(event.target.value);
            if (Number.isFinite(value)) setApi({ timeout_secs: value });
          }}
        />
      </Field>

      <div className={styles.inline}>
        <Button size="sm" variant="ghost" onClick={restore}>
          恢复默认
        </Button>
      </div>
    </>
  );
}
