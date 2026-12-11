import { invoke } from "@tauri-apps/api/core";

import type {
  AspectRequest,
  AspectWarningDto,
  CacheDirInfoDto,
  ClearCacheResultDto,
  DetectFfmpegRequest,
  DetectFfmpegResult,
  EnqueueTasksRequest,
  ExportLogsRequest,
  ExportTextSubtitleRequest,
  ExportTextSubtitleResult,
  LogPayload,
  LogsRequest,
  PreviewFrameDto,
  PreviewFrameRequest,
  PreviewOcrFrameRequest,
  PreviewOcrResultDto,
  ProbeVideoRequest,
  RemoveTaskRequest,
  ResumableTaskDto,
  Settings,
  SmokeRequest,
  SmokeResultDto,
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
