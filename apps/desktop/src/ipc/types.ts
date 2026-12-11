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
  /** 关闭模型思考/推理输出；旧配置缺省为 true。 */
  disable_thinking: boolean;
  /** 合并到请求体顶层的额外字段。 */
  extra_body?: Record<string, unknown>;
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
  /** 自定义任务缓存根目录；空/缺省时走便携模式或系统应用数据目录。 */
  custom_cache_dir?: string;
  /** 任务完全成功后自动删除 `frames/`（保留 manifest/results）。 */
  auto_clean_frames: boolean;
  /** 每百万 token 的价格（元），供前端预估费用。 */
  cost_per_million_tokens?: number;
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
  /** 整批失败数；进度条据此标出橙色失败段。 */
  failed_batches?: number;
  /** 失败批次 0-based 索引。 */
  failed_batch_indices?: number[];
  /** 当前使用模型，供状态卡展示。 */
  model?: string;
  /** 实际生效解码器（cuda / d3d11va / videotoolbox / cpu）。 */
  decoder?: string;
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
  failed_batch_indices?: number[];
}

export interface ProgressPayload {
  task_id: string;
  stage: "probe" | "extract" | "recognize" | "export" | "done";
  /** 与 stage 同步的状态，前端据此即时更新任务状态卡。 */
  status?: TaskStatus;
  frames_extracted: number;
  frames_kept: number;
  batches_done: number;
  batches_total: number;
  tokens: number;
  /** 续跑首事件携带：本次开始前已完成的批次数。 */
  resumed_from?: number;
  message?: string;
  failed_batches?: number;
  failed_batch_indices?: number[];
  model?: string;
  decoder?: string;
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
  /** 当前进度快照，状态切换时一次性对齐数字。 */
  progress?: TaskProgress;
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

/** 缓存目录信息（`get_cache_dir_info`）。 */
export interface CacheDirInfoDto {
  path: string;
  is_portable: boolean;
  is_custom: boolean;
  size_bytes: number;
  task_count: number;
}

/** 清理已完成缓存结果（`clear_completed_cache`）。 */
export interface ClearCacheResultDto {
  freed_bytes: number;
  removed_count: number;
}

/** 单帧试识别入参（`preview_ocr_frame`）。 */
export interface PreviewOcrFrameRequest {
  path: string;
  timestamp_sec: number;
  roi: RoiDto;
  mode?: OcrMode;
  /** 覆盖当前 API 设置；缺省读取全局设置。 */
  api?: ApiSettings;
  /** 覆盖拼图宽度；缺省读取当前设置。 */
  stitch_width?: number;
  ffmpeg_path?: string;
  ffprobe_path?: string;
}

/** 单帧试识别结果（`preview_ocr_frame`）。 */
export interface PreviewOcrResultDto {
  text: string;
  secondary_text: string;
  elapsed_ms: number;
  total_tokens: number;
  model: string;
  parse_error?: string;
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
