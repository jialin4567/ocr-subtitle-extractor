import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";

export interface UnsavedConfirmDialogProps {
  open: boolean;
  fileName?: string;
  targetName?: string;
  busy?: boolean;
  onSaveAndContinue: () => void;
  onDiscard: () => void;
  onCancel: () => void;
}

/** 切换或重新打开字幕前存在未保存修改时的确认弹窗。 */
export function UnsavedConfirmDialog({
  open,
  fileName,
  targetName,
  busy = false,
  onSaveAndContinue,
  onDiscard,
  onCancel,
}: UnsavedConfirmDialogProps) {
  if (!open) return null;
  return (
    <Dialog
      open={open}
      onClose={onCancel}
      title="有未保存的字幕修改"
      footer={
        <>
          <Button variant="ghost" size="sm" disabled={busy} onClick={onCancel}>
            取消
          </Button>
          <Button variant="secondary" size="sm" disabled={busy} onClick={onDiscard}>
            不保存
          </Button>
          <Button variant="primary" size="sm" loading={busy} onClick={onSaveAndContinue}>
            保存并继续
          </Button>
        </>
      }
    >
      <p style={{ margin: 0 }}>
        当前字幕{fileName ? `「${fileName}」` : ""}有未保存的修改
        {targetName ? `，切换到「${targetName}」前是否保存？` : "，切换前是否保存？"}
      </p>
    </Dialog>
  );
}
