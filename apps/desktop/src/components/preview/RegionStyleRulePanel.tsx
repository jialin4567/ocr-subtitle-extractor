import {
  useEffect,
  useRef,
  useState,
  type ChangeEvent,
  type ClipboardEvent,
  type CSSProperties,
  type DragEvent,
} from "react";

import { analyzeRegionStyleRule } from "../../ipc/commands";
import type {
  AnalyzeRegionStyleRuleRequest,
  AnalyzeRegionStyleRuleResult,
  RoiDto,
  StyleRuleIntent,
} from "../../ipc/types";
import { MAX_STYLE_RULE_CHARS, normalizeStyleRule } from "../../lib/regions";
import { hasRoi } from "../../lib/roi";
import { Button } from "../ui/Button";

const MAX_SAMPLE_IMAGES = 3;
const MIN_SAMPLE_IMAGES = 1;
const MAX_CONTRAST_IMAGES = 2;
const MAX_SAMPLE_BYTES = 2 * 1024 * 1024;
const ALLOWED_IMAGE_TYPES = new Set([
  "image/jpeg",
  "image/jpg",
  "image/png",
  "image/webp",
]);
const IMAGE_ACCEPT = "image/jpeg,image/png,image/webp";

const KEEP_MATCHING_HINT =
  "“换歌/新样式/双语异字体可能漏识，可补充代表样本或微调规则”";

type SampleTarget = "main" | "contrast";

interface StyleSample {
  id: string;
  dataUrl: string;
  name: string;
}

interface CachedAnalysis {
  result: AnalyzeRegionStyleRuleResult;
  intent: StyleRuleIntent;
  cacheKey: string;
}

interface SyncConfirmState {
  targetId: string;
  intent: StyleRuleIntent;
  rule: string;
  cacheKey: string;
}

type FeedbackKind = "success" | "warning" | "error" | "info";

interface Feedback {
  kind: FeedbackKind;
  message: string;
}

interface CandidateRule {
  rule: string;
  intent: StyleRuleIntent;
}

export interface OtherStyleRuleRegion {
  id: string;
  slot: number;
  label: string;
  hasStyleRule: boolean;
}

export interface RegionStyleRulePanelProps {
  regionId: string;
  styleRule?: string;
  roi: RoiDto;
  disabled?: boolean;
  videoPath?: string;
  previewTimeSec?: number;
  otherRegions?: OtherStyleRuleRegion[];
  onApplyStyleRuleToRegion?: (
    targetRegionId: string,
    styleRule: string,
  ) => void;
  onChangeStyleRule: (regionId: string, styleRule: string | undefined) => void;
}

function countStyleRuleScalars(raw: string): number {
  const unified = raw.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  const normalized = unified
    .split("\n")
    .map((line) => line.trimEnd())
    .join("\n")
    .trim();
  return Array.from(normalized).length;
}

function serializeIdentityNumber(value: number | undefined): string {
  return typeof value === "number" ? String(value) : "";
}

function buildCaptureIdentityKey(
  captureCurrentFrame: boolean,
  videoPath: string | undefined,
  previewTimeSec: number | undefined,
  roi: RoiDto,
): string {
  if (!captureCurrentFrame) return "";
  return [
    videoPath ?? "",
    serializeIdentityNumber(previewTimeSec),
    serializeIdentityNumber(roi.x),
    serializeIdentityNumber(roi.y),
    serializeIdentityNumber(roi.w),
    serializeIdentityNumber(roi.h),
  ].join("|");
}

function makeSampleCacheKey(
  regionId: string,
  sampleVersion: number,
  captureIdentityKey: string,
): string {
  return captureIdentityKey === ""
    ? `${regionId}:${sampleVersion}`
    : `${regionId}:${sampleVersion}:${captureIdentityKey}`;
}

function validateImageFile(file: File): string | undefined {
  const type = (file.type || "").toLowerCase();
  const name = file.name || "未命名图片";
  if (!ALLOWED_IMAGE_TYPES.has(type)) {
    return `仅支持 JPEG / PNG / WebP 图片：${name}`;
  }
  if (file.size > MAX_SAMPLE_BYTES) {
    return `单张图片不能超过 2MB：${name}`;
  }
  return undefined;
}

function readFileAsDataUrl(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      resolve(typeof reader.result === "string" ? reader.result : "");
    };
    reader.onerror = () => {
      reject(reader.error ?? new Error("读取图片失败"));
    };
    reader.readAsDataURL(file);
  });
}

function extractClipboardFiles(clipboardData: DataTransfer | null): File[] {
  if (!clipboardData) return [];
  const directFiles = clipboardData.files
    ? Array.from(clipboardData.files)
    : [];
  if (directFiles.length > 0) return directFiles;
  if (!clipboardData.items) return [];
  const files: File[] = [];
  for (const item of Array.from(clipboardData.items)) {
    if (item.kind !== "file") continue;
    const file = item.getAsFile();
    if (file) files.push(file);
  }
  return files;
}

function extractDroppedFiles(dataTransfer: DataTransfer | null): File[] {
  if (!dataTransfer?.files) return [];
  return Array.from(dataTransfer.files);
}

function formatError(error: unknown): string {
  if (error && typeof error === "object") {
    const maybe = error as { message?: unknown };
    if (typeof maybe.message === "string" && maybe.message.trim()) {
      return maybe.message;
    }
  }
  if (error instanceof Error && error.message) return error.message;
  if (typeof error === "string" && error.trim()) return error;
  return "未知错误";
}

