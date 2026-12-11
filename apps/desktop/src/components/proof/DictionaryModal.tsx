import { useEffect } from "react";
import { Download, FolderOpen } from "lucide-react";

import type { DictionaryInfoDto } from "../../ipc/types";
import { formatBytes } from "../../lib/format";
import { useProof } from "../../store/useProof";
import { toast } from "../../store/useToast";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import styles from "./DictionaryModal.module.css";

export interface DictionaryModalProps {
  open: boolean;
  onClose: () => void;
}

function statusText(item: DictionaryInfoDto): string {
  if (!item.installed) return "未安装";
  const parts = ["已安装"];
  if (item.word_count !== undefined) parts.push(`${item.word_count.toLocaleString()} 词`);
  if (item.file_size_bytes !== undefined) parts.push(formatBytes(item.file_size_bytes));
  return parts.join(" · ");
}

/** 9 国词典管理：展示安装目录、安装状态与一键下载。 */
export function DictionaryModal({ open, onClose }: DictionaryModalProps) {
  const dictionaries = useProof((s) => s.dictionaries);
  const installDir = useProof((s) => s.dictionaryDir);
  const loading = useProof((s) => s.dictionariesLoading);
  const downloadingCode = useProof((s) => s.downloadingCode);
  const loadDictionaries = useProof((s) => s.loadDictionaries);
  const downloadDictionary = useProof((s) => s.downloadDictionary);
  const error = useProof((s) => s.error);
  const clearError = useProof((s) => s.clearError);

  useEffect(() => {
    if (open) void loadDictionaries();
  }, [open, loadDictionaries]);

  useEffect(() => {
    if (!open) clearError();
  }, [open, clearError]);

  const install = async (item: DictionaryInfoDto) => {
    const ok = await downloadDictionary(item.code);
    if (ok) toast.success(`已安装词典：${item.name}`);
    else toast.error(`词典下载失败：${item.name}`, useProof.getState().error);
  };

  return (
    <Dialog
      open={open}
      onClose={onClose}
      title="语言词典管理"
      footer={
        <Button variant="ghost" size="sm" onClick={onClose}>
          关闭
        </Button>
      }
    >
      <div className={styles.dirRow}>
        <FolderOpen size={13} aria-hidden="true" />
        <span className={styles.dirLabel}>安装目录</span>
        <span className={styles.dir} title={installDir ?? ""}>
          {installDir ?? "读取中…"}
        </span>
      </div>

      {error && <p className={styles.error}>{error}</p>}

      <ul className={styles.list}>
        {dictionaries.map((item) => {
          const busy = downloadingCode === item.code;
          return (
            <li key={item.code} className={styles.item}>
              <div className={styles.info}>
                <span className={styles.name}>{item.name}</span>
                <span className={styles.code}>{item.code}</span>
                <span
                  className={styles.status}
                  data-installed={item.installed || undefined}
                >
                  {statusText(item)}
                </span>
              </div>
              <Button
                size="sm"
                variant={item.installed ? "secondary" : "primary"}
                loading={busy}
                disabled={Boolean(downloadingCode) && !busy}
                icon={<Download size={12} aria-hidden="true" />}
                onClick={() => void install(item)}
              >
                {item.installed ? "重新下载" : "下载"}
              </Button>
            </li>
          );
        })}
        {!loading && dictionaries.length === 0 && (
          <li className={styles.empty}>未读取到内置词典列表</li>
        )}
      </ul>

      <p className={styles.note}>
        词典下载自 wooorm/dictionaries 公开源；只保存在本地，不会上传字幕内容。
      </p>
    </Dialog>
  );
}
