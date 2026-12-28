// 与 Rust `src-tauri/src/dto.rs` 一一对应；字段名保持 snake_case。

import type { RegionRole, SubtitleRegion } from "../lib/regions";

export type { RegionRole };

export type DedupMode = "iou" | "mad";
/** 关键帧结束时间判定模式；与 Rust `EndTimeMode` 的 snake_case 序列化一致。 */
export type EndTimeMode = "next_frame" | "last_frame";
export type OcrMode = "auto" | "bilingual" | "zh" | "en";
export type ExportMode = "bilingual" | "zh" | "en";
export type Encoding = "utf8" | "utf8bom";
export type Appearance = "system" | "light" | "dark";
export type OutputPolicy = "video_dir" | "task_dir";
/** ASS/SSA 字幕对齐标签：画面九宫格位置（`{\an1}`～`{\an9}`）。 */
export type SubtitleAlignment =
  | "an1"
  | "an2"
  | "an3"
  | "an4"
  | "an5"
  | "an6"
  | "an7"
  | "an8"
  | "an9";
/** 字幕首尾包装：按行套用 `prefix + 正文 + suffix`；前后缀均为空表示不包装。 */
export interface SubtitleWrap {
  prefix: string;
  suffix: string;
}
/** 计价币种。 */
export type Currency = "CNY" | "USD";

export interface IpcError {
  code: string;
  message: string;
  hint?: string;
}

/** 内封字幕流类型：文本软字幕 / PGS 图形字幕 / 其他图形字幕。 */
export type SubtitleStreamKind = "text" | "bitmap_pgs" | "bitmap_other";

/** 单条内封字幕流（`probe_video` 返回），字段与 Rust `SubtitleStreamInfo` 对齐。 */
export interface SubtitleStreamInfo {
  /** ffprobe 全局 stream index。 */
  stream_index: number;
  /** 0-based 字幕轨序号（对应 `ffmpeg -map 0:s:<index>`）。 */
  subtitle_index: number;
  codec_name: string;
  kind: SubtitleStreamKind;
  language: string | null;
  title: string | null;
  is_default: boolean;
  is_forced: boolean;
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
  /** 容器格式（如 `"matroska,webm"`）；旧后端缺省。 */
  container?: string | null;
  /** 主音轨编码（如 `"ac3"`）；无音轨或旧后端缺省。 */
  audio_codec?: string | null;
  /** 内封字幕流；旧后端缺省时按空数组处理。 */
  subtitle_streams: SubtitleStreamInfo[];
}

export interface RoiDto {
  x: number;
  y: number;
  w: number;
  h: number;
}

/** 区域锚点行 DTO（`RegionAnchorLineDto`）；缺省拓展系数回退全局设置。 */
export interface RegionAnchorLineDto {
  /** 1-based 锚点序号。 */
  id: number;
  /** 归一化水平中心点 `[0.0, 1.0]`。 */
  cx: number;
  /** 归一化行中心纵坐标 `[0.0, 1.0]`。 */
  cy: number;
  /** 归一化字幕行高 `(0.0, 1.0]`。 */
  height: number;
  /** 可选语种标签（如 `"zh"` / `"en"` / `"ja"` / `"ko"`）。 */
  language?: string | null;
  /** 去重紧贴横向拓展系数（相对行高）；缺省回退 `RunSettings.anchor_expand_x`。 */
  dedup_expand_x?: number;
  /** 去重纵向拓展系数（相对行高）；缺省回退 `RunSettings.anchor_expand_y`。 */
  dedup_expand_y?: number;
  /** 可选整行安全宽带（全片多帧并集产出）。 */
  vlm_safe_roi?: RoiDto | null;
}

/**
 * 区域锚点行请求入参（`RegionAnchorLineDto` 反序列化契约）。
 * 字段均可缺省：缺省时由 Rust `#[serde(default)]` 补齐；`dedup_expand_x/y`
 * 缺省回退全局系数、显式数值（含 `0`）保持，且禁止显式 `null`。
 */
export interface RegionAnchorLineInput {
  id?: number;
  cx?: number;
  cy?: number;
  height?: number;
  language?: string | null;
  dedup_expand_x?: number;
  dedup_expand_y?: number;
  vlm_safe_roi?: RoiDto | null;
}

/** 样式规则分析意图：决定将中性视觉特征渲染成白名单还是黑名单规则。 */
export type StyleRuleIntent = "keep_matching" | "exclude_matching";

