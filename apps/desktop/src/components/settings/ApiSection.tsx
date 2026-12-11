import { useState } from "react";
import { Copy, Eye, EyeOff } from "lucide-react";

import { copyText } from "../../lib/clipboard";
import { maskKey } from "../../lib/mask";
import { formatExtraBody, firstMissingApiField, parseExtraBody, validateApi } from "../../lib/settings";
import { testConnection } from "../../ipc/commands";
import type { IpcError } from "../../ipc/types";
import { useProject } from "../../store/useProject";
import { useSettings } from "../../store/useSettings";
import { toast } from "../../store/useToast";
import { Button } from "../ui/Button";
import { Field } from "../ui/Field";
import { Switch } from "../ui/Switch";
import styles from "./settings.module.css";

interface TestState {
  ok: boolean;
  text: string;
  details?: string;
}

export function ApiSection() {
  const api = useSettings((s) => s.settings.api);
  const mode = useSettings((s) => s.settings.run.mode);
  const cost = useSettings((s) => s.settings.cost_per_million_tokens);
  const setApi = useSettings((s) => s.setApi);
  const setCostPerMillionTokens = useSettings((s) => s.setCostPerMillionTokens);
  const preview = useProject((s) => s.preview);
  const [showKey, setShowKey] = useState(false);
  const [testing, setTesting] = useState(false);
  const [result, setResult] = useState<TestState | null>(null);
  const [extraBody, setExtraBody] = useState(() => formatExtraBody(api.extra_body));
  const [extraBodyError, setExtraBodyError] = useState<string | undefined>();

  const errors = validateApi(api);

  const commitExtraBody = () => {
    const parsed = parseExtraBody(extraBody);
    if (parsed.error) {
      setExtraBodyError(parsed.error);
      return;
    }
    setExtraBodyError(undefined);
    // 保存前统一格式；留空时把字段置为 undefined。
    setExtraBody(formatExtraBody(parsed.value));
    setApi({ extra_body: parsed.value });
  };

  const runTest = async () => {
    const missing = firstMissingApiField(api);
    if (missing) {
      setResult({ ok: false, text: "请先补全 Base URL、模型名与 API Key" });
      document.getElementById(`settings-${missing}`)?.focus();
      return;
    }
    setTesting(true);
    setResult(null);
    try {
      const smoke = await testConnection({
        api,
        mode,
        preview_jpeg_base64: preview?.jpeg_base64,
      });
      if (smoke.ok) {
        const parsed = smoke.parsed_n !== undefined ? ` · ${smoke.parsed_n} 条解析` : "";
        setResult({
          ok: true,
          text: `✓ 已连通 · ${(smoke.latency_ms / 1000).toFixed(1)}s${parsed} · ${smoke.tokens} tok`,
        });
      } else {
        const details = smoke.parse_error ?? smoke.content_excerpt;
        setResult({ ok: false, text: "✕ 已连接但解析失败", details });
      }
    } catch (err) {
      const e = err as IpcError;
      const details = `[${e.code ?? "unknown"}] ${e.message ?? String(err)}${e.hint ? `\n${e.hint}` : ""}`;
      setResult({ ok: false, text: `✕ ${e.message ?? "连通测试失败"}`, details });
    } finally {
      setTesting(false);
    }
  };

  const copyDetails = async () => {
    if (!result) return;
    const ok = await copyText(result.details ?? result.text);
    if (ok) toast.success("已复制详情");
    else toast.error("复制失败", "请手动选择文本复制");
  };

  return (
    <>
      <Field
        label="Base URL"
        htmlFor="settings-base_url"
        hint="例如 https://host/v1，缺失 /v1 时后端会自动补全"
        error={api.base_url.trim() ? errors.base_url : undefined}
      >
        <input
          id="settings-base_url"
          data-settings-field="base_url"
          value={api.base_url}
          placeholder="https://host/v1"
          autoComplete="off"
          spellCheck={false}
          onChange={(event) => setApi({ base_url: event.target.value })}
        />
      </Field>

      <Field label="模型" htmlFor="settings-model">
        <input
          id="settings-model"
          data-settings-field="model"
          value={api.model}
          placeholder="模型名称"
          autoComplete="off"
          spellCheck={false}
          onChange={(event) => setApi({ model: event.target.value })}
        />
      </Field>

      <Field label="API Key" htmlFor="settings-api_key" hint="日志与导出中仅出现脱敏值">
        <div className={styles.inline} style={{ flex: 1 }}>
          {showKey ? (
            <input
              id="settings-api_key"
              data-settings-field="api_key"
              type="text"
              value={api.api_key}
              placeholder="sk-…"
              autoComplete="off"
              spellCheck={false}
              onChange={(event) => setApi({ api_key: event.target.value })}
            />
          ) : (
            <input
              id="settings-api_key"
              data-settings-field="api_key"
              type="text"
              readOnly
              value={maskKey(api.api_key)}
              className={styles.mono}
              onFocus={() => setShowKey(true)}
            />
          )}
          <Button
            size="sm"
            variant="ghost"
            iconOnly
            aria-label={showKey ? "隐藏 API Key" : "显示 API Key"}
            onClick={() => setShowKey((v) => !v)}
            icon={showKey ? <EyeOff size={14} /> : <Eye size={14} />}
          />
        </div>
      </Field>

      <div className={styles.row}>
        <span className={styles.rowLabel}>
          使用 JSON 模式
          <span className={styles.rowHint}> · 中转站不支持时自动降级</span>
        </span>
        <Switch
          label="使用 JSON 模式"
          checked={api.json_object}
          onChange={(json_object) => setApi({ json_object })}
        />
      </div>

      <div className={styles.row}>
        <span className={styles.rowLabel}>
          关闭思考模式
          <span className={styles.rowHint}> · 推荐</span>
        </span>
        <Switch
          label="关闭思考模式（推荐）"
          checked={api.disable_thinking}
          onChange={(disable_thinking) => setApi({ disable_thinking })}
        />
      </div>
      <p className={styles.note}>
        千问/百炼会自动注入 <code>enable_thinking: false</code>，降低耗时与 Token 消耗。
      </p>

      <Field
        label="自定义额外参数（extra_body JSON）"
        htmlFor="settings-extra-body"
        hint='可选，例如 {"enable_thinking": false}；留空表示不发送'
        error={extraBodyError}
      >
        <textarea
          id="settings-extra-body"
          className={styles.textarea}
          value={extraBody}
          placeholder='{"enable_thinking": false}'
          spellCheck={false}
          onChange={(event) => {
            setExtraBody(event.target.value);
            if (extraBodyError) setExtraBodyError(undefined);
          }}
          onBlur={commitExtraBody}
        />
      </Field>

      <Field
        label="每百万 Token 单价（元）"
        htmlFor="settings-cost"
        hint="留空不显示费用；填写后任务队列会自动估算花费"
      >
        <input
          id="settings-cost"
          className={styles.number}
          type="number"
          min={0}
          step={0.1}
          placeholder="例如 2"
          value={cost ?? ""}
          onChange={(event) => {
            const raw = event.target.value.trim();
            if (!raw) {
              setCostPerMillionTokens(undefined);
              return;
            }
            const value = Number(raw);
            if (Number.isFinite(value) && value >= 0) setCostPerMillionTokens(value);
          }}
        />
      </Field>

      <div className={styles.inline}>
        <Button size="sm" variant="secondary" loading={testing} onClick={() => void runTest()}>
          测试连通
        </Button>
      </div>

      {result && (
        <div className={`${styles.result} ${result.ok ? styles.resultOk : styles.resultErr}`} role={result.ok ? "status" : "alert"}>
          <div className={styles.resultText}>
            <div>{result.text}</div>
            {result.details && (
              <div className={styles.mono} style={{ whiteSpace: "pre-wrap", marginTop: 4 }}>
                {result.details}
              </div>
            )}
          </div>
          {!result.ok && (
            <Button
              size="sm"
              variant="ghost"
              className={styles.copyButton}
              icon={<Copy size={12} />}
              aria-label="复制失败详情"
              onClick={() => void copyDetails()}
            >
              复制
            </Button>
          )}
        </div>
      )}

    </>
  );
}
