import { useEffect, useMemo, useRef, useState } from "react";
import { Check, RotateCcw, Sparkles, Square } from "lucide-react";

import type { ReviewCategory, ReviewSuggestionDto } from "../../ipc/types";
import {
  REVIEW_CATEGORIES,
  REVIEW_CATEGORY_LABEL,
  countReviewCategories,
  countReviewMatches,
  diffText,
  isReviewSuggestionStale,
  type ReviewCategoryFilter,
} from "../../lib/proof";
import { clampReviewBatchSize } from "../../lib/settings";
import { useProof } from "../../store/useProof";
import { useSettings } from "../../store/useSettings";
import { toast } from "../../store/useToast";
import { ProgressBar } from "../queue/ProgressBar";
import { Button } from "../ui/Button";
import { Select } from "../ui/Select";
import styles from "./AiReviewPanel.module.css";

const LANGUAGE_OPTIONS = [
  { value: "", label: "自动" },
  { value: "中文", label: "中文" },
  { value: "English", label: "English" },
  { value: "한국어", label: "한국어" },
  { value: "日本語", label: "日本語" },
];

const DEFAULT_BATCH_SIZE = 20;

function clampBatchSize(raw: string): number {
  const num = Number(raw);
  if (!Number.isFinite(num)) return DEFAULT_BATCH_SIZE;
  return clampReviewBatchSize(num);
}

function SuggestionDiffBefore({
  before,
  after,
}: {
  before: string;
  after: string;
}) {
  const segments = useMemo(() => diffText(before, after), [before, after]);
  return (
    <span className={styles.diffText}>
      {segments.map((segment, index) => {
        if (segment.kind === "insert") return null;
        if (segment.kind === "delete") {
          return (
            <del key={index} className={styles.diffDelete}>
              {segment.text}
            </del>
          );
        }
        return <span key={index}>{segment.text}</span>;
      })}
    </span>
  );
}

function SuggestionDiffAfter({
  before,
  after,
}: {
  before: string;
  after: string;
}) {
  const segments = useMemo(() => diffText(before, after), [before, after]);
  return (
    <span className={styles.diffText}>
      {segments.map((segment, index) => {
        if (segment.kind === "delete") return null;
        if (segment.kind === "insert") {
          return (
            <ins key={index} className={styles.diffInsert}>
              {segment.text}
            </ins>
          );
        }
        return <span key={index}>{segment.text}</span>;
      })}
    </span>
  );
}

/**
 * 独立大模型 AI 审阅面板：
 * 控制栏 + 实时进度/失败重试 + 分类筛选胶囊 + 整宽差异对比表 + 批量应用（单步可撤销）。
 */