/** 多字幕框配置 DTO（与 Rust `SubtitleRegionDto` 对齐，含可选锚点行与样式规则）。 */
export interface SubtitleRegionDto extends Omit<SubtitleRegion, "anchor"> {
  /** 可选工字字幕锚点行；旧请求缺省为空。 */
  anchor?: RegionAnchorLineDto;
}

/**
 * 多字幕框请求入参：外层保持 camelCase，缺省字段由 Rust 默认值补齐；
 * `anchor` 允许缺省或显式 `null`（反序列化为 `None`）。
 */
export interface SubtitleRegionInput {
  id?: string;
  slot?: number;
  roi: RoiDto;
  language?: string;
  detectedLanguage?: string | null;
  alignment?: SubtitleAlignment;
  wrap?: SubtitleWrap;
  origin?: string | null;
  anchor?: RegionAnchorLineInput | null;
  /** 区域级视觉样式筛选规则；缺省不做样式筛选。 */
  styleRule?: string;
  /** 区域语义角色；缺省按通用处理。 */
  role?: RegionRole;
  /** 区域自定义显示名称；缺省为空。 */
  name?: string;
}

export interface PreviewFrameDto {
  jpeg_base64: string;
  width: number;
  height: number;
  time_ms: number;
}

/** 本地视频播放模式（与 Rust `PlaybackMode` snake_case 序列化一致）。 */
export type PlaybackMode = "direct" | "remux" | "transcode";

/** 准备视频播放请求（`prepare_video_playback`）。 */
export interface PrepareVideoPlaybackRequest {
  path: string;
  force_transcode?: boolean;
  start_ms?: number;
}

/** 准备视频播放响应（`prepare_video_playback`）。 */
export interface PrepareVideoPlaybackResponse {
  media_id: string;
  url: string;
  mode: PlaybackMode;
  seekable: boolean;
  stream_start_ms: number;
  duration_ms: number;
}

/** 停止视频播放请求（`stop_video_playback`）；缺省 `media_id` 停止全部活跃流。 */
export interface StopVideoPlaybackRequest {
  media_id?: string | null;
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
  /** 每分钟最大请求数；缺省或 0 表示不限速。 */
  rpm?: number;
  /** 请求代理地址（http/https/socks5）；缺省或空串表示直连。 */
  proxy_url?: string;
  /** 是否启用代理；缺省为 false。 */
  proxy_enabled?: boolean;
}

/** 可复用的供应商配置档：API 参数 + 独立计价。 */
export interface ProviderProfileDto {
  id: string;
  name: string;
  api: ApiSettings;
  /** 输入 token 单价（每百万 token）。 */
  input_cost_per_million?: number;
  /** 输出 token 单价（每百万 token）。 */
  output_cost_per_million?: number;
  currency: Currency;
}

/** VAD 配置（与 Rust `VadConfig` / `RunSettings.vad` 对齐）。 */
export interface VadSettings {
  /** 是否启用 VAD（默认开启）。 */
  enabled: boolean;
  /** 进入语音的概率阈值，范围 `0.05..=1.0`，默认 `0.35`。 */
  threshold: number;
  /** 迟滞宽度，范围 `0..=1.0`，默认 `0.12`。 */
  hysteresis: number;
  /** 最短语音时长（ms），范围 `0..=60000`，默认 `64`。 */
  min_speech_ms: number;
  /** 最短静音时长（ms），范围 `0..=60000`，默认 `100`。 */
  min_silence_ms: number;
  /** 语音段前后扩展留白（ms），范围 `0..=10000`，默认 `100`。 */
  pad_ms: number;
}

/** OCR 前静音帧双向过滤运行模式；与 Rust `PreOcrFilterMode` 一致。 */
export type PreOcrFilterMode = "off" | "observe" | "enforce";

/** 非主字幕区域框（Box）纯视觉门控档位；与 Rust `BoxVisualGateProfile` 一致。 */
export type BoxVisualGateProfile = "off" | "conservative" | "balanced" | "strict";

