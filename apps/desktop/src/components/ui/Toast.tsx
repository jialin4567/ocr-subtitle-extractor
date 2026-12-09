import { useEffect } from "react";
import { AlertTriangle, CheckCircle2, Info, X } from "lucide-react";

import { useToastStore, type ToastItem } from "../../store/useToast";
import styles from "./Toast.module.css";

const ICONS = {
  info: Info,
  success: CheckCircle2,
  error: AlertTriangle,
} as const;

function ToastRow({ item }: { item: ToastItem }) {
  const dismiss = useToastStore((s) => s.dismiss);

  useEffect(() => {
    // 错误类必须手动关闭；其余 4s 自动消失。
    if (item.kind === "error") return;
    const timer = window.setTimeout(() => dismiss(item.id), 4000);
    return () => window.clearTimeout(timer);
  }, [dismiss, item.id, item.kind]);

  const Icon = ICONS[item.kind];
  return (
    <div className={`${styles.toast} ${styles[item.kind]}`} role={item.kind === "error" ? "alert" : "status"}>
      <Icon size={15} className={styles.icon} aria-hidden="true" />
      <div className={styles.text}>
        <p className={styles.message}>{item.message}</p>
        {item.details && <p className={styles.details}>{item.details}</p>}
      </div>
      <button type="button" className={styles.close} aria-label="关闭提示" onClick={() => dismiss(item.id)}>
        <X size={13} aria-hidden="true" />
      </button>
    </div>
  );
}

export function ToastViewport() {
  const items = useToastStore((s) => s.items);
  return (
    <div className={styles.viewport} aria-live="polite">
      {items.map((item) => (
        <ToastRow key={item.id} item={item} />
      ))}
    </div>
  );
}
