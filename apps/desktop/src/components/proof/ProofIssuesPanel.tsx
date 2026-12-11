import { useState } from "react";
import { BookOpen, Sparkles, SpellCheck } from "lucide-react";

import { useProof } from "../../store/useProof";
import { Button } from "../ui/Button";
import { AiReviewPanel } from "./AiReviewPanel";
import styles from "./ProofIssuesPanel.module.css";

export interface ProofIssuesPanelProps {
  /** 打开语言词典管理弹窗。 */
  onManageDictionaries: () => void;
}

type IssueTab = "spell" | "review";

/** 底部问题面板：拼写检查 + 独立大模型 AI 审阅。 */
export function ProofIssuesPanel({ onManageDictionaries }: ProofIssuesPanelProps) {
  const spellIssues = useProof((s) => s.spellIssues);
  const spellChecked = useProof((s) => s.spellChecked);
  const spellchecking = useProof((s) => s.spellchecking);
  const spellError = useProof((s) => s.spellError);
  const replaceIssue = useProof((s) => s.replaceIssue);
  const ignoreWord = useProof((s) => s.ignoreWord);
  const review = useProof((s) => s.review);
  const [tab, setTab] = useState<IssueTab>("spell");

  return (
    <section className={styles.panel} data-tab={tab} aria-label="校对问题面板">
      <div className={styles.tabs} role="tablist" aria-label="问题类型">
        <button
          type="button"
          role="tab"
          aria-selected={tab === "spell"}
          className={styles.tab}
          data-active={tab === "spell" || undefined}
          onClick={() => setTab("spell")}
        >
          <SpellCheck size={13} aria-hidden="true" /> 拼写检查
          <span className={styles.badge}>{spellIssues.length}</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={tab === "review"}
          className={styles.tab}
          data-active={tab === "review" || undefined}
          onClick={() => setTab("review")}
        >
          <Sparkles size={13} aria-hidden="true" /> AI 审阅
          {review.suggestions.length > 0 && (
            <span className={styles.badge}>{review.suggestions.length}</span>
          )}
        </button>
      </div>

      {tab === "spell" ? (
        <div className={styles.body}>
          {spellError && <p className={styles.error}>{spellError}</p>}
          {spellchecking && <p className={styles.hint}>正在检查字幕拼写…</p>}
          {!spellchecking && !spellError && spellIssues.length === 0 && (
            <p className={styles.hint}>
              {spellChecked
                ? "未发现拼写问题。"
                : "点击上方「拼写检查」按当前语言词典扫描整篇字幕。"}
            </p>
          )}
          {spellIssues.length > 0 && (
            <ul className={styles.list}>
              {spellIssues.map((issue) => (
                <li
                  key={`${issue.cue_index}:${issue.start_char}:${issue.end_char}:${issue.word}`}
                  className={styles.issue}
                >
                  <span className={styles.cueIndex}>#{issue.cue_index}</span>
                  <span className={styles.word} title={`疑似拼写错误：${issue.word}`}>
                    {issue.word}
                  </span>
                  <div className={styles.suggestions}>
                    {issue.suggestions.length === 0 ? (
                      <span className={styles.noSuggestion}>无候选词</span>
                    ) : (
                      issue.suggestions.map((suggestion) => (
                        <button
                          key={suggestion}
                          type="button"
                          className={styles.suggestion}
                          title={`替换为「${suggestion}」`}
                          onClick={() => replaceIssue(issue, suggestion)}
                        >
                          {suggestion}
                        </button>
                      ))
                    )}
                  </div>
                  <button
                    type="button"
                    className={styles.ignore}
                    title="加入忽略词列表，之后不再提示"
                    onClick={() => void ignoreWord(issue.word)}
                  >
                    忽略此词
                  </button>
                </li>
              ))}
            </ul>
          )}
          <span className={styles.spacer} />
          <Button
            variant="ghost"
            size="sm"
            icon={<BookOpen size={13} aria-hidden="true" />}
            onClick={onManageDictionaries}
          >
            词典管理
          </Button>
        </div>
      ) : (
        <AiReviewPanel />
      )}
    </section>
  );
}
