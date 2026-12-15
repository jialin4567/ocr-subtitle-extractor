import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  BookOpen,
  FileText,
  FolderOpen,
  Plus,
  Save,
  Search,
  SpellCheck,
  Undo2,
  X,
} from "lucide-react";

import { isTauriRuntime } from "../../ipc/commands";
import { subscribeReviewProgress } from "../../ipc/events";
import type { SubtitleFormat, TaskDto } from "../../ipc/types";
import {
  filterCues,
  formatFromPath,
  groupIssuesByCue,
  hasSubtitleOutput,
} from "../../lib/proof";
import {
  baseFileName,
  saveProofAsWithDialog,
  saveProofWithGuard,
} from "../../lib/proofSave";
import { useProof } from "../../store/useProof";
import { useProject } from "../../store/useProject";
import { useQueue } from "../../store/useQueue";
import { toast } from "../../store/useToast";
import { Button } from "../ui/Button";
import { Select } from "../ui/Select";
import { CueTable, type CueTableHandle } from "./CueTable";
import { DictionaryModal } from "./DictionaryModal";
import { ProofIssuesPanel } from "./ProofIssuesPanel";
import { UnsavedConfirmDialog } from "./UnsavedConfirmDialog";
import styles from "./ProofWorkbench.module.css";

const SUBTITLE_EXTENSIONS = ["srt", "ass", "ssa", "vtt"];
const SAVE_FORMATS: SubtitleFormat[] = ["srt", "ass", "vtt"];

function errorOf(): string | undefined {
  return useProof.getState().error;
}

export interface ProofWorkbenchProps {
  /** 当前视图是否可见；隐藏时仍挂载以保留编辑态，但不抢占全局快捷键。 */
  active?: boolean;
}

/**
 * 字幕校对工作台：时间轴编辑、多格式保存、拼写检查与词典管理。
 * 3B-2b 的 AI 审阅会直接复用同一份 store 与事件订阅。
 */
