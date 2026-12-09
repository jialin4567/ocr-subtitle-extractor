import { useEffect, useRef, type ReactNode } from "react";

import styles from "./Drawer.module.css";

export interface DrawerProps {
  open: boolean;
  onClose: () => void;
  title: string;
  children: ReactNode;
  footer?: ReactNode;
  labelledBy?: string;
}

/** 右侧滑出抽屉：原生 <dialog showModal> 负责焦点陷阱与 Esc。 */
export function Drawer({ open, onClose, title, children, footer, labelledBy }: DrawerProps) {
  const ref = useRef<HTMLDialogElement>(null);
  const restore = useRef<HTMLElement | null>(null);

  useEffect(() => {
    const dialog = ref.current;
    if (!dialog) return;
    if (open && !dialog.open) {
      restore.current = document.activeElement as HTMLElement | null;
      dialog.showModal();
      const first = dialog.querySelector<HTMLElement>(
        "[data-autofocus], input, select, textarea, button",
      );
      first?.focus();
    } else if (!open && dialog.open) {
      dialog.close();
      restore.current?.focus();
    }
  }, [open]);

  return (
    <dialog
      ref={ref}
      className={styles.drawer}
      aria-labelledby={labelledBy}
      onCancel={(event) => {
        event.preventDefault();
        onClose();
      }}
      onClick={(event) => {
        if (event.target === ref.current) onClose();
      }}
    >
      <div className={styles.head}>
        <h2 className={styles.title} id={labelledBy}>
          {title}
        </h2>
        <button type="button" className={styles.close} aria-label={`关闭${title}`} onClick={onClose}>
          ×
        </button>
      </div>
      {/* 关闭时卸载内容：避免 API Key 明文态等局部状态跨次打开残留。 */}
      {open && <div className={styles.body}>{children}</div>}
      {open && footer && <div className={styles.footer}>{footer}</div>}
    </dialog>
  );
}
