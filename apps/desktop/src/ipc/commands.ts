import { invoke } from "@tauri-apps/api/core";

import type {
  AnalyzeRegionStyleRuleRequest,
  AnalyzeRegionStyleRuleResult,
  AnalyzeSubtitleAnchorsRequest,
  AnalyzeSubtitleAnchorsResult,
  AspectRequest,
  AspectWarningDto,
  AutoDetectRoiRequest,
  AutoDetectRoiResponse,
  CacheDirInfoDto,
  ClearCacheResultDto,
  DetectFfmpegRequest,
  DetectFfmpegResult,
  DetectFrameRoisRequest,
  DictionaryListDto,
  DownloadDictionaryResult,
  EnqueueTasksRequest,
  ExportLogsRequest,
  ExportTextSubtitleRequest,
  ExportTextSubtitleResult,
  LoadSubtitleResult,
  LogPayload,
  LogsRequest,
  McpSettings,
  McpStatusDto,
  McpTokenDto,
  NetworkInterfaceDto,
  PrepareVideoPlaybackRequest,
  PrepareVideoPlaybackResponse,
  PreviewFrameDto,
  PreviewFrameRequest,
  PreviewOcrFrameRequest,
  PreviewOcrResultDto,
  ProbeFrameAnchorsRequest,
  ProbeFrameAnchorsResult,
  ProbeVideoRequest,
  RemoveTaskRequest,
  ResumableTaskDto,
  SaveSubtitleRequest,
  SaveSubtitleResult,
  Settings,
  SmokeRequest,
  SmokeResultDto,
  SpellcheckRequest,
  SpellcheckResult,
  StartAiReviewRequest,
  StartAiReviewResult,
  StopVideoPlaybackRequest,
  TaskDto,
  TaskIdRequest,
  VideoMetaDto,
} from "./types";

/** 浏览器开发模式下没有 Tauri 运行时，统一给出可读错误而不是崩溃。 */
export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export class IpcNotAvailableError extends Error {
  readonly code = "not_tauri";
  readonly hint = "请通过 `npm run tauri dev` 启动桌面端，或在 Tauri 应用中使用。";

  constructor() {
    super("当前不在 Tauri 运行时中");
    this.name = "IpcNotAvailableError";
  }
}

function normalizeError(err: unknown): never {
  if (err && typeof err === "object" && "code" in err && "message" in err) {
    throw err;
  }
  const message = typeof err === "string" ? err : err instanceof Error ? err.message : String(err);
  throw { code: "unknown", message } as { code: string; message: string };
}

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (!isTauriRuntime()) {
    throw new IpcNotAvailableError();
  }
  try {
    return await invoke<T>(cmd, args);
  } catch (err) {
    normalizeError(err);
  }
}

export const detectFfmpeg = (req: DetectFfmpegRequest = {}) =>
  call<DetectFfmpegResult>("detect_ffmpeg", { req });

export const probeVideo = (req: ProbeVideoRequest) =>
  call<VideoMetaDto>("probe_video", { req });

/** 内封文本软字幕无损导出 SRT（零 Token，不经过 OCR）。 */
export const exportTextSubtitle = (req: ExportTextSubtitleRequest) =>
  call<ExportTextSubtitleResult>("export_text_subtitle", { req });

export const extractPreview = (req: PreviewFrameRequest) =>
  call<PreviewFrameDto>("extract_preview", { req });

/** 准备本地视频播放：注册媒体服务并返回直出/换壳/转码播放地址。 */
export const prepareVideoPlayback = (req: PrepareVideoPlaybackRequest) =>
  call<PrepareVideoPlaybackResponse>("prepare_video_playback", { req });

/** 停止本地视频播放；未传请求体时传 `null`，后端据此停止全部活跃会话。 */
export const stopVideoPlayback = (req?: StopVideoPlaybackRequest) =>
  call<void>("stop_video_playback", { req: req ?? null });

export const checkAspectRatios = (req: AspectRequest) =>
  call<AspectWarningDto[]>("check_aspect_ratios", { req });

export const loadSettings = () => call<Settings>("load_settings");

export const saveSettings = (settings: Settings) =>
  call<Settings>("save_settings", { settings });

export const testConnection = (req: SmokeRequest) =>
  call<SmokeResultDto>("test_connection", { req });

export const listResumableTasks = () =>
  call<ResumableTaskDto[]>("list_resumable_tasks");

export const listTasks = () => call<TaskDto[]>("list_tasks");

export const startTask = (req: EnqueueTasksRequest) =>
  call<TaskDto[]>("start_task", { req });

export const pauseTask = (req: TaskIdRequest) =>
  call<TaskDto>("pause_task", { req });

export const resumeTask = (req: TaskIdRequest) =>
  call<TaskDto>("resume_task", { req });

export const cancelTask = (req: TaskIdRequest | string) =>
  call<TaskDto>("cancel_task", {
    req: typeof req === "string" ? { task_id: req } : req,
  });

export const removeTask = (req: RemoveTaskRequest) =>
  call<void>("remove_task", { req });

export const getLogs = (req?: LogsRequest) =>
  call<LogPayload[]>("get_logs", { req });

export const clearLogs = () => call<void>("clear_logs");

export const exportLogs = (req: ExportLogsRequest) =>
  call<string>("export_logs", { req });

