import {
  Fragment,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { createPortal } from "react-dom";

import styles from "./ContextMenu.module.css";

export interface ContextMenuItem {
  id: string;
  label: string;
  icon?: ReactNode;
  /** 危险操作（如删除）使用 --danger 配色。 */
  danger?: boolean;
  disabled?: boolean;
  /** 在该项之前渲染一条分隔线。 */
  separatorBefore?: boolean;
  /** 右侧补充说明（如快捷键）。 */
  hint?: string;
  onSelect: () => void;
}

export interface ContextMenuProps {
  open: boolean;
  /** 触发位置（视口坐标）。 */
  x: number;
  y: number;
  items: readonly ContextMenuItem[];
  onClose: () => void;
  ariaLabel?: string;
}

const VIEWPORT_MARGIN = 8;

/**
 * 轻量化自定义右键菜单：固定定位并按视口边界防溢出，
 * 点击外部、滚动、缩放窗口或按 Escape 自动关闭。
 */
export function ContextMenu({
  open,
  x,
  y,
  items,
  onClose,
  ariaLabel = "操作菜单",
}: ContextMenuProps) {
  const menuRef = useRef<HTMLDivElement>(null);
  const [position, setPosition] = useState({ left: x, top: y });

  useLayoutEffect(() => {
    if (!open) return;
    const rect = menuRef.current?.getBoundingClientRect();
    const width = rect?.width ?? 0;
    const height = rect?.height ?? 0;
    const viewportWidth = typeof window === "undefined" ? 0 : window.innerWidth;
    const viewportHeight = typeof window === "undefined" ? 0 : window.innerHeight;
    const left = Math.max(
      VIEWPORT_MARGIN,
      Math.min(x, viewportWidth - width - VIEWPORT_MARGIN),
    );
    const top = Math.max(
      VIEWPORT_MARGIN,
      Math.min(y, viewportHeight - height - VIEWPORT_MARGIN),
    );
    setPosition({ left, top });
  }, [open, x, y, items.length]);

  useEffect(() => {
    if (!open) return;
    const handlePointerDown = (event: MouseEvent) => {
      const target = event.target;
      if (menuRef.current && target instanceof Node && menuRef.current.contains(target)) {
        return;
      }
      onClose();
    };
    const handleScrollOrResize = () => onClose();
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("mousedown", handlePointerDown, true);
    window.addEventListener("scroll", handleScrollOrResize, true);
    window.addEventListener("resize", handleScrollOrResize);
    window.addEventListener("keydown", handleKeyDown);
    return () => {
      window.removeEventListener("mousedown", handlePointerDown, true);
      window.removeEventListener("scroll", handleScrollOrResize, true);
      window.removeEventListener("resize", handleScrollOrResize);
      window.removeEventListener("keydown", handleKeyDown);
    };
  }, [open, onClose]);

  if (!open) return null;

  return createPortal(
    <div
      ref={menuRef}
      className={styles.menu}
      style={{ left: position.left, top: position.top }}
      role="menu"
      aria-label={ariaLabel}
      data-context-menu="true"
    >
      {items.map((item) => (
        <Fragment key={item.id}>
          {item.separatorBefore && <div className={styles.separator} role="separator" />}
          <button
            type="button"
            role="menuitem"
            className={styles.item}
            data-danger={item.danger || undefined}
            disabled={item.disabled}
            onClick={() => {
              if (item.disabled) return;
              onClose();
              item.onSelect();
            }}
          >
            {item.icon && (
              <span className={styles.icon} aria-hidden="true">
                {item.icon}
              </span>
            )}
            <span className={styles.label}>{item.label}</span>
            {item.hint && <span className={styles.hint}>{item.hint}</span>}
          </button>
        </Fragment>
      ))}
    </div>,
    document.body,
  );
}