/** OCR 前静音帧双向过滤配置（与 Rust `PreOcrFilterConfig` 对齐，默认 `observe`）。 */
export interface PreOcrFilterSettings {
  /** 运行模式：`off` 关闭 / `observe` 仅诊断 / `enforce` 实际跳过 VLM OCR。 */
  mode: PreOcrFilterMode;
  /** 非主字幕区域框（Box）纯视觉门控档位，默认 `off`。 */
  box_visual_gate: BoxVisualGateProfile;
  /** 弱人声放行概率阈值，范围 `[0, 1]`，默认 `0.10`。 */
  weak_speech_prob_thresh: number;
  /** 音频审计窗口前后扩展边距（ms），范围 `0..=5000`，默认 `150`。 */
  audio_window_margin_ms: number;
  /** 全片有效语音覆盖率下限，范围 `[0, 1]`，默认 `0.02`。 */
  min_speech_coverage: number;
  /** 强文字视觉证据置信度阈值，范围 `[0, 1]`，默认 `0.60`。 */
  strong_det_conf: number;
  /** 可信视觉负证据最高检测置信度上限，范围 `[0, 1]`，默认 `0.42` 且须 `<= strong_det_conf`。 */
  neg_det_conf_max: number;
  /** 可信视觉负证据概率图峰值上限，范围 `[0, 1]`，默认 `0.50`。 */
  neg_max_prob_max: number;
  /** 可信视觉负证据允许的最大有效检出帧数（`0..=4294967295` 的 u32 整数），默认 `1`。 */
  max_neg_valid_det_frames: number;
  /** 可信视觉负证据横向覆盖占比上限，范围 `[0, 1]`，默认 `0.15`。 */
  neg_horizontal_coverage_max: number;
}

export interface RunSettings {
  fps: number;
  dedup_mode: DedupMode;
  iou_threshold: number;
  mad_threshold: number;
  stitch_width: number;
  batch_size: number;
  mode: OcrMode;
  /** 仅 `en` 单语模式生效的目标语言（如“韩语”）；缺省表示“仅外文（自动）”。 */
  target_language?: string;
  /** 本地小模型辅助去重（过滤无字幕帧并在文字区局部去重）；缺省为 true。 */
  text_det_dedup?: boolean;
  /** 一级像素差预筛阈值（0 表示关闭预筛，范围 0~255 整数）。 */
  pixel_diff_thresh: number;
  /** 最短字幕时长（毫秒，范围 0~10000 整数）。 */
  min_duration_ms: number;
  /** 关键帧结束时间判定模式。 */
  end_time_mode: EndTimeMode;
  /** 相邻字幕最小间隔（毫秒，范围 0~5000 整数）。 */
  min_gap_ms: number;
  /** 去重检测框横向拓展系数（相对字幕行高，范围 0~5）。 */
  anchor_expand_x: number;
  /** 去重检测框纵向拓展系数（相对字幕行高，范围 0~5）。 */
  anchor_expand_y: number;
  /** 人声检测（VAD）配置；默认开启并采用短叹词调优参数。 */
  vad: VadSettings;
  /** OCR 前静音帧双向过滤配置；旧配置缺省默认 `observe`。 */
  pre_ocr_filter: PreOcrFilterSettings;
}

/**
 * 运行参数请求入参：旧版必填字段保持不变，Phase 3 新增字段均可缺省
 * （由 Rust `RunSettings` 的 `serde(default)` 补齐）；`vad` 允许局部字段。
 */
export interface RunSettingsInput {
  fps: number;
  dedup_mode: DedupMode;
  iou_threshold: number;
  mad_threshold: number;
  stitch_width: number;
  batch_size: number;
  mode: OcrMode;
  target_language?: string;
  text_det_dedup?: boolean;
  pixel_diff_thresh?: number;
  min_duration_ms?: number;
  end_time_mode?: EndTimeMode;
  min_gap_ms?: number;
  anchor_expand_x?: number;
  anchor_expand_y?: number;
  vad?: Partial<VadSettings>;
  pre_ocr_filter?: Partial<PreOcrFilterSettings>;
}

export interface ExportSettings {
  mode: ExportMode;
  encoding: Encoding;
}

/** MCP 服务访问权限模式；与 Rust `McpAccessMode` snake_case 序列化一致。 */
export type McpAccessMode = "read_only" | "read_write";

/** MCP 服务监听绑定模式；与 Rust `McpBindMode` 内部标签 `kind` 序列化一致。 */
export type McpBindMode =
  | { kind: "local_only" }
  | { kind: "interface_ip"; ip: string };

/** MCP 服务持久化配置（与 Rust `McpSettings` 对齐，绝不包含 Token 字段）。 */
export interface McpSettings {
  enabled: boolean;
  bind_mode: McpBindMode;
  port: number;
  access_mode: McpAccessMode;
}

