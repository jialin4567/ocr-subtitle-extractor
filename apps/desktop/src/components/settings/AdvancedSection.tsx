import { useState } from "react";

import type {
  BoxVisualGateProfile,
  DedupMode,
  EndTimeMode,
  PreOcrFilterMode,
} from "../../ipc/types";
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
  const setVad = useSettings((s) => s.setVad);
  const setPreOcrFilter = useSettings((s) => s.setPreOcrFilter);
  const setApi = useSettings((s) => s.setApi);
  const resetRun = useSettings((s) => s.resetRun);
  const run = settings.run;
  const vad = run.vad;
  const preOcrFilter = run.pre_ocr_filter;
  const errors = { ...validateRun(run), ...validateApi(settings.api) };
  const [drafts, setDrafts] = useState<Record<string, string>>({});

  const changeNumber = (key: string, raw: string, apply: (value: number) => void) => {
    if (raw.trim() === "") {
      setDrafts((prev) => ({ ...prev, [key]: raw }));
      return;
    }
    const value = Number(raw);
    if (!Number.isFinite(value)) {
      setDrafts((prev) => ({ ...prev, [key]: raw }));
      return;
    }
    setDrafts((prev) => {
      if (!(key in prev)) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });
    apply(value);
  };

  const clearDraft = (key: string) => {
    setDrafts((prev) => {
      if (!(key in prev)) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });
  };

  const draftValue = (key: string, value: number) => drafts[key] ?? String(value);

  const restore = () => {
    setDrafts({});
    resetRun();
    setApi({ concurrency: 12, timeout_secs: 120 });
    toast.info("已恢复高级参数默认值");
  };

  return (
    <>
      <Field
        label="抽帧帧率 fps"
        htmlFor="settings-fps"
        error={errors.fps}
        hint="默认 2，范围 1~10，支持小数；滑块可快速调节"
      >
        <input
          id="settings-fps"
          className={styles.number}
          type="number"
          min={1}
          max={10}
          step="any"
          value={draftValue("fps", run.fps)}
          onChange={(event) =>
            changeNumber("fps", event.target.value, (fps) => setRun({ fps }))
          }
          onBlur={() => clearDraft("fps")}
        />
        <input
          aria-label="抽帧帧率滑块"
          className={styles.range}
          type="range"
          min={1}
          max={10}
          step={0.5}
          value={Number.isFinite(run.fps) ? Math.min(10, Math.max(1, run.fps)) : 1}
          onChange={(event) => {
            clearDraft("fps");
            setRun({ fps: Number(event.target.value) });
          }}
        />
        <span className={styles.value}>{run.fps}</span>
      </Field>

      <Field
        label="一级像素差预筛阈值"
        htmlFor="settings-pixel-diff-thresh"
        error={errors.pixel_diff_thresh}
        hint="0 为关闭一级预筛，默认 25 跳过静止帧"
      >
        <input
          id="settings-pixel-diff-thresh"
          className={styles.number}
          type="number"
          min={0}
          max={255}
          step={1}
          value={draftValue("pixel_diff_thresh", run.pixel_diff_thresh)}
          onChange={(event) =>
            changeNumber("pixel_diff_thresh", event.target.value, (value) =>
              setRun({ pixel_diff_thresh: value }),
            )
          }
          onBlur={() => clearDraft("pixel_diff_thresh")}
        />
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

      <section className={styles.subgroup}>
        <h3 className={styles.groupTitle}>时间轴精细规则</h3>
        <Field
          label="最短持续时间（ms）"
          htmlFor="settings-min-duration"
          error={errors.min_duration_ms}
          hint="整数 0~10000 ms，默认 100"
        >
          <input
            id="settings-min-duration"
            className={styles.number}
            type="number"
            min={0}
            max={10000}
            step={1}
            value={draftValue("min_duration_ms", run.min_duration_ms)}
            onChange={(event) =>
              changeNumber("min_duration_ms", event.target.value, (value) =>
                setRun({ min_duration_ms: value }),
              )
            }
            onBlur={() => clearDraft("min_duration_ms")}
          />
        </Field>

        <div className={styles.stack}>
          <span className={styles.rowLabel}>结束时间判定</span>
          <Segmented<EndTimeMode>
            label="结束时间判定"
            value={run.end_time_mode}
            options={[
              { value: "next_frame", label: "下一帧时间" },
              { value: "last_frame", label: "末帧时间" },
            ]}
            onChange={(end_time_mode) => setRun({ end_time_mode })}
          />
          {errors.end_time_mode && <p className={styles.errorText}>{errors.end_time_mode}</p>}
        </div>

        <Field
          label="连续字幕最小间隔（ms）"
          htmlFor="settings-min-gap"
          error={errors.min_gap_ms}
          hint="整数 0~5000 ms，默认 1ms 防重叠闪烁，0 为关闭"
        >
          <input
            id="settings-min-gap"
            className={styles.number}
            type="number"
            min={0}
            max={5000}
            step={1}
            value={draftValue("min_gap_ms", run.min_gap_ms)}
            onChange={(event) =>
              changeNumber("min_gap_ms", event.target.value, (value) =>
                setRun({ min_gap_ms: value }),
              )
            }
            onBlur={() => clearDraft("min_gap_ms")}
          />
        </Field>
      </section>

      <section className={styles.subgroup}>
        <h3 className={styles.groupTitle}>锚点去重框拓展系数</h3>
        <div className={styles.fieldGrid}>
          <Field
            label="横向拓展系数"
            htmlFor="settings-anchor-expand-x"
            error={errors.anchor_expand_x}
            hint="相对字高比例，0~5，默认 0.1"
          >
            <input
              id="settings-anchor-expand-x"
              className={styles.number}
              type="number"
              min={0}
              max={5}
              step={0.05}
              value={draftValue("anchor_expand_x", run.anchor_expand_x)}
              onChange={(event) =>
                changeNumber("anchor_expand_x", event.target.value, (value) =>
                  setRun({ anchor_expand_x: value }),
                )
              }
              onBlur={() => clearDraft("anchor_expand_x")}
            />
          </Field>
          <Field
            label="纵向拓展系数"
            htmlFor="settings-anchor-expand-y"
            error={errors.anchor_expand_y}
            hint="相对字高比例，0~5，默认 0"
          >
            <input
              id="settings-anchor-expand-y"
              className={styles.number}
              type="number"
              min={0}
              max={5}
              step={0.05}
              value={draftValue("anchor_expand_y", run.anchor_expand_y)}
              onChange={(event) =>
                changeNumber("anchor_expand_y", event.target.value, (value) =>
                  setRun({ anchor_expand_y: value }),
                )
              }
              onBlur={() => clearDraft("anchor_expand_y")}
            />
          </Field>
        </div>
      </section>

      <section className={styles.subgroup}>
        <h3 className={styles.groupTitle}>Silero VAD 人声预筛</h3>
        <div className={styles.row}>
          <span className={styles.rowLabel}>
            任务开始前自动进行人声检测
            <span className={styles.rowHint}> · 过滤静音画面道具杂字并提速</span>
          </span>
          <Switch
            label="任务开始前自动进行人声检测"
            checked={vad.enabled}
            onChange={(enabled) => setVad({ enabled })}
          />
        </div>
        <p className={styles.note}>
          默认开启。开启后先由 Silero VAD 识别语音段，再针对语音区间抽帧与识别，兼顾短促叹词召回与静音跳帧；关闭后仍可调整下方参数。
        </p>
        {errors.vad && (
          <p className={styles.errorText} role="alert">
            {errors.vad}
          </p>
        )}

        <div className={styles.fieldGrid}>
          <Field
            label="人声阈值"
            htmlFor="settings-vad-threshold"
            hint="范围 0.05~1.0，默认 0.35"
          >
            <input
              id="settings-vad-threshold"
              className={styles.number}
              type="number"
              min={0.05}
              max={1}
              step="any"
              value={draftValue("vad_threshold", vad.threshold)}
              onChange={(event) =>
                changeNumber("vad_threshold", event.target.value, (value) =>
                  setVad({ threshold: value }),
                )
              }
              onBlur={() => clearDraft("vad_threshold")}
            />
          </Field>
          <Field
            label="迟滞阈值"
            htmlFor="settings-vad-hysteresis"
            hint="范围 0~1.0，默认 0.12"
          >
            <input
              id="settings-vad-hysteresis"
              className={styles.number}
              type="number"
              min={0}
              max={1}
              step="any"
              value={draftValue("vad_hysteresis", vad.hysteresis)}
              onChange={(event) =>
                changeNumber("vad_hysteresis", event.target.value, (value) =>
                  setVad({ hysteresis: value }),
                )
              }
              onBlur={() => clearDraft("vad_hysteresis")}
            />
          </Field>
        </div>

        <div className={styles.fieldGrid}>
          <Field
            label="最短人声（ms）"
            htmlFor="settings-vad-min-speech"
            hint="范围 0~60000 ms，默认 64"
          >
            <input
              id="settings-vad-min-speech"
              className={styles.number}
              type="number"
              min={0}
              max={60000}
              step={1}
              value={draftValue("vad_min_speech_ms", vad.min_speech_ms)}
              onChange={(event) =>
                changeNumber("vad_min_speech_ms", event.target.value, (value) =>
                  setVad({ min_speech_ms: value }),
                )
              }
              onBlur={() => clearDraft("vad_min_speech_ms")}
            />
          </Field>
          <Field
            label="最短静音（ms）"
            htmlFor="settings-vad-min-silence"
            hint="范围 0~60000 ms，默认 100"
          >
            <input
              id="settings-vad-min-silence"
              className={styles.number}
              type="number"
              min={0}
              max={60000}
              step={1}
              value={draftValue("vad_min_silence_ms", vad.min_silence_ms)}
              onChange={(event) =>
                changeNumber("vad_min_silence_ms", event.target.value, (value) =>
                  setVad({ min_silence_ms: value }),
                )
              }
              onBlur={() => clearDraft("vad_min_silence_ms")}
            />
          </Field>
        </div>

        <Field
          label="前后留白（ms）"
          htmlFor="settings-vad-pad"
          hint="范围 0~10000 ms，默认 100"
        >
          <input
            id="settings-vad-pad"
            className={styles.number}
            type="number"
            min={0}
            max={10000}
            step={1}
            value={draftValue("vad_pad_ms", vad.pad_ms)}
            onChange={(event) =>
              changeNumber("vad_pad_ms", event.target.value, (value) =>
                setVad({ pad_ms: value }),
              )
            }
            onBlur={() => clearDraft("vad_pad_ms")}
          />
        </Field>
      </section>

      <section className={styles.subgroup}>
        <h3 className={styles.groupTitle}>OCR 前静音双向过滤</h3>
        <div className={styles.stack}>
          <span className={styles.rowLabel}>过滤模式</span>
          <Segmented<PreOcrFilterMode>
            label="OCR 前静音双向过滤模式"
            value={preOcrFilter.mode}
            options={[
              {
                value: "observe",
                label: "观察记录（默认）",
                title: "观察记录（默认 · 仅诊断不拦截）",
              },
              {
                value: "enforce",
                label: "启用拦截",
                title: "启用拦截（仅静音且视觉可信无字字幕行 / Box 视觉门控）",
              },
              { value: "off", label: "关闭", title: "关闭前置过滤" },
            ]}
            onChange={(mode) => setPreOcrFilter({ mode })}
          />
        </div>
        <div className={styles.stack}>
          <span className={styles.rowLabel}>非主字幕空帧门控（Box）</span>
          <Segmented<BoxVisualGateProfile>
            label="非主字幕空帧门控（Box）"
            value={preOcrFilter.box_visual_gate}
            options={[
              { value: "off", label: "关闭" },
              { value: "conservative", label: "保守" },
              { value: "balanced", label: "平衡" },
              { value: "strict", label: "严格" },
            ]}
            onChange={(box_visual_gate) => setPreOcrFilter({ box_visual_gate })}
          />
        </div>
        <p className={styles.note}>
          主字幕（Anchor）的静音 + 视觉过滤与上方模式联动：观察记录会照常完成全部 OCR 并在区域目录写入
          pre_ocr_decisions.jsonl 供实测核对零漏字，启用拦截仅对静音且视觉可信无字的字幕行生效。
          非主字幕区域框（Box）纯视觉门控默认关闭（保护传统单框主字幕），开启「保守 / 平衡 /
          严格」后完全不依赖 VAD 音频，在「仅观测」下记录统计、在「启用拦截」下真正省费拦截空帧。
        </p>
        {preOcrFilter.mode === "off" && preOcrFilter.box_visual_gate !== "off" && (
          <p className={styles.note}>
            当前全局 OCR 前过滤模式为「关闭」，Box 门控暂不生效；请将上方模式切换为「观察记录（仅观测）」或「启用拦截」。
          </p>
        )}
        {!vad.enabled && (
          <p className={styles.note}>
            当前已关闭 VAD 语音检测，静音双向过滤会自动降级放行（不生效）；Box 纯视觉门控不依赖 VAD 音频，仍可独立生效。
          </p>
        )}
        {errors.pre_ocr_filter && (
          <p className={styles.errorText} role="alert">
            {errors.pre_ocr_filter}
          </p>
        )}
      </section>

      <div className={styles.inline}>
        <Button size="sm" variant="ghost" onClick={restore}>
          恢复默认
        </Button>
      </div>
    </>
  );
}
