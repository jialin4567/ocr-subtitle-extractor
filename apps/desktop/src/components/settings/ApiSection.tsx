import { useEffect, useState, type ChangeEvent } from "react";
import { Copy, Eye, EyeOff } from "lucide-react";

import { copyText } from "../../lib/clipboard";
import { maskKey } from "../../lib/mask";
import { formatExtraBody, firstMissingApiField, parseExtraBody, validateApi, validateReviewSettings } from "../../lib/settings";
import { testConnection } from "../../ipc/commands";
import type { Currency, IpcError } from "../../ipc/types";
import { useProject } from "../../store/useProject";
import { useSettings } from "../../store/useSettings";
import { toast } from "../../store/useToast";
import { Button } from "../ui/Button";
import { Field } from "../ui/Field";
import { Select } from "../ui/Select";
import { Switch } from "../ui/Switch";
import styles from "./settings.module.css";

interface TestState {
  ok: boolean;
  text: string;
  details?: string;
}

function costValue(event: ChangeEvent<HTMLInputElement>): number | undefined {
  const raw = event.target.value.trim();
  if (!raw) return undefined;
  const value = Number(raw);
  return Number.isFinite(value) && value >= 0 ? value : undefined;
}

export function ApiSection() {
  const settings = useSettings((s) => s.settings);
  const api = settings.api;
  const profiles = settings.profiles;
  const currency = settings.currency;
  const combinedCost = settings.cost_per_million_tokens;
  const activeProfile = profiles.find((p) => p.id === settings.active_ocr_profile_id);
  const mode = settings.run.mode;
  const setApi = useSettings((s) => s.setApi);
  const setInputCost = useSettings((s) => s.setInputCost);
  const setOutputCost = useSettings((s) => s.setOutputCost);
  const setCurrency = useSettings((s) => s.setCurrency);
  const setCostPerMillionTokens = useSettings((s) => s.setCostPerMillionTokens);
  const addProfile = useSettings((s) => s.addProfile);
  const renameProfile = useSettings((s) => s.renameProfile);
  const removeProfile = useSettings((s) => s.removeProfile);
  const setActiveOcrProfileId = useSettings((s) => s.setActiveOcrProfileId);
  const setActiveReviewProfileId = useSettings((s) => s.setActiveReviewProfileId);
  const setReviewConcurrency = useSettings((s) => s.setReviewConcurrency);
  const setReviewBatchSize = useSettings((s) => s.setReviewBatchSize);
  const preview = useProject((s) => s.preview);
  const [showKey, setShowKey] = useState(false);
  const [testing, setTesting] = useState(false);
  const [result, setResult] = useState<TestState | null>(null);
  const activeProfileId = settings.active_ocr_profile_id;
  const serializedExtraBody = formatExtraBody(api.extra_body);
  const [extraBodyDraft, setExtraBodyDraft] = useState<{
    profileId: string | undefined;
    text: string;
  }>(() => ({
    profileId: activeProfileId,
    text: serializedExtraBody,
  }));
  const [extraBodyError, setExtraBodyError] = useState<string | undefined>();
  // 配置档名称使用本地草稿：允许输入过程中清空，避免 rename 拒绝空串导致删不掉最后一个字符。
  const [nameDraft, setNameDraft] = useState(activeProfile?.name ?? "");

  useEffect(() => {
    setExtraBodyDraft({
      profileId: activeProfileId,
      text: serializedExtraBody,
    });
    setExtraBodyError(undefined);
  }, [activeProfileId, serializedExtraBody]);

  useEffect(() => {
    setNameDraft(activeProfile?.name ?? "");
  }, [activeProfile?.id, activeProfile?.name]);

  const commitProfileName = () => {
    if (!activeProfile) return;
    const next = nameDraft.trim();
    if (next) {
      if (next !== activeProfile.name) renameProfile(activeProfile.id, next);
      setNameDraft(next);
      return;
    }
    // 清空后失焦/回车：回退为原名称，绝不写入空档位名。
    setNameDraft(activeProfile.name);
  };

  const errors = validateApi(api);
  const reviewErrors = validateReviewSettings(settings);

  const profileOptions = [
    {
      value: "",
      label: profiles.length > 0 ? "不使用配置档（手动 API）" : "默认（手动 API）",
    },
    ...profiles.map((profile) => ({ value: profile.id, label: profile.name || profile.id })),
  ];

  const commitExtraBody = () => {
    // 失焦提交前校验草稿绑定的档位 ID 与当前活跃档位一致，防止切换档位时串写旧档草稿。
    const currentProfileId = useSettings.getState().settings.active_ocr_profile_id;
    if (
      extraBodyDraft.profileId !== activeProfileId ||
      extraBodyDraft.profileId !== currentProfileId
    ) {
      return;
    }
    const parsed = parseExtraBody(extraBodyDraft.text);
    if (parsed.error) {
      setExtraBodyError(parsed.error);
      return;
    }
    setExtraBodyError(undefined);
    // 保存前统一格式；留空时把字段置为 undefined。
    setExtraBodyDraft({
      profileId: activeProfileId,
      text: formatExtraBody(parsed.value),
    });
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
        proxy_url: api.proxy_url,
        proxy_enabled: api.proxy_enabled ?? false,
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
      <div className={styles.stack}>
        <span className={styles.rowLabel}>供应商配置档</span>
        <div className={styles.controlRow}>
          <Select
            aria-label="供应商配置档"
            className={styles.grow}
            value={settings.active_ocr_profile_id ?? ""}
            options={profileOptions}
            onChange={(event) => setActiveOcrProfileId(event.target.value || undefined)}
          />
          <Button
            size="sm"
            variant="secondary"
            onClick={() => {
              addProfile();
              toast.success(
                "已新增配置档",
                profiles.length === 0 ? "当前 OCR 已切换到新档位" : undefined,
              );
            }}
          >
            新增配置档
          </Button>
        </div>
        {activeProfile && (
          <div className={styles.controlRow}>
            <input
              aria-label="配置档名称"
              className={styles.profileName}
              value={nameDraft}
              placeholder="配置档名称"
              spellCheck={false}
              onChange={(event) => setNameDraft(event.target.value)}
              onBlur={commitProfileName}
              onKeyDown={(event) => {
                if (event.nativeEvent.isComposing || event.keyCode === 229) return;
                if (event.key === "Enter") {
                  event.preventDefault();
                  commitProfileName();
                }
              }}
            />
            <Button
              size="sm"
              variant="danger"
              onClick={() => {
                removeProfile(activeProfile.id);
                toast.info("已删除配置档", "当前 API 保留为手动配置");
              }}
            >
              删除
            </Button>
          </div>
        )}
        <div className={styles.stack}>
          <span className={styles.rowLabel}>
            AI 审阅默认档
            <span className={styles.rowHint}> · 字幕校对 AI 审阅默认使用</span>
          </span>
          <Select
            aria-label="AI 审阅默认档"
            value={settings.active_review_profile_id ?? ""}
            options={[{ value: "", label: "未设置" }, ...profileOptions.slice(1)]}
            onChange={(event) => setActiveReviewProfileId(event.target.value || undefined)}
          />
        </div>
        <Field
          label="AI 审阅并发请求"
          htmlFor="settings-review-concurrency"
          hint="同时发起的审阅请求数量，范围 1~32，默认 6"
          error={reviewErrors.review_concurrency}
        >
          <input
            id="settings-review-concurrency"
            className={styles.number}
            type="number"
            min={1}
            max={32}
            step={1}
            value={settings.review_concurrency}
            onChange={(event) => setReviewConcurrency(Number(event.target.value))}
          />
        </Field>
        <Field
          label="AI 审阅每批条数"
          htmlFor="settings-review-batch-size"
          hint="默认每次审阅的字幕条数，范围 5~200，默认 20"
          error={reviewErrors.review_batch_size}
        >
          <input
            id="settings-review-batch-size"
            className={styles.number}
            type="number"
            min={5}
            max={200}
            step={1}
            value={settings.review_batch_size}
            onChange={(event) => setReviewBatchSize(Number(event.target.value))}
          />
        </Field>
        <p className={styles.note}>
          配置档保存独立的 API 与单价；切换档位会同步下方 API 与计价字段。
        </p>
      </div>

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
          启用代理
          <span className={styles.rowHint}> · 支持 HTTP / SOCKS5</span>
        </span>
        <Switch
          label="启用代理 · 支持 HTTP / SOCKS5"
          checked={api.proxy_enabled ?? false}
          onChange={(proxy_enabled) => setApi({ proxy_enabled })}
        />
      </div>

      <Field
        label="代理地址"
        htmlFor="settings-proxy_url"
        hint={
          api.proxy_enabled
            ? "支持 HTTP / HTTPS / SOCKS5 代理，用于访问 GPT、Gemini 等海外模型与 AI 审阅"
            : "已停用，当前直连；打开上方开关后生效（已填写的地址会保留）"
        }
      >
        <input
          id="settings-proxy_url"
          data-settings-field="proxy_url"
          className={api.proxy_enabled ? undefined : styles.proxyDisabled}
          value={api.proxy_url ?? ""}
          placeholder="留空直连，支持 http://127.0.0.1:7890 或 socks5://127.0.0.1:7891"
          autoComplete="off"
          spellCheck={false}
          onChange={(event) => setApi({ proxy_url: event.target.value })}
        />
      </Field>

      <Field
        label="每分钟最大请求数（RPM）"
        htmlFor="settings-rpm"
        hint="留空或 0 表示不限速；用于避免中转站限流。"
      >
        <input
          id="settings-rpm"
          className={styles.number}
          type="number"
          min={0}
          step={1}
          placeholder="不限"
          value={api.rpm ?? ""}
          onChange={(event) => {
            const raw = event.target.value.trim();
            if (!raw) {
              setApi({ rpm: undefined });
              return;
            }
            const value = Number(raw);
            if (Number.isInteger(value) && value >= 0) setApi({ rpm: value });
          }}
        />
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
          value={extraBodyDraft.text}
          placeholder='{"enable_thinking": false}'
          spellCheck={false}
          onChange={(event) => {
            setExtraBodyDraft({
              profileId: activeProfileId,
              text: event.target.value,
            });
            if (extraBodyError) setExtraBodyError(undefined);
          }}
          onBlur={commitExtraBody}
        />
      </Field>

      <div className={styles.stack}>
        <span className={styles.rowLabel}>
          费用单价（每百万 Token）
          <span className={styles.rowHint}> · 输入/输出分开计价</span>
        </span>
        <div className={styles.controlRow}>
          <span className={styles.rowHint}>输入</span>
          <input
            aria-label="输入单价（每百万 Token）"
            className={styles.number}
            type="number"
            min={0}
            step={0.01}
            placeholder="例如 2"
            value={settings.input_cost_per_million ?? ""}
            onChange={(event) => setInputCost(costValue(event))}
          />
          <span className={styles.rowHint}>输出</span>
          <input
            aria-label="输出单价（每百万 Token）"
            className={styles.number}
            type="number"
            min={0}
            step={0.01}
            placeholder="例如 8"
            value={settings.output_cost_per_million ?? ""}
            onChange={(event) => setOutputCost(costValue(event))}
          />
        </div>
        <div className={styles.controlRow}>
          <span className={styles.rowHint}>币种</span>
          <Select
            aria-label="计价币种"
            value={currency}
            options={[
              { value: "CNY", label: "CNY ¥" },
              { value: "USD", label: "USD $" },
            ]}
            onChange={(event) => setCurrency(event.target.value as Currency)}
          />
        </div>
        {combinedCost !== undefined && (
          <div className={styles.controlRow}>
            <span className={styles.rowHint}>旧版统一单价（兜底）</span>
            <span className={styles.mono}>
              {combinedCost} / 百万 Token
            </span>
            <Button
              size="sm"
              variant="ghost"
              onClick={() => setCostPerMillionTokens(undefined)}
            >
              清除
            </Button>
          </div>
        )}
        <p className={styles.note}>
          留空不显示费用预估；未填分项单价时回退旧版统一单价。
        </p>
      </div>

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
