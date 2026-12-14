import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
  type FocusEvent,
  type KeyboardEvent,
  type MouseEvent,
} from "react";
import { Pencil, Plus, Timer, Trash2 } from "lucide-react";

import type { SpellcheckIssueDto, SubtitleCueDto } from "../../ipc/types";
import {
  formatCueRange,
  formatMsToTimecode,
  isValidCueRange,
  parseTimecodeToMs,
} from "../../lib/proof";
import { ContextMenu, type ContextMenuItem } from "../ui/ContextMenu";
import styles from "./CueTable.module.css";

export interface CueTableHandle {
  /** 提交当前处于编辑态的字幕草稿（用于不失焦直接 Ctrl/⌘+S 或点击保存）。 */
  flush: () => void;
  /** 提交并关闭所有行内草稿，避免结构变化后草稿错位到新序号。 */
  closeDrafts: () => boolean;
  /** 让指定 cue 进入文本编辑态（新增后自动聚焦用）。 */
  editText: (cueIndex: number) => void;
}

export interface CueTableProps {
  cues: SubtitleCueDto[];
  /** 已修改 cue 序号。 */
  modified: number[];
  /** 按 cue 聚合的拼写问题。 */
  issuesByCue: Map<number, SpellcheckIssueDto[]>;
  /** 提交一条字幕的多行文本修改。 */
  onCommitText: (cueIndex: number, text: string) => void;
  /** 提交一条字幕的起止时间；返回 false 表示校验失败。 */
  onCommitTime?: (cueIndex: number, startMs: number, endMs: number) => boolean;
  /** 在指定 cue 上方 / 下方插入新字幕；返回新 cue 序号用于自动进入编辑。 */
  onInsertCue?: (mode: "before" | "after", anchorIndex: number) => number | null | void;
  /** 删除指定 cue。 */
  onDeleteCue?: (cueIndex: number) => void;
  /** 当前选中的 cue 序号。 */
  selectedIndex?: number;
  /** 点击行时更新选中序号。 */
  onSelectCue?: (cueIndex: number) => void;
  /** 外部请求让某条字幕进入文本编辑态（新增字幕自动聚焦）。 */
  autoEditIndex?: number | null;
  /** 自动进入编辑态已完成，父组件可清除 autoEditIndex。 */
  onAutoEditConsumed?: () => void;
  /** 当前文件总条数，用于展示过滤比例。 */
  totalCues: number;
}

interface CueRowProps {
  cue: SubtitleCueDto;
  modified: boolean;
  issues: SpellcheckIssueDto[];
  selected: boolean;
  onCommitText: (cueIndex: number, text: string) => void;
  onCommitTime?: (cueIndex: number, startMs: number, endMs: number) => boolean;
  registerFlush: (cueIndex: number, fn: () => void) => () => void;
  registerClose: (cueIndex: number, fn: () => boolean) => () => void;
  onSelect?: (cueIndex: number) => void;
  onContextMenu?: (event: MouseEvent<HTMLElement>, cue: SubtitleCueDto) => void;
  onInsert?: (mode: "before" | "after", cueIndex: number) => void;
  onDelete?: (cueIndex: number) => void;
  autoEdit: boolean;
  autoTimeEdit: boolean;
  onAutoEditConsumed: () => void;
  onAutoTimeConsumed: () => void;
}

