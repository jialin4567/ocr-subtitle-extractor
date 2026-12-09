import type { AspectWarningDto } from "../../ipc/types";
import { Dialog } from "../ui/Dialog";
import styles from "./AspectDialog.module.css";

export interface AspectDialogProps {
  open: boolean;
  warnings: AspectWarningDto[];
  onClose: () => void;
}

function baseName(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

/** 宽高比偏差明细；只读列表，不阻止用户继续。 */
export function AspectDialog({ open, warnings, onClose }: AspectDialogProps) {
  return (
    <Dialog
      open={open}
      onClose={onClose}
      title="宽高比偏差提醒"
      footer={
        <span className={styles.note}>
          偏差 &gt;5% 的文件可能与基准视频裁切区域不一致，建议确认后再开始提取。
        </span>
      }
    >
      {warnings.length === 0 ? (
        <p className={styles.empty}>没有需要提醒的文件。</p>
      ) : (
        <ul className={styles.list}>
          {warnings.map((item) => (
            <li key={item.path} className={styles.item}>
              <span className={styles.name} title={item.path}>
                {baseName(item.path)}
              </span>
              <span className={styles.value}>{item.deviation_percent.toFixed(1)}%</span>
            </li>
          ))}
        </ul>
      )}
    </Dialog>
  );
}
