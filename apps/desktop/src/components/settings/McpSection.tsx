import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Copy, Eye, EyeOff, RefreshCw, ShieldAlert } from "lucide-react";

import {
  applyMcpConfig,
  getMcpStatus,
  getMcpToken,
  listNetworkInterfaces,
  rotateMcpToken,
} from "../../ipc/commands";
import { subscribeMcpStatus } from "../../ipc/events";
import type {
  McpAccessMode,
  McpBindMode,
  McpServerState,
  McpSettings,
  McpStatusDto,
  NetworkInterfaceDto,
} from "../../ipc/types";
import { copyText } from "../../lib/clipboard";
import { DEFAULT_MCP_SETTINGS } from "../../store/useSettings";
import { toast } from "../../store/useToast";
import { Button } from "../ui/Button";
import { Field } from "../ui/Field";
import { Segmented } from "../ui/Segmented";
import { Select, type SelectOption } from "../ui/Select";
import { Switch } from "../ui/Switch";
import styles from "./settings.module.css";

export interface McpSectionProps {
  /** 父级（如 TopBar/App）已订阅到的最新 MCP 状态；可缺省，本组件会自行加载并订阅。 */
  mcpStatus?: McpStatusDto | null;
  /** 状态变更通知；提供时视为父级统一管理状态来源，不再本地重复订阅。 */
  onStatusChange?: (status: McpStatusDto) => void;
}

const STATE_LABEL: Record<McpServerState, string> = {
  disabled: "已停用（disabled）",
  starting: "启动中（starting）",
  running: "运行中（running）",
  stopping: "停止中（stopping）",
  failed: "异常（failed）",
};

function errorText(err: unknown): string {
  const e = err as { message?: string; hint?: string };
  const message = e?.message ?? String(err);
  return e?.hint ? `${message}（${e.hint}）` : message;
}

function cloneMcpSettings(value: McpSettings | null | undefined): McpSettings {
  const source = value ?? DEFAULT_MCP_SETTINGS;
  return {
    enabled: typeof source.enabled === "boolean" ? source.enabled : DEFAULT_MCP_SETTINGS.enabled,
    bind_mode:
      source.bind_mode?.kind === "interface_ip"
        ? { kind: "interface_ip", ip: source.bind_mode.ip }
        : { kind: "local_only" },
    port:
      typeof source.port === "number" && Number.isFinite(source.port)
        ? source.port
        : DEFAULT_MCP_SETTINGS.port,
    access_mode:
      source.access_mode === "read_write" || source.access_mode === "read_only"
        ? source.access_mode
        : DEFAULT_MCP_SETTINGS.access_mode,
  };
}

function parsePort(raw: string): number | undefined {
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) return undefined;
  const value = Number(trimmed);
  if (!Number.isSafeInteger(value) || value < 1024 || value > 65535) return undefined;
  return value;
}

function portErrorFor(raw: string): string | undefined {
  if (raw.trim() === "") return "监听端口不能为空";
  if (!/^\d+$/.test(raw.trim())) return "监听端口需为 1024–65535 的整数";
  if (parsePort(raw) === undefined) return "监听端口需在 1024–65535 范围内";
  return undefined;
}

function isLoopbackIp(ip: string): boolean {
  return ip === "127.0.0.1" || ip === "::1" || ip.startsWith("127.");
}

function isValidIpv6Host(host: string): boolean {
  if (!host.includes(":")) return false;
  try {
    new URL(`http://[${host}]/`);
    return true;
  } catch {
    return false;
  }
}

function isValidIpv4Host(host: string): boolean {
  const parts = host.split(".");
  if (parts.length !== 4) return false;
  return parts.every(
    (part) => /^(?:0|[1-9]\d{0,2})$/.test(part) && Number(part) <= 255,
  );
}

function parseListenPort(raw: string): number | null {
  if (!/^\d{1,5}$/.test(raw)) return null;
  const port = Number(raw);
  if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
  return port;
}

