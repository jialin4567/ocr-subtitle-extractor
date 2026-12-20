import {
  useEffect,
  useRef,
  useState,
  type FocusEvent,
  type KeyboardEvent,
  type MouseEvent,
} from "react";
import {
  BookOpen,
  ChevronRight,
  Download,
  Pencil,
  Plus,
  Save,
  Timer,
  Trash2,
  Undo2,
  X,
} from "lucide-react";

import { isEditableTarget } from "../../hooks/useHotkeys";
import type { SubtitleCueDto } from "../../ipc/types";
import {
  formatCueRange,
  formatMsToTimecode,
  isValidCueRange,
  parseTimecodeToMs,
  stripAssTags,
} from "../../lib/proof";
import {
  baseFileName,
  saveProofAsWithDialog,
  saveProofWithGuard,
} from "../../lib/proofSave";
import { useProof } from "../../store/useProof";
import { toast } from "../../store/useToast";
import { UnsavedConfirmDialog } from "../proof/UnsavedConfirmDialog";
import { Button } from "../ui/Button";
import { ContextMenu, type ContextMenuItem } from "../ui/ContextMenu";
import styles from "./ResultsPanel.module.css";

export interface ResultsPanelProps {
  /** 单击字幕行：跳帧到该条并高亮。 */
  onSeekCue?: (cue: SubtitleCueDto) => void;
  /** 切到全宽「字幕校对」视图继续词典 / AI 审阅。 */
  onDeepProofread?: () => void;
  /** 当前预览视频播放时间（毫秒），用于新增字幕与「设为当前帧」。 */
  currentMs?: number;
  /** 当前是否正在播放，用于按播放时间高亮命中字幕条（不改 viewerIndex）。 */
  isPlaying?: boolean;
  /** 面板是否处于可见工作区；不可见时不抢占 Delete 快捷键。 */
  active?: boolean;
}

interface EditingDraft {
  docGen: number;
  filePath: string;
  cueIndex: number;
  text: string;
}

interface TimeDraft {
  docGen: number;
  filePath: string;
  cueIndex: number;
  start: string;
  end: string;
}

interface MenuState {
  x: number;
  y: number;
  cueIndex: number;
}

function commitPendingTextDraft(pending: EditingDraft | null) {
  if (!pending) return;
  const current = useProof.getState();
  // 提交前再次核对当前文档标识，绝不把旧草稿串写到新文档同序号行。
  if (current.docGen !== pending.docGen || current.filePath !== pending.filePath) {
    return;
  }
  const target = current.cues.find((cue) => cue.index === pending.cueIndex);
  if (target && target.text !== pending.text) {
    current.setCueText(target.index, pending.text);
  }
}

function commitPendingTimeDraft(
  pending: TimeDraft | null,
): { ok: true } | { ok: false; error: string } {
  if (!pending) return { ok: true };
  const startMs = parseTimecodeToMs(pending.start);
  const endMs = parseTimecodeToMs(pending.end);
  if (startMs === null || endMs === null) {
    return { ok: false, error: "时间格式不正确，示例 00:00:01,000" };
  }
  if (!isValidCueRange(startMs, endMs)) {
    return { ok: false, error: "结束时间必须晚于开始时间" };
  }
  const current = useProof.getState();
  if (current.docGen !== pending.docGen || current.filePath !== pending.filePath) {
    return { ok: true };
  }
  if (!current.updateCueTime(pending.cueIndex, startMs, endMs)) {
    return { ok: false, error: "无法更新该条时间轴，请重试" };
  }
  return { ok: true };
}

/**
 * 右侧「识别结果」Tab：列出当前 useProof 文档的全部字幕条，
 * 单击跳帧、双击行内编辑，并与全宽字幕校对共享同一份文档状态。
 */