/** MCP 服务生命周期状态；与 Rust `McpServerState` snake_case 序列化一致。 */
export type McpServerState = "disabled" | "starting" | "running" | "stopping" | "failed";

/** MCP 服务运行状态 DTO（与 Rust `McpStatusDto` 对齐，不包含 Token 明文）。 */
export interface McpStatusDto {
  state: McpServerState;
  desired_config: McpSettings;
  effective_config: McpSettings | null;
  effective_listen_addr: string | null;
  access_mode: McpAccessMode;
  last_error: string | null;
  token_configured: boolean;
}

/** 专用 IPC 返回的 MCP Token DTO。 */
export interface McpTokenDto {
  token: string;
}

/** 网络接口分类；与 Rust `NetworkInterfaceKind` snake_case 序列化一致。 */
export type NetworkInterfaceKind = "loopback" | "tailscale" | "lan" | "other";

/** 可绑定网络接口条目（与 Rust `NetworkInterfaceDto` 对齐）。 */
export interface NetworkInterfaceDto {
  name: string;
  ip: string;
  kind: NetworkInterfaceKind;
  recommended: boolean;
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
  /** 多供应商配置档；旧配置缺省为空数组。 */
  profiles: ProviderProfileDto[];
  /** 当前 OCR 使用的配置档 id；命中 profiles 时以该档 API 为准。 */
  active_ocr_profile_id?: string;
  /** 供后续 AI 审阅复用的独立配置档 id（当前仅持久化）。 */
  active_review_profile_id?: string;
  /** 当前 OCR 档位的输入 token 单价（每百万 token）。 */
  input_cost_per_million?: number;
  /** 当前 OCR 档位的输出 token 单价（每百万 token）。 */
  output_cost_per_million?: number;
  /** 当前 OCR 档位的计价币种。 */
  currency: Currency;
  /** AI 审阅独立并发请求数（1~32，默认 6）。 */
  review_concurrency: number;
  /** AI 审阅默认每批条数（5~200，默认 20）。 */
  review_batch_size: number;
  /** 预览画面「字幕对照」叠加字号（px，12~40，默认 20）。 */
  preview_comparison_font_size: number;
  /** MCP 服务配置；旧配置缺省时由前端回退默认值。 */
  mcp?: McpSettings;
}

export type TaskStatus =
  | "waiting"
  | "probing"
  | "extracting"
  | "recognizing"
  | "paused"
  | "partial"
  | "done"
  | "error"
  | "cancelled";

export interface TaskProgress {
  frames_extracted: number;
  frames_kept: number;
  batches_done: number;
  batches_total: number;
  tokens: number;
  /** 本次运行累计输入 token（分项计费）。 */
  prompt_tokens: number;
  /** 本次运行累计输出 token（分项计费）。 */
  completion_tokens: number;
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
  /** 主框区字幕位置标签（默认 `an2`）。 */
  primary_alignment: SubtitleAlignment;
  /** 副框区（双层字幕场景）；存在时独立跑一套识别。 */
  secondary_roi?: RoiDto;
  /** 副框区字幕位置标签（默认 `an8`）。 */
  secondary_alignment: SubtitleAlignment;
  /** 主框区字幕首尾包装；旧任务缺省为空包装。 */
  primary_wrap: SubtitleWrap;
  /** 副框区字幕首尾包装。 */
  secondary_wrap: SubtitleWrap;
  /** 多字幕框配置；为空时后端按旧 `roi` / `secondary_roi` 回退。 */
  regions?: SubtitleRegionDto[];
  /** 旧单框 `roi` 路径的视觉样式筛选规则；`regions` 非空时不得设置。 */
  style_rule?: string;
  /** 内封 PGS 字幕轨序号（0-based）；存在时任务走 PGS 直出 OCR。 */
  pgs_subtitle_index?: number;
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
  /** 后台执行者仍在退出中（已请求暂停/取消，等待释放执行槽位）；旧后端缺省为 false。 */
  cancelling?: boolean;
  /** 单调递增的状态/意图变更序号（旧后端缺省为 0）。 */
  state_seq?: number;
}

