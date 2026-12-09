import { useEffect, useRef, useState, type ReactNode } from "react";
import { ChevronDown } from "lucide-react";

import { validateRun } from "../../lib/settings";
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

function hasErrors(settings: ReturnType<typeof useSettings.getState>["settings"]): boolean {
  // API 未配置时仍允许保存运行/导出等设置；后端 Settings::validate 也不校验 API。
  return Object.keys(validateRun(settings.run)).length > 0;
}

/** 设置抽屉：接口 / 识别与导出 / 高级 / FFmpeg；300ms 防抖原子持久化。 */
export function SettingsDrawer({ open, onClose, focusField }: SettingsDrawerProps) {
  const settings = useSettings((s) => s.settings);
  const loaded = useSettings((s) => s.loaded);
  const saving = useSettings((s) => s.saving);
  const error = useSettings((s) => s.error);
  const save = useSettings((s) => s.save);
  const lastSaved = useRef<string>("");

  useEffect(() => {
    if (!open) return;
    lastSaved.current = JSON.stringify(useSettings.getState().settings);
  }, [open]);

  useEffect(() => {
    if (!open || !loaded) return;
    if (hasErrors(settings)) return;
    const signature = JSON.stringify(settings);
    if (signature === lastSaved.current) return;
    const timer = window.setTimeout(async () => {
      await save(settings);
      lastSaved.current = JSON.stringify(useSettings.getState().settings);
    }, 300);
    return () => window.clearTimeout(timer);
  }, [loaded, open, save, settings]);

  useEffect(() => {
    if (!open || !focusField) return;
    const timer = window.setTimeout(() => {
      document.getElementById(`settings-${focusField}`)?.focus();
    }, 30);
    return () => window.clearTimeout(timer);
  }, [focusField, open]);

  const close = () => {
    const current = useSettings.getState().settings;
    if (!hasErrors(current) && JSON.stringify(current) !== lastSaved.current) {
      void save(current);
    }
    onClose();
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