function pickRuleForIntent(
  result: AnalyzeRegionStyleRuleResult,
  resultIntent: StyleRuleIntent,
  targetIntent: StyleRuleIntent,
): string | undefined {
  const direct =
    targetIntent === "keep_matching"
      ? result.keepStyleRule
      : result.excludeStyleRule;
  if (direct && direct.trim()) return direct;
  if (
    resultIntent === targetIntent &&
    result.styleRule &&
    result.styleRule.trim()
  ) {
    return result.styleRule;
  }
  return undefined;
}

/**
 * 选中区域的视觉样式筛选折叠面板：
 * - 默认折叠，已有规则时在头部展示「已设规则」徽标；
 * - 支持手动编辑 / 清空规则，并实时做规范化计数与非法字符校验；
 * - 支持粘贴、拖入、文件选择样本图与当前帧采样；
 * - 分析结果按 (regionId, sampleVersion) 缓存，同组样本切换黑/白名单意图时直接复用对称规则；
 * - 所有异步结果绑定 (regionId, sampleVersion, editVersion) 快照，版本变化即静默丢弃。
 */
export function RegionStyleRulePanel({
  regionId,
  styleRule,
  roi,
  disabled = false,
  videoPath,
  previewTimeSec,
  otherRegions = [],
  onApplyStyleRuleToRegion,
  onChangeStyleRule,
}: RegionStyleRulePanelProps) {
  const [expanded, setExpanded] = useState(false);
  const [intent, setIntent] = useState<StyleRuleIntent>("exclude_matching");
  const intentRef = useRef<StyleRuleIntent>("exclude_matching");
  const [draft, setDraft] = useState(styleRule ?? "");
  const [samples, setSamples] = useState<StyleSample[]>([]);
  const [contrastSamples, setContrastSamples] = useState<StyleSample[]>([]);
  const [captureCurrentFrame, setCaptureCurrentFrame] = useState(false);
  const [analyzing, setAnalyzing] = useState(false);
  const [feedback, setFeedback] = useState<Feedback | undefined>();
  const [candidate, setCandidate] = useState<CandidateRule | undefined>();
  const [sampleError, setSampleError] = useState<string | undefined>();
  const [cachedAnalysis, setCachedAnalysis] = useState<
    CachedAnalysis | undefined
  >();
  const [syncConfirm, setSyncConfirm] = useState<
    SyncConfirmState | undefined
  >();
  const [syncFeedback, setSyncFeedback] = useState<Feedback | undefined>();
  const [pendingMain, setPendingMain] = useState(0);
  const [pendingContrast, setPendingContrast] = useState(0);

  const regionIdRef = useRef(regionId);
  regionIdRef.current = regionId;
  const disposedRef = useRef(false);
  const sampleSeqRef = useRef(0);
  const sampleVersionRef = useRef(0);
  const editVersionRef = useRef(0);
  const intentVersionRef = useRef(0);
  const sessionTokenRef = useRef(0);
  const activeRequestRef = useRef(0);
  const cacheRef = useRef(new Map<string, CachedAnalysis>());
  const lastEmittedRef = useRef<{ raw: string } | null>(null);
  const samplesRef = useRef<StyleSample[]>([]);
  const contrastSamplesRef = useRef<StyleSample[]>([]);
  const captureCurrentFrameRef = useRef(false);
  const pendingMainRef = useRef(0);
  const pendingContrastRef = useRef(0);
  const captureKeyRef = useRef("");

  const captureAvailable =
    Boolean(videoPath && videoPath.trim() !== "") &&
    hasRoi(roi) &&
    typeof previewTimeSec === "number" &&
    Number.isFinite(previewTimeSec) &&
    previewTimeSec >= 0;
  const activeCaptureKey = buildCaptureIdentityKey(
    captureCurrentFrame,
    videoPath,
    previewTimeSec,
    roi,
  );
  captureKeyRef.current = activeCaptureKey;

  const currentCacheKey = () =>
    makeSampleCacheKey(
      regionIdRef.current,
      sampleVersionRef.current,
      captureKeyRef.current,
    );

  const ruleValidation = normalizeStyleRule(draft);
  const scalarCount = ruleValidation.error
    ? countStyleRuleScalars(draft)
    : Array.from(ruleValidation.value ?? "").length;
  const hasRule = draft.trim().length > 0;

  useEffect(() => {
    disposedRef.current = false;
    return () => {
      disposedRef.current = true;
    };
  }, []);

  useEffect(() => {
    intentRef.current = intent;
  }, [intent]);

  // 若调用方未以 key 重建面板，regionId 变化时手动重置本区域编辑态并作废旧请求。
  const prevRegionIdRef = useRef(regionId);
  const prevCaptureKeyRef = useRef(activeCaptureKey);
  useEffect(() => {
    if (prevRegionIdRef.current === regionId) return;
    prevRegionIdRef.current = regionId;
    sessionTokenRef.current += 1;
    intentVersionRef.current += 1;
    activeRequestRef.current += 1;
    setAnalyzing(false);
    setExpanded(false);
    setIntent("exclude_matching");
    intentRef.current = "exclude_matching";
    setDraft(styleRule ?? "");
    setSamples([]);
    samplesRef.current = [];
    setContrastSamples([]);
    contrastSamplesRef.current = [];
    setCaptureCurrentFrame(false);
    captureCurrentFrameRef.current = false;
    pendingMainRef.current = 0;
    pendingContrastRef.current = 0;
    setPendingMain(0);
    setPendingContrast(0);
    setFeedback(undefined);
    setCandidate(undefined);
    setSampleError(undefined);
    setCachedAnalysis(undefined);
    setSyncConfirm(undefined);
    setSyncFeedback(undefined);
    sampleVersionRef.current = 0;
    editVersionRef.current = 0;
    prevCaptureKeyRef.current = "";
    cacheRef.current.clear();
    lastEmittedRef.current = null;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [regionId]);

  // 外部 styleRule 变化时同步草稿；跳过本组件刚提交并已由父级归一化回传的值，避免打断输入。
  useEffect(() => {
    const expected = lastEmittedRef.current;
    if (expected) {
      const normalizedExpected = normalizeStyleRule(expected.raw).value;
      if (normalizedExpected === (styleRule ?? undefined)) {
        lastEmittedRef.current = null;
        return;
      }
    }
    setDraft(styleRule ?? "");
  }, [styleRule]);

  const nextSampleId = () => {
    sampleSeqRef.current += 1;
    return `style-sample-${sampleSeqRef.current}`;
  };

  const invalidateInFlight = () => {
    activeRequestRef.current += 1;
    setAnalyzing(false);
  };

  const bumpSampleVersion = () => {
    sampleVersionRef.current += 1;
    invalidateInFlight();
    cacheRef.current.clear();
    setCachedAnalysis(undefined);
    setSyncConfirm(undefined);
    setSyncFeedback(undefined);
    setCandidate(undefined);
    setFeedback(undefined);
  };

  const bumpEditVersion = () => {
    editVersionRef.current += 1;
    invalidateInFlight();
    setCandidate(undefined);
    setFeedback(undefined);
  };

  // 勾选当前帧时，视频路径 / 时间戳 / ROI 数值构成有效样本身份；变化时按改样本处理。
  useEffect(() => {
    if (prevCaptureKeyRef.current === activeCaptureKey) return;
    prevCaptureKeyRef.current = activeCaptureKey;
    bumpSampleVersion();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeCaptureKey]);

  const applyRuleToRegion = (rule: string | undefined) => {
    const next = rule ?? "";
    lastEmittedRef.current = { raw: next };
    setDraft(next);
    onChangeStyleRule(regionIdRef.current, next === "" ? undefined : next);
  };

  const handleAnalyzedResult = (
    result: AnalyzeRegionStyleRuleResult,
    resultIntent: StyleRuleIntent,
    targetIntent: StyleRuleIntent,
    source: "fresh" | "cache",
  ) => {
    const warning = (result.warning ?? "").trim();
    if (!result.usable) {
      setCandidate(undefined);
      setFeedback({
        kind: "error",
        message:
          warning ||
          "模型判定样本不可用，请重新截取更清晰的样本图后再试",
      });
      return;
    }

    const rawRule = pickRuleForIntent(result, resultIntent, targetIntent);
    if (!rawRule) {
      setCandidate(undefined);
      setFeedback({
        kind: warning ? "warning" : "info",
        message: warning || "分析完成，但未生成可用规则，未自动套用",
      });
      return;
    }

    const normalized = normalizeStyleRule(rawRule);
    if (normalized.error || !normalized.value) {
      setCandidate(undefined);
      setFeedback({
        kind: "error",
        message: normalized.error ?? "生成的样式规则为空，未自动套用",
      });
      return;
    }

    if (result.autoApply && warning.length === 0) {
      applyRuleToRegion(normalized.value);
      setCandidate(undefined);
      setFeedback({
        kind: "success",
        message:
          source === "cache"
            ? "已复用同组样式特征并套用对称规则"
            : "已根据样本分析自动套用规则",
      });
      return;
    }

    setCandidate({ rule: normalized.value, intent: targetIntent });
    setFeedback({
      kind: "warning",
      message: warning || "分析完成，请确认后手动套用规则",
    });
  };

  const handleIntentChange = (nextIntent: StyleRuleIntent) => {
    if (disabled || nextIntent === intentRef.current) return;
    // 每次实际切换意图都递增代次并作废飞行中旧请求，来回切回也不让旧请求复活。
    intentVersionRef.current += 1;
    invalidateInFlight();
    setIntent(nextIntent);
    intentRef.current = nextIntent;
    setCandidate(undefined);
    setFeedback(undefined);
    setSyncConfirm(undefined);
    setSyncFeedback(undefined);
    const cached = cacheRef.current.get(currentCacheKey());
    if (cached) {
      // 一鱼两吃：命中同一组样本缓存时直接切换对称规则，绝不再次请求 VLM。
      handleAnalyzedResult(
        cached.result,
        cached.intent,
        nextIntent,
        "cache",
      );
    }
  };

  const handleDraftChange = (event: ChangeEvent<HTMLTextAreaElement>) => {
    if (disabled) return;
    const next = event.target.value;
    setDraft(next);
    bumpEditVersion();
    lastEmittedRef.current = { raw: next };
    onChangeStyleRule(regionIdRef.current, next === "" ? undefined : next);
  };

  const handleClearRule = () => {
    if (disabled) return;
    bumpEditVersion();
    applyRuleToRegion(undefined);
  };

  const applyCandidateRule = () => {
    if (!candidate || disabled) return;
    const normalized = normalizeStyleRule(candidate.rule);
    if (normalized.error || !normalized.value) {
      setFeedback({
        kind: "error",
        message: normalized.error ?? "候选规则为空，无法套用",
      });
      return;
    }
    editVersionRef.current += 1;
    activeRequestRef.current += 1;
    setAnalyzing(false);
    applyRuleToRegion(normalized.value);
    setCandidate(undefined);
    setFeedback({ kind: "success", message: "已手动套用候选规则" });
  };

  const setPendingForTarget = (target: SampleTarget, next: number) => {
    if (target === "main") {
      pendingMainRef.current = next;
      setPendingMain(next);
    } else {
      pendingContrastRef.current = next;
      setPendingContrast(next);
    }
  };

  const pendingRefForTarget = (target: SampleTarget) =>
    target === "main" ? pendingMainRef.current : pendingContrastRef.current;

  const addFiles = async (files: File[], target: SampleTarget) => {
    if (disabled || files.length === 0) return;
    const sessionToken = sessionTokenRef.current;
    const ownerRegionId = regionIdRef.current;
    const errors: string[] = [];
    const validFiles: File[] = [];
    for (const file of files) {
      const error = validateImageFile(file);
      if (error) errors.push(error);
      else validFiles.push(file);
    }

    const existingCount =
      target === "main"
        ? samplesRef.current.length +
          pendingMainRef.current +
          (captureCurrentFrameRef.current ? 1 : 0)
        : contrastSamplesRef.current.length + pendingContrastRef.current;
    const limit =
      target === "main" ? MAX_SAMPLE_IMAGES : MAX_CONTRAST_IMAGES;
    const accepted = validFiles.slice(0, Math.max(0, limit - existingCount));
    if (validFiles.length > accepted.length) {
      errors.push(
        target === "main"
          ? "主样本图最多 3 张（含当前帧采样）"
          : "对比样本图最多 2 张",
      );
    }
    if (accepted.length === 0) {
      setSampleError(errors.length > 0 ? errors.join("；") : undefined);
      return;
    }

    // 在 FileReader 开始前预留容量名额，并与后续读取共享上限约束。
    setPendingForTarget(
      target,
      pendingRefForTarget(target) + accepted.length,
    );
    setSampleError(errors.length > 0 ? errors.join("；") : undefined);
    // 接受有效导入时立即递增样本身份，作废飞行中的旧分析与缓存。
    bumpSampleVersion();

    try {
      const dataUrls = await Promise.all(
        accepted.map((file) => readFileAsDataUrl(file)),
      );
      if (
        disposedRef.current ||
        sessionTokenRef.current !== sessionToken ||
        regionIdRef.current !== ownerRegionId
      ) {
        return;
      }
      const loaded: StyleSample[] = dataUrls.map((dataUrl, index) => ({
        id: nextSampleId(),
        dataUrl,
        name: accepted[index].name || "图片",
      }));
      setPendingForTarget(
        target,
        Math.max(0, pendingRefForTarget(target) - accepted.length),
      );
      if (target === "main") {
        const next = [...samplesRef.current, ...loaded];
        samplesRef.current = next;
        setSamples(next);
      } else {
        const next = [...contrastSamplesRef.current, ...loaded];
        contrastSamplesRef.current = next;
        setContrastSamples(next);
      }
    } catch (error) {
      if (
        disposedRef.current ||
        sessionTokenRef.current !== sessionToken ||
        regionIdRef.current !== ownerRegionId
      ) {
        return;
      }
      // 失败时释放本批全部预留名额（含尚未读完的同批文件）。
      setPendingForTarget(
        target,
        Math.max(0, pendingRefForTarget(target) - accepted.length),
      );
      setSampleError(`读取图片失败：${formatError(error)}`);
    }
  };

  const removeSample = (target: SampleTarget, id: string) => {
    if (disabled) return;
    if (target === "main") {
      const next = samplesRef.current.filter((sample) => sample.id !== id);
      samplesRef.current = next;
      setSamples(next);
    } else {
      const next = contrastSamplesRef.current.filter(
        (sample) => sample.id !== id,
      );
      contrastSamplesRef.current = next;
      setContrastSamples(next);
    }
    bumpSampleVersion();
    setSampleError(undefined);
  };

  const handleCaptureToggle = (checked: boolean) => {
    if (disabled) return;
    if (checked) {
      if (!captureAvailable) {
        setSampleError("当前视频路径、预览时间或区域框不可用，无法采样当前帧");
        return;
      }
      if (
        samplesRef.current.length + pendingMainRef.current + 1 >
        MAX_SAMPLE_IMAGES
      ) {
        setSampleError("主样本图最多 3 张（含当前帧采样），请先删除部分已添加样本");
        return;
      }
    }
    setCaptureCurrentFrame(checked);
    captureCurrentFrameRef.current = checked;
    setSampleError(undefined);
    bumpSampleVersion();
  };

  const handleFileInputChange =
    (target: SampleTarget) => (event: ChangeEvent<HTMLInputElement>) => {
      const files = event.target.files ? Array.from(event.target.files) : [];
      void addFiles(files, target);
      event.target.value = "";
    };

  const handlePanelPaste = (event: ClipboardEvent<HTMLDivElement>) => {
    if (disabled) return;
    const files = extractClipboardFiles(event.clipboardData);
    if (files.length === 0) return;
    event.preventDefault();
    void addFiles(files, "main");
  };

  const handlePanelDrop = (event: DragEvent<HTMLDivElement>) => {
    if (disabled) return;
    const files = extractDroppedFiles(event.dataTransfer);
    if (files.length === 0) return;
    event.preventDefault();
    void addFiles(files, "main");
  };

  const handlePanelDragOver = (event: DragEvent<HTMLDivElement>) => {
    if (disabled) return;
    event.preventDefault();
  };

  const handleContrastPaste = (event: ClipboardEvent<HTMLDivElement>) => {
    if (disabled) return;
    const files = extractClipboardFiles(event.clipboardData);
    if (files.length === 0) return;
    event.preventDefault();
    event.stopPropagation();
    void addFiles(files, "contrast");
  };

  const handleContrastDrop = (event: DragEvent<HTMLDivElement>) => {
    if (disabled) return;
    const files = extractDroppedFiles(event.dataTransfer);
    if (files.length === 0) return;
    event.preventDefault();
    event.stopPropagation();
    void addFiles(files, "contrast");
  };

  const handleAnalyze = async () => {
    if (
      disabled ||
      analyzing ||
      pendingMainRef.current > 0 ||
      pendingContrastRef.current > 0
    ) {
      return;
    }
    setSampleError(undefined);
    setFeedback(undefined);
    setCandidate(undefined);

    const sampleImages = samplesRef.current.map((sample) => sample.dataUrl);
    const contrastImages = contrastSamplesRef.current.map(
      (sample) => sample.dataUrl,
    );
    const effectiveSampleCount =
      sampleImages.length +
      (captureCurrentFrameRef.current ? 1 : 0);
    if (
      effectiveSampleCount < MIN_SAMPLE_IMAGES ||
      effectiveSampleCount > MAX_SAMPLE_IMAGES
    ) {
      setFeedback({
        kind: "error",
        message: `主样本图（含当前帧）数量需为 1~3 张，当前为 ${effectiveSampleCount} 张`,
      });
      return;
    }
    if (contrastImages.length > MAX_CONTRAST_IMAGES) {
      setFeedback({
        kind: "error",
        message: `对比样本图最多 2 张，当前为 ${contrastImages.length} 张`,
      });
      return;
    }
    if (captureCurrentFrameRef.current && !captureAvailable) {
      setFeedback({
        kind: "error",
        message: "采样当前帧需要有效的视频路径、预览时间与区域框",
      });
      return;
    }

    const request: AnalyzeRegionStyleRuleRequest = {
      intent,
      sampleImages,
      contrastImages,
    };
    if (captureCurrentFrameRef.current) {
      request.captureCurrentFrame = true;
      request.path = videoPath as string;
      request.timestampSec = previewTimeSec as number;
      request.roi = { ...roi };
    }

    const snapshot = {
      regionId: regionIdRef.current,
      sampleVersion: sampleVersionRef.current,
      editVersion: editVersionRef.current,
      intentVersion: intentVersionRef.current,
      cacheKey: currentCacheKey(),
      intent,
    };
    const requestId = activeRequestRef.current + 1;
    activeRequestRef.current = requestId;
    setAnalyzing(true);

    const isStale = () =>
      disposedRef.current ||
      activeRequestRef.current !== requestId ||
      intentVersionRef.current !== snapshot.intentVersion ||
      regionIdRef.current !== snapshot.regionId ||
      sampleVersionRef.current !== snapshot.sampleVersion ||
      editVersionRef.current !== snapshot.editVersion ||
      currentCacheKey() !== snapshot.cacheKey;

    try {
      const result = await analyzeRegionStyleRule(request);
      if (isStale()) return;
      cacheRef.current.set(snapshot.cacheKey, {
        result,
        intent: snapshot.intent,
        cacheKey: snapshot.cacheKey,
      });
      setCachedAnalysis({
        result,
        intent: snapshot.intent,
        cacheKey: snapshot.cacheKey,
      });
      setSyncConfirm(undefined);
      setSyncFeedback(undefined);
      handleAnalyzedResult(
        result,
        snapshot.intent,
        intentRef.current,
        "fresh",
      );
    } catch (error) {
      if (isStale()) return;
      setCandidate(undefined);
      setFeedback({
        kind: "error",
        message: `样式分析失败：${formatError(error)}`,
      });
    } finally {
      if (
        !disposedRef.current &&
        activeRequestRef.current === requestId &&
        intentVersionRef.current === snapshot.intentVersion &&
        currentCacheKey() === snapshot.cacheKey
      ) {
        setAnalyzing(false);
      }
    }
  };

  const activeCachedAnalysis =
    cachedAnalysis && cachedAnalysis.cacheKey === currentCacheKey()
      ? cachedAnalysis
      : undefined;
  const oppositeRule = (() => {
    if (
      !activeCachedAnalysis ||
      !activeCachedAnalysis.result.usable ||
      otherRegions.length === 0 ||
      !onApplyStyleRuleToRegion
    ) {
      return undefined;
    }
    const raw =
      intent === "keep_matching"
        ? activeCachedAnalysis.result.excludeStyleRule
        : activeCachedAnalysis.result.keepStyleRule;
    const trimmed = raw?.trim();
    return trimmed ? trimmed : undefined;
  })();
  const activeSyncConfirm =
    syncConfirm &&
    oppositeRule &&
    syncConfirm.intent === intent &&
    syncConfirm.rule === oppositeRule &&
    syncConfirm.cacheKey === currentCacheKey()
      ? syncConfirm
      : undefined;
  const showSyncSection =
    oppositeRule !== undefined && otherRegions.length > 0;
  const syncDisabled = disabled || analyzing;
  const hasPendingReads = pendingMain > 0 || pendingContrast > 0;

  const handleSyncApply = (target: OtherStyleRuleRegion) => {
    if (syncDisabled || !oppositeRule || !onApplyStyleRuleToRegion) return;
    if (target.hasStyleRule) {
      setSyncFeedback(undefined);
      setSyncConfirm({
        targetId: target.id,
        intent,
        rule: oppositeRule,
        cacheKey: currentCacheKey(),
      });
      return;
    }
    onApplyStyleRuleToRegion(target.id, oppositeRule);
    setSyncConfirm(undefined);
    setSyncFeedback({
      kind: "success",
      message: `已应用到 ${target.label}`,
    });
  };

  const handleSyncConfirm = (target: OtherStyleRuleRegion) => {
    if (
      syncDisabled ||
      !oppositeRule ||
      !onApplyStyleRuleToRegion ||
      !syncConfirm ||
      !activeSyncConfirm
    ) {
      return;
    }
    if (
      syncConfirm.targetId !== target.id ||
      syncConfirm.intent !== intent ||
      syncConfirm.rule !== oppositeRule ||
      syncConfirm.cacheKey !== currentCacheKey()
    ) {
      return;
    }
    onApplyStyleRuleToRegion(target.id, oppositeRule);
    setSyncConfirm(undefined);
    setSyncFeedback({
      kind: "success",
      message: `已覆盖 ${target.label} 的规则`,
    });
  };

  const handleSyncCancel = () => {
    setSyncConfirm(undefined);
  };

  const renderSampleList = (
    target: SampleTarget,
    list: StyleSample[],
  ) =>
    list.map((sample, index) => {
      const kindLabel = target === "main" ? "主样本" : "对比样本";
      return (
        <div key={sample.id} style={thumbItemStyle}>
          <img
            src={sample.dataUrl}
            alt={`${kindLabel} ${index + 1} 预览`}
            title={sample.name}
            style={thumbImageStyle}
          />
          <button
            type="button"
            aria-label={`删除${kindLabel} ${index + 1}`}
            disabled={disabled}
            onClick={() => removeSample(target, sample.id)}
            style={removeSampleButtonStyle}
          >
            删除
          </button>
        </div>
      );
    });

  return (
    <div style={panelStyle}>
      <div style={headerRowStyle}>
        <button
          type="button"
          aria-expanded={expanded}
          onClick={() => setExpanded((prev) => !prev)}
          style={headerButtonStyle}
        >
          <span>视觉样式筛选（可选）</span>
          <span aria-hidden="true">{expanded ? "▾" : "▸"}</span>
        </button>
        {hasRule && <span style={badgeStyle}>已设规则</span>}
        {expanded && (
          <Button
            size="sm"
            variant="ghost"
            onClick={() => setExpanded(false)}
            title="收起视觉样式筛选面板"
            style={{ marginLeft: "auto" }}
          >
            收起
          </Button>
        )}
      </div>

      {expanded && (
        <div
          role="region"
          aria-label="视觉样式筛选面板"
          onPaste={handlePanelPaste}
          onDrop={handlePanelDrop}
          onDragOver={handlePanelDragOver}
          style={bodyStyle}
        >
          <div style={rowStyle} role="group" aria-label="样式筛选意图">
            <span style={labelStyle}>分析意图</span>
            <Button
              size="sm"
              variant={intent === "exclude_matching" ? "secondary" : "ghost"}
              aria-pressed={intent === "exclude_matching"}
              disabled={disabled}
              onClick={() => handleIntentChange("exclude_matching")}
            >
              排除这类样式
            </Button>
            <Button
              size="sm"
              variant={intent === "keep_matching" ? "secondary" : "ghost"}
              aria-pressed={intent === "keep_matching"}
              disabled={disabled}
              onClick={() => handleIntentChange("keep_matching")}
            >
              仅识别这类样式
            </Button>
          </div>
          {intent === "keep_matching" && (
            <p style={hintStyle}>{KEEP_MATCHING_HINT}</p>
          )}

          <label style={stackStyle}>
            <span style={labelStyle}>样式规则（可手动编辑）</span>
            <textarea
              aria-label="视觉样式筛选规则"
              value={draft}
              rows={4}
              disabled={disabled}
              placeholder="例如：忽略倾斜连笔的手写艺术花体，保留端正规整的印刷体字幕"
              onChange={handleDraftChange}
              style={textareaStyle}
            />
          </label>
          <div style={rowStyle}>
            <span style={countStyle}>
              {`${scalarCount} / ${MAX_STYLE_RULE_CHARS}`}
            </span>
            <Button
              size="sm"
              variant="ghost"
              disabled={disabled || draft.length === 0}
              onClick={handleClearRule}
            >
              清空规则
            </Button>
          </div>
          {ruleValidation.error && (
            <p role="alert" style={errorStyle}>
              {ruleValidation.error}
            </p>
          )}

          <label style={checkboxStyle}>
            <input
              type="checkbox"
              checked={captureCurrentFrame}
              disabled={disabled || !captureAvailable}
              onChange={(event) => handleCaptureToggle(event.target.checked)}
            />
            <span>采样当前视频帧（按当前框裁剪）</span>
          </label>
          {!captureAvailable && (
            <p style={hintStyle}>
              需要有效的视频路径、预览时间与区域框才能采样当前帧
            </p>
          )}
          <p style={hintStyle}>建议只截取目标文字及少量上下文</p>
          <p style={hintStyle}>
            支持粘贴、拖入或选择图片（JPEG / PNG / WebP，单张不超过 2MB）
          </p>

          <div role="group" aria-label="主样本区域" style={sampleZoneStyle}>
            <div style={rowStyle}>
              <span style={labelStyle}>
                {`主样本（${samples.length + (captureCurrentFrame ? 1 : 0)} / ${MAX_SAMPLE_IMAGES}）`}
              </span>
              <label
                style={{
                  ...fileLabelStyle,
                  opacity: disabled ? 0.5 : 1,
                }}
              >
                添加主样本图片
                <input
                  type="file"
                  aria-label="添加主样本图片"
                  accept={IMAGE_ACCEPT}
                  multiple
                  disabled={disabled}
                  onChange={handleFileInputChange("main")}
                  style={hiddenInputStyle}
                />
              </label>
            </div>
            <div style={thumbRowStyle}>
              {renderSampleList("main", samples)}
            </div>
          </div>

          <div
            role="group"
            aria-label="对比样本区域"
            onPaste={handleContrastPaste}
            onDrop={handleContrastDrop}
            onDragOver={handlePanelDragOver}
            style={sampleZoneStyle}
          >
            <div style={rowStyle}>
              <span style={labelStyle}>
                {`对比样本（${contrastSamples.length} / ${MAX_CONTRAST_IMAGES}）`}
              </span>
              <label
                style={{
                  ...fileLabelStyle,
                  opacity: disabled ? 0.5 : 1,
                }}
              >
                添加对比样本图片
                <input
                  type="file"
                  aria-label="添加对比样本图片"
                  accept={IMAGE_ACCEPT}
                  multiple
                  disabled={disabled}
                  onChange={handleFileInputChange("contrast")}
                  style={hiddenInputStyle}
                />
              </label>
            </div>
            <div style={thumbRowStyle}>
              {renderSampleList("contrast", contrastSamples)}
            </div>
          </div>

          {sampleError && (
            <p role="alert" style={errorStyle}>
              {sampleError}
            </p>
          )}

          <div style={rowStyle}>
            <Button
              size="sm"
              variant="secondary"
              loading={analyzing}
              disabled={disabled || hasPendingReads}
              onClick={() => void handleAnalyze()}
            >
              AI 分析样式
            </Button>
            {analyzing && (
              <span style={hintStyle}>正在分析样本，请稍候…</span>
            )}
            {hasPendingReads && (
              <span style={hintStyle}>正在读取样本图片，请稍候…</span>
            )}
          </div>

          {feedback && (
            <p
              role={
                feedback.kind === "error" || feedback.kind === "warning"
                  ? "alert"
                  : "status"
              }
              style={
                feedback.kind === "error"
                  ? errorStyle
                  : feedback.kind === "warning"
                    ? warningStyle
                    : feedback.kind === "success"
                      ? successStyle
                      : hintStyle
              }
            >
              {feedback.message}
            </p>
          )}

          {candidate && (
            <div style={candidateStyle}>
              <span style={labelStyle}>候选规则（尚未自动套用）</span>
              <pre style={candidateRuleStyle}>{candidate.rule}</pre>
              <div style={rowStyle}>
                <Button
                  size="sm"
                  variant="secondary"
                  disabled={disabled}
                  onClick={applyCandidateRule}
                >
                  仍要套用
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  disabled={disabled}
                  onClick={() => setCandidate(undefined)}
                >
                  取消
                </Button>
              </div>
            </div>
          )}

          {showSyncSection && oppositeRule && (
            <div
              role="group"
              aria-label="同步反向规则到其他框"
              style={candidateStyle}
            >
              <span style={labelStyle}>同步反向规则到其他框</span>
              <p style={hintStyle}>
                {intent === "keep_matching"
                  ? "让其他框排除这类样式（不重复调 AI）"
                  : "让其他框仅识别这类样式（不重复调 AI）"}
              </p>
              {otherRegions.map((target) => {
                const confirming = activeSyncConfirm?.targetId === target.id;
                return (
                  <div
                    key={target.id}
                    style={syncTargetRowStyle}
                    role="group"
                    aria-label={`同步到 ${target.label}`}
                  >
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={syncDisabled}
                      onClick={() => handleSyncApply(target)}
                    >
                      {`应用到 ${target.label}`}
                    </Button>
                    {confirming && (
                      <>
                        <span style={hintStyle}>
                          {`${target.label} 已有规则，确认覆盖？`}
                        </span>
                        <Button
                          size="sm"
                          variant="secondary"
                          disabled={syncDisabled}
                          onClick={() => handleSyncConfirm(target)}
                        >
                          确认覆盖
                        </Button>
                        <Button
                          size="sm"
                          variant="ghost"
                          disabled={syncDisabled}
                          onClick={handleSyncCancel}
                        >
                          取消
                        </Button>
                      </>
                    )}
                  </div>
                );
              })}
              {syncFeedback && (
                <p
                  role={
                    syncFeedback.kind === "error" ? "alert" : "status"
                  }
                  style={
                    syncFeedback.kind === "error"
                      ? errorStyle
                      : successStyle
                  }
                >
                  {syncFeedback.message}
                </p>
              )}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

const panelStyle: CSSProperties = {
  display: "flex",
  flexDirection: "column",
  gap: "var(--sp-2)",
  minWidth: 0,
  paddingTop: "var(--sp-2)",
  borderTop: "1px solid var(--border)",
};

const headerRowStyle: CSSProperties = {
  display: "flex",
  alignItems: "center",
  gap: "var(--sp-2)",
  flexWrap: "wrap",
  minWidth: 0,
};

const headerButtonStyle: CSSProperties = {
  display: "inline-flex",
  alignItems: "center",
  gap: "var(--sp-1)",
  padding: 0,
  border: 0,
  background: "transparent",
  color: "var(--text-2)",
  font: "inherit",
  fontWeight: "var(--fw-title)",
  cursor: "pointer",
};

const badgeStyle: CSSProperties = {
  flex: "none",
  padding: "0 4px",
  borderRadius: "var(--r-sm)",
  border: "1px solid var(--accent)",
  background: "var(--accent-weak)",
  color: "var(--accent)",
  fontSize: 11,
  lineHeight: "16px",
  whiteSpace: "nowrap",
};

const bodyStyle: CSSProperties = {
  display: "flex",
  flexDirection: "column",
  gap: "var(--sp-2)",
  minWidth: 0,
  maxHeight: "min(30vh, 260px)",
  overflowY: "auto",
  outline: "none",
};

const rowStyle: CSSProperties = {
  display: "flex",
  alignItems: "center",
  gap: "var(--sp-1)",
  flexWrap: "wrap",
  minWidth: 0,
};

const stackStyle: CSSProperties = {
  display: "flex",
  flexDirection: "column",
  gap: "var(--sp-1)",
  minWidth: 0,
};

const labelStyle: CSSProperties = {
  color: "var(--text-2)",
  fontWeight: "var(--fw-title)",
  whiteSpace: "nowrap",
};

const hintStyle: CSSProperties = {
  margin: 0,
  color: "var(--text-2)",
  fontSize: "var(--fs-small)",
};

const checkboxStyle: CSSProperties = {
  display: "inline-flex",
  alignItems: "center",
  gap: "6px",
  color: "var(--text-1)",
  fontSize: "var(--fs-small)",
  cursor: "pointer",
};

const textareaStyle: CSSProperties = {
  width: "100%",
  minHeight: 72,
  boxSizing: "border-box",
  padding: "var(--sp-1)",
  border: "1px solid var(--border)",
  borderRadius: "var(--r-sm)",
  background: "var(--bg-surface)",
  color: "var(--text-1)",
  fontFamily: "inherit",
  fontSize: "var(--fs-small)",
  lineHeight: 1.5,
  resize: "vertical",
};

const countStyle: CSSProperties = {
  marginLeft: "auto",
  color: "var(--text-2)",
  fontFamily: "var(--font-mono)",
  fontSize: "var(--fs-mono)",
  fontVariantNumeric: "tabular-nums",
  whiteSpace: "nowrap",
};

const errorStyle: CSSProperties = {
  margin: 0,
  color: "var(--danger, #d70015)",
  fontSize: "var(--fs-small)",
};

const warningStyle: CSSProperties = {
  margin: 0,
  padding: "var(--sp-1) var(--sp-2)",
  border: "1px solid var(--warn, #b25000)",
  borderRadius: "var(--r-sm)",
  background: "var(--warn-weak)",
  color: "var(--warn, #b25000)",
  fontSize: "var(--fs-small)",
};

const successStyle: CSSProperties = {
  margin: 0,
  color: "var(--accent)",
  fontSize: "var(--fs-small)",
};

const sampleZoneStyle: CSSProperties = {
  display: "flex",
  flexDirection: "column",
  gap: "var(--sp-1)",
  minWidth: 0,
  padding: "var(--sp-1) var(--sp-2)",
  border: "1px dashed var(--border)",
  borderRadius: "var(--r-sm)",
  background: "var(--bg-hover)",
};

const fileLabelStyle: CSSProperties = {
  position: "relative",
  flex: "none",
  height: 24,
  display: "inline-flex",
  alignItems: "center",
  padding: "0 var(--sp-2)",
  border: "1px solid var(--border)",
  borderRadius: "var(--r-sm)",
  background: "var(--bg-surface)",
  color: "var(--text-1)",
  fontSize: "var(--fs-small)",
  cursor: "pointer",
};

const hiddenInputStyle: CSSProperties = {
  position: "absolute",
  width: 1,
  height: 1,
  padding: 0,
  margin: -1,
  overflow: "hidden",
  clip: "rect(0, 0, 0, 0)",
  whiteSpace: "nowrap",
  border: 0,
};

const thumbRowStyle: CSSProperties = {
  display: "flex",
  alignItems: "flex-start",
  gap: "var(--sp-2)",
  flexWrap: "wrap",
  minWidth: 0,
};

const thumbItemStyle: CSSProperties = {
  display: "flex",
  flexDirection: "column",
  alignItems: "center",
  gap: 2,
};

const thumbImageStyle: CSSProperties = {
  width: 72,
  height: 48,
  objectFit: "contain",
  border: "1px solid var(--border)",
  borderRadius: "var(--r-sm)",
  background: "var(--bg-surface)",
};

const removeSampleButtonStyle: CSSProperties = {
  padding: "0 4px",
  border: 0,
  background: "transparent",
  color: "var(--text-2)",
  fontSize: 11,
  cursor: "pointer",
};

const candidateStyle: CSSProperties = {
  display: "flex",
  flexDirection: "column",
  gap: "var(--sp-1)",
  minWidth: 0,
  padding: "var(--sp-1) var(--sp-2)",
  border: "1px solid var(--border)",
  borderRadius: "var(--r-sm)",
  background: "var(--bg-surface)",
};

const candidateRuleStyle: CSSProperties = {
  margin: 0,
  padding: "var(--sp-1)",
  borderRadius: "var(--r-sm)",
  background: "var(--bg-hover)",
  color: "var(--text-1)",
  fontFamily: "var(--font-mono)",
  fontSize: "var(--fs-mono)",
  whiteSpace: "pre-wrap",
  wordBreak: "break-word",
};

const syncTargetRowStyle: CSSProperties = {
  display: "flex",
  alignItems: "center",
  gap: "var(--sp-1)",
  flexWrap: "wrap",
  minWidth: 0,
};