export interface RegionPipelineReportDto {
  slot: number;
  kind: "anchor" | "box" | string;
  det_frames: number;
  blank_frames_filtered: number;
  cloud_keyframes: number;
  cloud_batches: number;
  segments_exported: number;
  /** OCR 前过滤模式：`off` / `observe` / `enforce`；旧 JSON 缺省为空串。 */
  pre_ocr_mode?: string;
  /** `Enforce` 下实际跳过 VLM OCR 的帧数。 */
  pre_ocr_filtered?: number;
  /** `Observe` 模拟可拦截帧数；`Enforce` 下等于 `pre_ocr_filtered`。 */
  pre_ocr_would_filter?: number;
  /** 音频静音但被视觉正证据/不确定态豁免放行的帧数。 */
  pre_ocr_visual_rescued?: number;
  /** 常规 VAD 未命中但被弱人声豁免放行的帧数。 */
  pre_ocr_weak_speech_rescued?: number;
  /** 区域语义角色。 */
  role?: RegionRole;
  /** 区域自定义显示名称。 */
  name?: string;
  /** 音频静音但被视觉正证据判定通过的帧数。 */
  pre_ocr_box_visual_passed?: number;
  /** 音频静音且视觉判定不确定但仍放行的帧数。 */
  pre_ocr_box_visual_unknown?: number;
  /** VAD 空窗补抽帧数。 */
  vad_gap_rescued_frames?: number;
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
  regions?: RegionPipelineReportDto[];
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
  /** 本次运行累计输入 token（分项计费）。 */
  prompt_tokens: number;
  /** 本次运行累计输出 token（分项计费）。 */
  completion_tokens: number;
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
  /** 后台执行者仍在停止/完成收尾；旧后端缺省按 false 处理。 */
  cancelling?: boolean;
  /** 单调递增的状态/意图变更序号（旧后端缺省为 0）。 */
  state_seq?: number;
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
  /** 仅 `en` 单语模式生效的目标语言；旧任务缺省为 undefined。 */
  target_language?: string;
  /** 主框区字幕位置标签（默认 `an2`）。 */
  primary_alignment: SubtitleAlignment;
  /** 副框区；旧 manifest 未持久化时为 undefined。 */
  secondary_roi?: RoiDto;
  /** 副框区字幕位置标签（默认 `an8`）。 */
  secondary_alignment: SubtitleAlignment;
  /** 主框区字幕首尾包装；旧清单缺省为空包装。 */
  primary_wrap: SubtitleWrap;
  /** 副框区字幕首尾包装。 */
  secondary_wrap: SubtitleWrap;
  /** 多字幕框配置；旧清单缺省时回退主/副框。 */
  regions?: SubtitleRegionDto[];
  /** 来自内封 PGS 直出任务时的字幕轨序号。 */
  pgs_subtitle_index?: number;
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
  /** 仅 `en` 单语模式生效的目标语言；缺省回退当前设置。 */
  target_language?: string;
  /** 覆盖当前 API 设置；缺省读取全局设置。 */
  api?: ApiSettings;
  /** 覆盖拼图宽度；缺省读取当前设置。 */
  stitch_width?: number;
  /** 试识别正文的首尾包装；后端同时兼容旧字段名 `wrap`。 */
  primary_wrap?: SubtitleWrap;
  /** 多字幕框配置；缺省时后端回退单框 `roi`。 */
  regions?: SubtitleRegionInput[];
  /** 旧单框 `roi` 路径的视觉样式筛选规则；`regions` 非空时不得设置。 */
  styleRule?: string;
  ffmpeg_path?: string;
  ffprobe_path?: string;
}

/**
 * 一次性样本视觉样式分析请求（`analyze_region_style_rule`）。
 * 字段与 Rust `AnalyzeRegionStyleRuleRequest`（`rename_all = "camelCase"`）对齐。
 * `captureCurrentFrame=true` 时会额外从视频当前时间点按 `roi` 裁剪一张主样本，
 * 因此必须完整提供 `path` / `timestampSec` / `roi`。
 */
export interface AnalyzeRegionStyleRuleRequest {
  intent: StyleRuleIntent;
  /** 主样本图（base64，1~3 张；含 `captureCurrentFrame` 计入上限）。 */
  sampleImages?: string[];
  /** 可选对比样本图（base64，0~2 张）。 */
  contrastImages?: string[];
  path?: string;
  timestampSec?: number;
  roi?: RoiDto;
  captureCurrentFrame?: boolean;
  /** 覆盖当前 API 设置；缺省读取全局设置。 */
  api?: ApiSettings;
  ffmpegPath?: string;
  ffprobePath?: string;
}

