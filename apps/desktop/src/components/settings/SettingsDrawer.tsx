import { useEffect, useState, type ReactNode } from "react";
import { ChevronDown } from "lucide-react";

import { useSettings } from "../../store/useSettings";
import { Drawer } from "../ui/Drawer";
import { AdvancedSection } from "./AdvancedSection";
import { ApiSection } from "./ApiSection";
import { ExportSection } from "./ExportSection";
import { RunSection } from "./RunSection";
import styles from "./settings.module.css";

export interface SettingsDrawerProps {
  open: boolean;
  onClose: () => void;
  focusField?: "base_url" | "model" | "api_key";
}

function Group({ title, defaultOpen, children }: { title: string; defaultOpen?: boolean; children: ReactNode }) {
  const [open, setOpen] = useState(Boolean(defaultOpen));
  return (
    <section className={styles.group}>
      <button type="button" className={styles.summary} aria-expanded={open} onClick={() => setOpen((v) => !v)}>
        <ChevronDown size={14} className={open ? styles.chevOpen : styles.chev} aria-hidden="true" />
        <span>{title}</span>
      </button>
      {open && <div className={styles.groupBody}>{children}</div>}
    </section>
  );
}

/** 设置抽屉：接口 / 识别与导出 / 高级 / FFmpeg；防抖与 flush 统一由 store 负责。 */
export function SettingsDrawer({ open, onClose, focusField }: SettingsDrawerProps) {
  const saving = useSettings((s) => s.saving);
  const error = useSettings((s) => s.error);
  const flushSave = useSettings((s) => s.flushSave);

  useEffect(() => {
    if (!open || !focusField) return;
    const timer = window.setTimeout(() => {
      document.getElementById(`settings-${focusField}`)?.focus();
    }, 30);
    return () => window.clearTimeout(timer);
  }, [focusField, open]);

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
        <Group title="高级">
          <AdvancedSection />
        </Group>
      </div>
    </Drawer>
  );
}