export function AiReviewPanel() {
  const cues = useProof((s) => s.cues);
  const review = useProof((s) => s.review);
  const startReview = useProof((s) => s.startReview);
  const cancelReview = useProof((s) => s.cancelReview);
  const applyReviewSuggestions = useProof((s) => s.applyReviewSuggestions);

  const settings = useSettings((s) => s.settings);
  const flushSave = useSettings((s) => s.flushSave);

  const defaultProfileId = useMemo(() => {
    const activeReviewId = settings.active_review_profile_id;
    if (activeReviewId && settings.profiles.some((p) => p.id === activeReviewId)) {
      return activeReviewId;
    }
    return "";
  }, [settings.active_review_profile_id, settings.profiles]);

  const [profileId, setProfileId] = useState<string>(defaultProfileId);
  const [modelOverride, setModelOverride] = useState<string>("");
  const [batchSizeDraft, setBatchSizeDraft] = useState<string>(() =>
    String(clampReviewBatchSize(settings.review_batch_size)),
  );
  const batchSizeTouched = useRef(false);
  const [language, setLanguage] = useState<string>("");
  const [categoryFilter, setCategoryFilter] = useState<ReviewCategoryFilter>("all");
  const [selectedIds, setSelectedIds] = useState<string[]>([]);
  const [occurrenceById, setOccurrenceById] = useState<Record<string, number>>({});

  // 用户未手动改过每批条数时，跟随设置中的 AI 审阅默认值。
  useEffect(() => {
    if (!batchSizeTouched.current) {
      setBatchSizeDraft(String(clampReviewBatchSize(settings.review_batch_size)));
    }
  }, [settings.review_batch_size]);

  useEffect(() => {
    setProfileId((current) => {
      if (current && settings.profiles.some((p) => p.id === current)) return current;
      return defaultProfileId;
    });
  }, [defaultProfileId, settings.profiles]);

  // 同步清理已不存在于建议列表中的选中 ID。
  useEffect(() => {
    const available = new Set(review.suggestions.map((item) => item.id));
    setSelectedIds((prev) => {
      const next = prev.filter((id) => available.has(id));
      return next.length === prev.length ? prev : next;
    });
  }, [review.suggestions]);

  const profileOptions = useMemo(() => {
    const ocrProfile = settings.profiles.find((p) => p.id === settings.active_ocr_profile_id);
    const fallbackModel = ocrProfile?.api.model || settings.api.model;
    const fallbackLabel = ocrProfile
      ? `默认 API（跟随 ${ocrProfile.name}）`
      : fallbackModel
        ? `默认 API（${fallbackModel}）`
        : "默认 API（当前配置）";
    return [
      { value: "", label: fallbackLabel },
      ...settings.profiles.map((profile) => ({
        value: profile.id,
        label: profile.api.model
          ? `${profile.name || profile.id} · ${profile.api.model}`
          : profile.name || profile.id,
      })),
    ];
  }, [settings.active_ocr_profile_id, settings.api.model, settings.profiles]);

  const effectiveModel = useMemo(() => {
    const picked = settings.profiles.find((p) => p.id === profileId);
    if (picked) return picked.api.model;
    const ocr = settings.profiles.find((p) => p.id === settings.active_ocr_profile_id);
    return ocr?.api.model || settings.api.model;
  }, [profileId, settings.active_ocr_profile_id, settings.api.model, settings.profiles]);

  const resolvedProfileId = useMemo(() => {
    if (profileId) return profileId;
    // 用户显式切回「默认 API」且设置里存在审阅默认档时，若存在 OCR 档则显式传 OCR 档以避免后端兜底回审阅档。
    if (settings.active_review_profile_id && settings.active_ocr_profile_id) {
      return settings.active_ocr_profile_id;
    }
    return undefined;
  }, [profileId, settings.active_ocr_profile_id, settings.active_review_profile_id]);

  const counts = useMemo(
    () => countReviewCategories(review.suggestions),
    [review.suggestions],
  );

  const filteredSuggestions = useMemo(
    () =>
      categoryFilter === "all"
        ? review.suggestions
        : review.suggestions.filter((item) => item.category === categoryFilter),
    [categoryFilter, review.suggestions],
  );

  const staleById = useMemo(() => {
    const map = new Map<string, boolean>();
    for (const item of review.suggestions) {
      map.set(item.id, isReviewSuggestionStale(cues, item, review.baselineTexts));
    }
    return map;
  }, [cues, review.baselineTexts, review.suggestions]);

  const matchCountById = useMemo(() => {
    const cueTextByIndex = new Map<number, string>();
    for (const cue of cues) cueTextByIndex.set(cue.index, cue.text);
    const map = new Map<string, number>();
    for (const item of review.suggestions) {
      const text = cueTextByIndex.get(item.cue_index) ?? "";
      map.set(item.id, countReviewMatches(text, item.before));
    }
    return map;
  }, [cues, review.suggestions]);

  const selectedSet = useMemo(() => new Set(selectedIds), [selectedIds]);

  const applicableFiltered = useMemo(
    () => filteredSuggestions.filter((item) => !staleById.get(item.id)),
    [filteredSuggestions, staleById],
  );

  const selectedApplicable = useMemo(
    () =>
      review.suggestions.filter(
        (item) => selectedSet.has(item.id) && !staleById.get(item.id),
      ),
    [review.suggestions, selectedSet, staleById],
  );

  const completedCount = useMemo(() => {
    if (review.completedBatches) return review.completedBatches.length;
    if (review.done && review.totalBatches > 0 && !review.cancelled) return review.totalBatches;
    return 0;
  }, [review.cancelled, review.completedBatches, review.done, review.totalBatches]);

  const failedBatches = review.failedBatches ?? [];

  const handleStart = async () => {
    const batchSize = clampBatchSize(batchSizeDraft);
    batchSizeTouched.current = true;
    setBatchSizeDraft(String(batchSize));
    await flushSave();
    await startReview({
      profileId: resolvedProfileId,
      modelOverride: modelOverride.trim() || undefined,
      batchSize,
      language: language || undefined,
    });
  };

  const handleRetryFailed = async () => {
    if (failedBatches.length === 0) return;
    // 重试失败批次必须锁定原始 batchSize，保证批号与分批区间对应。
    const batchSize = review.lastOptions?.batchSize ?? clampBatchSize(batchSizeDraft);
    batchSizeTouched.current = true;
    setBatchSizeDraft(String(batchSize));
    if (review.baselineTexts) {
      const hasEditedCueInRetry = failedBatches.some((batchIdx) => {
        const start = Math.min(batchIdx * batchSize, cues.length);
        const end = Math.min(start + batchSize, cues.length);
        return cues
          .slice(start, end)
          .some((cue) => review.baselineTexts?.[cue.index] !== cue.text);
      });
      if (hasEditedCueInRetry) {
        toast.info("检测到重试批次字幕已编辑", "已按最新字幕文本与原分批大小重试");
      }
    }
    await flushSave();
    await startReview({
      profileId: resolvedProfileId,
      modelOverride: modelOverride.trim() || undefined,
      batchSize,
      language: language || undefined,
      batchIndices: failedBatches,
    });
  };

  const toggleSelect = (id: string) => {
    setSelectedIds((prev) =>
      prev.includes(id) ? prev.filter((item) => item !== id) : [...prev, id],
    );
  };

  const selectAllVisible = () => {
    const next = new Set(selectedIds);
    for (const item of applicableFiltered) next.add(item.id);
    setSelectedIds(Array.from(next));
  };

  const deselectAllVisible = () => {
    const visibleIds = new Set(filteredSuggestions.map((item) => item.id));
    setSelectedIds((prev) => prev.filter((id) => !visibleIds.has(id)));
  };

  const invertVisible = () => {
    const next = new Set(selectedIds);
    for (const item of applicableFiltered) {
      if (next.has(item.id)) next.delete(item.id);
      else next.add(item.id);
    }
    setSelectedIds(Array.from(next));
  };

  const applySelected = () => {
    if (selectedApplicable.length === 0) return;
    const payload = selectedApplicable.map((item) => {
      const count = matchCountById.get(item.id) ?? 0;
      if (count > 1) {
        const picked = occurrenceById[item.id] ?? item.occurrenceIndex ?? 0;
        return { ...item, occurrenceIndex: picked };
      }
      return item;
    });
    const applied = applyReviewSuggestions(payload);
    if (applied > 0) {
      setSelectedIds([]);
      toast.success(`已应用 ${applied} 条修改`, "可在顶部工具栏点击「撤销」一键还原");
    } else {
      toast.info("没有可应用的修改", "对应字幕可能已被修改或不再匹配");
    }
  };

  const statusText = review.reviewing
    ? "审阅中…"
    : review.cancelled
      ? "已停止"
      : failedBatches.length > 0
        ? "部分批次失败"
        : review.done && review.totalBatches > 0
          ? "审阅完成"
          : undefined;

  return (
    <div className={styles.root}>
      {/* 控制栏 */}
      <div className={styles.controlBar}>
        <label className={styles.controlGroup}>
          <span className={styles.label}>配置档</span>
          <Select
            aria-label="AI 审阅配置档"
            value={profileId}
            options={profileOptions}
            disabled={review.reviewing}
            onChange={(event) => setProfileId(event.target.value)}
          />
        </label>

        <label className={styles.controlGroup}>
          <span className={styles.label}>模型</span>
          <input
            type="text"
            className={styles.modelInput}
            aria-label="覆盖模型名"
            value={modelOverride}
            placeholder={effectiveModel ? `默认：${effectiveModel}` : "覆盖模型名（可选）"}
            disabled={review.reviewing}
            spellCheck={false}
            onChange={(event) => setModelOverride(event.target.value)}
          />
        </label>

        <label className={styles.controlGroup}>
          <span className={styles.label}>每批</span>
          <input
            type="number"
            className={styles.batchInput}
            aria-label="每批条数"
            min={5}
            max={200}
            step={1}
            value={batchSizeDraft}
            disabled={review.reviewing}
            onChange={(event) => {
              batchSizeTouched.current = true;
              setBatchSizeDraft(event.target.value);
            }}
            onBlur={() => setBatchSizeDraft(String(clampBatchSize(batchSizeDraft)))}
          />
        </label>

        <label className={styles.controlGroup}>
          <span className={styles.label}>目标语言</span>
          <Select
            aria-label="目标语言"
            value={language}
            options={LANGUAGE_OPTIONS}
            disabled={review.reviewing}
            onChange={(event) => setLanguage(event.target.value)}
          />
        </label>

        <span className={styles.spacer} />

        {review.reviewing ? (
          <Button
            size="sm"
            variant="danger"
            icon={<Square size={12} aria-hidden="true" />}
            onClick={() => void cancelReview()}
          >
            停止
          </Button>
        ) : (
          <Button
            size="sm"
            variant="primary"
            icon={<Sparkles size={13} aria-hidden="true" />}
            disabled={cues.length === 0}
            onClick={() => void handleStart()}
          >
            开始 AI 审阅
          </Button>
        )}
      </div>

      {/* 进度条 */}
      {(review.reviewing || review.totalBatches > 0) && (
        <div className={styles.progressRow}>
          <div className={styles.progressTrack}>
            <ProgressBar
              done={completedCount}
              total={review.totalBatches}
              indeterminate={review.reviewing && review.totalBatches === 0}
              failedIndices={failedBatches}
              label="AI 审阅进度"
            />
          </div>
          <span className={styles.progressMeta}>
            {completedCount} / {review.totalBatches} 批 ·{" "}
            {review.tokens.toLocaleString()} tokens
            {statusText ? ` · ${statusText}` : ""}
          </span>
        </div>
      )}

      {/* 失败提示条与重试按钮 */}
      {(failedBatches.length > 0 || review.error) && (
        <div className={styles.errorBanner} role="alert">
          <span className={styles.errorText}>
            {failedBatches.length > 0
              ? `${failedBatches.length} 个批次失败（第 ${failedBatches
                  .map((idx) => idx + 1)
                  .join("、")} 批）${review.error ? `：${review.error}` : ""}`
              : review.error}
          </span>
          {failedBatches.length > 0 && !review.reviewing && (
            <Button
              size="sm"
              variant="secondary"
              icon={<RotateCcw size={12} aria-hidden="true" />}
              onClick={() => void handleRetryFailed()}
            >
              重试失败批次
            </Button>
          )}
        </div>
      )}

      {/* 分类筛选胶囊 + 批量勾选操作栏 */}
      <div className={styles.filterActionRow}>
        <div className={styles.pills} role="group" aria-label="建议分类筛选">
          <button
            type="button"
            className={styles.pill}
            aria-pressed={categoryFilter === "all"}
            data-active={categoryFilter === "all" || undefined}
            onClick={() => setCategoryFilter("all")}
          >
            全部
            <span className={styles.pillCount}>{counts.all}</span>
          </button>
          {REVIEW_CATEGORIES.map((category: ReviewCategory) => (
            <button
              key={category}
              type="button"
              className={styles.pill}
              aria-pressed={categoryFilter === category}
              data-active={categoryFilter === category || undefined}
              onClick={() => setCategoryFilter(category)}
            >
              {REVIEW_CATEGORY_LABEL[category]}
              <span className={styles.pillCount}>{counts[category]}</span>
            </button>
          ))}
        </div>

        <div className={styles.batchActions}>
          <Button
            size="sm"
            variant="ghost"
            disabled={applicableFiltered.length === 0}
            onClick={selectAllVisible}
          >
            全选
          </Button>
          <Button
            size="sm"
            variant="ghost"
            disabled={filteredSuggestions.length === 0}
            onClick={deselectAllVisible}
          >
            取消全选
          </Button>
          <Button
            size="sm"
            variant="ghost"
            disabled={applicableFiltered.length === 0}
            onClick={invertVisible}
          >
            反选
          </Button>
          <Button
            size="sm"
            variant="primary"
            icon={<Check size={12} aria-hidden="true" />}
            disabled={selectedApplicable.length === 0}
            onClick={applySelected}
          >
            应用所选修改
          </Button>
        </div>
      </div>

      {/* 整宽差异对比表 */}
      <div className={styles.tableWrap}>
        {filteredSuggestions.length === 0 ? (
          <p className={styles.emptyHint}>
            {review.suggestions.length > 0
              ? "当前分类下暂无审阅建议。"
              : review.reviewing
                ? "正在等待大模型返回审阅建议…"
                : review.done && !review.cancelled && !review.error && failedBatches.length === 0
                  ? "AI 审阅完成，未发现需要修改的条目。"
                  : "配置模型与每批条数后点击「开始 AI 审阅」，将按批次检查拼写、语法、标点与大小写错误。"}
          </p>
        ) : (
          <table className={styles.table} aria-label="AI 审阅差异对比表">
            <thead>
              <tr>
                <th className={styles.checkCol} scope="col">
                  应用
                </th>
                <th className={styles.indexCol} scope="col">
                  # 序号
                </th>
                <th className={styles.typeCol} scope="col">
                  操作类型
                </th>
                <th className={styles.diffCol} scope="col">
                  之前
                </th>
                <th className={styles.diffCol} scope="col">
                  之后
                </th>
              </tr>
            </thead>
            <tbody>
              {filteredSuggestions.map((suggestion: ReviewSuggestionDto) => {
                const stale = Boolean(staleById.get(suggestion.id));
                const checked = !stale && selectedSet.has(suggestion.id);
                const matchCount = matchCountById.get(suggestion.id) ?? 0;
                const currentOcc = occurrenceById[suggestion.id] ?? suggestion.occurrenceIndex ?? 0;
                return (
                  <tr
                    key={suggestion.id}
                    className={styles.row}
                    data-stale={stale || undefined}
                  >
                    <td className={styles.checkCol}>
                      <input
                        type="checkbox"
                        className={styles.checkbox}
                        checked={checked}
                        disabled={stale}
                        aria-label={`应用第 ${suggestion.cue_index} 条修改`}
                        onChange={() => toggleSelect(suggestion.id)}
                      />
                    </td>
                    <td className={styles.indexCol}>
                      <span className={styles.cueIndex}>#{suggestion.cue_index}</span>
                    </td>
                    <td className={styles.typeCol}>
                      <span className={styles.category}>
                        {REVIEW_CATEGORY_LABEL[suggestion.category]}
                      </span>
                    </td>
                    <td className={styles.diffCol}>
                      <div className={styles.cellBody}>
                        <SuggestionDiffBefore
                          before={suggestion.before}
                          after={suggestion.after}
                        />
                        {!stale && matchCount > 1 && (
                          <div className={styles.multiMatch}>
                            <span
                              className={styles.multiBadge}
                              title={`该句包含 ${matchCount} 处匹配「${suggestion.before}」，请选择要替换的位置`}
                            >
                              同句 {matchCount} 处匹配
                            </span>
                            <select
                              className={styles.occSelect}
                              aria-label={`选择第 ${suggestion.cue_index} 条的匹配位置`}
                              value={currentOcc}
                              onChange={(event) => {
                                const idx = Number(event.target.value);
                                setOccurrenceById((prev) => ({
                                  ...prev,
                                  [suggestion.id]: idx,
                                }));
                              }}
                            >
                              {Array.from({ length: matchCount }, (_, idx) => (
                                <option key={idx} value={idx}>
                                  第 {idx + 1} 处
                                </option>
                              ))}
                            </select>
                          </div>
                        )}
                        {stale && (
                          <span
                            className={styles.staleBadge}
                            title="原文已被手动修改，无法自动应用该建议"
                          >
                            已失效
                          </span>
                        )}
                      </div>
                    </td>
                    <td className={styles.diffCol}>
                      <div className={styles.cellBody}>
                        <SuggestionDiffAfter
                          before={suggestion.before}
                          after={suggestion.after}
                        />
                        {suggestion.reason && (
                          <span className={styles.reason}>{suggestion.reason}</span>
                        )}
                      </div>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        )}
      </div>
    </div>
  );
}