export const openOutput = (req: TaskIdRequest) =>
  call<void>("open_output", { req });

export const readOutput = (req: TaskIdRequest) =>
  call<string>("read_output", { req });

export const openTaskDir = (req: TaskIdRequest) =>
  call<void>("open_task_dir", { req });

export const revealInFolder = (taskId: string) =>
  call<void>("reveal_in_folder", { req: { task_id: taskId } });

export const validateSettings = (settings: Settings) =>
  call<void>("validate_settings", { settings });

export const getCacheDirInfo = () => call<CacheDirInfoDto>("get_cache_dir_info");

export const openCacheDir = () => call<null>("open_cache_dir");

export const clearCompletedCache = () =>
  call<ClearCacheResultDto>("clear_completed_cache");

export const previewOcrFrame = (req: PreviewOcrFrameRequest) =>
  call<PreviewOcrResultDto>("preview_ocr_frame", { req });

/** 一次性样本视觉样式分析：传图或按视频时间戳 + ROI 采当前帧生成 styleRule。 */
export const analyzeRegionStyleRule = (req: AnalyzeRegionStyleRuleRequest) =>
  call<AnalyzeRegionStyleRuleResult>("analyze_region_style_rule", { req });

/** 自动框选：两阶段抽样整帧文本检测并聚类出字幕带/预填多框。 */
export const autoDetectRoi = (req: AutoDetectRoiRequest) =>
  call<AutoDetectRoiResponse>("auto_detect_roi", { req });

/** 单帧快速框选：抽取指定时间点的单帧并检测字幕带。 */
export const detectFrameRois = (req: DetectFrameRoisRequest) =>
  call<AutoDetectRoiResponse>("detect_frame_rois", { req });

/** VAD 引导一键分析多行字幕锚点。 */
export const analyzeSubtitleAnchors = (req: AnalyzeSubtitleAnchorsRequest) =>
  call<AnalyzeSubtitleAnchorsResult>("analyze_subtitle_anchors", { req });

/** 当前帧多锚点实时探测：按锚点返回紧贴去重框与安全保宽框。 */
export const probeFrameAnchors = (req: ProbeFrameAnchorsRequest) =>
  call<ProbeFrameAnchorsResult>("probe_frame_anchors", { req });

// ---------------------------------------------------------------------------
// 字幕校对工作台（Milestone 3B-1 后端命令）
// ---------------------------------------------------------------------------

/** 读取本地字幕文件（.srt / .ass / .vtt），后端统一解析为 cue 列表。 */
export const loadSubtitleFile = (path: string) =>
  call<LoadSubtitleResult>("load_subtitle_file", { path });

/** 按指定格式（SRT / ASS / VTT）写回字幕文件。 */
export const saveSubtitleFile = (req: SaveSubtitleRequest) =>
  call<SaveSubtitleResult>("save_subtitle_file", { req });

/** 列出内置 9 国词典及安装状态。 */
export const listDictionaries = () => call<DictionaryListDto>("list_dictionaries");

/** 下载并安装指定语言词典。 */
export const downloadDictionary = (code: string) =>
  call<DownloadDictionaryResult>("download_dictionary", { code });

/** 按语言词典对字幕做纯本地拼写检查。 */
export const spellcheckCues = (req: SpellcheckRequest) =>
  call<SpellcheckResult>("spellcheck_cues", { req });

/** 将单词加入忽略列表，后续拼写检查不再报告。 */
export const addIgnoredWord = (word: string) =>
  call<null>("add_ignored_word", { word });

/** 启动 AI 审阅；进度通过 `proof://review_progress` 事件推送。 */
export const startAiReview = (req: StartAiReviewRequest) =>
  call<StartAiReviewResult>("start_ai_review", { req });

/** 取消进行中的 AI 审阅；返回是否成功发出取消。 */
export const cancelAiReview = (reviewId: string) =>
  call<boolean>("cancel_ai_review", { review_id: reviewId });

// ---------------------------------------------------------------------------
// MCP 服务（Slice 5C-1 IPC 封装）
// ---------------------------------------------------------------------------

export const getMcpStatus = () => call<McpStatusDto>("get_mcp_status");

export const applyMcpConfig = (config: McpSettings) =>
  call<McpStatusDto>("apply_mcp_config", { config });

export const getMcpToken = () => call<McpTokenDto>("get_mcp_token");

export const rotateMcpToken = () => call<McpTokenDto>("rotate_mcp_token");

export const listNetworkInterfaces = () =>
  call<NetworkInterfaceDto[]>("list_network_interfaces");

// ---------------------------------------------------------------------------
// 前端日志上报
// ---------------------------------------------------------------------------

export type ClientLogLevel = "info" | "warn" | "error";

/**
 * 向前端日志通道上报一条诊断记录。
 * 非 Tauri 运行时静默忽略；上报自身失败也不得影响调用方业务流程。
 */
export async function reportClientLog(
  level: ClientLogLevel,
  source: string,
  message: string,
): Promise<void> {
  try {
    if (!isTauriRuntime()) {
      return;
    }
    await invoke("report_client_log", { level, source, message });
  } catch {
    // 日志上报失败（含运行时检测异常）必须静默吞掉，避免引发二次报错。
  }
}