function CueRow({
  cue,
  modified,
  issues,
  selected,
  onCommitText,
  onCommitTime,
  registerFlush,
  registerClose,
  onSelect,
  onContextMenu,
  onInsert,
  onDelete,
  autoEdit,
  autoTimeEdit,
  onAutoEditConsumed,
  onAutoTimeConsumed,
}: CueRowProps) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(cue.text);
  const [timeEditing, setTimeEditing] = useState(false);
  const [startDraft, setStartDraft] = useState("");
  const [endDraft, setEndDraft] = useState("");
  const [timeError, setTimeError] = useState<string | undefined>();

  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const startInputRef = useRef<HTMLInputElement>(null);
  const editingRef = useRef(editing);
  const draftRef = useRef(draft);
  const cueRef = useRef(cue);
  const onCommitRef = useRef(onCommitText);
  const onCommitTimeRef = useRef(onCommitTime);
  const timeEditingRef = useRef(timeEditing);
  const startRef = useRef(startDraft);
  const endRef = useRef(endDraft);
  const commitTimeRef = useRef<() => boolean>(() => true);
  const autoEditConsumedRef = useRef(onAutoEditConsumed);
  const autoTimeConsumedRef = useRef(onAutoTimeConsumed);

  editingRef.current = editing;
  draftRef.current = draft;
  cueRef.current = cue;
  onCommitRef.current = onCommitText;
  onCommitTimeRef.current = onCommitTime;
  timeEditingRef.current = timeEditing;
  startRef.current = startDraft;
  endRef.current = endDraft;
  autoEditConsumedRef.current = onAutoEditConsumed;
  autoTimeConsumedRef.current = onAutoTimeConsumed;

  const beginTextEdit = useCallback(() => {
    draftRef.current = cueRef.current.text;
    editingRef.current = true;
    setDraft(cueRef.current.text);
    setEditing(true);
  }, []);

  const beginTimeEdit = useCallback(() => {
    const target = cueRef.current;
    const start = formatMsToTimecode(target.start_ms);
    const end = formatMsToTimecode(target.end_ms);
    startRef.current = start;
    endRef.current = end;
    timeEditingRef.current = true;
    setStartDraft(start);
    setEndDraft(end);
    setTimeError(undefined);
    setTimeEditing(true);
  }, []);

  const closeTimeEdit = useCallback(() => {
    timeEditingRef.current = false;
    setTimeEditing(false);
    setTimeError(undefined);
  }, []);

  const commitTime = useCallback((): boolean => {
    if (!timeEditingRef.current) return true;
    const target = cueRef.current;
    const startMs = parseTimecodeToMs(startRef.current);
    const endMs = parseTimecodeToMs(endRef.current);
    if (startMs === null || endMs === null) {
      setTimeError("时间格式不正确，示例 00:00:01,000");
      return false;
    }
    if (!isValidCueRange(startMs, endMs)) {
      setTimeError("结束时间必须晚于开始时间");
      return false;
    }
    const commit = onCommitTimeRef.current;
    if (commit && !commit(target.index, startMs, endMs)) {
      setTimeError("无法更新该条时间轴，请重试");
      return false;
    }
    closeTimeEdit();
    return true;
  }, [closeTimeEdit]);
  commitTimeRef.current = commitTime;

  useEffect(() => {
    if (!editing) {
      setDraft(cue.text);
      draftRef.current = cue.text;
    }
  }, [cue.text, editing]);

  useEffect(() => {
    if (editing) textareaRef.current?.focus();
  }, [editing]);

  useEffect(() => {
    if (timeEditing) startInputRef.current?.focus();
  }, [timeEditing]);

  // 新增字幕经由父级请求自动进入文本编辑态。
  useEffect(() => {
    if (!autoEdit) return;
    beginTextEdit();
    autoEditConsumedRef.current();
  }, [autoEdit, beginTextEdit]);

  // 右键「编辑时间轴」请求自动展开时间轴编辑器。
  useEffect(() => {
    if (!autoTimeEdit) return;
    beginTimeEdit();
    autoTimeConsumedRef.current();
  }, [autoTimeEdit, beginTimeEdit]);

  useEffect(() => {
    const flush = () => {
      if (editingRef.current && draftRef.current !== cueRef.current.text) {
        onCommitRef.current(cueRef.current.index, draftRef.current);
      }
      commitTimeRef.current();
    };
    return registerFlush(cue.index, flush);
  }, [cue.index, registerFlush]);

  /** 结构变化前提交并关闭草稿，避免行号重排后草稿写到别的字幕条。 */
  const closeDrafts = useCallback((): boolean => {
    if (editingRef.current) {
      editingRef.current = false;
      setEditing(false);
      if (draftRef.current !== cueRef.current.text) {
        onCommitRef.current(cueRef.current.index, draftRef.current);
      }
    }
    // 时间轴草稿非法时保留编辑态并阻止结构变化。
    if (timeEditingRef.current && !commitTimeRef.current()) return false;
    return true;
  }, []);

  useEffect(
    () => registerClose(cue.index, closeDrafts),
    [cue.index, registerClose, closeDrafts],
  );

  const commit = () => {
    editingRef.current = false;
    setEditing(false);
    if (draftRef.current !== cue.text) onCommitText(cue.index, draftRef.current);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.nativeEvent.isComposing || event.keyCode === 229) return;
    if (event.key === "Escape") {
      event.preventDefault();
      // Esc 放弃本次编辑，恢复当前字幕原文。
      draftRef.current = cue.text;
      editingRef.current = false;
      setDraft(cue.text);
      setEditing(false);
    } else if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
      event.preventDefault();
      commit();
    }
  };

  const onTimeKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.nativeEvent.isComposing || event.keyCode === 229) return;
    if (event.key === "Enter") {
      event.preventDefault();
      commitTime();
    } else if (event.key === "Escape") {
      event.preventDefault();
      closeTimeEdit();
    }
  };

  const onTimeBlur = (event: FocusEvent<HTMLDivElement>) => {
    const next = event.relatedTarget as Node | null;
    if (next instanceof Node && event.currentTarget.contains(next)) return;
    commitTime();
  };

  return (
    <tr
      className={styles.row}
      data-modified={modified || undefined}
      data-selected={selected || undefined}
      onClick={() => onSelect?.(cue.index)}
      onContextMenu={(event) => {
        event.preventDefault();
        onSelect?.(cue.index);
        onContextMenu?.(event, cue);
      }}
    >
      <td className={styles.indexCell}>
        <span className={styles.index}>{cue.index}</span>
      </td>
      <td className={styles.timeCell}>
        {timeEditing ? (
          <div className={styles.timeEditor} onBlur={onTimeBlur} onKeyDown={onTimeKeyDown}>
            <input
              ref={startInputRef}
              className={styles.timeInput}
              value={startDraft}
              aria-label={`第 ${cue.index} 条开始时间`}
              spellCheck={false}
              onChange={(event) => {
                startRef.current = event.target.value;
                setStartDraft(event.target.value);
                setTimeError(undefined);
              }}
            />
            <span className={styles.timeArrow} aria-hidden="true">
              →
            </span>
            <input
              className={styles.timeInput}
              value={endDraft}
              aria-label={`第 ${cue.index} 条结束时间`}
              spellCheck={false}
              onChange={(event) => {
                endRef.current = event.target.value;
                setEndDraft(event.target.value);
                setTimeError(undefined);
              }}
            />
            {timeError && (
              <p className={styles.timeError} role="alert">
                {timeError}
              </p>
            )}
          </div>
        ) : (
          <button
            type="button"
            className={styles.timeButton}
            title="点击编辑时间轴"
            aria-label={`第 ${cue.index} 条时间轴`}
            onClick={() => beginTimeEdit()}
          >
            <span className={styles.timecode}>{formatCueRange(cue)}</span>
          </button>
        )}
      </td>
      <td className={styles.textCell}>
        {editing ? (
          <textarea
            ref={textareaRef}
            className={styles.editor}
            value={draft}
            rows={Math.min(6, Math.max(2, draft.split("\n").length))}
            spellCheck={false}
            aria-label={`编辑第 ${cue.index} 条字幕`}
            onChange={(event) => {
              draftRef.current = event.target.value;
              setDraft(event.target.value);
            }}
            onBlur={commit}
            onKeyDown={onKeyDown}
          />
        ) : (
          <button
            type="button"
            className={styles.textButton}
            title="点击编辑字幕文本"
            onClick={() => beginTextEdit()}
          >
            <span className={styles.text}>{cue.text || "（空字幕）"}</span>
            {issues.length > 0 && (
              <span className={styles.issueBadge} title={issues.map((i) => i.word).join("、")}>
                拼写 ×{issues.length}
              </span>
            )}
          </button>
        )}
      </td>
      <td className={styles.actionsCell}>
        <div className={styles.rowActions}>
          {onInsert && (
            <button
              type="button"
              className={styles.rowAction}
              title="在下方插入字幕"
              aria-label={`在第 ${cue.index} 条下方插入`}
              onClick={(event) => {
                event.stopPropagation();
                onInsert("after", cue.index);
              }}
            >
              <Plus size={12} aria-hidden="true" />
            </button>
          )}
          {onDelete && (
            <button
              type="button"
              className={styles.rowAction}
              data-danger="true"
              title="删除字幕"
              aria-label={`删除第 ${cue.index} 条字幕`}
              onClick={(event) => {
                event.stopPropagation();
                onDelete(cue.index);
              }}
            >
              <Trash2 size={12} aria-hidden="true" />
            </button>
          )}
        </div>
      </td>
    </tr>
  );
}

