import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";

import type { SpellcheckIssueDto, SubtitleCueDto } from "../../ipc/types";
import { formatCueRange } from "../../lib/proof";
import styles from "./CueTable.module.css";

export interface CueTableHandle {
  /** 提交当前处于编辑态的字幕草稿（用于不失焦直接 Ctrl/⌘+S 或点击保存）。 */
  flush: () => void;
}

export interface CueTableProps {
  cues: SubtitleCueDto[];
  /** 已修改 cue 序号。 */
  modified: number[];
  /** 按 cue 聚合的拼写问题。 */
  issuesByCue: Map<number, SpellcheckIssueDto[]>;
  /** 提交一条字幕的多行文本修改。 */
  onCommitText: (cueIndex: number, text: string) => void;
  /** 当前文件总条数，用于展示过滤比例。 */
  totalCues: number;
}

interface CueRowProps {
  cue: SubtitleCueDto;
  modified: boolean;
  issues: SpellcheckIssueDto[];
  onCommitText: (cueIndex: number, text: string) => void;
  registerFlush: (cueIndex: number, fn: () => void) => () => void;
}

function CueRow({ cue, modified, issues, onCommitText, registerFlush }: CueRowProps) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(cue.text);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const editingRef = useRef(editing);
  const draftRef = useRef(draft);
  const cueRef = useRef(cue);
  const onCommitRef = useRef(onCommitText);

  editingRef.current = editing;
  draftRef.current = draft;
  cueRef.current = cue;
  onCommitRef.current = onCommitText;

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
    const flush = () => {
      if (editingRef.current && draftRef.current !== cueRef.current.text) {
        onCommitRef.current(cueRef.current.index, draftRef.current);
      }
    };
    return registerFlush(cue.index, flush);
  }, [cue.index, registerFlush]);

  const commit = () => {
    editingRef.current = false;
    setEditing(false);
    if (draftRef.current !== cue.text) onCommitText(cue.index, draftRef.current);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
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

  return (
    <tr className={styles.row} data-modified={modified || undefined}>
      <td className={styles.indexCell}>
        <span className={styles.index}>{cue.index}</span>
      </td>
      <td className={styles.timeCell}>
        <span className={styles.timecode}>{formatCueRange(cue)}</span>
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
            onClick={() => {
              draftRef.current = cue.text;
              editingRef.current = true;
              setDraft(cue.text);
              setEditing(true);
            }}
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
    </tr>
  );
}

/** 时间轴表格：`#` / 时间轴 / 字幕文本（点击进入多行编辑）。 */
export const CueTable = forwardRef<CueTableHandle, CueTableProps>(function CueTable(
  { cues, modified, issuesByCue, onCommitText, totalCues },
  ref,
) {
  const flushMapRef = useRef(new Map<number, () => void>());

  const registerFlush = useCallback((cueIndex: number, fn: () => void) => {
    flushMapRef.current.set(cueIndex, fn);
    return () => {
      if (flushMapRef.current.get(cueIndex) === fn) {
        flushMapRef.current.delete(cueIndex);
      }
    };
  }, []);

  useImperativeHandle(
    ref,
    () => ({
      flush: () => {
        for (const fn of flushMapRef.current.values()) {
          fn();
        }
      },
    }),
    [],
  );

  const modifiedSet = new Set(modified);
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
          </tr>
        </thead>
        <tbody>
          {cues.map((cue) => (
            <CueRow
              key={cue.index}
              cue={cue}
              modified={modifiedSet.has(cue.index)}
              issues={issuesByCue.get(cue.index) ?? []}
              onCommitText={onCommitText}
              registerFlush={registerFlush}
            />
          ))}
        </tbody>
      </table>
      {cues.length === 0 && <p className={styles.empty}>没有匹配的字幕行</p>}
    </div>
  );
});