/** 一次性样本视觉样式分析结果（与 Rust `AnalyzeRegionStyleRuleResult` 对齐）。 */
export interface AnalyzeRegionStyleRuleResult {
  usable: boolean;
  visualTraits: string;
  contrastTraits: string;
  warning: string;
  /** 按请求意图生成的最终规则；不可用/需警告不自动套用时缺省。 */
  styleRule?: string;
  /** 基于同一组中性特征生成的黑名单规则（排除匹配样式）。 */
  excludeStyleRule?: string;
  /** 基于同一组中性特征生成的白名单规则（仅保留匹配样式）。 */
  keepStyleRule?: string;
  /** 是否可无确认地直接套用 `styleRule`。 */
  autoApply: boolean;
  model: string;
  elapsedMs: number;
}

/** 多框试识别结果中的单框结果。 */
export interface PreviewOcrRegionResult {
  id: string;
  slot: number;
  text: string;
  secondary_text: string;
  tokens: number;
  parse_error?: string;
}

/** 单帧试识别结果（`preview_ocr_frame`）。 */
export interface PreviewOcrResultDto {
  text: string;
  secondary_text: string;
  elapsed_ms: number;
  total_tokens: number;
  model: string;
  parse_error?: string;
  /** 多框试识别时按框返回的结果；单框可为缺省。 */
  region_results?: PreviewOcrRegionResult[];
}

/** 自动框选入参（`auto_detect_roi`）；后端兼容 `video_path` 别名。 */
export interface AutoDetectRoiRequest {
  path: string;
  max_regions?: number;
  initial_samples?: number;
  max_samples?: number;
  trim_edge_ratio?: number;
  mode?: OcrMode;
}

/** 自动框选抽样帧中的单个检测框（归一化坐标 0..1）。 */
export interface AutoRoiBoxDto {
  x: number;
  y: number;
  w: number;
  h: number;
  confidence: number;
  /** 命中字幕带下标；未命中时为 null/undefined。 */
  band_index?: number | null;
}

/** 单个抽样时间点及该帧全部检测框。 */
export interface AutoRoiSampleDto {
  time_ms: number;
  boxes: AutoRoiBoxDto[];
}

/** 聚类后的字幕带明细。 */
export interface AutoRoiBandDto {
  roi: RoiDto;
  score: number;
  detected_language?: string | null;
  alignment_hint: SubtitleAlignment;
  kind: string;
  sub_rois?: RoiDto[];
  sample_count: number;
}

/** 自动框选结果（`auto_detect_roi`）。 */
export interface AutoDetectRoiResponse {
  regions: SubtitleRegionDto[];
  bands: AutoRoiBandDto[];
  samples: AutoRoiSampleDto[];
  sampled_frames: number;
  hit_frames: number;
  low_confidence: boolean;
  backend: string;
  elapsed_ms: number;
  fallback_hint: string | null;
  /** 代表帧时间（毫秒）；用于自动框选后跳转到有字幕的代表帧。 */
  representative_time_ms?: number | null;
  /** 单帧经过角落水印+语种模式过滤并按行紧贴合并的独立行框列表。 */
  line_boxes?: RoiDto[];
}

/** 工字字幕锚点行 DTO（`SubtitleAnchorLineDto`，字段名对应 Rust snake_case）。 */
export interface SubtitleAnchorLineDto {
  /** 1-based 锚点序号。 */
  id: number;
  /** 归一化水平中心点 `[0.0, 1.0]`。 */
  cx: number;
  /** 归一化行中心纵坐标 `[0.0, 1.0]`。 */
  cy: number;
  /** 归一化字幕行高 `(0.0, 1.0]`。 */
  height: number;
  /** 可选语种标签（如 `"zh"` / `"en"` / `"ja"` / `"ko"`）。 */
  language?: string | null;
  /** 去重紧贴横向拓展系数（相对行高）。 */
  dedup_expand_x: number;
  /** 去重纵向拓展系数（相对行高）。 */
  dedup_expand_y: number;
  /** 可选整行安全宽带（全片多帧并集产出）。 */
  vlm_safe_roi?: RoiDto | null;
}

/** VAD 配置 DTO（`VadConfigDto`）。 */
export interface VadConfigDto {
  /** 显式开关；`null`/缺省表示由上层优先级决定。 */
  enabled?: boolean | null;
  threshold: number;
  hysteresis: number;
  min_speech_ms: number;
  min_silence_ms: number;
  pad_ms: number;
}