export function ProofWorkbench({ active = true }: ProofWorkbenchProps) {
  const filePath = useProof((s) => s.filePath);
  const cues = useProof((s) => s.cues);
  const dirty = useProof((s) => s.dirty);
  const opening = useProof((s) => s.opening);
  const saving = useProof((s) => s.saving);
  const undo = useProof((s) => s.undo);
  const modified = useProof((s) => s.modified);
  const search = useProof((s) => s.search);
  const onlyModified = useProof((s) => s.onlyModified);
  const onlyIssues = useProof((s) => s.onlyIssues);
  const setSearch = useProof((s) => s.setSearch);
  const setOnlyModified = useProof((s) => s.setOnlyModified);
  const setOnlyIssues = useProof((s) => s.setOnlyIssues);
  const openFile = useProof((s) => s.openFile);
  const setCueText = useProof((s) => s.setCueText);
  const updateCueTime = useProof((s) => s.updateCueTime);
  const undoEdit = useProof((s) => s.undoEdit);
  const selectedIndex = useProof((s) => s.selectedIndex);
  const setSelectedIndex = useProof((s) => s.setSelectedIndex);

  const dictionaries = useProof((s) => s.dictionaries);
  const langCode = useProof((s) => s.langCode);
  const setLangCode = useProof((s) => s.setLangCode);
  const loadDictionaries = useProof((s) => s.loadDictionaries);
  const runSpellcheck = useProof((s) => s.runSpellcheck);
  const spellchecking = useProof((s) => s.spellchecking);
  const spellIssues = useProof((s) => s.spellIssues);
  const applyReviewProgress = useProof((s) => s.applyReviewProgress);

  const tasks = useQueue((s) => s.tasks);

  const [dictionaryOpen, setDictionaryOpen] = useState(false);
  const [pendingOpenPath, setPendingOpenPath] = useState<string | null>(null);
  const [pendingEditIndex, setPendingEditIndex] = useState<number | null>(null);
  const [closeConfirmOpen, setCloseConfirmOpen] = useState(false);
  const cueTableRef = useRef<CueTableHandle>(null);

  /** 结构变化前提交并关闭行内草稿，避免重新编号后草稿落到别的字幕条。 */
  const closeEditorDrafts = useCallback(
    () => cueTableRef.current?.closeDrafts() ?? true,
    [],
  );

  /** 新增后清除过滤条件并请求该条自动进入文本编辑态。 */
  const revealNewCue = useCallback((cueIndex: number | null | void) => {
    if (typeof cueIndex !== "number") return;
    const state = useProof.getState();
    if (state.search || state.onlyModified || state.onlyIssues) {
      state.setSearch("");
      state.setOnlyModified(false);
      state.setOnlyIssues(false);
    }
    setPendingEditIndex(cueIndex);
  }, []);

  const addCue = useCallback(() => {
    if (!closeEditorDrafts()) return;
    const state = useProof.getState();
    const anchor =
      state.selectedIndex !== undefined &&
      state.cues.some((cue) => cue.index === state.selectedIndex)
        ? state.selectedIndex
        : undefined;
    const newIndex =
      anchor !== undefined
        ? state.insertCue({ mode: "after", anchorIndex: anchor })
        : state.insertCue({
            mode: "atTime",
            currentMs: useProject.getState().timeMs,
          });
    revealNewCue(newIndex);
  }, [closeEditorDrafts, revealNewCue]);

  const insertCue = useCallback(
    (mode: "before" | "after", anchorIndex: number) => {
      if (!closeEditorDrafts()) return null;
      const newIndex = useProof.getState().insertCue({ mode, anchorIndex });
      revealNewCue(newIndex);
      return newIndex;
    },
    [closeEditorDrafts, revealNewCue],
  );

  const deleteCue = useCallback(
    (cueIndex: number) => {
      if (!closeEditorDrafts()) return;
      if (pendingEditIndex === cueIndex) setPendingEditIndex(null);
      useProof.getState().deleteCue(cueIndex);
    },
    [closeEditorDrafts, pendingEditIndex],
  );

  // AI 审阅进度事件：3B-2b 启动审阅后自动汇入 store。
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void subscribeReviewProgress((payload) => applyReviewProgress(payload)).then((off) => {
      if (disposed) off();
      else unlisten = off;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [applyReviewProgress]);

  const performOpen = useCallback(
    async (path: string) => {
      // 替换文档前先关闭草稿，避免旧草稿的 index 命中新文件的同号字幕条。
      cueTableRef.current?.closeDrafts();
      const ok = await openFile(path, {
        videoPath: useProject.getState().video?.path,
      });
      if (ok) toast.success("已加载字幕文件", baseFileName(path));
      else toast.error("打开字幕失败", errorOf());
      return ok;
    },
    [openFile],
  );

  const openFromPath = useCallback(
    async (path: string) => {
      if (!closeEditorDrafts()) return false;
      if (useProof.getState().dirty) {
        setPendingOpenPath(path);
        return false;
      }
      return await performOpen(path);
    },
    [closeEditorDrafts, performOpen],
  );

  const openLocal = useCallback(async () => {
    if (!isTauriRuntime()) {
      toast.info("浏览器预览模式无法选择本地文件", "请通过 npm run tauri dev 启动桌面端");
      return;
    }
    try {
      const picked = await openDialog({
        title: "打开字幕文件",
        multiple: false,
        directory: false,
        filters: [{ name: "字幕文件", extensions: SUBTITLE_EXTENSIONS }],
      });
      if (typeof picked === "string") await openFromPath(picked);
    } catch (err) {
      toast.error("打开文件选择器失败", String((err as Error)?.message ?? err));
    }
  }, [openFromPath]);

  const saveCurrent = useCallback(async () => {
    // 时间轴草稿非法时中止保存，避免把半成品写入文件后丢失输入。
    if (!closeEditorDrafts()) return false;
    return await saveProofWithGuard();
  }, [closeEditorDrafts]);

  // 校对视图可见时全局接管 Ctrl/⌘ + S：焦点在表格空白或编辑框内都能先提交草稿再保存。
  useEffect(() => {
    if (!active || !filePath) return;
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "s") {
        event.preventDefault();
        void saveCurrent();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [active, filePath, saveCurrent]);

  const saveAsFormat = useCallback(
    async (format: SubtitleFormat) => {
      if (!closeEditorDrafts()) return;
      await saveProofAsWithDialog(format);
    },
    [closeEditorDrafts],
  );

  const confirmSaveAndSwitch = useCallback(async () => {
    const target = pendingOpenPath;
    if (!target) return;
    const ok = await saveCurrent();
    if (!ok) {
      // 保存失败或取消另存为时中止切换，保留当前修改。
      return;
    }
    setPendingOpenPath(null);
    await performOpen(target);
  }, [pendingOpenPath, performOpen, saveCurrent]);

  const confirmDiscardAndSwitch = useCallback(async () => {
    const target = pendingOpenPath;
    setPendingOpenPath(null);
    if (target) await performOpen(target);
  }, [pendingOpenPath, performOpen]);

  /** 关闭当前字幕：清空文档、预览视频绑定与画面字幕对照叠加层。 */
  const closeDocument = useCallback(() => {
    setPendingOpenPath(null);
    setCloseConfirmOpen(false);
    useProof.getState().closeFile();
    toast.info("已清空当前字幕");
  }, []);

  const requestClose = useCallback(() => {
    // 先提交并关闭行内草稿，草稿内的修改同样会触发未保存确认。
    if (!closeEditorDrafts()) return;
    if (useProof.getState().dirty) {
      setCloseConfirmOpen(true);
      return;
    }
    closeDocument();
  }, [closeDocument, closeEditorDrafts]);

  const confirmSaveAndClose = useCallback(async () => {
    const ok = await saveCurrent();
    if (!ok) return;
    closeDocument();
  }, [closeDocument, saveCurrent]);

  const convertToSimplified = useCallback(() => {
    if (!closeEditorDrafts()) return;
    const changed = useProof.getState().convertAllToSimplified();
    if (changed > 0) {
      toast.success(`已将 ${changed} 条繁体字幕转为简体`, "可点击撤销恢复");
    } else {
      toast.info("当前字幕已是简体，无需转换");
    }
  }, [closeEditorDrafts]);

  const runSpell = useCallback(async () => {
    if (!closeEditorDrafts()) return;
    // 先刷新词典状态，确保语言下拉与安装情况是最新的。
    await loadDictionaries();
    const dictionary = useProof
      .getState()
      .dictionaries.find((item) => item.code === useProof.getState().langCode);
    if (!dictionary?.installed) {
      toast.error("该语言词典尚未安装", "请先在「词典管理」中下载对应语言词典");
      setDictionaryOpen(true);
      return;
    }
    await runSpellcheck();
  }, [closeEditorDrafts, loadDictionaries, runSpellcheck]);

  const filtered = useMemo(
    () =>
      filterCues(
        cues,
        { search, onlyModified, onlyIssues },
        modified,
        spellIssues,
      ),
    [cues, search, onlyModified, onlyIssues, modified, spellIssues],
  );
  const issuesByCue = useMemo(() => groupIssuesByCue(spellIssues), [spellIssues]);
  const recent = useMemo(
    () => tasks.filter(hasSubtitleOutput).slice(-8).reverse(),
    [tasks],
  );

  const langOptions = useMemo(() => {
    if (dictionaries.length === 0) {
      return [{ value: langCode, label: langCode }];
    }
    return dictionaries.map((item) => ({
      value: item.code,
      label: item.installed ? `${item.name} · ${item.code}` : `${item.name} · 未安装`,
    }));
  }, [dictionaries, langCode]);

  if (!filePath) {
    return (
      <div className={styles.workbench} data-workbench="proof">
        <div className={styles.empty}>
          <div className={styles.emptyCard}>
            <FileText size={30} aria-hidden="true" />
            <h2 className={styles.emptyTitle}>字幕校对</h2>
            <p className={styles.emptyHint}>
              打开已有的 .srt / .ass / .vtt 字幕，逐条校对时间轴与文本，
              支持 SRT / ASS / VTT 多格式保存与本地拼写检查。
            </p>
            <Button
              variant="primary"
              size="md"
              loading={opening}
              icon={<FolderOpen size={14} aria-hidden="true" />}
              onClick={() => void openLocal()}
            >
              打开字幕文件（.srt / .ass / .vtt）
            </Button>
          </div>

          {recent.length > 0 && (
            <section className={styles.recent} aria-label="最近完成的任务">
              <h3 className={styles.recentTitle}>最近完成的任务</h3>
              <ul className={styles.recentList}>
                {recent.map((task: TaskDto) => (
                  <li key={task.task_id}>
                    <button
                      type="button"
                      className={styles.recentItem}
                      title={task.srt_path}
                      onClick={() => void openFromPath(task.srt_path as string)}
                    >
                      <span className={styles.recentName}>{task.name}</span>
                      <span className={styles.recentMeta}>
                        {task.subtitle_count ?? 0} 条 ·{" "}
                        {task.status === "partial" ? "部分失败" : "已完成"}
                      </span>
                    </button>
                  </li>
                ))}
              </ul>
            </section>
          )}
        </div>

        <DictionaryModal
          open={dictionaryOpen}
          onClose={() => setDictionaryOpen(false)}
        />
      </div>
    );
  }

  return (
    <div className={styles.workbench} data-workbench="proof">
      <header className={styles.toolbar}>
        <Button
          size="sm"
          variant="secondary"
          loading={opening}
          icon={<FolderOpen size={13} aria-hidden="true" />}
          onClick={() => void openLocal()}
        >
          打开
        </Button>
        <span className={styles.fileName} title={filePath}>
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
          icon={<Plus size={13} aria-hidden="true" />}
          onClick={addCue}
          title="新增一条字幕（跟随选中行或当前预览时间）"
        >
          新增字幕
        </Button>
        <Button
          size="sm"
          variant="primary"
          loading={saving}
          icon={<Save size={13} aria-hidden="true" />}
          onClick={() => void saveCurrent()}
        >
          保存
        </Button>
        <div className={styles.saveAs} role="group" aria-label="另存为">
          <span className={styles.saveAsLabel}>另存为</span>
          {SAVE_FORMATS.map((format) => (
            <Button
              key={format}
              size="sm"
              variant="secondary"
              disabled={saving}
              onClick={() => void saveAsFormat(format)}
            >
              {format.toUpperCase()}
            </Button>
          ))}
        </div>
        <Button
          size="sm"
          variant="secondary"
          disabled={cues.length === 0}
          onClick={convertToSimplified}
          title="将当前字幕中的繁体中文一键转为简体（支持撤销）"
        >
          繁→简
        </Button>
        <Button
          size="sm"
          variant="ghost"
          icon={<Undo2 size={13} aria-hidden="true" />}
          disabled={undo.length === 0}
          onClick={undoEdit}
        >
          撤销
        </Button>
        <Button
          size="sm"
          variant="ghost"
          icon={<X size={13} aria-hidden="true" />}
          onClick={requestClose}
          title="清空当前加载的字幕（含未保存确认）"
        >
          清空
        </Button>
      </header>

      <div className={styles.filterBar}>
        <label className={styles.search}>
          <Search size={13} aria-hidden="true" />
          <input
            value={search}
            placeholder="搜索字幕文本或序号"
            aria-label="搜索字幕文本或序号"
            onChange={(event) => setSearch(event.target.value)}
          />
        </label>
        <button
          type="button"
          className={styles.filterToggle}
          aria-pressed={onlyModified}
          data-active={onlyModified || undefined}
          onClick={() => setOnlyModified(!onlyModified)}
        >
          仅已修改
        </button>
        <button
          type="button"
          className={styles.filterToggle}
          aria-pressed={onlyIssues}
          data-active={onlyIssues || undefined}
          onClick={() => setOnlyIssues(!onlyIssues)}
        >
          仅有拼写问题
        </button>
        <span className={styles.spacer} />
        <span className={styles.formatHint}>{formatFromPath(filePath).toUpperCase()}</span>
        <Select
          aria-label="拼写检查语言"
          value={langCode}
          options={langOptions}
          onChange={(event) => setLangCode(event.target.value)}
        />
        <Button
          size="sm"
          variant="secondary"
          loading={spellchecking}
          icon={<SpellCheck size={13} aria-hidden="true" />}
          onClick={() => void runSpell()}
        >
          拼写检查
        </Button>
        <Button
          size="sm"
          variant="ghost"
          icon={<BookOpen size={13} aria-hidden="true" />}
          onClick={() => setDictionaryOpen(true)}
        >
          词典管理
        </Button>
      </div>

      <CueTable
        ref={cueTableRef}
        cues={filtered}
        modified={modified}
        issuesByCue={issuesByCue}
        onCommitText={setCueText}
        onCommitTime={updateCueTime}
        onInsertCue={insertCue}
        onDeleteCue={deleteCue}
        selectedIndex={selectedIndex}
        onSelectCue={setSelectedIndex}
        autoEditIndex={pendingEditIndex}
        onAutoEditConsumed={() => setPendingEditIndex(null)}
        totalCues={cues.length}
      />

      <ProofIssuesPanel onManageDictionaries={() => setDictionaryOpen(true)} />

      <DictionaryModal
        open={dictionaryOpen}
        onClose={() => setDictionaryOpen(false)}
      />

      <UnsavedConfirmDialog
        open={pendingOpenPath !== null}
        fileName={filePath ? baseFileName(filePath) : undefined}
        targetName={pendingOpenPath ? baseFileName(pendingOpenPath) : undefined}
        busy={saving}
        onSaveAndContinue={() => void confirmSaveAndSwitch()}
        onDiscard={() => void confirmDiscardAndSwitch()}
        onCancel={() => setPendingOpenPath(null)}
      />

      <UnsavedConfirmDialog
        open={closeConfirmOpen}
        intent="close"
        fileName={filePath ? baseFileName(filePath) : undefined}
        busy={saving}
        onSaveAndContinue={() => void confirmSaveAndClose()}
        onDiscard={closeDocument}
        onCancel={() => setCloseConfirmOpen(false)}
      />
    </div>
  );
}
