import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type SyntheticEvent,
} from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open as openDialog } from "@tauri-apps/plugin-dialog";

import { EmptyDropzone } from "./components/EmptyDropzone";
import { FfmpegBanner } from "./components/FfmpegBanner";
import { LogDrawer } from "./components/LogDrawer";
import { SettingsLoadBanner } from "./components/SettingsLoadBanner";
import { ProofWorkbench } from "./components/proof/ProofWorkbench";
import { UnsavedConfirmDialog } from "./components/proof/UnsavedConfirmDialog";
import { QueuePanel, type QueuePanelTab } from "./components/queue/QueuePanel";
import { TopBar, type WorkbenchView } from "./components/TopBar";
import { PreviewCanvas } from "./components/preview/PreviewCanvas";
import type { AnchorDragContext } from "./components/preview/AnchorLayer";
import { PreviewOcrBar } from "./components/preview/PreviewOcrBar";
import { UnifiedRegionBar } from "./components/preview/UnifiedRegionBar";
import { SubtitleStreamsBanner } from "./components/preview/SubtitleStreamsBanner";
import { Timeline } from "./components/preview/Timeline";
import { VideoInfoBar } from "./components/preview/VideoInfoBar";
import { SettingsDrawer } from "./components/settings/SettingsDrawer";
import { ToastViewport } from "./components/ui/Toast";
import { hasOpenModal, isEditableTarget, useHotkeys } from "./hooks/useHotkeys";
import {
  analyzeSubtitleAnchors,
  detectFrameRois,
  getMcpStatus,
  isTauriRuntime,
  prepareVideoPlayback,
  probeFrameAnchors,
  stopVideoPlayback,
} from "./ipc/commands";
import { subscribeMcpStatus, subscribeTaskEvents } from "./ipc/events";
import type {
  Appearance,
  McpStatusDto,
  RegionAnchorLineDto,
  RoiDto,
  RunSettings,
  SubtitleAnchorLineDto,
  SubtitleCueDto,
  TaskDto,
  TaskStatus,
  VideoMetaDto,
} from "./ipc/types";
import {
  computeActualUsage,
  estimateEpisodeCost,
  formatActualUsage,
  formatMoney,
  missingPriceHint,
  resolvePricing,
} from "./lib/cost";
import { findActiveCues } from "./lib/comparison";
import { cueSeekTargetMs, stripAssTags } from "./lib/proof";
import {
  MAX_REGIONS,
  createAnchorRegion,
  getRegionKind,
  isAnchorRegion,
  isValidRegionAnchor,
  regionsFromLegacy,
  type MigrateLegacySelectionInput,
  type RegionLanguage,
  type RegionSlot,
  type SubtitleRegion,
} from "./lib/regions";
import { hasRoi } from "./lib/roi";
import { baseFileName, saveProofWithGuard } from "./lib/proofSave";
import { firstMissingApiField, validateRun } from "./lib/settings";
import { formatDuration } from "./lib/format";
import { useLog } from "./store/useLog";
import { useProject } from "./store/useProject";
import { useProof, type OpenFileOptions } from "./store/useProof";
import { useQueue } from "./store/useQueue";
import { useSettings } from "./store/useSettings";
import { toast } from "./store/useToast";
import styles from "./App.module.css";

const VIDEO_EXTENSIONS = ["mkv", "mp4", "mov", "avi", "webm", "flv", "ts", "m4v"];
const TERMINAL: TaskStatus[] = ["done", "partial", "error", "paused", "cancelled"];
/** 兼容旧后端：progress 事件缺少 status 时按 stage 推导运行态。 */
const STAGE_STATUS: Partial<Record<string, TaskStatus>> = {
  probe: "probing",
  extract: "extracting",
  recognize: "recognizing",
};

type FocusField = "base_url" | "model" | "api_key";