/** 时间轴表格：`#` / 时间轴 / 字幕文本（点击进入多行编辑）。 */
export const CueTable = forwardRef<CueTableHandle, CueTableProps>(function CueTable(
  {
    cues,
    modified,
    issuesByCue,
    onCommitText,
    onCommitTime,
    onInsertCue,
    onDeleteCue,
    selectedIndex,
    onSelectCue,
    autoEditIndex,
    onAutoEditConsumed,
    totalCues,
  },
  ref,
) {
  const flushMapRef = useRef(new Map<number, () => void>());
  const closeMapRef = useRef(new Map<number, () => boolean>());
  const [autoTextIndex, setAutoTextIndex] = useState<number | null>(null);
  const [autoTimeIndex, setAutoTimeIndex] = useState<number | null>(null);
  const [menu, setMenu] = useState<{ x: number; y: number; cueIndex: number } | null>(
    null,
  );

  const registerFlush = useCallback((cueIndex: number, fn: () => void) => {
    flushMapRef.current.set(cueIndex, fn);
    return () => {
      if (flushMapRef.current.get(cueIndex) === fn) {
        flushMapRef.current.delete(cueIndex);
      }
    };
  }, []);

  const registerClose = useCallback((cueIndex: number, fn: () => boolean) => {
    closeMapRef.current.set(cueIndex, fn);
    return () => {
      if (closeMapRef.current.get(cueIndex) === fn) {
        closeMapRef.current.delete(cueIndex);
      }
    };
  }, []);

  const closeAllDrafts = useCallback((): boolean => {
    let ok = true;
    for (const fn of closeMapRef.current.values()) {
      if (!fn()) ok = false;
    }
    return ok;
  }, []);

  useImperativeHandle(
    ref,
    () => ({
      flush: () => {
        for (const fn of flushMapRef.current.values()) {
          fn();
        }
      },
      closeDrafts: closeAllDrafts,
      editText: (cueIndex: number) => setAutoTextIndex(cueIndex),
    }),
    [closeAllDrafts],
  );

  const requestTextEdit = useCallback((cueIndex: number) => {
    setAutoTextIndex(cueIndex);
  }, []);

  const requestTimeEdit = useCallback((cueIndex: number) => {
    setAutoTimeIndex(cueIndex);
  }, []);

  const insertCue = useCallback(
    (mode: "before" | "after", anchorIndex: number) => {
      if (!closeAllDrafts()) return;
      const created = onInsertCue?.(mode, anchorIndex);
      if (typeof created === "number") setAutoTextIndex(created);
    },
    [closeAllDrafts, onInsertCue],
  );

  const removeCue = useCallback(
    (cueIndex: number) => {
      if (!closeAllDrafts()) return;
      onDeleteCue?.(cueIndex);
    },
    [closeAllDrafts, onDeleteCue],
  );

  const consumeTextEdit = useCallback(() => {
    setAutoTextIndex(null);
    onAutoEditConsumed?.();
  }, [onAutoEditConsumed]);

  const visibleTextEditIndex = autoEditIndex ?? autoTextIndex;
  const modifiedSet = new Set(modified);

  const menuCue = menu ? cues.find((cue) => cue.index === menu.cueIndex) : undefined;
  const menuItems: ContextMenuItem[] = menuCue
    ? [
        {
          id: "edit-text",
          label: "编辑文本",
          icon: <Pencil size={12} />,
          onSelect: () => requestTextEdit(menuCue.index),
        },
        {
          id: "edit-time",
          label: "编辑时间轴",
          icon: <Timer size={12} />,
          onSelect: () => requestTimeEdit(menuCue.index),
        },
        ...(onInsertCue
          ? [
              {
                id: "insert-before",
                label: "在上方插入",
                icon: <Plus size={12} />,
                separatorBefore: true,
                onSelect: () => insertCue("before", menuCue.index),
              },
              {
                id: "insert-after",
                label: "在下方插入",
                icon: <Plus size={12} />,
                onSelect: () => insertCue("after", menuCue.index),
              },
            ]
          : []),
        ...(onDeleteCue
          ? [
              {
                id: "delete",
                label: "删除字幕",
                icon: <Trash2 size={12} />,
                danger: true,
                separatorBefore: true,
                onSelect: () => removeCue(menuCue.index),
              },
            ]
          : []),
      ]
    : [];

  return (
    <div className={styles.wrap}>
      <table className={styles.table}>
        <thead>
          <tr>
            <th className={styles.indexCell} scope="col">
              #
            </th>
            <th className={styles.timeCell} scope="col">
              时间轴
            </th>
            <th className={styles.textCell} scope="col">
              字幕文本
              <span className={styles.count}>
                {cues.length} / {totalCues}
              </span>
            </th>
            <th className={styles.actionsCell} scope="col">
              <span className="sr-only">行操作</span>
            </th>
          </tr>
        </thead>
        <tbody>
          {cues.map((cue) => (
            <CueRow
              key={cue.index}
              cue={cue}
              modified={modifiedSet.has(cue.index)}
              issues={issuesByCue.get(cue.index) ?? []}
              selected={selectedIndex === cue.index}
              onCommitText={onCommitText}
              onCommitTime={onCommitTime}
              registerFlush={registerFlush}
              registerClose={registerClose}
              onSelect={onSelectCue}
              onInsert={onInsertCue ? insertCue : undefined}
              onDelete={onDeleteCue ? removeCue : undefined}
              onContextMenu={(event, target) =>
                setMenu({ x: event.clientX, y: event.clientY, cueIndex: target.index })
              }
              autoEdit={visibleTextEditIndex === cue.index}
              autoTimeEdit={autoTimeIndex === cue.index}
              onAutoEditConsumed={consumeTextEdit}
              onAutoTimeConsumed={() => setAutoTimeIndex(null)}
            />
          ))}
        </tbody>
      </table>
      {cues.length === 0 && <p className={styles.empty}>没有匹配的字幕行</p>}
      <ContextMenu
        open={menu !== null}
        x={menu?.x ?? 0}
        y={menu?.y ?? 0}
        items={menuItems}
        onClose={() => setMenu(null)}
        ariaLabel="字幕行操作"
      />
    </div>
  );
});
