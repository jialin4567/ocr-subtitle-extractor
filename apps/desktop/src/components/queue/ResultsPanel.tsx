import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { BookOpen, ChevronRight, Download, Save } from "lucide-react";

import type { SubtitleCueDto } from "../../ipc/types";
import { formatCueRange, stripAssTags } from "../../lib/proof";
import {
  baseFileName,
  saveProofAsWithDialog,
  saveProofWithGuard,
} from "../../lib/proofSave";
import { useProof } from "../../store/useProof";
import { Button } from "../ui/Button";
import styles from "./ResultsPanel.module.css";

export interface ResultsPanelProps {
  /** 单击字幕行：跳帧到该条并高亮。 */
  onSeekCue?: (cue: SubtitleCueDto) => void;
  /** 切到全宽「字幕校对」视图继续词典 / AI 审阅。 */
  onDeepProofread?: () => void;
}

interface EditingDraft {
  docGen: number;
  filePath: string;
  cueIndex: number;
  text: string;
}

/**
 * 右侧「识别结果」Tab：列出当前 useProof 文档的全部字幕条，
 * 单击跳帧、双击行内编辑，并与全宽字幕校对共享同一份文档状态。
 */
export function ResultsPanel({ onSeekCue, onDeepProofread }: ResultsPanelProps) {
  const filePath = useProof((s) => s.filePath);
  const docGen = useProof((s) => s.docGen);
  const cues = useProof((s) => s.cues);
  const dirty = useProof((s) => s.dirty);
  const saving = useProof((s) => s.saving);
  const viewerIndex = useProof((s) => s.viewerIndex);
  const setViewerIndex = useProof((s) => s.setViewerIndex);
  const setCueText = useProof((s) => s.setCueText);
  const setInlineEditing = useProof((s) => s.setInlineEditing);

  const [editingDraft, setEditingDraft] = useState<EditingDraft | null>(null);
  const editingDraftRef = useRef<EditingDraft | null>(null);

  const activeDraft =
    editingDraft &&
    filePath !== undefined &&
    editingDraft.docGen === docGen &&
    editingDraft.filePath === filePath
      ? editingDraft
      : null;
  const editingIndex = activeDraft?.cueIndex;
  const draft = activeDraft?.text ?? "";
  const isEditing = activeDraft !== null;

  // 文档切换时立即重置行内草稿，避免旧文档未提交内容串写到新文档同序号行。
  useEffect(() => {
    const prev = editingDraftRef.current;
    if (prev && (prev.docGen !== docGen || prev.filePath !== filePath)) {
      editingDraftRef.current = null;
      setEditingDraft(null);
    }
  }, [docGen, filePath]);

  useEffect(() => {
    setInlineEditing(isEditing);
  }, [isEditing, setInlineEditing]);

  useEffect(() => {
    return () => {
      editingDraftRef.current = null;
      setInlineEditing(false);
    };
  }, [setInlineEditing]);

  const select = (cue: SubtitleCueDto) => {
    setViewerIndex(cue.index);
    onSeekCue?.(cue);
  };

  const startEdit = (cue: SubtitleCueDto) => {
    if (!filePath) return;
    const next: EditingDraft = {
      docGen,
      filePath,
      cueIndex: cue.index,
      text: cue.text,
    };
    editingDraftRef.current = next;
    setEditingDraft(next);
    setInlineEditing(true);
  };

  const commit = () => {
    const pending = editingDraftRef.current;
    if (!pending) return;
    editingDraftRef.current = null;
    setEditingDraft(null);
    setInlineEditing(false);
    const current = useProof.getState();
    // 提交前再次核对当前文档标识，绝不把旧草稿串写到新文档同序号行。
    if (current.docGen !== pending.docGen || current.filePath !== pending.filePath) {
      return;
    }
    const target = current.cues.find((cue) => cue.index === pending.cueIndex);
    if (target && target.text !== pending.text) setCueText(target.index, pending.text);
  };

  const cancel = () => {
    editingDraftRef.current = null;
    setEditingDraft(null);
    setInlineEditing(false);
  };

  const onEditorKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.nativeEvent.isComposing || event.keyCode === 229) return;
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      commit();
    } else if (event.key === "Escape") {
      event.preventDefault();
      cancel();
    }
  };

  if (!filePath) {
    return (
      <div className={styles.empty}>
        <p className={styles.emptyTitle}>还没有识别结果</p>
        <p className={styles.emptyHint}>
          任务完成后会自动载入对应字幕；也可在任务卡片点击「对照」或「校对」。
        </p>
      </div>
    );
  }

  return (
    <div className={styles.wrap}>
      <div className={styles.toolbar}>
        <span className={styles.file} title={filePath}>
          {baseFileName(filePath)}
          {dirty && (
            <span className={styles.dirtyDot} title="有未保存修改" aria-label="有未保存修改">
              ●
            </span>
          )}
        </span>
        <span className={styles.spacer} />
        <Button
          size="sm"
          variant="secondary"
          loading={saving}
          icon={<Save size={12} aria-hidden="true" />}
          onClick={() => void saveProofWithGuard()}
        >
          保存
        </Button>
        <Button
          size="sm"
          variant="primary"
          disabled={saving}
          icon={<Download size={12} aria-hidden="true" />}
          onClick={() => void saveProofAsWithDialog("srt")}
        >
          导出 SRT
        </Button>
      </div>

      <button type="button" className={styles.deepAction} onClick={onDeepProofread}>
        <span className={styles.deepIcon} aria-hidden="true">
          <BookOpen size={15} />
        </span>
        <span className={styles.deepText}>
          <strong className={styles.deepTitle}>深度校对（词典 / AI 审阅）</strong>
          <span className={styles.deepHint}>逐条检查拼写、语法与译文，支持多语种词典</span>
        </span>
        <ChevronRight size={15} className={styles.deepChevron} aria-hidden="true" />
      </button>

      {cues.length === 0 ? (
        <div className={styles.empty}>
          <p className={styles.emptyTitle}>该字幕没有可对照的条目</p>
        </div>
      ) : (
        <ul className={styles.list} aria-label="识别结果字幕列表">
          {cues.map((cue) => {
            const selected = viewerIndex === cue.index;
            if (editingIndex === cue.index) {
              return (
                <li key={cue.index} className={styles.item} data-selected={selected || undefined}>
                  <div className={styles.editRow}>
                    <span className={styles.index}>#{cue.index}</span>
                    <span className={styles.time}>{formatCueRange(cue)}</span>
                    <textarea
                      key={`${docGen}:${filePath}:${cue.index}`}
                      className={styles.editor}
                      value={draft}
                      rows={Math.min(6, Math.max(2, draft.split("\n").length))}
                      spellCheck={false}
                      autoFocus
                      aria-label={`编辑第 ${cue.index} 条字幕`}
                      onChange={(event) => {
                        const nextText = event.target.value;
                        const prev = editingDraftRef.current;
                        if (!prev || prev.docGen !== docGen || prev.filePath !== filePath) return;
                        const next = { ...prev, text: nextText };
                        editingDraftRef.current = next;
                        setEditingDraft(next);
                      }}
                      onBlur={commit}
                      onKeyDown={onEditorKeyDown}
                    />
                  </div>
                </li>
              );
            }
            return (
              <li key={cue.index} className={styles.item} data-selected={selected || undefined}>
                <button
                  type="button"
                  className={styles.row}
                  aria-pressed={selected}
                  aria-label={`第 ${cue.index} 条字幕`}
                  title="单击跳帧对照，双击行内编辑"
                  onClick={() => select(cue)}
                  onDoubleClick={() => startEdit(cue)}
                >
                  <span className={styles.index}>#{cue.index}</span>
                  <span className={styles.time}>{formatCueRange(cue)}</span>
                  <span className={styles.text}>{stripAssTags(cue.text) || "（空字幕）"}</span>
                </button>
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}