function buildListenUrl(status: McpStatusDto | null): string | null {
  const raw = status?.effective_listen_addr?.trim();
  if (!raw) return null;
  const cleaned = raw.replace(/^https?:\/\//i, "").replace(/\/+$/, "");
  if (!cleaned || cleaned.includes("/")) return null;

  if (cleaned.startsWith("[")) {
    const close = cleaned.indexOf("]");
    if (close <= 1) return null;
    const host = cleaned.slice(1, close);
    const rest = cleaned.slice(close + 1);
    if (!isValidIpv6Host(host)) return null;
    if (rest) {
      if (!rest.startsWith(":")) return null;
      if (parseListenPort(rest.slice(1)) === null) return null;
    }
    return `http://[${host}]${rest}/mcp`;
  }

  // 不含方括号：先判定整串是否为合法完整裸 IPv6，避免把末尾 hextet 误当端口。
  if (isValidIpv6Host(cleaned)) {
    return `http://[${cleaned}]/mcp`;
  }

  const lastColon = cleaned.lastIndexOf(":");
  if (lastColon <= 0) return null;
  const host = cleaned.slice(0, lastColon);
  const port = parseListenPort(cleaned.slice(lastColon + 1));
  if (port === null) return null;
  if (host === "localhost" || isValidIpv4Host(host)) {
    return `http://${host}:${port}/mcp`;
  }
  if (host.includes(":") && isValidIpv6Host(host)) {
    return `http://[${host}]:${port}/mcp`;
  }
  return null;
}

function buildClientConfig(url: string, token: string): string {
  return JSON.stringify(
    {
      mcpServers: {
        "ocr-desktop": {
          type: "http",
          url,
          headers: {
            Authorization: `Bearer ${token}`,
          },
        },
      },
    },
    null,
    2,
  );
}

/** MCP 服务设置：独立本地草稿 + 显式「应用」，Token 仅通过专用 IPC 按需读取。 */
export function McpSection({ mcpStatus, onStatusChange }: McpSectionProps) {
  const [status, setStatus] = useState<McpStatusDto | null>(mcpStatus ?? null);
  const statusRef = useRef<McpStatusDto | null>(mcpStatus ?? null);
  const onStatusChangeRef = useRef(onStatusChange);
  const [draft, setDraft] = useState<McpSettings>(() =>
    cloneMcpSettings(mcpStatus?.desired_config),
  );
  const [portInput, setPortInput] = useState(() =>
    String(cloneMcpSettings(mcpStatus?.desired_config).port),
  );
  const [dirty, setDirtyState] = useState(false);
  const dirtyRef = useRef(false);
  const draftVersionRef = useRef(0);
  const [interfaces, setInterfaces] = useState<NetworkInterfaceDto[]>([]);
  const [interfaceError, setInterfaceError] = useState<string | undefined>();
  const [statusError, setStatusError] = useState<string | undefined>();
  const [applyError, setApplyError] = useState<string | undefined>();
  const [applying, setApplying] = useState(false);

  const [token, setToken] = useState<string | null>(null);
  const tokenRef = useRef<string | null>(null);
  const tokenOpVersionRef = useRef(0);
  const [tokenLoading, setTokenLoading] = useState(false);
  const [tokenError, setTokenError] = useState<string | undefined>();
  const [tokenVisible, setTokenVisible] = useState(false);
  const [confirmReset, setConfirmReset] = useState(false);
  const [rotatingToken, setRotatingToken] = useState(false);
  const rotatingTokenRef = useRef(false);

  const statusFromParent = mcpStatus !== undefined;
  const hasStatusChange = onStatusChange !== undefined;

  const setDirty = useCallback((value: boolean) => {
    dirtyRef.current = value;
    setDirtyState(value);
  }, []);

  const applyStatus = useCallback(
    (next: McpStatusDto | null) => {
      // 受控模式展示状态完全由父级 mcpStatus 驱动，禁止迟到命令回包覆写父级新推送。
      if (statusFromParent) return;
      statusRef.current = next;
      setStatus(next);
      if (next && onStatusChangeRef.current) onStatusChangeRef.current(next);
    },
    [statusFromParent],
  );

  const commitToken = useCallback((value: string | null) => {
    tokenRef.current = value;
    setToken(value);
  }, []);

  const syncDraftFromStatus = useCallback((next: McpStatusDto) => {
    if (dirtyRef.current) return;
    const normalized = cloneMcpSettings(next.desired_config);
    draftVersionRef.current += 1;
    setDraft(normalized);
    setPortInput(String(normalized.port));
  }, []);

  const updateDraft = useCallback(
    (patch: Partial<McpSettings>) => {
      draftVersionRef.current += 1;
      setDraft((prev) => ({ ...prev, ...patch }));
      setDirty(true);
      setApplyError(undefined);
    },
    [setDirty],
  );

  const updateBindMode = useCallback(
    (value: string) => {
      if (value === "local") {
        const bind_mode: McpBindMode = { kind: "local_only" };
        updateDraft({ bind_mode });
        return;
      }
      const ip = value.startsWith("ip:") ? value.slice(3) : value;
      updateDraft({ bind_mode: { kind: "interface_ip", ip } });
    },
    [updateDraft],
  );

  const loadToken = useCallback(async (): Promise<string | null> => {
    if (rotatingTokenRef.current) return null;
    if (tokenRef.current !== null) return tokenRef.current;
    const version = tokenOpVersionRef.current;
    setTokenLoading(true);
    try {
      const result = await getMcpToken();
      if (tokenOpVersionRef.current !== version) return null;
      commitToken(result.token);
      setTokenError(undefined);
      return result.token;
    } catch (err) {
      if (tokenOpVersionRef.current !== version) return null;
      const message = errorText(err);
      setTokenError(message);
      toast.error("读取 MCP Token 失败", message);
      return null;
    } finally {
      if (tokenOpVersionRef.current === version) {
        setTokenLoading(false);
      }
    }
  }, [commitToken]);

  useEffect(() => {
    onStatusChangeRef.current = onStatusChange;
  }, [onStatusChange]);

  // 状态通道单源：父级提供受控状态或状态回调时不再重复本地读取/订阅；否则先监听再读快照。
  useEffect(() => {
    if (statusFromParent || hasStatusChange) return;
    let cancelled = false;
    let unsubscribe: (() => void) | undefined;
    let pushSeq = 0;

    const acceptStatus = (next: McpStatusDto) => {
      if (cancelled) return;
      pushSeq += 1;
      applyStatus(next);
      setStatusError(undefined);
      syncDraftFromStatus(next);
    };

    const loadSnapshot = async () => {
      const snapshotSeq = pushSeq;
      try {
        const next = await getMcpStatus();
        if (cancelled || !next || pushSeq !== snapshotSeq) return;
        applyStatus(next);
        setStatusError(undefined);
        syncDraftFromStatus(next);
      } catch (err) {
        if (cancelled || pushSeq !== snapshotSeq) return;
        setStatusError(errorText(err));
      }
    };

    void (async () => {
      try {
        const off = await subscribeMcpStatus(acceptStatus);
        if (cancelled) {
          // StrictMode 首挂载 cleanup 早于异步订阅完成：立即释放过期监听。
          off();
        } else {
          unsubscribe = off;
        }
      } catch {
        // 订阅注册失败仍尝试一次快照读取。
      }
      if (cancelled) return;
      await loadSnapshot();
    })();

    return () => {
      cancelled = true;
      const off = unsubscribe;
      unsubscribe = undefined;
      off?.();
    };
  }, [statusFromParent, hasStatusChange, applyStatus, syncDraftFromStatus]);

  useEffect(() => {
    if (!statusFromParent) return;
    statusRef.current = mcpStatus ?? null;
    if (!mcpStatus) {
      setStatus(null);
      return;
    }
    setStatus(mcpStatus);
    setStatusError(undefined);
    syncDraftFromStatus(mcpStatus);
  }, [statusFromParent, mcpStatus, syncDraftFromStatus]);

  useEffect(() => {
    let cancelled = false;
    void listNetworkInterfaces()
      .then((list) => {
        if (cancelled) return;
        setInterfaces(Array.isArray(list) ? list : []);
        setInterfaceError(undefined);
      })
      .catch((err) => {
        if (cancelled) return;
        setInterfaces([]);
        setInterfaceError(errorText(err));
      });
    return () => {
      cancelled = true;
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    const version = tokenOpVersionRef.current;
    setTokenLoading(true);
    void getMcpToken()
      .then((result) => {
        if (cancelled || tokenOpVersionRef.current !== version) return;
        commitToken(result.token);
        setTokenError(undefined);
      })
      .catch((err) => {
        if (cancelled || tokenOpVersionRef.current !== version) return;
        setTokenError(errorText(err));
      })
      .finally(() => {
        if (cancelled || tokenOpVersionRef.current !== version) return;
        setTokenLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [commitToken]);

  const bindMode = draft.bind_mode;
  const selectedIp = bindMode.kind === "interface_ip" ? bindMode.ip : null;
  const selectedInterface = selectedIp
    ? interfaces.find((item) => item.ip === selectedIp)
    : undefined;
  const showHttpWarning =
    selectedIp !== null &&
    !isLoopbackIp(selectedIp) &&
    selectedInterface?.kind !== "tailscale";

  const bindOptions = useMemo<SelectOption[]>(() => {
    const options: SelectOption[] = [{ value: "local", label: "127.0.0.1 (仅本机)" }];
    const seen = new Set<string>();
    for (const item of interfaces) {
      if (!item || typeof item.ip !== "string" || item.ip === "") continue;
      if (item.ip === "127.0.0.1" || item.ip === "::1" || item.kind === "loopback") continue;
      if (seen.has(item.ip)) continue;
      seen.add(item.ip);
      const kindLabel =
        item.kind === "tailscale"
          ? "Tailscale 推荐"
          : item.kind === "lan"
            ? "局域网 IP"
            : "其他网卡";
      const namePart = item.name ? ` · ${item.name}` : "";
      options.push({
        value: `ip:${item.ip}`,
        label: `${item.ip}${namePart}（${kindLabel}）`,
      });
    }
    if (selectedIp && !seen.has(selectedIp)) {
      options.push({
        value: `ip:${selectedIp}`,
        label: `${selectedIp}（当前配置）`,
      });
    }
    return options;
  }, [interfaces, selectedIp]);

  const bindValue = selectedIp !== null ? `ip:${selectedIp}` : "local";
  const portError = portErrorFor(portInput);
  const visibleStatus = statusFromParent ? (mcpStatus ?? null) : status;
  const listenUrl = buildListenUrl(visibleStatus);

  const apply = async () => {
    if (applying) return;
    const validationError = portErrorFor(portInput);
    if (validationError) {
      setApplyError(undefined);
      return;
    }
    const next: McpSettings = {
      ...draft,
      port: Number(portInput.trim()),
    };
    const submittedVersion = draftVersionRef.current;
    setApplying(true);
    setApplyError(undefined);
    try {
      const updated = await applyMcpConfig(next);
      if (updated) {
        applyStatus(updated);
      }
      // 提交期间用户又编辑草稿时保留最新输入与未应用标记，只更新运行状态。
      if (draftVersionRef.current === submittedVersion) {
        if (updated) {
          const normalized = cloneMcpSettings(updated.desired_config ?? next);
          setDraft(normalized);
          setPortInput(String(normalized.port));
        } else {
          setDraft(next);
          setPortInput(String(next.port));
        }
        setDirty(false);
      }
      toast.success("MCP 服务配置已应用");
    } catch (err) {
      const message = errorText(err);
      setApplyError(message);
      toast.error("应用 MCP 配置失败", message);
    } finally {
      setApplying(false);
    }
  };

  const toggleTokenVisible = async () => {
    if (rotatingTokenRef.current) return;
    const version = tokenOpVersionRef.current;
    if (!tokenVisible && tokenRef.current === null) {
      const loaded = await loadToken();
      if (
        loaded === null ||
        tokenOpVersionRef.current !== version ||
        rotatingTokenRef.current
      ) {
        return;
      }
    }
    if (rotatingTokenRef.current) return;
    setTokenVisible((visible) => !visible);
  };

  const copyToken = async () => {
    if (rotatingTokenRef.current) return;
    const version = tokenOpVersionRef.current;
    const value = tokenRef.current ?? (await loadToken());
    if (
      value === null ||
      tokenOpVersionRef.current !== version ||
      rotatingTokenRef.current
    ) {
      return;
    }
    if (rotatingTokenRef.current) return;
    const ok = await copyText(value);
    if (ok) {
      toast.success("已复制 MCP Token", "请妥善保管，勿泄露给他人");
    } else {
      toast.error("复制 MCP Token 失败");
    }
  };

  const confirmRotateToken = async () => {
    if (rotatingTokenRef.current) return;
    rotatingTokenRef.current = true;
    setRotatingToken(true);
    // 重置开始即清空旧 Token、收起显隐并作废所有更早的读取承诺。
    tokenOpVersionRef.current += 1;
    commitToken(null);
    setTokenVisible(false);
    setTokenLoading(false);
    try {
      const result = await rotateMcpToken();
      tokenOpVersionRef.current += 1;
      commitToken(result.token);
      setTokenError(undefined);
      setTokenLoading(false);
      setTokenVisible(false);
      setConfirmReset(false);
      const prev = statusRef.current;
      if (prev) applyStatus({ ...prev, token_configured: true });
      toast.success("已重置 MCP Token", "旧 Token 已失效，请同步更新客户端配置");
    } catch (err) {
      // 被作废的旧读取不会清理自己的加载态，重置失败时在此立即收尾。
      setTokenLoading(false);
      toast.error("重置 MCP Token 失败", errorText(err));
    } finally {
      rotatingTokenRef.current = false;
      setRotatingToken(false);
    }
  };

  const copyConfig = async (includeToken: boolean) => {
    if (!listenUrl) return;
    if (includeToken && rotatingTokenRef.current) return;
    let tokenValue = "<YOUR_MCP_TOKEN>";
    if (includeToken) {
      const version = tokenOpVersionRef.current;
      const current = tokenRef.current ?? (await loadToken());
      if (
        current === null ||
        tokenOpVersionRef.current !== version ||
        rotatingTokenRef.current
      ) {
        return;
      }
      tokenValue = current;
    }
    if (includeToken && rotatingTokenRef.current) return;
    const ok = await copyText(buildClientConfig(listenUrl, tokenValue));
    if (!ok) {
      toast.error("复制连接配置失败");
      return;
    }
    if (includeToken) {
      toast.success("已复制含敏感密钥的连接配置，请勿泄露");
    } else {
      toast.success("已复制连接配置（不含密钥）", "请将 <YOUR_MCP_TOKEN> 替换为实际 Token");
    }
  };

  return (
    <>
      <section className={styles.subgroup} aria-label="MCP 服务状态">
        <div className={styles.row}>
          <span className={styles.rowLabel}>当前运行状态</span>
          <span className={styles.badge} data-mcp-state={visibleStatus?.state ?? "loading"}>
            {visibleStatus ? STATE_LABEL[visibleStatus.state] : "读取中…"}
          </span>
        </div>
        {visibleStatus && (
          <p className={styles.note}>
            实际监听地址：
            <span className={styles.mono}>{visibleStatus.effective_listen_addr ?? "未监听"}</span>
          </p>
        )}
        {visibleStatus?.last_error && (
          <div className={`${styles.result} ${styles.resultErr}`} role="alert">
            <span className={styles.resultText}>最近错误：{visibleStatus.last_error}</span>
          </div>
        )}
        {statusError && (
          <p className={styles.errorText} role="alert">
            读取 MCP 状态失败：{statusError}
          </p>
        )}
      </section>

      <div className={styles.row}>
        <span className={styles.rowLabel}>
          启用 MCP 服务
          <span className={styles.rowHint}> · 内嵌 Streamable HTTP（/mcp）</span>
        </span>
        <Switch
          label="启用 MCP 服务"
          checked={draft.enabled}
          onChange={(enabled) => updateDraft({ enabled })}
        />
      </div>

      <Field
        label="监听地址"
        htmlFor="settings-mcp-bind"
        hint="仅本机仅绑定 127.0.0.1；跨机接入建议优先选择 Tailscale 地址"
      >
        <Select
          id="settings-mcp-bind"
          value={bindValue}
          options={bindOptions}
          onChange={(event) => updateBindMode(event.target.value)}
        />
      </Field>
      {interfaceError && (
        <p className={styles.errorText} role="alert">
          读取网卡列表失败：{interfaceError}
        </p>
      )}

      {showHttpWarning && (
        <div className={`${styles.result} ${styles.resultErr}`} role="alert">
          <ShieldAlert size={15} aria-hidden="true" />
          <span className={styles.resultText}>
            当前选择普通局域网/其他网卡 IP，将使用明文 HTTP 传输，Token
            与请求内容可能被同网段监听；建议优先使用 Tailscale 或配置 HTTPS 反向代理。
          </span>
        </div>
      )}

      <Field
        label="监听端口"
        htmlFor="settings-mcp-port"
        error={portError}
        hint="范围 1024–65535，默认 37421"
      >
        <input
          id="settings-mcp-port"
          className={styles.number}
          type="number"
          min={1024}
          max={65535}
          step={1}
          value={portInput}
          onChange={(event) => {
            const raw = event.target.value;
            draftVersionRef.current += 1;
            setPortInput(raw);
            setDirty(true);
            setApplyError(undefined);
            const parsed = parsePort(raw);
            if (parsed !== undefined) {
              setDraft((prev) => ({ ...prev, port: parsed }));
            }
          }}
        />
      </Field>

      <div className={styles.stack}>
        <span className={styles.rowLabel}>权限模式</span>
        <Segmented<McpAccessMode>
          label="MCP 权限模式"
          value={draft.access_mode}
          options={[
            { value: "read_only", label: "仅只读诊断" },
            { value: "read_write", label: "诊断 + 业务控制" },
          ]}
          onChange={(access_mode) => updateDraft({ access_mode })}
        />
        <p className={styles.note}>
          仅只读诊断只暴露诊断工具；诊断 + 业务控制额外允许任务控制与写入工具。
        </p>
      </div>

      {applyError && (
        <p className={styles.errorText} role="alert">
          应用 MCP 配置失败：{applyError}
        </p>
      )}
      <div className={styles.inline}>
        <Button
          variant="primary"
          size="sm"
          loading={applying}
          onClick={() => void apply()}
        >
          应用
        </Button>
        {dirty && <span className={styles.badge}>有未应用的更改</span>}
        <span className={styles.rowHint}>草稿仅保存在本地，点击「应用」后生效</span>
      </div>

      <section className={styles.subgroup} aria-label="MCP Token 管理">
        <Field
          label="MCP Token"
          htmlFor="settings-mcp-token"
          hint="Token 独立存储，不随普通设置加载；重置后旧 Token 立即失效"
        >
          <div className={styles.inline} style={{ flex: 1 }}>
            <input
              id="settings-mcp-token"
              type={tokenVisible ? "text" : "password"}
              className={styles.mono}
              value={token ?? ""}
              placeholder={tokenLoading ? "读取中…" : tokenError ? "Token 暂不可用" : ""}
              autoComplete="off"
              spellCheck={false}
              readOnly
            />
            <Button
              size="sm"
              variant="ghost"
              icon={tokenVisible ? <EyeOff size={13} /> : <Eye size={13} />}
              disabled={rotatingToken}
              onClick={() => void toggleTokenVisible()}
            >
              {tokenVisible ? "隐藏 Token" : "显示 Token"}
            </Button>
          </div>
        </Field>
        {tokenError && (
          <p className={styles.errorText} role="alert">
            读取 MCP Token 失败：{tokenError}
          </p>
        )}

        <div className={styles.buttonRow}>
          <Button
            size="sm"
            variant="secondary"
            icon={<Copy size={13} />}
            disabled={rotatingToken}
            onClick={() => void copyToken()}
          >
            复制 Token
          </Button>
          <Button
            size="sm"
            variant="danger"
            icon={<RefreshCw size={13} />}
            disabled={rotatingToken}
            onClick={() => setConfirmReset(true)}
          >
            重置 Token
          </Button>
        </div>

        {confirmReset && (
          <div className={styles.confirmBox} role="region" aria-label="确认重置 MCP Token">
            <p className={styles.confirmText}>
              确定重置 MCP Token 吗？旧 Token 会立即失效，所有已配置的客户端都需要更新为新的 Token。
            </p>
            <div className={styles.confirmActions}>
              <Button
                size="sm"
                variant="ghost"
                disabled={rotatingToken}
                onClick={() => setConfirmReset(false)}
              >
                取消
              </Button>
              <Button
                size="sm"
                variant="danger"
                loading={rotatingToken}
                onClick={() => void confirmRotateToken()}
              >
                确认重置
              </Button>
            </div>
          </div>
        )}
      </section>

      <section className={styles.subgroup} aria-label="客户端连接配置">
        <h3 className={styles.groupTitle}>客户端连接配置</h3>
        <p className={styles.note}>
          当前监听 URL：
          <span className={styles.mono}>
            {listenUrl ?? "未监听 / 请先启用并应用服务"}
          </span>
        </p>
        <div className={styles.buttonRow}>
          <Button
            size="sm"
            variant="secondary"
            icon={<Copy size={13} />}
            disabled={!listenUrl}
            onClick={() => void copyConfig(false)}
          >
            复制连接配置（不含密钥）
          </Button>
          <Button
            size="sm"
            variant="secondary"
            icon={<Copy size={13} />}
            disabled={!listenUrl || rotatingToken}
            onClick={() => void copyConfig(true)}
          >
            复制含 Token 配置
          </Button>
        </div>
        <p className={styles.note}>
          含 Token 配置会包含真实密钥，请勿在聊天记录、截图或日志中泄露。
        </p>
      </section>
    </>
  );
}