function baseName(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

function stateAnnouncement(status: TaskStatus): string {
  switch (status) {
    case "done":
      return "已完成";
    case "partial":
      return "部分失败，可续跑";
    case "paused":
      return "已暂停，可继续";
    case "cancelled":
      return "已取消";
    case "error":
      return "执行失败";
    default:
      return "状态已更新";
  }
}

const REGION_LANGUAGES: RegionLanguage[] = ["auto", "zh", "zh-tw", "en", "ja", "ko"];
const MAX_ANCHOR_EXPAND_RATIO = 5;
const MAX_ANCHOR_ID = 0xffffffff;
const MIN_ANCHOR_HEIGHT = 0.01;

type EnqueueRegion = SubtitleRegion;

/** 有效混合区域：合法锚点行不看最小 ROI；自由框需具备 hasRoi（排除 0×0 占位框）。 */
function isEffectiveRegion(region: SubtitleRegion): boolean {
  if (getRegionKind(region) === "anchor") {
    return isValidRegionAnchor(region.anchor);
  }
  return hasRoi(region.roi);
}

function normalizeAnchorLanguage(language: string | null | undefined): RegionLanguage {
  if (!language) return "auto";
  const normalized = language.trim().toLowerCase();
  return (REGION_LANGUAGES as string[]).includes(normalized)
    ? (normalized as RegionLanguage)
    : "auto";
}

function finiteInRange(value: unknown, min: number, max: number): value is number {
  return (
    typeof value === "number" && Number.isFinite(value) && value >= min && value <= max
  );
}

function clampAnchorNumber(
  value: unknown,
  fallback: number,
  min: number,
  max: number,
): number {
  if (typeof value !== "number" || !Number.isFinite(value)) return fallback;
  return Math.min(max, Math.max(min, value));
}

/** 与 Rust `Roi::validate` 的 `1.0 + f32::EPSILON` 上限保持一致。 */
const RUST_ROI_MAX_END = Math.fround(1 + 2 ** -23);

function validAnchorSafeRoi(roi: RoiDto | null | undefined): RoiDto | undefined {
  if (!roi) return undefined;
  const { x, y, w, h } = roi;
  if (![x, y, w, h].every((value) => typeof value === "number")) return undefined;
  const fx = Math.fround(x);
  const fy = Math.fround(y);
  const fw = Math.fround(w);
  const fh = Math.fround(h);
  if (![fx, fy, fw, fh].every(Number.isFinite)) return undefined;
  if (fx < 0 || fy < 0 || fw <= 0 || fh <= 0) return undefined;
  if (fx > 1 || fy > 1 || fw > 1 || fh > 1) return undefined;
  if (
    Math.fround(fx + fw) > RUST_ROI_MAX_END ||
    Math.fround(fy + fh) > RUST_ROI_MAX_END
  ) {
    return undefined;
  }
  return { x, y, w, h };
}

/** 锚点行高序列化保留 Rust 契约 `(0, 1]`，仅非正值回退最小合法高度。 */
function anchorLineHeight(value: unknown): number {
  if (typeof value !== "number" || !Number.isFinite(value)) return 0.06;
  if (value <= 0) return MIN_ANCHOR_HEIGHT;
  return Math.min(1, value);
}

/** 锚点行 → 区域锚点入参；省略 dedup_expand_x/y，交由后端回退全局设置。 */
function anchorLineInput(
  line: RegionAnchorLineDto,
): RegionAnchorLineDto | undefined {
  if (!Number.isInteger(line.id) || line.id < 1 || line.id > MAX_ANCHOR_ID) {
    return undefined;
  }
  const input: RegionAnchorLineDto = {
    id: line.id,
    cx: clampAnchorNumber(line.cx, 0.5, 0, 1),
    cy: clampAnchorNumber(line.cy, 0.9, 0, 1),
    height: anchorLineHeight(line.height),
  };
  const language = normalizeAnchorLanguage(line.language);
  if (language !== "auto") input.language = language;
  const safeRoi = validAnchorSafeRoi(line.vlm_safe_roi);
  if (safeRoi) input.vlm_safe_roi = safeRoi;
  return input;
}

/** 区域锚点 DTO → 实时探测所需完整锚点行（缺省拓展系数回退 0）。 */
function anchorLineFromRegion(anchor: RegionAnchorLineDto): SubtitleAnchorLineDto {
  return {
    ...anchor,
    dedup_expand_x: anchor.dedup_expand_x ?? 0,
    dedup_expand_y: anchor.dedup_expand_y ?? 0,
  };
}

/** 混合有效锚点区域 → 锚点行列表（按区域槽位顺序）。 */
function anchorLinesFromRegions(regions: SubtitleRegion[]): SubtitleAnchorLineDto[] {
  return regions
    .filter((region) => isAnchorRegion(region) && isValidRegionAnchor(region.anchor))
    .map((region) => anchorLineFromRegion(region.anchor!));
}

/** 混合有效区域 → 入队区域：锚点区域附带合法 anchor，自由框区域删除 anchor。 */
function mixedRegionsForEnqueue(regions: SubtitleRegion[]): EnqueueRegion[] {
  const out: EnqueueRegion[] = [];
  for (const region of regions) {
    if (!isEffectiveRegion(region)) continue;
    if (isAnchorRegion(region) && isValidRegionAnchor(region.anchor)) {
      const anchor = anchorLineInput(region.anchor);
      if (!anchor) continue;
      out.push({ ...region, anchor });
      continue;
    }
    const copy: EnqueueRegion = { ...region };
    delete copy.anchor;
    out.push(copy);
  }
  return out;
}

interface EnqueueBatch {
  pgsIndex: number | undefined;
  paths: string[];
  regions?: EnqueueRegion[];
}

interface SkippedVideo {
  path: string;
  reason: string;
}

interface EnqueuePlan {
  batches: EnqueueBatch[];
  skipped: SkippedVideo[];
  enqueueCount: number;
}

interface EnqueuePlanInput {
  videos: VideoMetaDto[];
  pgsTracks: Record<string, number>;
  currentPath: string | undefined;
  regions: SubtitleRegion[];
  defaultRegions: SubtitleRegion[];
  regionsByVideo: Record<string, SubtitleRegion[]>;
}

function hasOwnKey<T>(record: Record<string, T>, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(record, key);
}

/**
 * 按视频统一生成入队计划：先判 PGS，再按该视频区域快照判 OCR。
 * 显式空框组/占位框不回退旧式 roi/secondary_roi，直接跳过并记录原因。
 */
function buildEnqueuePlan(input: EnqueuePlanInput): EnqueuePlan {
  const batches = new Map<string, EnqueueBatch>();
  const skipped: SkippedVideo[] = [];
  let enqueueCount = 0;

  for (const item of input.videos) {
    const pgsIndex = input.pgsTracks[item.path];
    if (pgsIndex !== undefined) {
      const key = `pgs:${pgsIndex}`;
      const existing = batches.get(key);
      if (existing) existing.paths.push(item.path);
      else batches.set(key, { pgsIndex, paths: [item.path] });
      enqueueCount += 1;
      continue;
    }

    const hasEntry = hasOwnKey(input.regionsByVideo, item.path);
    const source = hasEntry
      ? (input.regionsByVideo[item.path] ?? [])
      : item.path === input.currentPath
        ? input.regions
        : input.defaultRegions;
    const regionsForVideo = mixedRegionsForEnqueue(source);
    if (regionsForVideo.length === 0) {
      skipped.push({
        path: item.path,
        reason: hasEntry
          ? source.length === 0
            ? "字幕框组为空"
            : "未配置有效字幕行或区域框"
          : "项目默认字幕框组为空或仅含 0×0 等无效占位框",
      });
      continue;
    }

    const key = `roi:${JSON.stringify(regionsForVideo)}`;
    const existing = batches.get(key);
    if (existing) existing.paths.push(item.path);
    else batches.set(key, { pgsIndex: undefined, paths: [item.path], regions: regionsForVideo });
    enqueueCount += 1;
  }

  return { batches: [...batches.values()], skipped, enqueueCount };
}

function skippedSummary(skipped: SkippedVideo[]): string {
  return skipped
    .map((item) => `${baseName(item.path)}：${item.reason}`)
    .join("；");
}

interface ProbeExpandSnapshot {
  x?: number;
  y?: number;
}

/** 从同一份设置快照提取每轴有效拓展系数；非法轴回退锚点自身值。 */
function probeExpandSnapshot(
  run: Pick<RunSettings, "anchor_expand_x" | "anchor_expand_y">,
): ProbeExpandSnapshot {
  return {
    x: finiteInRange(run.anchor_expand_x, 0, MAX_ANCHOR_EXPAND_RATIO)
      ? run.anchor_expand_x
      : undefined,
    y: finiteInRange(run.anchor_expand_y, 0, MAX_ANCHOR_EXPAND_RATIO)
      ? run.anchor_expand_y
      : undefined,
  };
}

function expandSnapshotsEqual(
  a: ProbeExpandSnapshot,
  b: ProbeExpandSnapshot,
): boolean {
  return a.x === b.x && a.y === b.y;
}

function anchorProbeKey(
  path: string,
  timeMs: number,
  generation: number,
  frameEpoch: number,
  expand: ProbeExpandSnapshot,
  anchorsKey = "",
): string {
  return JSON.stringify([
    path,
    Math.round(timeMs),
    generation,
    frameEpoch,
    expand.x ?? null,
    expand.y ?? null,
    anchorsKey,
  ]);
}

/** 实时探测锚点：dedup_expand_x/y 对齐当前设置页拓展系数，非法值回退锚点原值。 */
function probeAnchorsWithSettings(
  anchors: SubtitleAnchorLineDto[],
  expand: ProbeExpandSnapshot,
): SubtitleAnchorLineDto[] {
  return anchors.map((line) => ({
    ...line,
    dedup_expand_x: expand.x ?? line.dedup_expand_x,
    dedup_expand_y: expand.y ?? line.dedup_expand_y,
  }));
}

/** 实时探测请求快照签名：锚点几何、安全宽带与拓展系数任一变化都应重测。 */
function anchorsProbeSignature(
  anchors: SubtitleAnchorLineDto[],
  expand: ProbeExpandSnapshot,
): string {
  return JSON.stringify(
    probeAnchorsWithSettings(anchors, expand).map((line) => [
      line.id,
      line.cx,
      line.cy,
      line.height,
      line.dedup_expand_x,
      line.dedup_expand_y,
      line.vlm_safe_roi ?? null,
    ]),
  );
}

/**
 * 工字锚点行 → 混合锚点区域：保留合法 anchor 字段，
 * 并兼容旧测试仅校验提取宽带 ROI 的用法。
 */
function anchorForRegion(line: SubtitleAnchorLineDto): SubtitleAnchorLineDto {
  const safeRoi = validAnchorSafeRoi(line.vlm_safe_roi);
  const copy: SubtitleAnchorLineDto = { ...line };
  if (safeRoi) copy.vlm_safe_roi = safeRoi;
  else delete copy.vlm_safe_roi;
  return copy;
}

export function anchorLinesToRegions(lines: SubtitleAnchorLineDto[]): SubtitleRegion[] {
  return lines
    .slice(0, MAX_REGIONS)
    .map((line, index) =>
      createAnchorRegion(anchorForRegion(line), (index + 1) as RegionSlot),
    );
}

export default function App() {
  const settings = useSettings((s) => s.settings);
  const loadSettings = useSettings((s) => s.load);
  const flushSave = useSettings((s) => s.flushSave);
  const setAppearance = useSettings((s) => s.setAppearance);
  const previewComparisonFontSize = useSettings(
    (s) => s.settings.preview_comparison_font_size,
  );
  const setPreviewComparisonFontSize = useSettings(
    (s) => s.setPreviewComparisonFontSize,
  );

  const detect = useProject((s) => s.detect);
  const ffmpeg = useProject((s) => s.ffmpeg);
  const detecting = useProject((s) => s.detecting);
  const videos = useProject((s) => s.videos);
  const video = useProject((s) => s.video);
  const videoActivationId = useProject((s) => s.videoActivationId);
  const preview = useProject((s) => s.preview);
  const previewLoading = useProject((s) => s.previewLoading);
  const previewError = useProject((s) => s.previewError);
  const importing = useProject((s) => s.importing);
  const roi = useProject((s) => s.roi);
  const regions = useProject((s) => s.regions);
  const defaultRegions = useProject((s) => s.defaultRegions);
  const regionsByVideo = useProject((s) => s.regionsByVideo);
  const activeRegionId = useProject((s) => s.activeRegionId);
  const dualRoi = useProject((s) => s.dualRoi);
  const secondaryRoi = useProject((s) => s.secondaryRoi);
  const primaryAlignment = useProject((s) => s.primaryAlignment);
  const secondaryAlignment = useProject((s) => s.secondaryAlignment);
  const primaryWrap = useProject((s) => s.primaryWrap);
  const secondaryWrap = useProject((s) => s.secondaryWrap);
  const timeMs = useProject((s) => s.timeMs);
  const setRoi = useProject((s) => s.setRoi);
  const setSecondaryRoi = useProject((s) => s.setSecondaryRoi);
  const removeRegion = useProject((s) => s.removeRegion);
  const selectRegion = useProject((s) => s.selectRegion);
  const updateRegion = useProject((s) => s.updateRegion);
  const resetRegions = useProject((s) => s.resetRegions);
  const showAuxiliaryBoxes = useProject((s) => s.showAuxiliaryBoxes);
  const hiddenRegionIds = useProject((s) => s.hiddenRegionIds);
  const hideAllRegionOverlays = useProject((s) => s.hideAllRegionOverlays);
  const toggleRegionHidden = useProject((s) => s.toggleRegionHidden);
  const toggleHideAllRegionOverlays = useProject(
    (s) => s.toggleHideAllRegionOverlays,
  );
  const frameAnchorProbes = useProject((s) => s.frameAnchorProbes);
  const hideDetections = useProject((s) => s.hideDetections);
  const anchorProbeGeneration = useProject((s) => s.anchorProbeGeneration);
  const playbackFrameEpoch = useProject((s) => s.playbackFrameEpoch);
  const frameDetectedBoxes = useProject((s) => s.frameDetectedBoxes);
  const frameDetectionGeneration = useProject((s) => s.frameDetectionGeneration);
  const setFrameDetectedBoxes = useProject((s) => s.setFrameDetectedBoxes);
  const addAnchorRegion = useProject((s) => s.addAnchorRegion);
  const addBoxRegion = useProject((s) => s.addBoxRegion);
  const updateAnchorRegion = useProject((s) => s.updateAnchorRegion);
  const replaceAnchorRegions = useProject((s) => s.replaceAnchorRegions);
  const migrateLegacySelection = useProject((s) => s.migrateLegacySelection);
  const setShowAuxiliaryBoxes = useProject((s) => s.setShowAuxiliaryBoxes);
  const setHideDetections = useProject((s) => s.setHideDetections);
  const setFrameAnchorProbes = useProject((s) => s.setFrameAnchorProbes);
  const addVideos = useProject((s) => s.addVideos);
  const selectVideo = useProject((s) => s.selectVideo);
  const seek = useProject((s) => s.seek);
  const retryPreview = useProject((s) => s.retryPreview);
  const isPlaying = useProject((s) => s.isPlaying);
  const playbackRate = useProject((s) => s.playbackRate);
  const volume = useProject((s) => s.volume);
  const muted = useProject((s) => s.muted);
  const playbackSession = useProject((s) => s.playbackSession);
  const playbackLoading = useProject((s) => s.playbackLoading);
  const setPlaying = useProject((s) => s.setPlaying);
  const setPlaybackTimeMs = useProject((s) => s.setPlaybackTimeMs);
  const setPlaybackRate = useProject((s) => s.setPlaybackRate);
  const setVolume = useProject((s) => s.setVolume);
  const setMuted = useProject((s) => s.setMuted);
  const setPlaybackSession = useProject((s) => s.setPlaybackSession);
  const setPlaybackLoading = useProject((s) => s.setPlaybackLoading);
  const setPlaybackError = useProject((s) => s.setPlaybackError);
  const resetPlayback = useProject((s) => s.resetPlayback);

  const startQueue = useQueue((s) => s.start);
  const busy = useQueue((s) => s.busy);
  const queueTasks = useQueue((s) => s.tasks);
  const loadTasks = useQueue((s) => s.loadTasks);
  const refreshResumables = useQueue((s) => s.refreshResumables);
  const patchProgress = useQueue((s) => s.patchProgress);
  const setStatus = useQueue((s) => s.setStatus);
  const applyState = useQueue((s) => s.applyState);
  const appendLog = useLog((s) => s.append);
  const loadLogs = useLog((s) => s.load);

  const [view, setView] = useState<WorkbenchView>("extract");
  const [analyzingAnchors, setAnalyzingAnchors] = useState(false);
  const [, setProbingAnchors] = useState(false);
  const anchorProbeSeqRef = useRef(0);
  const anchorAnalyzeSeqRef = useRef(0);
  const anchorProbeTimerRef = useRef<number | undefined>(undefined);
  const lastAnchorProbeKeyRef = useRef<string | undefined>(undefined);
  const lastAnchorProbeSeqRef = useRef<number | undefined>(undefined);
  const frameDetectSeqRef = useRef(0);
  const frameDetectTimerRef = useRef<number | undefined>(undefined);
  const lastFrameDetectKeyRef = useRef<string | undefined>(undefined);
  const [rightTab, setRightTab] = useState<QueuePanelTab>("queue");
  const openProofFile = useProof((s) => s.openFile);
  const proofFilePath = useProof((s) => s.filePath);
  const proofVideoPath = useProof((s) => s.videoPath);
  const proofCues = useProof((s) => s.cues);
  const comparisonEnabled = useProof((s) => s.comparisonEnabled);
  const setComparisonEnabled = useProof((s) => s.setComparisonEnabled);
  const proofSaving = useProof((s) => s.saving);
  const [pendingProofTask, setPendingProofTask] = useState<TaskDto | null>(null);
  // 未保存确认后：true 切到全宽校对，false 留在右侧识别结果对照。
  const [pendingProofOpenView, setPendingProofOpenView] = useState(false);
  const [pendingWindowClose, setPendingWindowClose] = useState(false);
  const allowWindowCloseRef = useRef(false);
  const videoRef = useRef<HTMLVideoElement | null>(null);
  const selectTaskSeqRef = useRef(0);
  const selectTaskPathSeqRef = useRef<Record<string, number>>({});
  const regionInstanceStampsRef = useRef<Map<string, number>>(new Map());
  const regionStampCounterRef = useRef(0);
  const [regionInstanceStamps, setRegionInstanceStamps] = useState<
    Record<string, number>
  >({});
  const playbackSeqRef = useRef(0);
  const activeSessionSeqRef = useRef(0);
  const pendingSeekOnLoadRef = useRef<number | null>(null);
  const unmountedRef = useRef(false);
  const transcodeFallbackUsedRef = useRef(false);

  /** 把任务 SRT 载入共享 useProof 文档；`openView` 决定是否切到全宽校对。 */
  const loadProofDocument = useCallback(
    async (
      task: TaskDto,
      openView: boolean,
      openOptions?: OpenFileOptions,
    ): Promise<boolean> => {
      if (!task.srt_path) {
        toast.error("该任务还没有导出的字幕");
        return false;
      }
      const ok = await openProofFile(task.srt_path, {
        ...openOptions,
        videoPath: task.path,
      });
      if (!ok) {
        const latest = useProof.getState();
        const guard = openOptions?.onlyIfUnchanged;
        const skippedByGuard =
          guard !== undefined &&
          (latest.docGen !== guard.docGen ||
            latest.revision !== guard.revision ||
            latest.inlineEditing);
        if (!skippedByGuard && latest.error) {
          toast.error("加载字幕失败", latest.error);
        }
        return false;
      }
      if (openView) setView("proof");
      else setRightTab("results");
      return true;
    },
    [openProofFile],
  );

  /** 任务完成 / 点击「对照」：自动载入对应 SRT，但不静默覆盖未保存的校对修改或活跃行内草稿。 */
  const loadComparisonTask = useCallback(
    async (task: TaskDto) => {
      if (!task.srt_path) return;
      const proof = useProof.getState();
      if (proof.filePath === task.srt_path) {
        setRightTab("results");
        return;
      }
      if (proof.dirty || proof.inlineEditing) return;
      await loadProofDocument(task, false, {
        onlyIfUnchanged: { docGen: proof.docGen, revision: proof.revision },
      });
    },
    [loadProofDocument],
  );

  const [settingsOpen, setSettingsOpen] = useState(false);
  const [settingsSection, setSettingsSection] = useState<"mcp" | undefined>(undefined);
  const [mcpStatus, setMcpStatus] = useState<McpStatusDto | null>(null);
  const [logsOpen, setLogsOpen] = useState(false);
  const [focusField, setFocusField] = useState<FocusField | undefined>();
  const [starting, setStarting] = useState(false);
  const startingRef = useRef(false);
  const [announcement, setAnnouncement] = useState("");
  // 每个待开始视频各自选择的 PGS 直出字幕轨，避免把 A 的轨道传给没有该轨道的 B。
  const [pgsTracks, setPgsTracks] = useState<Record<string, number>>({});

  useEffect(() => {
    void (async () => {
      // 启动顺序：设置 → FFmpeg 检测 → 恢复断点任务（含准确 x/y 批进度）→ 日志。
      await loadSettings();
      const saved = useSettings.getState().settings;
      await detect({ ffmpeg_path: saved.ffmpeg_path, ffprobe_path: saved.ffprobe_path });
      await refreshResumables();
      await loadLogs();
    })();
  }, [loadSettings, detect, refreshResumables, loadLogs]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let pushSeq = 0;

    const release = (off: (() => void) | undefined) => {
      if (!off) return;
      const fn = off;
      unlisten = undefined;
      fn();
    };

    void (async () => {
      // 先建立实时监听，再请求快照，避免迟到的 disabled 覆盖已收到的 running 推送。
      try {
        const off = await subscribeMcpStatus((status) => {
          if (disposed) return;
          pushSeq += 1;
          setMcpStatus(status);
        });
        if (disposed) {
          // StrictMode 首挂载的 cleanup 会早于异步订阅完成：此时立即释放过期监听。
          release(off);
          return;
        }
        unlisten = off;
      } catch {
        // 订阅失败仍尝试一次快照读取。
      }
      if (disposed) return;
      const snapshotSeq = pushSeq;
      try {
        const status = await getMcpStatus();
        if (!disposed && status && pushSeq === snapshotSeq) setMcpStatus(status);
      } catch {
        // 非 Tauri / 读取失败静默忽略；已有实时推送时也不覆盖状态。
      }
    })();

    return () => {
      disposed = true;
      release(unlisten);
    };
  }, []);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void subscribeTaskEvents({
      onProgress: (p) => {
        // progress 事件自带状态与失败批次：先对齐数字，再同步状态，避免运行中仍显示「等待」。
        patchProgress(p.task_id, {
          frames_extracted: p.frames_extracted,
          frames_kept: p.frames_kept,
          batches_done: p.batches_done,
          batches_total: p.batches_total,
          tokens: p.tokens,
          prompt_tokens: p.prompt_tokens ?? 0,
          completion_tokens: p.completion_tokens ?? 0,
          failed_batches: p.failed_batches ?? 0,
          failed_batch_indices: p.failed_batch_indices ?? [],
          ...(p.resumed_from !== undefined ? { resumed_from: p.resumed_from } : {}),
          ...(p.model ? { model: p.model } : {}),
          ...(p.decoder ? { decoder: p.decoder } : {}),
        });
        // 状态优先取事件字段；旧后端缺省时按阶段推导，避免运行中仍显示「等待」。
        const nextStatus = p.status ?? STAGE_STATUS[p.stage];
        if (nextStatus) setStatus(p.task_id, nextStatus);
      },
      onState: (s) => {
        // 同步运行态与 cancelling 置位/清除；旧后端缺省时按 false 处理。
        // 若收到 state_seq > 0 && state_seq < last_seq 的过期事件，直接忽略，避免覆盖新一轮状态。
        if (!applyState(s.task_id, s.status, Boolean(s.cancelling), s.state_seq)) return;
        // 状态切换时携带的进度快照一次性覆盖，避免只更新状态导致数字滞后。
        if (s.progress) patchProgress(s.task_id, s.progress);
        const task = useQueue.getState().tasks.find((t) => t.task_id === s.task_id);
        if (TERMINAL.includes(s.status)) {
          // 拉取完整 DTO（srt_path / 失败条数 / 断点信息）。
          void loadTasks().then(() => {
            const updated = useQueue
              .getState()
              .tasks.find((t) => t.task_id === s.task_id);
            // 完成 / 部分失败且已导出 SRT 时，自动载入右侧识别结果做同屏对照。
            if (
              updated &&
              updated.srt_path &&
              (updated.status === "done" || updated.status === "partial")
            ) {
              void loadComparisonTask(updated);
            }
          });
          const label = task?.name ?? s.task_id;
          setAnnouncement(`任务「${label}」${stateAnnouncement(s.status)}`);
          if (s.status === "done") {
            const usageInput =
              s.progress ??
              task?.progress ??
              (s.report
                ? {
                    batches_done: s.report.batches_run,
                    prompt_tokens: s.report.prompt_tokens,
                    completion_tokens: s.report.completion_tokens,
                    tokens: s.report.total_tokens,
                    frames_extracted: s.report.frames_extracted,
                    frames_kept: s.report.frames_kept,
                  }
                : undefined);
            const usage = usageInput
              ? computeActualUsage(
                  usageInput,
                  resolvePricing(useSettings.getState().settings),
                )
              : undefined;
            const details =
              usage && (usage.batches > 0 || usage.tokens > 0)
                ? formatActualUsage(usage)
                : undefined;
            toast.success(`任务完成：${label}`, details);
          } else if (s.status === "partial") {
            toast.error(`任务部分失败：${label}`, "可一键续跑补齐失败批次");
          } else if (s.status === "error") {
            toast.error(`任务失败：${label}`, s.error?.message);
          } else if (s.status === "paused") {
            toast.info(`任务已暂停：${label}`);
          } else if (s.status === "cancelled") {
            toast.info(`任务已取消：${label}`);
          }
        }
      },
      onLog: appendLog,
    }).then((off) => {
      // StrictMode 首挂载的 cleanup 会早于异步订阅完成：此时立即释放过期监听。
      if (disposed) off();
      else unlisten = off;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [patchProgress, setStatus, applyState, appendLog, loadTasks, loadComparisonTask]);

  useEffect(() => {
    if (!isTauriRuntime()) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void getCurrentWindow()
      .onCloseRequested(async (event) => {
        if (allowWindowCloseRef.current) return;
        if (!useProof.getState().dirty) return;
        event.preventDefault();
        setPendingWindowClose(true);
      })
      .then((off) => {
        if (disposed) off();
        else unlisten = off;
      })
      .catch(() => {
        // 非 Tauri 或窗口监听不可用时忽略，不阻断主界面。
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  useEffect(() => {
    const root = document.documentElement;
    if (settings.appearance === "system") delete root.dataset.theme;
    else root.dataset.theme = settings.appearance;
  }, [settings.appearance]);

  // 无论从任务卡还是「字幕校对」载入字幕，右侧始终同步展示识别结果。
  useEffect(() => {
    if (proofFilePath) setRightTab("results");
  }, [proofFilePath]);

  // 为每个「视频路径 + 区域实例 ID」维护单调递增实例戳：
  // 优先采用 store 的实例戳（整组替换/新建时分配），缺失时用负值兜底以保持
  // 直接注入测试状态与原地编辑的实例身份稳定。
  useEffect(() => {
    const sync = (state: ReturnType<typeof useProject.getState>) => {
      const map = regionInstanceStampsRef.current;
      const liveKeys = new Set<string>();
      let changed = false;
      const collect = (path: string | undefined, list: SubtitleRegion[] | undefined) => {
        if (!path || !list) return;
        const prefix = `${path}\u0000`;
        for (const region of list) {
          const key = `${prefix}${region.id}`;
          liveKeys.add(key);
          const token = state.regionInstanceTokens[key];
          const existing = map.get(key);
          if (typeof token === "number" && Number.isFinite(token)) {
            if (existing !== token) {
              map.set(key, token);
              changed = true;
            }
          } else if (existing === undefined || existing >= 0) {
            regionStampCounterRef.current += 1;
            map.set(key, -regionStampCounterRef.current);
            changed = true;
          }
        }
      };
      collect(state.video?.path, state.regions);
      for (const [path, list] of Object.entries(state.regionsByVideo)) {
        collect(path, list);
      }
      for (const key of [...map.keys()]) {
        if (!liveKeys.has(key)) {
          map.delete(key);
          changed = true;
        }
      }
      if (!changed) return;
      setRegionInstanceStamps(
        Object.fromEntries(map.entries()) as Record<string, number>,
      );
    };
    sync(useProject.getState());
    return useProject.subscribe(sync);
  }, []);

  // 视频被移出待开始列表后清理其 PGS 选择，避免路径复用时串用旧轨道。
  useEffect(() => {
    setPgsTracks((prev) => {
      const paths = new Set(videos.map((v) => v.path));
      const entries = Object.entries(prev).filter(([path]) => paths.has(path));
      if (entries.length === Object.keys(prev).length) return prev;
      return Object.fromEntries(entries) as Record<string, number>;
    });
  }, [videos]);

  const probeExpand = useMemo(
    () => probeExpandSnapshot(settings.run),
    [settings.run.anchor_expand_x, settings.run.anchor_expand_y],
  );
  const enqueuePlan = useMemo(
    () =>
      buildEnqueuePlan({
        videos,
        pgsTracks,
        currentPath: video?.path,
        regions,
        defaultRegions,
        regionsByVideo,
      }),
    [videos, pgsTracks, video?.path, regions, defaultRegions, regionsByVideo],
  );
  const effectiveRegions = useMemo(
    () => regions.filter((region) => isEffectiveRegion(region)),
    [regions],
  );
  const selectedRegion = useMemo(
    () =>
      regions.find((region) => region.id === activeRegionId) ??
      effectiveRegions[0] ??
      regions[0],
    [activeRegionId, effectiveRegions, regions],
  );
  const validRegions = effectiveRegions;
  const effectiveAnchorLines = useMemo(
    () => anchorLinesFromRegions(effectiveRegions),
    [effectiveRegions],
  );
  const probeRoisById = useMemo(() => {
    const byAnchorId = new Map<number, RoiDto>();
    for (const probe of frameAnchorProbes) {
      if (probe.dedup_roi && hasRoi(probe.dedup_roi)) {
        byAnchorId.set(probe.anchor_id, probe.dedup_roi);
      }
    }
    const map: Record<string, RoiDto | undefined> = {};
    for (const region of regions) {
      if (!isAnchorRegion(region) || !isValidRegionAnchor(region.anchor)) continue;
      const probeRoi = byAnchorId.get(region.anchor.id);
      if (probeRoi) map[region.id] = probeRoi;
    }
    return map;
  }, [frameAnchorProbes, regions]);
  const ffmpegReady = Boolean(ffmpeg?.ok);
  const roiReady = validRegions.length > 0;
  const pgsSubtitleIndex = video ? pgsTracks[video.path] : undefined;
  const pgsSubtitleIndexRef = useRef(pgsSubtitleIndex);
  pgsSubtitleIndexRef.current = pgsSubtitleIndex;
  const currentVideoInstanceStamps = useMemo(() => {
    const path = video?.path;
    if (!path) return undefined;
    const prefix = `${path}\u0000`;
    const stamps: Record<string, number> = {};
    for (const [key, stamp] of Object.entries(regionInstanceStamps)) {
      if (key.startsWith(prefix)) stamps[key.slice(prefix.length)] = stamp;
    }
    return stamps;
  }, [regionInstanceStamps, video?.path]);

  const updatePgsSubtitleIndex = useCallback(
    (index: number | undefined) => {
      const path = video?.path;
      if (!path) return;
      setPgsTracks((prev) => {
        const next = { ...prev };
        if (index === undefined) delete next[path];
        else next[path] = index;
        return next;
      });
    },
    [video?.path],
  );

  const terminatePlaybackFailure = useCallback(
    (message: string, detail?: string) => {
      playbackSeqRef.current += 1;
      activeSessionSeqRef.current = 0;
      pendingSeekOnLoadRef.current = null;
      const session = useProject.getState().playbackSession;
      if (session) {
        void stopVideoPlayback({ media_id: session.media_id }).catch(() => {});
      }
      resetPlayback();
      if (detail) setPlaybackError(detail);
      const latest = useProject.getState();
      if (latest.video) void latest.seek(Math.round(latest.timeMs));
      toast.error(message, detail);
    },
    [resetPlayback, setPlaybackError],
  );

  const invokeVideoPlay = useCallback(
    (el: HTMLVideoElement, expectedSeq: number, expectedMediaId: string) => {
      let result: Promise<void> | undefined;
      try {
        result = el.play();
      } catch (err) {
        result = Promise.reject(err);
      }
      if (!result || typeof result.catch !== "function") return;
      void result.catch((err: unknown) => {
        const state = useProject.getState();
        if (
          unmountedRef.current ||
          state.playbackLoading ||
          expectedSeq !== playbackSeqRef.current ||
          activeSessionSeqRef.current !== expectedSeq ||
          videoRef.current !== el ||
          state.playbackSession?.media_id !== expectedMediaId
        ) {
          return;
        }
        const e = err as { name?: string; message?: string };
        const detail =
          e?.message ?? (e?.name ? `播放被浏览器拒绝（${e.name}）` : "无法开始播放");
        const session = state.playbackSession;
        playbackSeqRef.current += 1;
        activeSessionSeqRef.current = 0;
        pendingSeekOnLoadRef.current = null;
        setPlaying(false);
        if (session && !session.seekable) {
          void stopVideoPlayback({ media_id: session.media_id }).catch(() => {});
          setPlaybackSession(null);
        }
        setPlaybackError(detail);
        toast.error("无法开始播放，请点击播放重试", detail);
      });
    },
    [setPlaybackError, setPlaybackSession, setPlaying],
  );

  const startPlaybackAt = useCallback(
    async (path: string, startMs: number, forceTranscode: boolean) => {
      const seq = ++playbackSeqRef.current;
      const targetMs = Math.max(0, Math.round(startMs));
      setPlaybackLoading(true);
      setPlaybackError(null);
      try {
        const res = await prepareVideoPlayback({
          path,
          start_ms: targetMs,
          force_transcode: forceTranscode,
        });
        if (
          seq !== playbackSeqRef.current ||
          unmountedRef.current ||
          useProject.getState().video?.path !== path
        ) {
          void stopVideoPlayback({ media_id: res.media_id }).catch(() => {});
          return;
        }
        pendingSeekOnLoadRef.current = res.seekable ? targetMs : 0;
        activeSessionSeqRef.current = seq;
        setPlaybackSession(res);
        setPlaybackTimeMs(targetMs);
        setPlaying(true);
        setPlaybackLoading(false);
      } catch (err) {
        if (
          seq !== playbackSeqRef.current ||
          unmountedRef.current ||
          useProject.getState().video?.path !== path
        ) {
          return;
        }
        const e = err as { message?: string; hint?: string };
        const detail = e?.hint
          ? `${e.message ?? "播放失败"}（${e.hint}）`
          : String(e?.message ?? err);
        terminatePlaybackFailure("当前视频播放失败，已保留抽帧预览", detail);
      }
    },
    [terminatePlaybackFailure, setPlaybackError, setPlaybackLoading, setPlaybackSession, setPlaybackTimeMs, setPlaying],
  );

  const handleTogglePlay = useCallback(async () => {
    const state = useProject.getState();
    const el = videoRef.current;
    if (state.isPlaying) {
      playbackSeqRef.current += 1;
      activeSessionSeqRef.current = 0;
      pendingSeekOnLoadRef.current = null;
      setPlaybackLoading(false);
      el?.pause();
      setPlaying(false);
      const session = state.playbackSession;
      const hasCurrentTime =
        el !== null && typeof el.currentTime === "number" && Number.isFinite(el.currentTime);
      const currentMs =
        hasCurrentTime && el
          ? session
            ? session.seekable
              ? el.currentTime * 1000
              : session.stream_start_ms + el.currentTime * 1000
            : state.timeMs
          : state.timeMs;
      if (session && !session.seekable) {
        void stopVideoPlayback({ media_id: session.media_id }).catch(() => {});
        setPlaybackSession(null);
      }
      void seek(Math.round(currentMs));
      return;
    }
    const latest = useProject.getState();
    const currentVideo = latest.video;
    if (
      !currentVideo?.path ||
      currentVideo.duration_ms <= 0 ||
      latest.playbackLoading
    ) {
      return;
    }
    transcodeFallbackUsedRef.current = false;
    const startMs =
      latest.timeMs >= Math.max(0, currentVideo.duration_ms - 200)
        ? 0
        : Math.round(latest.timeMs);
    const session = latest.playbackSession;
    const currentEl = videoRef.current;
    if (session && session.seekable === true && currentEl) {
      currentEl.currentTime = startMs / 1000;
      currentEl.playbackRate = latest.playbackRate;
      currentEl.volume = latest.volume;
      currentEl.muted = latest.muted;
      setPlaying(true);
      setPlaybackTimeMs(startMs);
      activeSessionSeqRef.current = playbackSeqRef.current;
      invokeVideoPlay(currentEl, activeSessionSeqRef.current, session.media_id);
      return;
    }
    await startPlaybackAt(currentVideo.path, startMs, false);
  }, [
    seek,
    setPlaybackLoading,
    setPlaybackSession,
    setPlaybackTimeMs,
    setPlaying,
    startPlaybackAt,
    invokeVideoPlay,
  ]);

  const applyVideoReadyState = useCallback(
    (el: HTMLVideoElement) => {
      const state = useProject.getState();
      const session = state.playbackSession;
      if (
        !session ||
        state.playbackLoading ||
        activeSessionSeqRef.current !== playbackSeqRef.current ||
        el.getAttribute("src") !== session.url
      ) {
        return;
      }
      if (pendingSeekOnLoadRef.current != null) {
        el.currentTime = pendingSeekOnLoadRef.current / 1000;
        pendingSeekOnLoadRef.current = null;
      }
      if (state.isPlaying) {
        el.playbackRate = state.playbackRate;
        el.volume = state.volume;
        el.muted = state.muted;
        invokeVideoPlay(el, activeSessionSeqRef.current, session.media_id);
      }
    },
    [invokeVideoPlay],
  );

  const handleVideoLoadedMetadata = useCallback(
    (event: SyntheticEvent<HTMLVideoElement>) => {
      const el = event.currentTarget ?? videoRef.current;
      if (el) applyVideoReadyState(el);
    },
    [applyVideoReadyState],
  );

  const handleVideoTimeUpdate = useCallback(
    (event: SyntheticEvent<HTMLVideoElement>) => {
      const state = useProject.getState();
      if (!state.isPlaying) return;
      const session = state.playbackSession;
      const el = event.currentTarget ?? videoRef.current;
      if (!session || !el) return;
      if (typeof el.currentTime !== "number" || !Number.isFinite(el.currentTime)) return;
      const nextMs = session.seekable
        ? el.currentTime * 1000
        : session.stream_start_ms + el.currentTime * 1000;
      setPlaybackTimeMs(nextMs);
    },
    [setPlaybackTimeMs],
  );

  const handleVideoEnded = useCallback(() => {
    setPlaying(false);
    const session = useProject.getState().playbackSession;
    if (session && !session.seekable) {
      activeSessionSeqRef.current = 0;
      void stopVideoPlayback({ media_id: session.media_id }).catch(() => {});
      setPlaybackSession(null);
    }
  }, [setPlaybackSession, setPlaying]);

  const handleVideoError = useCallback(
    (event: SyntheticEvent<HTMLVideoElement>) => {
      const state = useProject.getState();
      const session = state.playbackSession;
      const currentVideo = state.video;
      if (!session || state.playbackLoading) return;
      const el = event.currentTarget ?? videoRef.current;
      const source = el?.getAttribute("src");
      if (!source || source !== session.url) return;
      if (
        currentVideo?.path &&
        session.mode !== "transcode" &&
        !transcodeFallbackUsedRef.current
      ) {
        transcodeFallbackUsedRef.current = true;
        void startPlaybackAt(currentVideo.path, Math.round(state.timeMs), true);
        return;
      }
      terminatePlaybackFailure("当前视频播放失败，已保留抽帧预览");
    },
    [startPlaybackAt, terminatePlaybackFailure],
  );

  const handleTimelineSeek = useCallback(
    (ms: number) => {
      const state = useProject.getState();
      if (!state.isPlaying) {
        void seek(ms);
        return;
      }
      const session = state.playbackSession;
      if (session?.seekable) {
        const target = Math.max(0, Math.round(ms));
        const el = videoRef.current;
        if (el) el.currentTime = target / 1000;
        setPlaybackTimeMs(target);
        return;
      }
      if (session && state.video?.path) {
        void startPlaybackAt(
          state.video.path,
          Math.round(ms),
          session.mode === "transcode",
        );
        return;
      }
      void seek(ms);
    },
    [seek, setPlaybackTimeMs, startPlaybackAt],
  );

  useEffect(() => {
    const el = videoRef.current;
    if (!el) return;
    el.playbackRate = playbackRate;
    el.volume = volume;
    el.muted = muted;
  }, [playbackSession, playbackRate, volume, muted]);

  useEffect(() => {
    const el = videoRef.current;
    if (!el || el.readyState < 1) return;
    applyVideoReadyState(el);
  }, [playbackSession?.url, applyVideoReadyState]);

  // 视频激活/重选/清空或卸载时停止上一次活跃播放会话，并使在途 prepare 请求失效。
  useEffect(() => {
    unmountedRef.current = false;
    let lastActivationId = useProject.getState().videoActivationId;
    let lastPath = useProject.getState().video?.path;
    let activeSession = useProject.getState().playbackSession;
    const unsubscribe = useProject.subscribe((state) => {
      const activationChanged =
        state.videoActivationId !== lastActivationId || state.video?.path !== lastPath;
      if (activationChanged) {
        lastActivationId = state.videoActivationId;
        lastPath = state.video?.path;
        playbackSeqRef.current += 1;
        activeSessionSeqRef.current = 0;
        pendingSeekOnLoadRef.current = null;
        transcodeFallbackUsedRef.current = false;
        const previousSession = activeSession;
        activeSession = null;
        if (previousSession) {
          void stopVideoPlayback({ media_id: previousSession.media_id }).catch(() => {});
        }
        // 激活更替时若 store 仍残留旧会话，不重复登记为当前活跃会话。
        activeSession =
          state.playbackSession && state.playbackSession !== previousSession
            ? state.playbackSession
            : null;
        return;
      }
      activeSession = state.playbackSession;
    });
    return () => {
      unsubscribe();
      unmountedRef.current = true;
      playbackSeqRef.current += 1;
      activeSessionSeqRef.current = 0;
      pendingSeekOnLoadRef.current = null;
      if (activeSession) {
        void stopVideoPlayback({ media_id: activeSession.media_id }).catch(() => {});
        activeSession = null;
      }
      useProject.getState().resetPlayback();
    };
  }, []);

  const checkEnvironment = useCallback(async () => {
    const saved = useSettings.getState().settings;
    const result = await detect({
      ffmpeg_path: saved.ffmpeg_path,
      ffprobe_path: saved.ffprobe_path,
    });
    if (result?.ok) {
      const version = result.version ? `（${result.version}）` : "";
      toast.success("环境检测通过", `FFmpeg 可用${version}`);
    } else {
      toast.error(
        "环境检测未通过",
        result?.version ??
          "未找到可用的 FFmpeg：Windows 可从 gyan.dev/ffmpeg/builds 下载，或执行 winget install Gyan.FFmpeg；也可在设置中指定路径",
      );
    }
  }, [detect]);

  const handlePaths = useCallback(
    async (paths: string[]) => {
      if (paths.length === 0) return;
      const result = await addVideos(paths);
      if (result.failed.length > 0) {
        toast.error(
          `${result.failed.length} 个文件无法读取`,
          result.failed.map((f) => `${baseName(f.path)}：${f.message}`).join("\n"),
        );
      }
      if (result.added.length > 0) toast.success(`已导入 ${result.added.length} 个视频`);
    },
    [addVideos],
  );

  const handleDropPaths = useCallback(
    (paths: string[]) => {
      void handlePaths(paths);
    },
    [handlePaths],
  );

  const browseVideos = useCallback(async () => {
    if (!ffmpegReady) {
      toast.error("请先安装或指定 FFmpeg", "导入视频需要 ffprobe 读取媒体信息");
      return;
    }
    if (!isTauriRuntime()) {
      toast.info("浏览器预览模式无法选择本地文件", "请通过 npm run tauri dev 启动桌面端");
      return;
    }
    try {
      const picked = await openDialog({
        title: "添加视频（可多选）",
        multiple: true,
        directory: false,
        filters: [{ name: "视频文件", extensions: VIDEO_EXTENSIONS }],
      });
      if (!picked) return;
      const paths = Array.isArray(picked) ? picked : [picked];
      await handlePaths(paths);
    } catch (err) {
      toast.error("打开文件选择器失败", String((err as Error)?.message ?? err));
    }
  }, [ffmpegReady, handlePaths]);

  const cycleAppearance = () => {
    const next: Appearance =
      settings.appearance === "system" ? "light" : settings.appearance === "light" ? "dark" : "system";
    // 统一由 useSettings 的 300ms 防抖持久化，避免双写。
    setAppearance(next);
  };

  const startHint = !ffmpegReady
    ? "请先安装或指定 FFmpeg"
    : videos.length === 0
      ? "请先添加视频"
      : enqueuePlan.batches.length === 0
        ? (() => {
            const base =
              "请先分析字幕或添加字幕行/区域框（或为所有视频开启 PGS 直出）";
            return enqueuePlan.skipped.length > 0
              ? `${base}；已跳过：${skippedSummary(enqueuePlan.skipped)}`
              : base;
          })()
        : undefined;

  const pricing = resolvePricing(settings);
  const episodeEstimate = video
    ? estimateEpisodeCost(
        video.duration_ms,
        settings.run.fps,
        settings.run.batch_size,
        dualRoi,
        pricing,
        validRegions.length,
      )
    : undefined;

  // 预估成本只在按 ROI 提取（非 PGS 直出）且已配置单价时展示。
  const estimateCost = pgsSubtitleIndex === undefined ? episodeEstimate?.cost : undefined;
  const estimateLabel =
    video && episodeEstimate && estimateCost !== undefined
      ? `本集预计约 ${episodeEstimate.batches} 批 · 约 ${formatMoney(estimateCost, pricing.currency)}`
      : undefined;
  const missingPriceNote = missingPriceHint(episodeEstimate?.missingPriceSide);
  const priceSummary =
    pricing.input !== undefined || pricing.output !== undefined
      ? [
          pricing.input !== undefined
            ? `输入 ${formatMoney(pricing.input, pricing.currency)}/M`
            : "未配置输入单价，按 0 计",
          pricing.output !== undefined
            ? `输出 ${formatMoney(pricing.output, pricing.currency)}/M`
            : "未配置输出单价，按 0 计",
        ].join(" · ")
      : pricing.combined !== undefined
        ? `综合 ${formatMoney(pricing.combined, pricing.currency)}/M`
        : "未配置单价";
  const regionSummary =
    validRegions.length === 2
      ? "双框区（两套识别）"
      : validRegions.length > 2
        ? `${validRegions.length} 框区（${validRegions.length} 套识别）`
        : "单框区";
  const estimateDetail =
    estimateLabel && video
      ? `按 ${formatDuration(video.duration_ms)}、${settings.run.fps} fps 采样、每批 ${
          settings.run.batch_size
        } 行、${regionSummary}与当前单价估算（${priceSummary}${
          missingPriceNote && pricing.input === undefined && pricing.output === undefined
            ? ` · ${missingPriceNote}`
            : ""
        }），实际以任务统计为准`
      : undefined;

  // 画面字幕对照：仅按当前播放头命中的全部字幕（可多条）展示；
  // 不叠加时间区间外的历史选中字幕，避免暂停态拖到其他时刻后串台。
  const comparisonCues = useMemo(
    () => findActiveCues(proofCues, timeMs),
    [proofCues, timeMs],
  );
  const comparisonCue = comparisonCues[0];
  // 画面字幕对照：只要当前预览视频已有对应字幕即可叠加。
  // 优先使用字幕文档记录的绑定视频；旧文档/先导入字幕后导入视频时，
  // 再按任务关系推断：能匹配当前视频的任务即可用，完全不属于任何任务的
  // 手动导入字幕也视为属于当前视频。
  const comparisonAvailable = useMemo(() => {
    if (proofCues.length === 0 || !video) return false;
    if (proofVideoPath !== undefined) return proofVideoPath === video.path;
    const matchingTask = queueTasks.some(
      (task) => task.path === video.path && task.srt_path === proofFilePath,
    );
    if (matchingTask) return true;
    const belongsToOtherTask = queueTasks.some(
      (task) => task.srt_path === proofFilePath && task.path !== video.path,
    );
    return !belongsToOtherTask;
  }, [proofCues.length, proofVideoPath, video, proofFilePath, queueTasks]);
  const comparisonText =
    comparisonAvailable && comparisonCue ? stripAssTags(comparisonCue.text) : "";

  // 分析/探测请求在切视频与卸载时立即失效，避免跨视频锁按钮与过期响应。
  // 订阅 store 同步感知路径切换，覆盖同一批次内 A→B→A 合并为一次提交的情况。
  useEffect(() => {
    const invalidate = () => {
      anchorAnalyzeSeqRef.current += 1;
      anchorProbeSeqRef.current += 1;
      frameDetectSeqRef.current += 1;
      if (anchorProbeTimerRef.current !== undefined) {
        window.clearTimeout(anchorProbeTimerRef.current);
        anchorProbeTimerRef.current = undefined;
      }
      if (frameDetectTimerRef.current !== undefined) {
        window.clearTimeout(frameDetectTimerRef.current);
        frameDetectTimerRef.current = undefined;
      }
      lastAnchorProbeKeyRef.current = undefined;
      lastAnchorProbeSeqRef.current = undefined;
      lastFrameDetectKeyRef.current = undefined;
      setAnalyzingAnchors(false);
      setProbingAnchors(false);
    };
    let lastPath = useProject.getState().video?.path;
    const unsubscribe = useProject.subscribe((state) => {
      const nextPath = state.video?.path;
      if (nextPath === lastPath) return;
      lastPath = nextPath;
      invalidate();
    });
    return () => {
      unsubscribe();
      invalidate();
    };
  }, []);

  const handleProbeFrameAnchors = useCallback(
    async (options?: { silent?: boolean; anchorsOverride?: SubtitleAnchorLineDto[] }) => {
      const current = useProject.getState();
      const targetPath = current.video?.path;
      if (!targetPath) return;
      const targetAnchors =
        options?.anchorsOverride ?? anchorLinesFromRegions(current.regions);
      if (targetAnchors.length === 0) return;
      const expectedGen = current.anchorProbeGeneration;
      const expectedFrameEpoch = current.playbackFrameEpoch;
      const targetTimeMs = Math.round(current.timeMs);
      // 同一份设置快照同时生成请求参数、去重 key 与响应校验快照。
      const latestRun = useSettings.getState().settings.run;
      const expand = probeExpandSnapshot(latestRun);
      const anchorsKey = anchorsProbeSignature(targetAnchors, expand);
      const probeKey = anchorProbeKey(
        targetPath,
        targetTimeMs,
        expectedGen,
        expectedFrameEpoch,
        expand,
        anchorsKey,
      );
      const seq = anchorProbeSeqRef.current + 1;
      anchorProbeSeqRef.current = seq;
      lastAnchorProbeKeyRef.current = probeKey;
      lastAnchorProbeSeqRef.current = seq;
      // 仅撤销仍由当前请求持有的去重记录，避免清掉更新请求的记录。
      const releaseOwnProbeKey = () => {
        if (
          lastAnchorProbeKeyRef.current === probeKey &&
          lastAnchorProbeSeqRef.current === seq
        ) {
          lastAnchorProbeKeyRef.current = undefined;
          lastAnchorProbeSeqRef.current = undefined;
        }
      };
      const matchesCurrentAnchors = (
        state: ReturnType<typeof useProject.getState>,
        expandSnap: ProbeExpandSnapshot,
      ) =>
        anchorsProbeSignature(
          anchorLinesFromRegions(state.regions),
          expandSnap,
        ) === anchorsKey;
      setProbingAnchors(true);
      try {
        const result = await probeFrameAnchors({
          path: targetPath,
          time_ms: targetTimeMs,
          anchors: probeAnchorsWithSettings(targetAnchors, expand),
        });
        const latest = useProject.getState();
        const currentExpand = probeExpandSnapshot(
          useSettings.getState().settings.run,
        );
        if (
          anchorProbeSeqRef.current !== seq ||
          latest.video?.path !== targetPath ||
          Math.round(latest.timeMs) !== targetTimeMs ||
          latest.isPlaying ||
          latest.anchorProbeGeneration !== expectedGen ||
          latest.playbackFrameEpoch !== expectedFrameEpoch ||
          !expandSnapshotsEqual(expand, currentExpand) ||
          !matchesCurrentAnchors(latest, currentExpand)
        ) {
          releaseOwnProbeKey();
          return;
        }
        setFrameAnchorProbes(result.items, expectedGen);
      } catch (err) {
        const latest = useProject.getState();
        const currentExpand = probeExpandSnapshot(
          useSettings.getState().settings.run,
        );
        if (
          anchorProbeSeqRef.current !== seq ||
          latest.video?.path !== targetPath ||
          Math.round(latest.timeMs) !== targetTimeMs ||
          latest.isPlaying ||
          latest.anchorProbeGeneration !== expectedGen ||
          latest.playbackFrameEpoch !== expectedFrameEpoch ||
          !expandSnapshotsEqual(expand, currentExpand) ||
          !matchesCurrentAnchors(latest, currentExpand)
        ) {
          releaseOwnProbeKey();
          return;
        }
        const e = err as { message?: string; hint?: string };
        const detail = e?.hint
          ? `${e.message ?? "探测当前帧失败"}（${e.hint}）`
          : String(e?.message ?? err);
        if (!options?.silent) toast.error("探测当前帧失败", detail);
      } finally {
        if (anchorProbeSeqRef.current === seq) setProbingAnchors(false);
      }
    },
    [setFrameAnchorProbes],
  );

  const handleAnalyzeAnchors = useCallback(async () => {
    if (analyzingAnchors) return;
    const targetPath = useProject.getState().video?.path;
    if (!targetPath) return;
    const latestRun = useSettings.getState().settings.run;
    const mode = latestRun.mode;
    // 复用 settings.ts 的 VAD 校验规则，但只校验本请求透传的 5 项参数：
    // 合成合法的非 VAD 字段并固定 enabled=true，避免无关草稿或 vad.enabled 阻断分析。
    const vadCheck = validateRun({
      ...latestRun,
      fps: 1,
      batch_size: 4,
      iou_threshold: 0.5,
      mad_threshold: 0,
      stitch_width: 512,
      pixel_diff_thresh: 0,
      min_duration_ms: 0,
      end_time_mode: "next_frame",
      min_gap_ms: 0,
      anchor_expand_x: 0,
      anchor_expand_y: 0,
      vad: {
        ...latestRun.vad,
        enabled: true,
      },
    });
    const vadError = vadCheck.vad;
    if (vadError) {
      toast.info("VAD 参数不合法，已使用默认 VAD 参数", vadError);
    }
    const vad = latestRun.vad;
    const vadPayload = vadError
      ? undefined
      : {
          threshold: vad.threshold,
          hysteresis: vad.hysteresis,
          min_speech_ms: vad.min_speech_ms,
          min_silence_ms: vad.min_silence_ms,
          pad_ms: vad.pad_ms,
        };
    const seq = anchorAnalyzeSeqRef.current + 1;
    anchorAnalyzeSeqRef.current = seq;
    setAnalyzingAnchors(true);
    try {
      const result = await analyzeSubtitleAnchors({
        path: targetPath,
        mode,
        use_vad: true,
        ...(vadPayload ? { vad: vadPayload } : {}),
      });
      if (
        anchorAnalyzeSeqRef.current !== seq ||
        useProject.getState().video?.path !== targetPath
      ) {
        return;
      }
      let normalizedLines: SubtitleAnchorLineDto[] = [];
      let shouldProbeCurrentFrame = false;
      let localTruncatedCount = 0;
      if (result.lines.length > 0) {
        // 保留既有自由框区域并优先占位，仅用剩余槽位接纳新锚点行。
        // 先剔除不合法的安全宽带，避免整条锚点因非法嵌套 ROI 被丢弃。
        const candidateAnchors = result.lines.map(anchorForRegion);
        const beforeReplace = useProject.getState();
        const existingBoxes = beforeReplace.regions.filter(
          (region) => getRegionKind(region) === "box" && hasRoi(region.roi),
        );
        const legalAnchorCount = candidateAnchors.filter(isValidRegionAnchor).length;
        const remainingSlots = Math.max(0, MAX_REGIONS - existingBoxes.length);
        localTruncatedCount = Math.max(0, legalAnchorCount - remainingSlots);
        replaceAnchorRegions(candidateAnchors, {
          preserveBoxRegions: true,
          preferExistingBoxes: true,
          videoPath: targetPath,
        });
        if (legalAnchorCount > 0 && remainingSlots === 0) {
          toast.info("区域数已达上限（6 个），未写入新字幕行");
          return;
        }
        const latest = useProject.getState();
        normalizedLines = anchorLinesFromRegions(latest.regions);
        if (normalizedLines.length > 0) {
          const firstAnchorRegion = latest.regions.find(
            (region) => isAnchorRegion(region) && isValidRegionAnchor(region.anchor),
          );
          if (firstAnchorRegion) selectRegion(firstAnchorRegion.id);
          shouldProbeCurrentFrame = true;
        }
      }
      const rep = result.representative_time_ms;
      const targetMs =
        typeof rep === "number" && Number.isFinite(rep) && rep >= 0 ? rep : undefined;
      const afterAnalyze = useProject.getState();
      if (
        targetMs !== undefined &&
        Math.round(targetMs) !== Math.round(afterAnalyze.timeMs)
      ) {
        // 跳转到代表帧，由切帧 effect 接管锚点探测，避免在旧黑帧白跑一次。
        void afterAnalyze.seek(targetMs);
      } else if (shouldProbeCurrentFrame) {
        void handleProbeFrameAnchors({
          silent: true,
          anchorsOverride: normalizedLines,
        });
      }
      if (normalizedLines.length === 0) {
        toast.info(
          "分析字幕行未检测到字幕行",
          result.fallback_hint ?? "请点击「添加字幕行」手动放置工字锚点",
        );
      } else {
        const summary = `分析字幕行完成：${normalizedLines.length} 行`;
        const extras: string[] = [];
        if (result.fallback_hint) extras.push(result.fallback_hint);
        if (result.used_vad_guidance) extras.push("已使用 VAD 引导");
        if (result.truncated_line_count > 0) {
          extras.push(`超出上限已截断 ${result.truncated_line_count} 条`);
        }
        if (localTruncatedCount > 0) {
          extras.push(`本地截断 ${localTruncatedCount} 条`);
        }
        if (
          result.fallback_hint ||
          result.truncated_line_count > 0 ||
          localTruncatedCount > 0
        ) {
          toast.info(summary, extras.join(" · "));
        } else {
          toast.success(
            summary,
            result.used_vad_guidance ? "已使用 VAD 引导" : undefined,
          );
        }
      }
    } catch (err) {
      if (
        anchorAnalyzeSeqRef.current !== seq ||
        useProject.getState().video?.path !== targetPath
      ) {
        return;
      }
      const e = err as { message?: string; hint?: string };
      const detail = e?.hint
        ? `${e.message ?? "分析字幕行失败"}（${e.hint}）`
        : String(e?.message ?? err);
      toast.error("分析字幕行失败", detail);
    } finally {
      if (anchorAnalyzeSeqRef.current === seq) setAnalyzingAnchors(false);
    }
  }, [
    analyzingAnchors,
    handleProbeFrameAnchors,
    replaceAnchorRegions,
    selectRegion,
  ]);

  const resolveAnchorRegion = useCallback(
    (anchorId: number, context?: AnchorDragContext) => {
      const current = useProject.getState();
      const currentPath = current.video?.path;
      if (!currentPath) return undefined;
      if (context) {
        if (
          context.sessionKey !== `${currentPath}\u0000${current.videoActivationId}`
        ) {
          return undefined;
        }
        if (
          context.regionId === undefined ||
          context.instanceStamp === undefined
        ) {
          return undefined;
        }
        const region = current.regions.find(
          (item) => item.id === context.regionId,
        );
        if (
          !region ||
          !isAnchorRegion(region) ||
          !isValidRegionAnchor(region.anchor) ||
          region.anchor.id !== anchorId
        ) {
          return undefined;
        }
        const stamp = regionInstanceStampsRef.current.get(
          `${currentPath}\u0000${region.id}`,
        );
        if (stamp === undefined || stamp !== context.instanceStamp) {
          return undefined;
        }
        return region;
      }
      return current.regions.find(
        (item) =>
          isAnchorRegion(item) &&
          isValidRegionAnchor(item.anchor) &&
          item.anchor.id === anchorId,
      );
    },
    [],
  );

  const handleUpdateAnchor = useCallback(
    (
      anchorId: number,
      patch: Partial<Omit<SubtitleAnchorLineDto, "id">>,
      context?: AnchorDragContext,
    ) => {
      const region = resolveAnchorRegion(anchorId, context);
      if (!region) return;
      updateAnchorRegion(region.id, patch);
    },
    [resolveAnchorRegion, updateAnchorRegion],
  );

  const handleCommitAnchor = useCallback(
    (anchorId: number, context?: AnchorDragContext) => {
      const target = resolveAnchorRegion(anchorId, context);
      if (!target) return;
      if (anchorProbeTimerRef.current !== undefined) {
        window.clearTimeout(anchorProbeTimerRef.current);
        anchorProbeTimerRef.current = undefined;
      }
      const current = useProject.getState();
      const currentPath = current.video?.path;
      if (!currentPath) return;
      const currentAnchors = anchorLinesFromRegions(current.regions);
      if (currentAnchors.length === 0) return;
      const expand = probeExpandSnapshot(useSettings.getState().settings.run);
      const key = anchorProbeKey(
        currentPath,
        current.timeMs,
        current.anchorProbeGeneration,
        current.playbackFrameEpoch,
        expand,
        anchorsProbeSignature(currentAnchors, expand),
      );
      // 拖拽停顿已由防抖探测过同一状态（含有效拓展系数）时，松手不再重复发送。
      if (lastAnchorProbeKeyRef.current === key) return;
      void handleProbeFrameAnchors({
        silent: true,
        anchorsOverride: currentAnchors,
      });
    },
    [handleProbeFrameAnchors, resolveAnchorRegion],
  );

  // 混合模式存在有效锚点行：切帧/切视频/锚点变化后 200ms 防抖静默探测当前帧。
  useEffect(() => {
    if (
      !video?.path ||
      effectiveAnchorLines.length === 0 ||
      analyzingAnchors ||
      isPlaying
    ) {
      return;
    }
    const anchorsKey = anchorsProbeSignature(effectiveAnchorLines, probeExpand);
    const key = anchorProbeKey(
      video.path,
      timeMs,
      anchorProbeGeneration,
      playbackFrameEpoch,
      probeExpand,
      anchorsKey,
    );
    if (lastAnchorProbeKeyRef.current === key) return;
    if (anchorProbeTimerRef.current !== undefined) {
      window.clearTimeout(anchorProbeTimerRef.current);
    }
    anchorProbeTimerRef.current = window.setTimeout(() => {
      anchorProbeTimerRef.current = undefined;
      const current = useProject.getState();
      if (!current.video?.path) return;
      const currentAnchors = anchorLinesFromRegions(current.regions);
      if (currentAnchors.length === 0) return;
      const currentExpand = probeExpandSnapshot(
        useSettings.getState().settings.run,
      );
      const currentKey = anchorProbeKey(
        current.video.path,
        current.timeMs,
        current.anchorProbeGeneration,
        current.playbackFrameEpoch,
        currentExpand,
        anchorsProbeSignature(currentAnchors, currentExpand),
      );
      if (lastAnchorProbeKeyRef.current === currentKey) return;
      void handleProbeFrameAnchors({ silent: true });
    }, 200);
    return () => {
      if (anchorProbeTimerRef.current !== undefined) {
        window.clearTimeout(anchorProbeTimerRef.current);
        anchorProbeTimerRef.current = undefined;
      }
    };
  }, [
    video?.path,
    timeMs,
    anchorProbeGeneration,
    playbackFrameEpoch,
    effectiveAnchorLines,
    probeExpand,
    analyzingAnchors,
    isPlaying,
    handleProbeFrameAnchors,
  ]);

  // 混合模式无有效区域：切帧/切视频后 200ms 防抖静默探测当前帧紧贴行框。
  // 添加任意字幕行或区域框后立即清空/停止。
  useEffect(() => {
    const active =
      Boolean(video?.path) &&
      pgsSubtitleIndex === undefined &&
      !hideDetections &&
      !analyzingAnchors &&
      !isPlaying &&
      validRegions.length === 0;
    if (!active || !video?.path) {
      if (frameDetectTimerRef.current !== undefined) {
        window.clearTimeout(frameDetectTimerRef.current);
        frameDetectTimerRef.current = undefined;
      }
      frameDetectSeqRef.current += 1;
      lastFrameDetectKeyRef.current = undefined;
      if (useProject.getState().frameDetectedBoxes.length > 0) {
        setFrameDetectedBoxes([]);
      }
      return;
    }
    const path = video.path;
    const targetTimeMs = Math.round(timeMs);
    const mode = settings.run.mode;
    const expectedGen = frameDetectionGeneration;
    const key = `${path}|${targetTimeMs}|${mode}|${expectedGen}`;
    if (lastFrameDetectKeyRef.current === key) return;
    // 进入新的防抖周期前立即清空上一帧白框，避免 200ms 窗口内残留错帧框。
    if (useProject.getState().frameDetectedBoxes.length > 0) {
      setFrameDetectedBoxes([]);
    }
    if (frameDetectTimerRef.current !== undefined) {
      window.clearTimeout(frameDetectTimerRef.current);
    }
    frameDetectTimerRef.current = window.setTimeout(() => {
      frameDetectTimerRef.current = undefined;
      const isCurrent = () => {
        const latest = useProject.getState();
        return (
          latest.video?.path === path &&
          latest.frameDetectionGeneration === expectedGen &&
          Math.round(latest.timeMs) === targetTimeMs &&
          !latest.isPlaying &&
          !latest.hideDetections &&
          useSettings.getState().settings.run.mode === mode &&
          pgsSubtitleIndexRef.current === undefined &&
          latest.regions.filter((region) => isEffectiveRegion(region)).length === 0
        );
      };
      if (!isCurrent()) return;
      if (lastFrameDetectKeyRef.current === key) return;
      const seq = frameDetectSeqRef.current + 1;
      frameDetectSeqRef.current = seq;
      lastFrameDetectKeyRef.current = key;
      void (async () => {
        try {
          const result = await detectFrameRois({
            path,
            time_ms: targetTimeMs,
            mode,
          });
          if (!isCurrent() || frameDetectSeqRef.current !== seq) return;
          setFrameDetectedBoxes(result.line_boxes ?? []);
        } catch {
          if (frameDetectSeqRef.current === seq && lastFrameDetectKeyRef.current === key) {
            lastFrameDetectKeyRef.current = undefined;
          }
          if (isCurrent() && frameDetectSeqRef.current === seq) {
            if (useProject.getState().frameDetectedBoxes.length > 0) {
              setFrameDetectedBoxes([]);
            }
          }
        }
      })();
    }, 200);
    return () => {
      if (frameDetectTimerRef.current !== undefined) {
        window.clearTimeout(frameDetectTimerRef.current);
        frameDetectTimerRef.current = undefined;
      }
    };
  }, [
    video?.path,
    pgsSubtitleIndex,
    hideDetections,
    analyzingAnchors,
    isPlaying,
    validRegions.length,
    timeMs,
    frameDetectionGeneration,
    settings.run.mode,
    setFrameDetectedBoxes,
  ]);

  const start = useCallback(async () => {
    if (startingRef.current || starting || busy || useQueue.getState().busy) return;
    const project = useProject.getState();
    const plan = buildEnqueuePlan({
      videos,
      pgsTracks,
      currentPath: project.video?.path,
      regions: project.regions,
      defaultRegions: project.defaultRegions,
      regionsByVideo: project.regionsByVideo,
    });
    if (!ffmpegReady || videos.length === 0 || plan.batches.length === 0) {
      toast.error("还缺少开始条件", startHint);
      return;
    }
    const missing = firstMissingApiField(settings.api);
    if (missing) {
      setFocusField(missing);
      setSettingsOpen(true);
      toast.error("API 配置不完整", "请补全 Base URL、模型名与 API Key");
      return;
    }
    const runErrors = validateRun(settings.run);
    if (Object.keys(runErrors).length > 0) {
      setSettingsOpen(true);
      toast.error("高级参数不合法", Object.values(runErrors).join("；"));
      return;
    }
    startingRef.current = true;
    setStarting(true);
    try {
      // 确保 300ms 防抖内的最新设置已落盘，后端流水线读取到的是新值。
      await flushSave();
      if (plan.skipped.length > 0) {
        toast.info(
          `已跳过 ${plan.skipped.length} 个未配置有效区域的视频`,
          plan.skipped
            .map((item) => `${baseName(item.path)}：${item.reason}`)
            .join("\n"),
        );
      }
      let failed = false;
      for (const { pgsIndex, paths, regions: batchRegions } of plan.batches) {
        const isPgs = pgsIndex !== undefined;
        const primary = batchRegions?.[0];
        const secondary = batchRegions?.[1];
        await startQueue(
          paths,
          isPgs ? undefined : (primary?.roi ?? roi),
          settings.run,
          settings.export,
          {
            pgsSubtitleIndex: pgsIndex,
            primaryAlignment: primary?.alignment ?? primaryAlignment,
            secondaryAlignment: secondary?.alignment ?? secondaryAlignment,
            primaryWrap: primary?.wrap ?? primaryWrap,
            secondaryWrap: secondary ? (secondary.wrap ?? secondaryWrap) : undefined,
            secondaryRoi: secondary?.roi,
            regions: isPgs ? undefined : batchRegions,
          },
        );
        if (useQueue.getState().error) {
          failed = true;
          break;
        }
      }
      if (failed) toast.error("开始提取失败", useQueue.getState().error);
      else toast.success(`已加入队列：${plan.enqueueCount} 个视频`);
    } finally {
      startingRef.current = false;
      setStarting(false);
    }
  }, [
    busy,
    ffmpegReady,
    flushSave,
    pgsTracks,
    primaryAlignment,
    primaryWrap,
    roi,
    secondaryAlignment,
    secondaryRoi,
    secondaryWrap,
    settings.api,
    settings.export,
    settings.run,
    startHint,
    startQueue,
    starting,
    videos,
  ]);

  const selectTask = useCallback(
    async (task: TaskDto) => {
      const seq = ++selectTaskSeqRef.current;
      selectTaskPathSeqRef.current[task.path] = seq;
      const initial = useProject.getState();
      const existing = initial.videos.find((v) => v.path === task.path);
      let activated = false;
      let selfActivating = false;
      let ownActivationId: number | undefined;
      let externalActivationObserved = false;
      let externalActivatedTargetPath = false;
      let lastActivationId = initial.videoActivationId;
      let lastPath = initial.video?.path;

      const activateTargetVideo = async () => {
        activated = true;
        selfActivating = true;
        let promise: Promise<void>;
        try {
          promise = selectVideo(task.path);
        } finally {
          selfActivating = false;
        }
        await promise;
      };

      // 导入/切视频期间追踪非本任务发起的激活（含同路径外部重选与跨路径切换）。
      const unsubscribe = useProject.subscribe((state) => {
        const activationChanged =
          state.videoActivationId !== lastActivationId ||
          state.video?.path !== lastPath;
        if (!activationChanged) return;
        lastActivationId = state.videoActivationId;
        lastPath = state.video?.path;
        if (selfActivating && state.video?.path === task.path) {
          selfActivating = false;
          ownActivationId = state.videoActivationId;
          return;
        }
        externalActivationObserved = true;
        if (state.video?.path === task.path) {
          externalActivatedTargetPath = true;
        }
      });

      try {
        if (existing) {
          await activateTargetVideo();
        } else {
          const result = await addVideos([task.path], { activate: false });
          if (result.failed.length > 0) {
            toast.error("无法打开任务视频", result.failed[0].message);
            return;
          }
          if (selectTaskPathSeqRef.current[task.path] !== seq) return;
          if (!useProject.getState().videos.some((v) => v.path === task.path)) {
            return;
          }
          const canActivate =
            seq === selectTaskSeqRef.current &&
            !externalActivationObserved &&
            !externalActivatedTargetPath;
          if (canActivate && !activated) {
            await activateTargetVideo();
          }
        }

        // 同路径后续任务点击或外部激活已接管该路径：旧任务不得再改写区域或激活状态。
        if (selectTaskPathSeqRef.current[task.path] !== seq) return;
        if (externalActivatedTargetPath) return;
        if (!useProject.getState().videos.some((v) => v.path === task.path)) {
          return;
        }
        if (task.pgs_subtitle_index !== undefined) return;

        const latest = useProject.getState();
        const ownsActive =
          seq === selectTaskSeqRef.current &&
          !externalActivationObserved &&
          ownActivationId !== undefined &&
          latest.videoActivationId === ownActivationId &&
          latest.video?.path === task.path;

        let migration: MigrateLegacySelectionInput | undefined;
        if (task.regions && task.regions.length > 0) {
          migration = { regions: task.regions as SubtitleRegion[] };
        } else if (task.roi) {
          const legacy = regionsFromLegacy({
            roi: task.roi,
            dualRoi: Boolean(task.secondary_roi),
            secondaryRoi: task.secondary_roi,
            primaryAlignment: task.primary_alignment,
            secondaryAlignment: task.secondary_alignment,
            primaryWrap: task.primary_wrap,
            secondaryWrap: task.secondary_wrap,
            styleRule: task.style_rule,
          });
          if (legacy.length > 0) {
            migration = { selectionMode: "box", regions: legacy };
          }
        }
        if (migration) {
          if (ownsActive) {
            migrateLegacySelection(migration, task.path);
          } else if (latest.video?.path !== task.path) {
            migrateLegacySelection(migration, task.path, { silent: true });
          }
        }
      } finally {
        unsubscribe();
      }
    },
    [addVideos, migrateLegacySelection, selectVideo],
  );

  const loadProofreadTask = useCallback(
    async (task: TaskDto) => {
      const ok = await loadProofDocument(task, true);
      if (ok) toast.success("已载入字幕", task.name);
    },
    [loadProofDocument],
  );

  const openProofread = useCallback(
    async (task: TaskDto) => {
      if (!task.srt_path) {
        toast.error("该任务还没有导出的字幕");
        return;
      }
      const proof = useProof.getState();
      if (proof.filePath === task.srt_path) {
        setView("proof");
        return;
      }
      if (proof.dirty) {
        setPendingProofOpenView(true);
        setPendingProofTask(task);
        return;
      }
      await loadProofreadTask(task);
    },
    [loadProofreadTask],
  );

  /** 任务卡片「对照」：载入右侧识别结果 Tab，留在当前视图同屏跳帧对照。 */
  const compareTask = useCallback(
    async (task: TaskDto) => {
      if (!task.srt_path) {
        toast.error("该任务还没有导出的字幕");
        return;
      }
      const proof = useProof.getState();
      if (proof.dirty && proof.filePath !== task.srt_path) {
        setPendingProofOpenView(false);
        setPendingProofTask(task);
        return;
      }
      await loadComparisonTask(task);
    },
    [loadComparisonTask],
  );

  const seekSeqRef = useRef(0);

  /** 点击识别结果行：必要时切到对应视频，再按「起点 + 最多 300ms 中点」跳帧。 */
  const seekToCue = useCallback(
    async (cue: SubtitleCueDto) => {
      const seq = ++seekSeqRef.current;
      const { docGen: capturedDocGen, filePath: capturedFilePath } = useProof.getState();
      try {
        const task = useQueue
          .getState()
          .tasks.find((item) => item.srt_path === capturedFilePath);
        let switchingVideo = false;
        if (task) {
          const current = useProject.getState().video;
          if (current?.path !== task.path) {
            switchingVideo = true;
            await selectVideo(task.path);
          }
        }
        const latestProof = useProof.getState();
        // 切换视频期间若字幕文档已切换或有更新的跳帧请求，不再误跳帧。
        if (
          seekSeqRef.current !== seq ||
          latestProof.docGen !== capturedDocGen ||
          latestProof.filePath !== capturedFilePath
        ) {
          return;
        }
        const targetMs = cueSeekTargetMs(cue);
        if (!switchingVideo && useProject.getState().isPlaying) {
          handleTimelineSeek(targetMs);
          return;
        }
        await seek(targetMs);
      } catch (err) {
        const latestProof = useProof.getState();
        if (
          seekSeqRef.current !== seq ||
          latestProof.docGen !== capturedDocGen ||
          latestProof.filePath !== capturedFilePath
        ) {
          return;
        }
        const e = err as { message?: string; hint?: string };
        const detail = e?.hint
          ? `${e.message ?? "无法读取对应视频"}（${e.hint}）`
          : String(e?.message ?? err);
        toast.error("跳帧失败", detail);
      }
    },
    [seek, selectVideo, handleTimelineSeek],
  );

  const confirmProofSaveAndSwitch = useCallback(async () => {
    const target = pendingProofTask;
    if (!target) return;
    const ok = await saveProofWithGuard();
    if (!ok) return;
    setPendingProofTask(null);
    if (pendingProofOpenView) await loadProofreadTask(target);
    else await loadProofDocument(target, false);
  }, [loadProofDocument, loadProofreadTask, pendingProofOpenView, pendingProofTask]);

  const confirmProofDiscardAndSwitch = useCallback(async () => {
    const target = pendingProofTask;
    setPendingProofTask(null);
    if (target) {
      if (pendingProofOpenView) await loadProofreadTask(target);
      else await loadProofDocument(target, false);
    }
  }, [loadProofDocument, loadProofreadTask, pendingProofOpenView, pendingProofTask]);

  const forceCloseWindow = useCallback(async () => {
    allowWindowCloseRef.current = true;
    setPendingWindowClose(false);
    if (!isTauriRuntime()) return;
    const win = getCurrentWindow();
    try {
      await win.close();
    } catch {
      try {
        await win.destroy();
      } catch {
        allowWindowCloseRef.current = false;
      }
    }
  }, []);

  const confirmWindowSaveAndClose = useCallback(async () => {
    const ok = await saveProofWithGuard();
    if (!ok) return;
    await forceCloseWindow();
  }, [forceCloseWindow]);

  const confirmWindowDiscardAndClose = useCallback(async () => {
    await forceCloseWindow();
  }, [forceCloseWindow]);

  // 全局 Space 播放/暂停；输入控件、按钮与弹窗内保留原生行为。
  useEffect(() => {
    if (view === "proof") return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.repeat) return;
      if (event.ctrlKey || event.metaKey || event.altKey) return;
      if (event.key !== " " && event.key !== "Spacebar" && event.code !== "Space") return;
      if (
        settingsOpen ||
        logsOpen ||
        pendingProofTask !== null ||
        pendingWindowClose ||
        hasOpenModal()
      ) {
        return;
      }
      const target = event.target;
      if (
        target instanceof HTMLElement &&
        (target.tagName === "BUTTON" ||
          target.tagName === "A" ||
          isEditableTarget(target))
      ) {
        return;
      }
      const state = useProject.getState();
      if (!state.video || state.playbackLoading) return;
      event.preventDefault();
      void handleTogglePlay();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [
    view,
    settingsOpen,
    logsOpen,
    pendingProofTask,
    pendingWindowClose,
    handleTogglePlay,
  ]);

  useHotkeys({
    onOpenFiles: () => void browseVideos(),
    onOpenSettings: () => {
      setFocusField(undefined);
      setSettingsSection(undefined);
      setSettingsOpen(true);
    },
    onOpenLogs: () => setLogsOpen(true),
    onStart: () => void start(),
    onViewExtract: () => setView("extract"),
    onViewProof: () => setView("proof"),
    modalOpen: settingsOpen || logsOpen || pendingProofTask !== null || pendingWindowClose,
    onEscape: () => {
      if (logsOpen) setLogsOpen(false);
      else if (settingsOpen) {
        // Esc 直接关抽屉时也要先 flush，不能静默丢弃 300ms 内的修改。
        void flushSave().finally(() => {
          setSettingsOpen(false);
          setSettingsSection(undefined);
        });
      }
    },
  });

  return (
    <div className={styles.app}>
      <TopBar
        appearance={settings.appearance}
        onCycleAppearance={cycleAppearance}
        onAdd={() => void browseVideos()}
        addDisabled={!ffmpegReady || importing}
        addHint={!ffmpegReady ? "请先安装或指定 FFmpeg" : "导入视频 · Ctrl/⌘ + O"}
        onOpenLogs={() => setLogsOpen(true)}
        onOpenSettings={() => {
          setFocusField(undefined);
          setSettingsSection(undefined);
          setSettingsOpen(true);
        }}
        onStart={() => void start()}
        canStart={
          ffmpegReady &&
          videos.length > 0 &&
          enqueuePlan.batches.length > 0 &&
          !starting &&
          !busy
        }
        startHint={startHint}
        starting={starting}
        selected={video}
        environmentReady={ffmpeg?.ok}
        environmentLabel={
          ffmpegReady
            ? `环境/硬件检测：FFmpeg ${ffmpeg?.version ?? "已就绪"} · 点击重新检测`
            : "环境/硬件检测：未检测到 FFmpeg · 点击重试"
        }
        environmentBusy={detecting}
        onCheckEnvironment={() => void checkEnvironment()}
        costLabel={estimateLabel}
        costDetail={estimateDetail}
        mcpStatus={mcpStatus}
        onOpenMcpSettings={() => {
          setFocusField(undefined);
          setSettingsSection("mcp");
          setSettingsOpen(true);
        }}
        view={view}
        onViewChange={setView}
      />

      <SettingsLoadBanner />
      <FfmpegBanner />

      <div className={styles.panes}>
        <div className={styles.pane} data-active={view === "extract" || undefined}>
          <div className={styles.body}>
            <main className={styles.workspace}>
              {video ? (
                <>
                  <SubtitleStreamsBanner
                    video={video}
                    pgsSubtitleIndex={pgsSubtitleIndex}
                    onPgsSubtitleIndexChange={updatePgsSubtitleIndex}
                    ffmpegPath={settings.ffmpeg_path}
                    ffprobePath={settings.ffprobe_path}
                  />
                  {pgsSubtitleIndex === undefined && (
                    <UnifiedRegionBar
                      regions={regions}
                      selectedRegionId={selectedRegion?.id}
                      videoWidth={video.width}
                      videoHeight={video.height}
                      videoPath={video.path}
                      previewTimeSec={Math.round(timeMs) / 1000}
                      showAuxiliaryBoxes={showAuxiliaryBoxes}
                      hiddenRegionIds={hiddenRegionIds}
                      hideAllRegionOverlays={hideAllRegionOverlays}
                      analyzing={analyzingAnchors}
                      probeRoisById={probeRoisById}
                      hideDetections={hideDetections}
                      videoCount={videos.length}
                      onAnalyzeSubtitles={() => void handleAnalyzeAnchors()}
                      onAddAnchorRegion={() => {
                        addAnchorRegion();
                      }}
                      onAddBoxRegion={() => {
                        addBoxRegion();
                      }}
                      onToggleAuxiliaryBoxes={setShowAuxiliaryBoxes}
                      onSelectRegion={selectRegion}
                      onRemoveRegion={removeRegion}
                      onChangeLanguage={(id, language) =>
                        updateRegion(id, { language })
                      }
                      onChangeAlignment={(id, alignment) =>
                        updateRegion(id, { alignment })
                      }
                      onChangeWrap={(id, wrap) => updateRegion(id, { wrap })}
                      onUpdateAnchorRegion={updateAnchorRegion}
                      onUpdateRegionRoi={(id, nextRoi) =>
                        updateRegion(id, { roi: nextRoi })
                      }
                      onChangeStyleRule={(id, styleRule) =>
                        updateRegion(id, { styleRule })
                      }
                      preOcrFilterMode={settings.run.pre_ocr_filter?.mode}
                      onChangeRole={(id, role) => updateRegion(id, { role })}
                      onChangeName={(id, name) => updateRegion(id, { name })}
                      onCopyToAll={() => {
                        const state = useProject.getState();
                        const currentPath = state.video?.path;
                        if (!currentPath) return;
                        const targetPaths = state.videos
                          .map((item) => item.path)
                          .filter((path) => path !== currentPath);
                        if (targetPaths.length === 0) return;
                        const result = state.applyRegionsToVideos(targetPaths);
                        if (result.count > 0) {
                          const detail =
                            result.aspectWarnings.length > 0
                              ? `有 ${result.aspectWarnings.length} 个视频宽高比差异较大，请核对区域位置`
                              : undefined;
                          toast.success(
                            `已应用到 ${result.count} 个其他视频`,
                            detail,
                          );
                        }
                      }}
                      onClearRegions={resetRegions}
                      onToggleHideDetections={setHideDetections}
                      onToggleRegionHidden={toggleRegionHidden}
                      onToggleHideAllRegionOverlays={
                        toggleHideAllRegionOverlays
                      }
                    />
                  )}
                  <PreviewCanvas
                    preview={preview}
                    video={video}
                    loading={previewLoading}
                    error={previewError}
                    roi={roi}
                    onRoiChange={setRoi}
                    timeMs={timeMs}
                    dualRoi={dualRoi}
                    secondaryRoi={secondaryRoi}
                    onSecondaryRoiChange={setSecondaryRoi}
                    comparisonText={comparisonText}
                    comparisonVisible={comparisonAvailable && comparisonEnabled}
                    comparisonFontSize={previewComparisonFontSize}
                    activeCues={
                      comparisonAvailable && comparisonEnabled ? comparisonCues : undefined
                    }
                    regions={regions}
                    selectedRegionId={selectedRegion?.id}
                    onSelectRegion={selectRegion}
                    onRegionChange={(id, nextRoi) => updateRegion(id, { roi: nextRoi })}
                    unifiedSelection
                    showAuxiliaryBoxes={showAuxiliaryBoxes}
                    hiddenRegionIds={hiddenRegionIds}
                    hideAllRegionOverlays={hideAllRegionOverlays}
                    frameAnchorProbes={frameAnchorProbes}
                    hideAnchorDetections={hideDetections}
                    frameDetectedBoxes={frameDetectedBoxes}
                    hideDetections={hideDetections}
                    dragSessionKey={
                      video
                        ? `${video.path}\u0000${videoActivationId}`
                        : undefined
                    }
                    anchorInstanceStamps={currentVideoInstanceStamps}
                    onUpdateAnchorWithContext={handleUpdateAnchor}
                    onCommitAnchorWithContext={handleCommitAnchor}
                    onRetry={() => void retryPreview()}
                    videoRef={videoRef}
                    playbackUrl={playbackSession?.url ?? null}
                    isPlaying={isPlaying}
                    playbackLoading={playbackLoading}
                    onVideoTimeUpdate={handleVideoTimeUpdate}
                    onVideoEnded={handleVideoEnded}
                    onVideoError={handleVideoError}
                    onVideoLoadedMetadata={handleVideoLoadedMetadata}
                  />
                  <div className={styles.controls}>
                    <Timeline
                      timeMs={timeMs}
                      durationMs={video.duration_ms}
                      disabled={video.duration_ms <= 0}
                      onSeek={handleTimelineSeek}
                      isPlaying={isPlaying}
                      playbackLoading={playbackLoading}
                      playbackMode={playbackSession?.mode ?? null}
                      playbackRate={playbackRate}
                      volume={volume}
                      muted={muted}
                      onTogglePlay={() => void handleTogglePlay()}
                      onPlaybackRateChange={setPlaybackRate}
                      onVolumeChange={setVolume}
                      onToggleMute={() => setMuted(!useProject.getState().muted)}
                    />
                    <div className={styles.metaRow}>
                      <VideoInfoBar video={video} />
                    </div>
                    <PreviewOcrBar
                      path={video.path}
                      timeMs={timeMs}
                      roi={validRegions[0]?.roi ?? roi}
                      mode={settings.run.mode}
                      targetLanguage={settings.run.target_language}
                      hasRoi={roiReady}
                      api={settings.api}
                      stitchWidth={settings.run.stitch_width}
                      ffmpegPath={settings.ffmpeg_path}
                      ffprobePath={settings.ffprobe_path}
                      primaryWrap={validRegions[0]?.wrap ?? primaryWrap}
                      regions={validRegions}
                      onFlushSettings={flushSave}
                      comparisonAvailable={comparisonAvailable}
                      comparisonEnabled={comparisonEnabled}
                      onComparisonChange={setComparisonEnabled}
                      comparisonFontSize={previewComparisonFontSize}
                      onComparisonFontSizeChange={setPreviewComparisonFontSize}
                    />
                  </div>
                </>
              ) : (
                <div className={styles.emptyWrap}>
                  <EmptyDropzone
                    onPaths={handleDropPaths}
                    onBrowse={() => void browseVideos()}
                    disabled={!ffmpegReady}
                    importing={importing}
                  />
                </div>
              )}
            </main>

            <QueuePanel
              onSelectTask={(task) => void selectTask(task)}
              onSelectVideo={(path) => void selectVideo(path)}
              onOpenLogs={() => setLogsOpen(true)}
              onProofread={(task) => void openProofread(task)}
              onCompare={(task) => void compareTask(task)}
              tab={rightTab}
              onTabChange={setRightTab}
              onSeekCue={(cue) => void seekToCue(cue)}
              onDeepProofread={() => setView("proof")}
              currentMs={timeMs}
              isPlaying={isPlaying && comparisonAvailable}
              active={view === "extract"}
            />
          </div>
        </div>

        <div className={styles.pane} data-active={view === "proof" || undefined}>
          <ProofWorkbench active={view === "proof"} />
        </div>
      </div>

      <SettingsDrawer
        open={settingsOpen}
        onClose={() => {
          setSettingsOpen(false);
          setSettingsSection(undefined);
        }}
        focusField={focusField}
        focusSection={settingsSection}
        mcpStatus={mcpStatus}
      />
      <LogDrawer open={logsOpen} onClose={() => setLogsOpen(false)} />
      <UnsavedConfirmDialog
        open={pendingProofTask !== null}
        fileName={proofFilePath ? baseFileName(proofFilePath) : undefined}
        targetName={pendingProofTask?.name}
        busy={proofSaving}
        onSaveAndContinue={() => void confirmProofSaveAndSwitch()}
        onDiscard={() => void confirmProofDiscardAndSwitch()}
        onCancel={() => setPendingProofTask(null)}
      />
      <UnsavedConfirmDialog
        open={pendingWindowClose}
        intent="app-close"
        fileName={proofFilePath ? baseFileName(proofFilePath) : undefined}
        busy={proofSaving}
        onSaveAndContinue={() => void confirmWindowSaveAndClose()}
        onDiscard={() => void confirmWindowDiscardAndClose()}
        onCancel={() => setPendingWindowClose(false)}
      />
      <ToastViewport />
      <div className="sr-only" aria-live="polite">
        {announcement}
      </div>
    </div>
  );
}
