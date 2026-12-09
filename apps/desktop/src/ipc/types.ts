// 与 Rust `src-tauri/src/dto.rs` 一一对应；字段名保持 snake_case。

export type DedupMode = "iou" | "mad";
export type OcrMode = "bilingual" | "zh" | "en";
export type ExportMode = "bilingual" | "zh" | "en";
export type Encoding = "utf8" | "utf8bom";
export type Appearance = "system" | "light" | "dark";
export type OutputPolicy = "video_dir" | "task_dir";

export interface IpcError {
  code: string;
  message: string;
  hint?: string;
}

export interface VideoMetaDto {
  path: string;
  width: number;
  height: number;
  duration_ms: number;
  fps: number;
  bit_depth?: number;
  codec?: string;
  pix_fmt?: string;
}

export interface RoiDto {
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface PreviewFrameDto {
  jpeg_base64: string;
  width: number;
  height: number;
  time_ms: number;
}

export interface AspectWarningDto {
  path: string;
  deviation_percent: number;
}

export interface DetectFfmpegResult {
  ok: boolean;
  ffmpeg?: string;
  ffprobe?: string;
  version?: string;
  source: "path" | "manual" | "missing";
}

export interface ApiSettings {
  base_url: string;
  api_key: string;
  model: string;
  concurrency: number;
  timeout_secs: number;
  json_object: boolean;
}

export interface RunSettings {
  fps: number;
  dedup_mode: DedupMode;
  iou_threshold: number;
  mad_threshold: number;
  stitch_width: number;
  batch_size: number;
  mode: OcrMode;
}

export interface ExportSettings {
  mode: ExportMode;
  encoding: Encoding;
}

export interface Settings {
  api: ApiSettings;
  run: RunSettings;
  export: ExportSettings;
  appearance: Appearance;
  output_policy: OutputPolicy;
  ffmpeg_path?: string;
  ffprobe_path?: string;
}

export type TaskStatus =
  | "waiting"
  | "probing"
  | "extracting"
  | "recognizing"
  | "paused"
  | "partial"
  | "done"
  | "error";

export interface TaskProgress {
  frames_extracted: number;
  frames_kept: number;
  batches_done: number;
  batches_total: number;
  tokens: number;
  resumed_from?: number;
}

export interface TaskDto {
  task_id: string;
  path: string;
  name: string;
  status: TaskStatus;
  task_dir: string;
  roi?: RoiDto;
  run: RunSettings;
  export: ExportSettings;
  progress: TaskProgress;
  aspect_deviation_percent?: number;
  srt_path?: string;
  subtitle_count?: number;
  failed_rows?: number;
  batch_errors?: number;
  error?: IpcError;
  resumable: boolean;
}

export interface PipelineReportDto {
  total_ms: number;
  probe_ms: number;
  extract_ms: number;
  recognize_ms: number;
  export_ms: number;
  frames_extracted: number;
  frames_kept: number;
  batches_total: number;
  batches_skipped: number;
  batches_run: number;
  requests: number;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  failed_rows: number;
  items_parsed: number;
  segments_exported: number;
  output?: string;
  task_dir: string;
  cancelled: boolean;
  batch_errors: number;
}

export interface ProgressPayload {
  task_id: string;
  stage: "probe" | "extract" | "recognize" | "export" | "done";
  frames_extracted: number;
  frames_kept: number;
  batches_done: number;
  batches_total: number;
  tokens: number;
  /** 续跑首事件携带：本次开始前已完成的批次数。 */
  resumed_from?: number;
  message?: string;
}

export interface LogPayload {
  ts: number;
  level: string;
  task_id?: string;
  stage?: string;
  text: string;
}

export interface TaskStatePayload {
  task_id: string;
  status: TaskStatus;
  report?: PipelineReportDto;
  error?: IpcError;
}

export interface SmokeResultDto {
  ok: boolean;
  latency_ms: number;
  parsed_n?: number;
  tokens: number;
  parse_error?: string;
  content_excerpt: string;
}

export interface ResumableTaskDto {
  task_id: string;
  task_dir: string;
  video_path: string;
  name: string;
  mode: OcrMode;
  batches_done: number;
  batches_total: number;
  frames_kept: number;
  status: TaskStatus;
}

export interface DetectFfmpegRequest {
  ffmpeg_path?: string;
  ffprobe_path?: string;
}

export interface ProbeVideoRequest {
  path: string;
  ffmpeg_path?: string;
  ffprobe_path?: string;
}

export interface PreviewFrameRequest {
  path: string;
  time_ms: number;
  max_width?: number;
  ffmpeg_path?: string;
  ffprobe_path?: string;
}

export interface AspectRequest {
  reference: VideoMetaDto;
  batch: VideoMetaDto[];
}

export interface SmokeRequest {
  api: ApiSettings;
  mode: OcrMode;
  preview_jpeg_base64?: string;
}

export interface EnqueueTasksRequest {
  paths: string[];
  roi?: RoiDto;
  run: RunSettings;
  export: ExportSettings;
}

export interface TaskIdRequest {
  task_id: string;
}

export interface RemoveTaskRequest {
  task_id: string;
  delete_dir: boolean;
}

export interface LogsRequest {
  limit?: number;
  level?: string;
  task_id?: string;
}

export interface ExportLogsRequest {
  path: string;
}