/** VAD 引导一键分析字幕行锚点请求（`analyze_subtitle_anchors`）。 */
export interface AnalyzeSubtitleAnchorsRequest {
  /** 目标视频路径。 */
  path: string;
  /** 识别模式；缺省时回退全局设置。 */
  mode?: OcrMode;
  /** 是否尝试使用 VAD 引导抽样；缺省回退 `vad.enabled`，再缺省为 true。 */
  use_vad?: boolean;
  /** VAD 参数；缺省使用默认配置。 */
  vad?: VadConfigDto;
  /** 第一阶段抽样帧数；缺省使用 core 默认值。 */
  initial_samples?: number;
  /** 两阶段抽样总上限；缺省使用 core 默认值。 */
  max_samples?: number;
  /** 避开片头片尾的比例；缺省使用 core 默认值。 */
  trim_edge_ratio?: number;
  ffmpeg_path?: string;
  ffprobe_path?: string;
}

/** VAD 引导一键分析字幕行锚点结果（`analyze_subtitle_anchors`）。 */
export interface AnalyzeSubtitleAnchorsResult {
  lines: SubtitleAnchorLineDto[];
  /** 按 `lines` 同步映射出的兼容区域列表。 */
  regions: SubtitleRegionDto[];
  /** 超过 `MAX_SUBTITLE_REGIONS` 被截断的锚点行数量。 */
  truncated_line_count: number;
  sampled_frames: number;
  used_vad_guidance: boolean;
  used_high_recall_fallback: boolean;
  low_confidence: boolean;
  elapsed_ms: number;
  /** 低置信时给前端的回退提示文案。 */
  fallback_hint?: string | null;
  /** 代表帧时间（毫秒）；用于分析后跳转到有字幕的代表帧。 */
  representative_time_ms?: number | null;
}

/** 当前帧多锚点实时探测请求（`probe_frame_anchors`）。 */
export interface ProbeFrameAnchorsRequest {
  /** 目标视频路径。 */
  path: string;
  time_ms: number;
  anchors: SubtitleAnchorLineDto[];
  ffmpeg_path?: string;
  ffprobe_path?: string;
}

/** 单个锚点在当前帧的探测结果。 */
export interface FrameAnchorProbeItemDto {
  anchor_id: number;
  matched: boolean;
  /** 当前帧紧贴文字的去重框。 */
  dedup_roi?: RoiDto | null;
  /** 当前帧送 VLM 的安全保宽框。 */
  ocr_roi?: RoiDto | null;
  matched_boxes: AutoRoiBoxDto[];
}

/** 当前帧多锚点实时探测结果（`probe_frame_anchors`）。 */
export interface ProbeFrameAnchorsResult {
  time_ms: number;
  items: FrameAnchorProbeItemDto[];
  elapsed_ms: number;
}

/** 单帧快速框选入参（`detect_frame_rois`）：抽取指定时间点单帧检测字幕带。 */
export interface DetectFrameRoisRequest {
  path: string;
  time_ms: number;
  mode?: OcrMode;
  ffmpeg_path?: string;
  ffprobe_path?: string;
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
  /** 可选顶层代理地址；缺省回退 `api.proxy_url`。 */
  proxy_url?: string;
  /** 是否启用代理；缺省回退 `api.proxy_enabled`。 */
  proxy_enabled?: boolean;
}

export interface EnqueueTasksRequest {
  paths: string[];
  roi?: RoiDto;
  /** 主框区字幕位置标签（默认 `an2`）。 */
  primary_alignment: SubtitleAlignment;
  /** 副框区（双层字幕场景）；PGS 直出模式下不传。 */
  secondary_roi?: RoiDto;
  /** 副框区字幕位置标签（默认 `an8`）。 */
  secondary_alignment: SubtitleAlignment;
  /** 主框区字幕首尾包装；旧前端缺省为空包装。 */
  primary_wrap: SubtitleWrap;
  /** 副框区字幕首尾包装。 */
  secondary_wrap: SubtitleWrap;
  /** 多字幕框配置（最多 6 个）；为空时后端回退 `roi` / `secondary_roi`。 */
  regions?: SubtitleRegionInput[];
  /** 旧单框 `roi` 路径的视觉样式筛选规则；`regions` 非空时不得设置。 */
  styleRule?: string;
  /** 该批视频统一使用内封 PGS 字幕轨直出 OCR（0-based）；缺省按硬字幕 ROI 提取。 */
  pgs_subtitle_index?: number;
  run: RunSettingsInput;
  export: ExportSettings;
}