export function ResultsPanel({
  onSeekCue,
  onDeepProofread,
  currentMs,
  isPlaying = false,
  active = true,
}: ResultsPanelProps) {
  const filePath = useProof((s) => s.filePath);
  const docGen = useProof((s) => s.docGen);
  const cues = useProof((s) => s.cues);
  const dirty = useProof((s) => s.dirty);
  const saving = useProof((s) => s.saving);
  const viewerIndex = useProof((s) => s.viewerIndex);
  const undo = useProof((s) => s.undo);
  const setViewerIndex = useProof((s) => s.setViewerIndex);
  const setInlineEditing = useProof((s) => s.setInlineEditing);

  const [editingDraft, setEditingDraft] = useState<EditingDraft | null>(null);
  const [timeDraft, setTimeDraft] = useState<TimeDraft | null>(null);
  const [timeError, setTimeError] = useState<string | undefined>();
  const [menu, setMenu] = useState<MenuState | null>(null);
  const [closeConfirmOpen, setCloseConfirmOpen] = useState(false);

  const editingDraftRef = useRef<EditingDraft | null>(null);
  const timeDraftRef = useRef<TimeDraft | null>(null);
  const itemRefs = useRef(new Map<number, HTMLLIElement>());
  const removeCueRef = useRef<(cueIndex: number) => void>(() => {});

  const activeDraft =
    editingDraft &&
    filePath !== undefined &&
    editingDraft.docGen === docGen &&
    editingDraft.filePath === filePath
      ? editingDraft
      : null;
  const activeTimeDraft =
    timeDraft &&
    filePath !== undefined &&
    timeDraft.docGen === docGen &&
    timeDraft.filePath === filePath
      ? timeDraft
      : null;
  const editingIndex = activeDraft?.cueIndex;
  const timeEditingIndex = activeTimeDraft?.cueIndex;
  const draft = activeDraft?.text ?? "";
  const isEditing = activeDraft !== null;
  const isTimeEditing = activeTimeDraft !== null;

  // 文档切换时立即重置行内草稿，避免旧文档未提交内容串写到新文档同序号行。
  useEffect(() => {
    const prevText = editingDraftRef.current;
    const prevTime = timeDraftRef.current;
    const changed =
      (prevText && (prevText.docGen !== docGen || prevText.filePath !== filePath)) ||
      (prevTime && (prevTime.docGen !== docGen || prevTime.filePath !== filePath));
    if (changed) {
      editingDraftRef.current = null;
      timeDraftRef.current = null;
      setEditingDraft(null);
      setTimeDraft(null);
      setTimeError(undefined);
    }
    setMenu(null);
  }, [docGen, filePath]);

  useEffect(() => {
    setInlineEditing(isEditing || isTimeEditing);
  }, [isEditing, isTimeEditing, setInlineEditing]);

  useEffect(() => {
    return () => {
      // 卸载前先提交未保存的行内文本/时间草稿（如切换队列 Tab），再清理状态。
      const pendingText = editingDraftRef.current;
      const pendingTime = timeDraftRef.current;
      editingDraftRef.current = null;
      timeDraftRef.current = null;
      commitPendingTimeDraft(pendingTime);
      commitPendingTextDraft(pendingText);
      setInlineEditing(false);
    };
  }, [setInlineEditing]);

  // 新增 / 上方插入后编辑器自动聚焦，并把该行滚动到可见区域。
  useEffect(() => {
    if (editingIndex === undefined) return;
    itemRefs.current.get(editingIndex)?.scrollIntoView?.({ block: "nearest" });
  }, [editingIndex]);

  const select = (cue: SubtitleCueDto) => {
    setViewerIndex(cue.index);
    onSeekCue?.(cue);
  };

  const closeTimeEditor = () => {
    timeDraftRef.current = null;
    setTimeDraft(null);
    setTimeError(undefined);
  };

  const commit = () => {
    const pending = editingDraftRef.current;
    if (!pending) return;
    editingDraftRef.current = null;
    setEditingDraft(null);
    commitPendingTextDraft(pending);
  };

  const cancel = () => {
    editingDraftRef.current = null;
    setEditingDraft(null);
  };

  const commitTimeEditor = (): boolean => {
    const pending = timeDraftRef.current;
    const result = commitPendingTimeDraft(pending);
    if (!result.ok) {
      setTimeError(result.error);
      return false;
    }
    closeTimeEditor();
    return true;
  };

  const startEdit = (cue: SubtitleCueDto) => {
    if (!filePath) return;
    // 文本编辑与时间轴编辑互斥：切换时丢弃未提交的时间轴草稿。
    if (timeDraftRef.current) closeTimeEditor();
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

  const startTimeEdit = (cue: SubtitleCueDto) => {
    if (!filePath) return;
    commit();
    setViewerIndex(cue.index);
    const next: TimeDraft = {
      docGen,
      filePath,
      cueIndex: cue.index,
      start: formatMsToTimecode(cue.start_ms),
      end: formatMsToTimecode(cue.end_ms),
    };
    timeDraftRef.current = next;
    setTimeDraft(next);
    setTimeError(undefined);
  };

  /** 提交所有行内草稿；时间轴草稿非法时中止保存，避免静默丢弃。 */
  const flush = (): boolean => {
    if (!commitTimeEditor()) return false;
    commit();
    return true;
  };

  /**
   * 增删会重排编号：先提交并关闭草稿，避免旧草稿在校验后写到新序号行。
   * 返回 false 表示时间轴草稿非法，调用方应中止结构修改。
   */
  const prepareStructuralChange = (): boolean => {
    if (!editingDraftRef.current && !timeDraftRef.current) return true;
    if (!flush()) return false;
    cancel();
    closeTimeEditor();
    return true;
  };

  const applyCurrentFrame = (field: "start" | "end") => {
    if (currentMs === undefined) return;
    const value = formatMsToTimecode(currentMs);
    const pending = timeDraftRef.current;
    if (!pending) return;
    const next = { ...pending, [field]: value };
    timeDraftRef.current = next;
    setTimeDraft(next);
    setTimeError(undefined);
  };

  const insertRelative = (mode: "before" | "after", cue: SubtitleCueDto) => {
    if (!prepareStructuralChange()) return;
    const state = useProof.getState();
    const newIndex = state.insertCue({ mode, anchorIndex: cue.index });
    if (newIndex === null) return;
    const inserted = useProof.getState().cues.find((item) => item.index === newIndex);
    if (inserted) startEdit(inserted);
  };

  const addCue = () => {
    if (!prepareStructuralChange()) return;
    const state = useProof.getState();
    const anchor =
      state.viewerIndex !== undefined &&
      state.cues.some((cue) => cue.index === state.viewerIndex)
        ? state.viewerIndex
        : undefined;
    const newIndex = state.insertCue(
      anchor !== undefined
        ? { mode: "after", anchorIndex: anchor }
        : { mode: "atTime", currentMs },
    );
    if (newIndex === null) return;
    const inserted = useProof.getState().cues.find((item) => item.index === newIndex);
    if (inserted) startEdit(inserted);
  };

  const removeCue = (cueIndex: number) => {
    if (!prepareStructuralChange()) return;
    useProof.getState().deleteCue(cueIndex);
  };
  removeCueRef.current = removeCue;

  const handleUndo = () => {
    cancel();
    closeTimeEditor();
    useProof.getState().undoEdit();
  };

  const handleConvertToSimplified = () => {
    if (!prepareStructuralChange()) return;
    const changed = useProof.getState().convertAllToSimplified();
    if (changed > 0) {
      toast.success(`已将 ${changed} 条繁体字幕转为简体`, "可点击撤销恢复");
    } else {
      toast.info("当前字幕已是简体，无需转换");
    }
  };

  /** 关闭当前字幕：清空共享文档与预览视频绑定，画面字幕对照随之隐藏。 */
  const closeDocument = () => {
    cancel();
    closeTimeEditor();
    setCloseConfirmOpen(false);
    useProof.getState().closeFile();
    toast.info("已清空当前字幕");
  };

  const requestClose = () => {
    // 先提交行内草稿，草稿内的修改同样进入未保存确认流程。
    if (!prepareStructuralChange()) return;
    if (useProof.getState().dirty) {
      setCloseConfirmOpen(true);
      return;
    }
    closeDocument();
  };

  const saveAndClose = async () => {
    if (!flush()) return;
    const ok = await saveProofWithGuard();
    if (!ok) return;
    closeDocument();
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

  const onTimeKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.nativeEvent.isComposing || event.keyCode === 229) return;
    if (event.key === "Enter") {
      event.preventDefault();
      commitTimeEditor();
    } else if (event.key === "Escape") {
      event.preventDefault();
      closeTimeEditor();
    }
  };

  const onTimeBlur = (event: FocusEvent<HTMLDivElement>) => {
    const next = event.relatedTarget as Node | null;
    if (next instanceof Node && event.currentTarget.contains(next)) return;
    commitTimeEditor();
  };

  const openMenu = (event: MouseEvent<HTMLElement>, cue: SubtitleCueDto) => {
    event.preventDefault();
    setViewerIndex(cue.index);
    setMenu({ x: event.clientX, y: event.clientY, cueIndex: cue.index });
  };

  // 非输入态下 Delete 删除当前选中的字幕条，单手快速清理多余 OCR 结果。
  useEffect(() => {
    if (!active) return;
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.defaultPrevented || event.key !== "Delete") return;
      if (event.ctrlKey || event.metaKey || event.altKey) return;
      if (isEditableTarget(event.target)) return;
      const state = useProof.getState();
      if (state.viewerIndex === undefined) return;
      if (!state.cues.some((cue) => cue.index === state.viewerIndex)) return;
      event.preventDefault();
      removeCueRef.current(state.viewerIndex);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [active]);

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

  const menuCue = menu
    ? cues.find((cue) => cue.index === menu.cueIndex)
    : undefined;
  const menuItems: ContextMenuItem[] = menuCue
    ? [
        {
          id: "edit-text",
          label: "编辑文本",
          icon: <Pencil size={12} />,
          onSelect: () => startEdit(menuCue),
        },
        {
          id: "edit-time",
          label: "编辑时间轴",
          icon: <Timer size={12} />,
          onSelect: () => startTimeEdit(menuCue),
        },
        {
          id: "insert-before",
          label: "在上方插入",
          icon: <Plus size={12} />,
          separatorBefore: true,
          onSelect: () => insertRelative("before", menuCue),
        },
        {
          id: "insert-after",
          label: "在下方插入",
          icon: <Plus size={12} />,
          onSelect: () => insertRelative("after", menuCue),
        },
        {
          id: "delete",
          label: "删除字幕",
          icon: <Trash2 size={12} />,
          danger: true,
          separatorBefore: true,
          onSelect: () => removeCue(menuCue.index),
        },
      ]
    : [];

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
        <div className={styles.toolbarActions}>
          <Button
            size="sm"
            variant="secondary"
            icon={<Plus size={12} aria-hidden="true" />}
            onClick={addCue}
            title="新增一条字幕（跟随当前选中条或播放时间）"
          >
            新增
          </Button>
          <Button
            size="sm"
            variant="secondary"
            disabled={cues.length === 0}
            onClick={handleConvertToSimplified}
            title="将当前字幕中的繁体中文一键转为简体（支持撤销）"
          >
            繁→简
          </Button>
          <Button
            size="sm"
            variant="ghost"
            icon={<Undo2 size={12} aria-hidden="true" />}
            disabled={undo.length === 0}
            onClick={handleUndo}
            title={undo.length > 0 ? `撤销上一步（可撤销 ${undo.length} 步）` : "暂无可撤销操作"}
            aria-label={undo.length > 0 ? `撤销，可撤销 ${undo.length} 步` : "撤销"}
          >
            撤销{undo.length > 0 ? ` ${undo.length}` : ""}
          </Button>
          <Button
            size="sm"
            variant="secondary"
            loading={saving}
            icon={<Save size={12} aria-hidden="true" />}
            onClick={() => {
              if (!flush()) return;
              void saveProofWithGuard();
            }}
          >
            保存
          </Button>
          <Button
            size="sm"
            variant="primary"
            disabled={saving}
            icon={<Download size={12} aria-hidden="true" />}
            onClick={() => {
              if (!flush()) return;
              void saveProofAsWithDialog("srt");
            }}
          >
            导出 SRT
          </Button>
          <Button
            size="sm"
            variant="ghost"
            icon={<X size={12} aria-hidden="true" />}
            onClick={requestClose}
            title="清空当前加载的字幕（含未保存确认）"
          >
            清空
          </Button>
        </div>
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
          <p className={styles.emptyHint}>点击上方「新增」即可从空白开始补录字幕。</p>
        </div>
      ) : (
        <ul className={styles.list} aria-label="识别结果字幕列表">
          {cues.map((cue) => {
            const selected = viewerIndex === cue.index;
            const playingActive =
              isPlaying &&
              typeof currentMs === "number" &&
              Number.isFinite(currentMs) &&
              cue.start_ms <= currentMs &&
              currentMs <= cue.end_ms;
            const itemClassName = playingActive
              ? `${styles.item} ${styles.playingActive}`
              : styles.item;
            const rowRef = (element: HTMLLIElement | null) => {
              if (element) itemRefs.current.set(cue.index, element);
              else itemRefs.current.delete(cue.index);
            };

            if (editingIndex === cue.index) {
              return (
                <li
                  key={cue.index}
                  ref={rowRef}
                  className={itemClassName}
                  data-selected={selected || undefined}
                  data-playing-active={playingActive ? "true" : undefined}
                >
                  <div className={styles.editRow}>
                    <span className={styles.index}>#{cue.index}</span>
                    <span className={styles.timeStatic}>{formatCueRange(cue)}</span>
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
              <li
                key={cue.index}
                ref={rowRef}
                className={itemClassName}
                data-selected={selected || undefined}
                data-playing-active={playingActive ? "true" : undefined}
                onContextMenu={(event) => openMenu(event, cue)}
              >
                <div className={styles.row}>
                  <span className={styles.index}>#{cue.index}</span>
                  {timeEditingIndex === cue.index ? (
                    <div
                      className={styles.timeEditor}
                      onBlur={onTimeBlur}
                      onKeyDown={onTimeKeyDown}
                    >
                      <label className={styles.timeField}>
                        <span className={styles.timeLabel}>起</span>
                        <input
                          className={styles.timeInput}
                          value={activeTimeDraft?.start ?? ""}
                          aria-label={`编辑第 ${cue.index} 条开始时间`}
                          spellCheck={false}
                          autoFocus
                          onChange={(event) => {
                            const pending = timeDraftRef.current;
                            if (!pending) return;
                            const next = { ...pending, start: event.target.value };
                            timeDraftRef.current = next;
                            setTimeDraft(next);
                            setTimeError(undefined);
                          }}
                        />
                      </label>
                      <label className={styles.timeField}>
                        <span className={styles.timeLabel}>止</span>
                        <input
                          className={styles.timeInput}
                          value={activeTimeDraft?.end ?? ""}
                          aria-label={`编辑第 ${cue.index} 条结束时间`}
                          spellCheck={false}
                          onChange={(event) => {
                            const pending = timeDraftRef.current;
                            if (!pending) return;
                            const next = { ...pending, end: event.target.value };
                            timeDraftRef.current = next;
                            setTimeDraft(next);
                            setTimeError(undefined);
                          }}
                        />
                      </label>
                      {currentMs !== undefined && (
                        <div className={styles.timeActions}>
                          <button
                            type="button"
                            className={styles.timeChip}
                            aria-label={`将第 ${cue.index} 条开始时间设为当前帧`}
                            onClick={() => applyCurrentFrame("start")}
                          >
                            起点设为当前帧
                          </button>
                          <button
                            type="button"
                            className={styles.timeChip}
                            aria-label={`将第 ${cue.index} 条结束时间设为当前帧`}
                            onClick={() => applyCurrentFrame("end")}
                          >
                            终点设为当前帧
                          </button>
                        </div>
                      )}
                      {timeError && (
                        <p className={styles.timeError} role="alert">
                          {timeError}
                        </p>
                      )}
                    </div>
                  ) : (
                    <button
                      type="button"
                      className={styles.time}
                      title="点击编辑时间轴"
                      aria-label={`第 ${cue.index} 条时间轴`}
                      onClick={() => startTimeEdit(cue)}
                    >
                      {formatCueRange(cue)}
                    </button>
                  )}
                  <button
                    type="button"
                    className={styles.textButton}
                    aria-pressed={selected}
                    aria-label={`第 ${cue.index} 条字幕`}
                    title="单击跳帧对照，双击行内编辑"
                    onClick={() => select(cue)}
                    onDoubleClick={() => startEdit(cue)}
                  >
                    <span className={styles.text}>
                      {stripAssTags(cue.text) || "（空字幕）"}
                    </span>
                  </button>
                  <div className={styles.rowActions}>
                    <button
                      type="button"
                      className={styles.rowAction}
                      aria-label={`编辑第 ${cue.index} 条时间轴`}
                      title="编辑时间轴"
                      onClick={() => startTimeEdit(cue)}
                    >
                      <Timer size={12} aria-hidden="true" />
                    </button>
                    <button
                      type="button"
                      className={styles.rowAction}
                      aria-label={`在第 ${cue.index} 条下方插入`}
                      title="在下方插入"
                      onClick={() => insertRelative("after", cue)}
                    >
                      <Plus size={12} aria-hidden="true" />
                    </button>
                    <button
                      type="button"
                      className={styles.rowAction}
                      data-danger="true"
                      aria-label={`删除第 ${cue.index} 条字幕`}
                      title="删除字幕"
                      onClick={() => removeCue(cue.index)}
                    >
                      <Trash2 size={12} aria-hidden="true" />
                    </button>
                  </div>
                </div>
              </li>
            );
          })}
        </ul>
      )}

      <ContextMenu
        open={menu !== null}
        x={menu?.x ?? 0}
        y={menu?.y ?? 0}
        items={menuItems}
        onClose={() => setMenu(null)}
        ariaLabel="字幕操作"
      />

      <UnsavedConfirmDialog
        open={closeConfirmOpen}
        intent="close"
        fileName={filePath ? baseFileName(filePath) : undefined}
        busy={saving}
        onSaveAndContinue={() => void saveAndClose()}
        onDiscard={closeDocument}
        onCancel={() => setCloseConfirmOpen(false)}
      />
    </div>
  );
}
