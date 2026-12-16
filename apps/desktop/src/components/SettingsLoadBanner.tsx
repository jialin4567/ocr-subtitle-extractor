import { useState } from "react";
import { AlertTriangle, RefreshCw, RotateCcw } from "lucide-react";

import { useSettings } from "../store/useSettings";
import { toast } from "../store/useToast";
import { Button } from "./ui/Button";
import { Dialog } from "./ui/Dialog";
import styles from "./SettingsLoadBanner.module.css";

/** 设置读取失败横幅：阻止自动保存覆盖损坏配置，提供重试读取与二次确认后重置。 */
export function SettingsLoadBanner() {
  const loadFailed = useSettings((s) => s.loadFailed);
  const error = useSettings((s) => s.error);
  const saving = useSettings((s) => s.saving);
  const load = useSettings((s) => s.load);
  const resetToDefaultsAfterLoadFailure = useSettings(
    (s) => s.resetToDefaultsAfterLoadFailure,
  );

  const [retrying, setRetrying] = useState(false);
  const [confirmOpen, setConfirmOpen] = useState(false);

  if (!loadFailed) return null;

  const retryLoad = async () => {
    if (retrying) return;
    setRetrying(true);
    try {
      await load();
      const latest = useSettings.getState();
      if (!latest.loadFailed) {
        setConfirmOpen(false);
        toast.success("设置已重新读取");
      } else if (latest.error) {
        toast.error("重试读取设置失败", latest.error);
      }
    } finally {
      setRetrying(false);
    }
  };

  const confirmReset = async () => {
    await resetToDefaultsAfterLoadFailure();
    const latest = useSettings.getState();
    if (!latest.loadFailed) {
      setConfirmOpen(false);
      toast.success("已重置为默认设置", "原配置文件已先备份");
    } else if (latest.error) {
      toast.error("重置默认设置失败", latest.error);
    }
  };

  return (
    <>
      <div className={styles.banner} role="alert">
        <AlertTriangle size={15} className={styles.icon} aria-hidden="true" />
        <div className={styles.text}>
          <strong className={styles.title}>设置文件读取失败，已阻止自动保存以保护原配置</strong>
          <span className={styles.detail} title={error}>
            {error
              ? `错误详情：${error}`
              : "请修复配置文件后重试读取，或确认重置为默认配置。"}
          </span>
        </div>
        <div className={styles.actions}>
          <Button
            size="sm"
            variant="secondary"
            icon={<RefreshCw size={13} aria-hidden="true" />}
            loading={retrying}
            onClick={() => void retryLoad()}
          >
            重试读取
          </Button>
          <Button
            size="sm"
            variant="danger"
            icon={<RotateCcw size={13} aria-hidden="true" />}
            disabled={retrying || saving}
            onClick={() => setConfirmOpen(true)}
          >
            重置为默认（会先备份原文件）
          </Button>
        </div>
      </div>

      <Dialog
        open={confirmOpen}
        onClose={() => {
          if (!saving) setConfirmOpen(false);
        }}
        title="确认重置为默认设置"
        footer={
          <>
            <Button
              size="sm"
              variant="ghost"
              disabled={saving}
              onClick={() => setConfirmOpen(false)}
            >
              取消
            </Button>
            <Button
              size="sm"
              variant="danger"
              loading={saving}
              onClick={() => void confirmReset()}
            >
              确认重置
            </Button>
          </>
        }
      >
        <p className={styles.confirmText}>
          重置后将以默认配置重新保存 settings.json；覆盖前系统会自动将损坏的原文件备份为
          settings.json.broken-*。确认继续吗？
        </p>
      </Dialog>
    </>
  );
}