/** 内封文本软字幕无损导出为 SRT（不经过 OCR）。 */
export interface ExportTextSubtitleRequest {
  video_path: string;
  /** 0-based 字幕轨序号（对应 `ffmpeg -map 0:s:<index>`）。 */
  subtitle_index: number;
  /** 未传时后端写入视频同目录的 `<视频名>.track<index>.srt` 并自动避让同名文件。 */
  output_path?: string;
  ffmpeg_path?: string;
  ffprobe_path?: string;
}

export interface ExportTextSubtitleResult {
  output_path: string;
  elapsed_ms: number;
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

// ---------------------------------------------------------------------------
// 字幕校对工作台（Milestone 3B）。字段与 Rust `dto.rs` 一一对应。
// ---------------------------------------------------------------------------

/** 一条带时间的字幕；`text` 保留 `\n` 与 `{\anN}` 位置标签。 */
export interface SubtitleCueDto {
  /** 1-based 序号。 */
  index: number;
  start_ms: number;
  end_ms: number;
  text: string;
}

/** 字幕导出格式，与 Rust `SubtitleFormat` 的 snake_case 序列化一致。 */
export type SubtitleFormat = "srt" | "ass" | "vtt";

/** `load_subtitle_file` 返回值。 */
export interface LoadSubtitleResult {
  path: string;
  cues: SubtitleCueDto[];
}

/** `save_subtitle_file` 入参。 */
export interface SaveSubtitleRequest {
  path: string;
  format: SubtitleFormat;
  cues: SubtitleCueDto[];
  /** 是否写入 UTF-8 BOM（默认否）。 */
  bom?: boolean;
}

/** `save_subtitle_file` 返回值。 */
export interface SaveSubtitleResult {
  path: string;
  cue_count: number;
}

/** 单本已内置词典的安装状态。 */
export interface DictionaryInfoDto {
  code: string;
  name: string;
  installed: boolean;
  word_count?: number;
  file_size_bytes?: number;
}

/** `list_dictionaries` 返回值。 */
export interface DictionaryListDto {
  install_dir: string;
  dictionaries: DictionaryInfoDto[];
}

/** `download_dictionary` 返回值。 */
export interface DownloadDictionaryResult {
  code: string;
  path: string;
  word_count: number;
  file_size_bytes: number;
}

/** `spellcheck_cues` 入参。 */
export interface SpellcheckRequest {
  lang_code: string;
  cues: SubtitleCueDto[];
}

/** 单个拼写问题；字符下标为 Unicode 标量（含 0）。 */
export interface SpellcheckIssueDto {
  cue_index: number;
  word: string;
  start_char: number;
  end_char: number;
  suggestions: string[];
}

/** `spellcheck_cues` 返回值。 */
export interface SpellcheckResult {
  issues: SpellcheckIssueDto[];
}

/** AI 审阅建议分类。 */
export type ReviewCategory = "spelling" | "grammar" | "punctuation" | "casing" | "other";

/** 单条 AI 审阅建议。 */
export interface ReviewSuggestionDto {
  id: string;
  cue_index: number;
  category: ReviewCategory;
  before: string;
  after: string;
  reason?: string;
  /** 目标字幕存在多处 `before` 时指定的 0-based 出现序号；缺省时默认首处。 */
  occurrenceIndex?: number;
}

/** `start_ai_review` 入参。 */
export interface StartAiReviewRequest {
  cues: SubtitleCueDto[];
  profile_id?: string;
  model_override?: string;
  batch_size?: number;
  /** 本次审阅并发请求数；缺省使用设置中的 `review_concurrency`。 */
  concurrency?: number;
  language?: string;
  /** 仅重试指定批次（0-based）；缺省审阅全部批次。 */
  batch_indices?: number[];
}

/** `start_ai_review` 返回值。 */
export interface StartAiReviewResult {
  review_id: string;
  total_batches: number;
}

/** `proof://review_progress` 事件负载；token 计数为本次审阅累计值。 */
export interface ReviewProgressPayload {
  review_id: string;
  batch_index: number;
  total_batches: number;
  suggestions: ReviewSuggestionDto[];
  tokens: number;
  prompt_tokens: number;
  completion_tokens: number;
  error?: string;
  done: boolean;
  cancelled: boolean;
}
