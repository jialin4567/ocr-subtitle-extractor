import { useCallback, useEffect, useRef, useState, type ReactNode, type Ref } from "react";
import { ChevronDown } from "lucide-react";

import { getCacheDirInfo } from "../../ipc/commands";
import type { CacheDirInfoDto, McpStatusDto } from "../../ipc/types";
import { useSettings } from "../../store/useSettings";
import { Drawer } from "../ui/Drawer";
import { AdvancedSection } from "./AdvancedSection";
import { ApiSection } from "./ApiSection";
import { CacheSection } from "./CacheSection";
import { ExportSection } from "./ExportSection";
import { McpSection } from "./McpSection";
import { RunSection } from "./RunSection";
import styles from "./settings.module.css";

export interface SettingsDrawerProps {
  open: boolean;
  onClose: () => void;
  focusField?: "base_url" | "model" | "api_key";
  focusSection?: "mcp";
  mcpStatus?: McpStatusDto | null;
}

function Group({
  title,
  defaultOpen,
  forceOpen,
  sectionRef,
  children,
}: {
  title: string;
  defaultOpen?: boolean;
  forceOpen?: boolean;
  sectionRef?: Ref<HTMLElement>;
  children: ReactNode;
}) {
  const [open, setOpen] = useState(Boolean(defaultOpen));
  useEffect(() => {
    if (forceOpen) setOpen(true);
  }, [forceOpen]);
  return (
    <section ref={sectionRef} className={styles.group}>
      <button type="button" className={styles.summary} aria-expanded={open} onClick={() => setOpen((v) => !v)}>
        <ChevronDown size={14} className={open ? styles.chevOpen : styles.chev} aria-hidden="true" />
        <span>{title}</span>
      </button>
      {open && <div className={styles.groupBody}>{children}</div>}
    </section>
  );
}

/** 设置抽屉：接口 / 识别与导出 / 高级 / FFmpeg；防抖与 flush 统一由 store 负责。 */
export function SettingsDrawer({ open, onClose, focusField, focusSection, mcpStatus }: SettingsDrawerProps) {
  const saving = useSettings((s) => s.saving);
  const error = useSettings((s) => s.error);
  const flushSave = useSettings((s) => s.flushSave);
  const mcpGroupRef = useRef<HTMLElement | null>(null);

  const [cacheInfo, setCacheInfo] = useState<CacheDirInfoDto | undefined>();
  const [cacheLoading, setCacheLoading] = useState(false);
  const [cacheError, setCacheError] = useState<string | undefined>();

  const refreshCache = useCallback(async () => {
    setCacheLoading(true);
    try {
      const info = await getCacheDirInfo();
      setCacheInfo(info);
      setCacheError(undefined);
    } catch (err) {
      setCacheInfo(undefined);
      const e = err as { message?: string; hint?: string };
      setCacheError(`${e?.message ?? String(err)}${e?.hint ? `（${e.hint}）` : ""}`);
    } finally {
      setCacheLoading(false);
    }
  }, []);

  // 打开抽屉时立即读取缓存目录信息（路径、模式、任务数与占用）。
  useEffect(() => {
    if (open) void refreshCache();
  }, [open, refreshCache]);

  useEffect(() => {
    if (!open || !focusField) return;
    const timer = window.setTimeout(() => {
      document.getElementById(`settings-${focusField}`)?.focus();
    }, 30);
    return () => window.clearTimeout(timer);
  }, [focusField, open]);

  useEffect(() => {
    if (!open || focusSection !== "mcp") return;
    const timer = window.setTimeout(() => {
      mcpGroupRef.current?.scrollIntoView?.({ block: "nearest" });
    }, 30);
    return () => window.clearTimeout(timer);
  }, [focusSection, open]);

  const focusMcp = open && focusSection === "mcp";

  const close = () => {
    // 关闭前等待最新设置落盘；即使校验失败也不能静默丢弃。
    void flushSave().finally(onClose);
  };

  return (
    <Drawer
      open={open}
      onClose={close}
      title="设置"
      labelledBy="settings-title"
      footer={
        <div className={styles.footerBar}>
          <span className={error ? styles.errorText : styles.rowHint}>
            {error ?? (saving ? "正在保存…" : "更改会自动保存")}
          </span>
        </div>
      }
    >
      <div className={styles.sections}>
        <Group title="接口" defaultOpen>
          <ApiSection />
        </Group>
        <Group title="识别与导出" defaultOpen>
          <RunSection />
          <div className={styles.divider} />
          <ExportSection />
        </Group>
        <Group title="缓存" defaultOpen>
          <CacheSection
            info={cacheInfo}
            loading={cacheLoading}
            error={cacheError}
            onRefresh={refreshCache}
          />
        </Group>
        <Group title="高级">
          <AdvancedSection />
        </Group>
        <Group title="MCP 服务" forceOpen={focusMcp} sectionRef={mcpGroupRef}>
          <McpSection mcpStatus={mcpStatus} />
        </Group>
      </div>
    </Drawer>
  );
}
