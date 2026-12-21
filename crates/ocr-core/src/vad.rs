//! 基于 `tract-onnx` 的流式 Silero VAD（16 kHz）人声检测引擎。
//!
//! 模型采用官方 `snakers4/silero-vad`（MIT）`v6.3` 的 16 kHz 专用 opset 15 导出
//! `silero_vad_16k_op15.onnx`，直接内嵌进二进制。模型仅包含标准算子、不含动态
//! `sr` 分支的 `If` 节点，可直接由 `tract-onnx 0.23.11` 加载并执行。
//!
//! 推理约定（与官方 `utils_vad.py` 一致）：
//! - `input`: float32 `[1, 576]`，前 64 样本为此前上下文，后 512 样本为当前 32 ms 分块；
//! - `state`: float32 `[2, 1, 128]`，LSTM 隐藏状态；
//! - `sr`: int64 标量，固定 `16000`；
//! - 输出 `output`: float32 `[1, 1]` 人声概率；`stateN`: float32 `[2, 1, 128]` 新状态。

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, VecDeque};
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tract_onnx::prelude::*;

use crate::error::{OcrError, Result};
use crate::ffmpeg::{AudioPcmReader, FfmpegTools};

/// 内嵌的 Silero VAD 16 kHz opset 15 模型（1,250,932 bytes）。
const DEFAULT_MODEL_BYTES: &[u8] = include_bytes!("../assets/models/silero_vad.onnx");

#[cfg(test)]
const DEFAULT_MODEL_BYTES_LEN: usize = 1_250_932;
#[cfg(test)]
const DEFAULT_MODEL_SHA256: &str =
    "59892301a48e373121ff29ef512598b4e5ff7ebba1a461e05d490fb3c21b354b";

/// 固定 16 kHz 采样率。
pub const SAMPLE_RATE: u32 = 16_000;
/// 每个流式推理分块的采样点数（32 ms @ 16 kHz）。
pub const CHUNK_SAMPLES: usize = 512;
/// 每次推理携带的历史 context 采样点数。
pub const CONTEXT_SAMPLES: usize = 64;
/// 模型输入张量长度（64 context + 512 chunk）。
pub const MODEL_INPUT_SAMPLES: usize = CONTEXT_SAMPLES + CHUNK_SAMPLES;
/// 隐藏状态张量元素数（`2 * 1 * 128`）。
pub const STATE_LEN: usize = 2 * 128;
/// 分块时长（毫秒）。
pub const CHUNK_MS: f64 = CHUNK_SAMPLES as f64 * 1000.0 / SAMPLE_RATE as f64;

/// 人声时间戳采样时，人声总覆盖低于全片该比例则回退全片均匀采样。
const MIN_SPEECH_COVERAGE_RATIO: f64 = 0.10;
/// 配置项允许的最大时间窗口（ms）。
const MAX_WINDOW_MS: u64 = 60_000;
/// 前后留白允许的最大值（ms）。
const MAX_PAD_MS: u64 = 10_000;

type VadPlan = RunnableModel<TypedFact, Box<dyn TypedOp>>;

/// VAD 配置（与 `config.rs` 中的 JSON 配置保持字段同名兼容）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VadConfig {
    /// 是否启用 VAD（默认开启）。
    pub enabled: bool,
    /// 进入语音的概率阈值，默认 `0.35`，允许范围 `[0.05, 1.0]`。
    pub threshold: f32,
    /// 迟滞宽度，默认 `0.12`（退出阈值 `0.23`）；退出阈值 = `(threshold - hysteresis).clamp(0.01, threshold)`，恒不大于 `threshold`。
    pub hysteresis: f32,
    /// 最短语音时长（ms），默认 `64`（2 个 32ms 块即可成段，避免漏掉短叹词）。
    pub min_speech_ms: u64,
    /// 最短静音时长（ms），默认 `100`；连续静音达到该值才结束语音段。
    pub min_silence_ms: u64,
    /// 语音段前后扩展留白（ms），默认 `100`。
    pub pad_ms: u64,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self::with_tuned_defaults(true)
    }
}

impl VadConfig {
    /// 构造调优后的默认参数：降低进入阈值与最短语音时长以召回轻声/气声短叹词，
    /// 并扩大前后留白覆盖短词起止边缘。
    pub fn with_tuned_defaults(enabled: bool) -> Self {
        Self {
            enabled,
            threshold: 0.35,
            hysteresis: 0.12,
            min_speech_ms: 64,
            min_silence_ms: 100,
            pad_ms: 100,
        }
    }

    /// 将当前配置覆盖为调优后的参数，保留原有的 `enabled` 开关状态。
    pub fn apply_tuned_defaults(&mut self) {
        let enabled = self.enabled;
        *self = Self::with_tuned_defaults(enabled);
    }

    /// 是否为旧版（v1）出厂默认参数组合，用于上层对旧配置做一次性迁移。
    ///
    /// 仅精确匹配旧版 5 个数值默认参数（浮点亦要求精确相等），不比较 `enabled`。
    pub fn is_legacy_v1_params(&self) -> bool {
        self.threshold == 0.50
            && self.hysteresis == 0.15
            && self.min_speech_ms == 250
            && self.min_silence_ms == 100
            && self.pad_ms == 30
    }

    /// 校验配置参数是否为有限值并位于合理范围。
    pub fn validate(&self) -> Result<()> {
        if !self.threshold.is_finite() || self.threshold < 0.05 || self.threshold > 1.0 {
            return Err(OcrError::Config(format!(
                "VAD threshold 必须在 [0.05, 1.0] 范围内，当前为 {}",
                self.threshold
            )));
        }
        if !self.hysteresis.is_finite() || self.hysteresis < 0.0 || self.hysteresis > 1.0 {
            return Err(OcrError::Config(format!(
                "VAD hysteresis 必须在 [0, 1] 范围内，当前为 {}",
                self.hysteresis
            )));
        }
        if self.min_speech_ms > MAX_WINDOW_MS {
            return Err(OcrError::Config(format!(
                "VAD min_speech_ms 不能超过 {MAX_WINDOW_MS}，当前为 {}",
                self.min_speech_ms
            )));
        }
        if self.min_silence_ms > MAX_WINDOW_MS {
            return Err(OcrError::Config(format!(
                "VAD min_silence_ms 不能超过 {MAX_WINDOW_MS}，当前为 {}",
                self.min_silence_ms
            )));
        }
        if self.pad_ms > MAX_PAD_MS {
            return Err(OcrError::Config(format!(
                "VAD pad_ms 不能超过 {MAX_PAD_MS}，当前为 {}",
                self.pad_ms
            )));
        }
        Ok(())
    }
}

/// 人声时间区间（毫秒）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeechSegment {
    pub start_ms: u64,
    pub end_ms: u64,
}

/// 进程级共享的 Silero VAD 运行计划。
pub struct SileroVadModel {
    plan: Arc<VadPlan>,
}

impl SileroVadModel {
    /// 从内嵌 ONNX 字节构建运行计划并完成优化。
    pub fn new() -> Result<Self> {
        let mut cursor = Cursor::new(DEFAULT_MODEL_BYTES);
        let mut model = tract_onnx::onnx()
            .model_for_read(&mut cursor)
            .map_err(|e| OcrError::Parse(format!("Silero VAD 模型解析失败：{e}")))?;

        model
            .set_input_fact(
                0,
                InferenceFact::dt_shape(
                    f32::datum_type(),
                    tvec![TDim::Val(1), TDim::Val(MODEL_INPUT_SAMPLES as i64)],
                ),
            )
            .map_err(|e| OcrError::Parse(format!("Silero VAD input 形状设置失败：{e}")))?;
        model
            .set_input_fact(
                1,
                InferenceFact::dt_shape(
                    f32::datum_type(),
                    tvec![TDim::Val(2), TDim::Val(1), TDim::Val(128)],
                ),
            )
            .map_err(|e| OcrError::Parse(format!("Silero VAD state 形状设置失败：{e}")))?;
        let scalar_shape: Vec<TDim> = Vec::new();
        model
            .set_input_fact(2, InferenceFact::dt_shape(i64::datum_type(), scalar_shape))
            .map_err(|e| OcrError::Parse(format!("Silero VAD sr 形状设置失败：{e}")))?;

        let plan = model
            .into_optimized()
            .map_err(|e| OcrError::Parse(format!("Silero VAD 模型优化失败：{e}")))?
            .into_runnable()
            .map_err(|e| OcrError::Parse(format!("Silero VAD 模型编译失败：{e}")))?;

        Ok(Self { plan })
    }

    /// 进程级懒加载单例，首次调用时初始化并缓存编译后的计划。
    ///
    /// 初始化结果（成功或失败）都会被 `OnceLock` 永久缓存：若首次初始化失败，
    /// 后续调用直接返回同一错误而不重试，需重启进程后才会再次尝试加载。
    pub fn global() -> Result<&'static Self> {
        static GLOBAL: OnceLock<std::result::Result<SileroVadModel, String>> = OnceLock::new();
        let entry = GLOBAL.get_or_init(|| Self::new().map_err(|e| e.to_string()));
        match entry {
            Ok(model) => Ok(model),
            Err(msg) => Err(OcrError::Parse(msg.clone())),
        }
    }

    /// 创建一个轻量流式会话（共享同一份编译计划，独立维护 `state` 与 `context`）。
    pub fn session(&self) -> SileroVadSession {
        SileroVadSession {
            plan: Arc::clone(&self.plan),
            state: vec![0.0; STATE_LEN],
            context: vec![0.0; CONTEXT_SAMPLES],
        }
    }
}

/// 流式 VAD 共用推理状态：统一处理片长上限截断、零填充与有效样本统计。
///
/// `SileroVadSession::detect_pcm_f32` 与 `detect_speech_in_video` 都通过本结构逐块推理，
/// 保证界外样本在推理前已被零填充、末块零填充不计入有效音频时长。
struct StreamingVadChunks {
    /// 按 `clip_duration_ms` 换算的最大有效样本数。
    max_samples: u64,
    /// 当前分块在完整输入流中的起始样本下标（按真实读入样本累计）。
    chunk_start_sample: u64,
    /// 已保留并参与推理的真实样本数（不含零填充与界外样本）。
    valid_samples: u64,
    /// 逐分块人声概率（界外块不推理）。
    probs: Vec<f32>,
}

impl StreamingVadChunks {
    fn new(clip_duration_ms: u64) -> Self {
        let max_samples =
            ((clip_duration_ms as u128 * SAMPLE_RATE as u128) / 1000).min(u64::MAX as u128) as u64;
        Self {
            max_samples,
            chunk_start_sample: 0,
            valid_samples: 0,
            probs: Vec::new(),
        }
    }

    /// 推入一块最多 [`CHUNK_SAMPLES`] 样本（`buf[..n]` 为真实输入）：
    /// 按 `max_samples` 截断块内界外样本并零填充至整块后再推理。
    fn push_chunk(
        &mut self,
        session: &mut SileroVadSession,
        buf: &mut [f32; CHUNK_SAMPLES],
        n: usize,
    ) -> Result<()> {
        let n_u64 = n.min(CHUNK_SAMPLES) as u64;
        let remaining = self.max_samples.saturating_sub(self.chunk_start_sample);
        let keep = n_u64.min(remaining) as usize;
        self.chunk_start_sample = self.chunk_start_sample.saturating_add(n_u64);
        if keep == 0 {
            return Ok(());
        }
        self.valid_samples = self.valid_samples.saturating_add(keep as u64);
        // 界外样本与尾部零填充统一清零，避免污染本块推理。
        buf[keep..].fill(0.0);
        self.probs.push(session.infer_chunk(buf)?);
        Ok(())
    }

    /// 将完整 PCM 切片按 [`CHUNK_SAMPLES`] 分块压入共用截断/推理路径。
    fn push_pcm_slice(&mut self, session: &mut SileroVadSession, samples: &[f32]) -> Result<()> {
        let mut padded = [0.0f32; CHUNK_SAMPLES];
        for chunk in samples.chunks(CHUNK_SAMPLES) {
            padded.fill(0.0);
            padded[..chunk.len()].copy_from_slice(chunk);
            self.push_chunk(session, &mut padded, chunk.len())?;
        }
        Ok(())
    }

    /// 依据真实有效样本数换算有效音频终点并执行统一后处理。
    fn finish(self, clip_duration_ms: u64, cfg: &VadConfig) -> Vec<SpeechSegment> {
        let audio_duration_ms = ((self.valid_samples as u128 * 1000) / SAMPLE_RATE as u128)
            .min(clip_duration_ms as u128) as u64;
        postprocess_vad_probs_with_audio_end(
            &self.probs,
            CHUNK_MS,
            audio_duration_ms,
            clip_duration_ms,
            cfg,
        )
    }
}

/// 轻量流式 VAD 会话：保存 LSTM 状态与 64 样本上下文。
pub struct SileroVadSession {
    plan: Arc<VadPlan>,
    state: Vec<f32>,
    context: Vec<f32>,
}

impl SileroVadSession {
    /// 基于全局懒加载模型创建新会话。
    pub fn new() -> Result<Self> {
        Ok(SileroVadModel::global()?.session())
    }

    /// 基于已有模型创建会话。
    pub fn from_model(model: &SileroVadModel) -> Self {
        model.session()
    }

    /// 清空隐藏状态与上下文，恢复初始状态。
    pub fn reset(&mut self) {
        self.state.fill(0.0);
        self.context.fill(0.0);
    }

    /// 对单个 512 样本（32 ms）分块执行一次流式推理，返回人声概率。
    ///
    /// 内部会自动拼接并更新 64 样本历史 context 及 LSTM 隐藏状态。
    pub fn infer_chunk(&mut self, samples_512: &[f32]) -> Result<f32> {
        if samples_512.len() != CHUNK_SAMPLES {
            return Err(OcrError::Config(format!(
                "Silero VAD 分块长度必须为 {CHUNK_SAMPLES}，实际为 {}",
                samples_512.len()
            )));
        }
        if samples_512.iter().any(|s| !s.is_finite()) {
            return Err(OcrError::Config(
                "Silero VAD 输入采样包含 NaN/Inf".to_string(),
            ));
        }

        let mut input_data = Vec::with_capacity(MODEL_INPUT_SAMPLES);
        input_data.extend_from_slice(&self.context);
        input_data.extend_from_slice(samples_512);
        let input =
            tract_ndarray::Array2::<f32>::from_shape_vec((1, MODEL_INPUT_SAMPLES), input_data)
                .map_err(|e| OcrError::Parse(format!("Silero VAD input 张量形状错误：{e}")))?
                .into_tensor()
                .into();
        let state = tract_ndarray::Array3::<f32>::from_shape_vec((2, 1, 128), self.state.clone())
            .map_err(|e| OcrError::Parse(format!("Silero VAD state 张量形状错误：{e}")))?
            .into_tensor()
            .into();
        let sr = tract_ndarray::Array0::<i64>::from_shape_vec((), vec![SAMPLE_RATE as i64])
            .map_err(|e| OcrError::Parse(format!("Silero VAD sr 张量形状错误：{e}")))?
            .into_tensor()
            .into();

        let outputs = self
            .plan
            .run(tvec!(input, state, sr))
            .map_err(|e| OcrError::Parse(format!("Silero VAD 推理失败：{e}")))?;
        let prob_tensor = outputs
            .first()
            .ok_or_else(|| OcrError::Parse("Silero VAD 未返回概率输出".to_string()))?;
        let prob_view = prob_tensor
            .to_plain_array_view::<f32>()
            .map_err(|e| OcrError::Parse(format!("Silero VAD 概率输出类型错误：{e}")))?;
        if prob_view.shape() != [1, 1] {
            return Err(OcrError::Parse(format!(
                "Silero VAD 概率输出形状异常：{:?}，期望 [1, 1]",
                prob_view.shape()
            )));
        }
        let prob = prob_view
            .iter()
            .next()
            .copied()
            .ok_or_else(|| OcrError::Parse("Silero VAD 概率输出为空".to_string()))?;
        if !prob.is_finite() || !(0.0..=1.0).contains(&prob) {
            return Err(OcrError::Parse(format!(
                "Silero VAD 概率输出非法（需为 [0, 1] 内有限值）：{prob}"
            )));
        }

        let state_tensor = outputs
            .get(1)
            .ok_or_else(|| OcrError::Parse("Silero VAD 未返回 stateN 输出".to_string()))?;
        let state_view = state_tensor
            .to_plain_array_view::<f32>()
            .map_err(|e| OcrError::Parse(format!("Silero VAD stateN 输出类型错误：{e}")))?;
        if state_view.shape() != [2, 1, 128] {
            return Err(OcrError::Parse(format!(
                "Silero VAD stateN 输出形状异常：{:?}，期望 [2, 1, 128]",
                state_view.shape()
            )));
        }
        let new_state: Vec<f32> = state_view.iter().copied().collect();
        if new_state.iter().any(|v| !v.is_finite()) {
            return Err(OcrError::Parse(
                "Silero VAD stateN 输出包含 NaN/Inf".to_string(),
            ));
        }
        self.state.copy_from_slice(&new_state);
        self.context
            .copy_from_slice(&samples_512[CHUNK_SAMPLES - CONTEXT_SAMPLES..]);

        Ok(prob)
    }

    /// 对整段 16 kHz 单声道 PCM 流式推理并返回后处理后的人声区间。
    ///
    /// 每次调用都会先重置会话状态，保证同一段 PCM 的检测结果可复现。
    pub fn detect_pcm_f32(
        &mut self,
        samples: &[f32],
        duration_ms: Option<u64>,
        cfg: &VadConfig,
    ) -> Result<Vec<SpeechSegment>> {
        cfg.validate()?;
        if samples.iter().any(|s| !s.is_finite()) {
            return Err(OcrError::Config(
                "Silero VAD 输入 PCM 包含 NaN/Inf".to_string(),
            ));
        }
        self.reset();

        let clip_duration_ms = duration_ms
            .unwrap_or_else(|| (samples.len() as f64 * 1000.0 / SAMPLE_RATE as f64).round() as u64);
        if samples.is_empty() {
            return Ok(Vec::new());
        }

        let mut chunks = StreamingVadChunks::new(clip_duration_ms);
        chunks.push_pcm_slice(self, samples)?;
        Ok(chunks.finish(clip_duration_ms, cfg))
    }
}

/// 流式读取视频内音频并检测人声区间（无音轨或无音频直接返回空）。
///
/// 复用定长栈缓冲逐块推理，不在内存中缓存整段 PCM；始终读完 PCM 流再
/// `finish()`，确保 ffmpeg 正常退出、不会因提前关闭管道出现 SIGPIPE 误报。
pub fn detect_speech_in_video(
    tools: &FfmpegTools,
    video_path: &Path,
    duration_ms: u64,
    cfg: &VadConfig,
) -> Result<Vec<SpeechSegment>> {
    detect_speech_in_video_with_cancel(tools, video_path, duration_ms, cfg, || false)
}

/// 同 [`detect_speech_in_video`]，但在读取与推理循环中支持协作式取消。
///
/// 取消置位后会立即 kill 音频解码子进程以唤醒可能阻塞的 PCM 读取，随后回收
/// 监视线程、FFmpeg 子进程与 stderr 线程并返回 [`OcrError::Cancelled`]。
pub fn detect_speech_in_video_with_cancel<F>(
    tools: &FfmpegTools,
    video_path: &Path,
    duration_ms: u64,
    cfg: &VadConfig,
    is_cancelled: F,
) -> Result<Vec<SpeechSegment>>
where
    F: Fn() -> bool + Send + Sync,
{
    cfg.validate()?;
    if is_cancelled() {
        return Err(OcrError::Cancelled);
    }
    if duration_ms == 0 {
        return Ok(Vec::new());
    }
    if !tools.probe_has_audio(video_path)? {
        return Ok(Vec::new());
    }
    if is_cancelled() {
        return Err(OcrError::Cancelled);
    }

    let video_start_secs = tools.probe_video_start_time_secs(video_path)?;
    if is_cancelled() {
        return Err(OcrError::Cancelled);
    }
    let mut reader = AudioPcmReader::spawn(tools, video_path, SAMPLE_RATE, video_start_secs)?;
    let abort_handle = reader.abort_handle();
    let mut session = SileroVadSession::new()?;
    let mut chunks = StreamingVadChunks::new(duration_ms);
    let mut buf = [0.0f32; CHUNK_SAMPLES];
    let mut total_samples: u64 = 0;
    let mut non_finite_count: u64 = 0;
    let stop_watch = AtomicBool::new(false);

    let loop_result: Result<bool> = std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            while !stop_watch.load(Ordering::Relaxed) {
                if is_cancelled() {
                    abort_handle.kill();
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let loop_result = (|| -> Result<bool> {
            loop {
                if is_cancelled() {
                    return Ok(true);
                }
                let n = reader.read_chunk_f32(&mut buf)?;
                if is_cancelled() {
                    return Ok(true);
                }
                if n == 0 {
                    break;
                }
                total_samples = total_samples.saturating_add(n as u64);
                for sample in &mut buf[..n] {
                    if !sample.is_finite() {
                        *sample = 0.0;
                        non_finite_count += 1;
                    }
                }
                // 超出片长上限的样本在推理前截断，但仍继续排空管道以保证 ffmpeg 正常退出。
                chunks.push_chunk(&mut session, &mut buf, n)?;
                if is_cancelled() {
                    return Ok(true);
                }
            }
            Ok(false)
        })();
        stop_watch.store(true, Ordering::Relaxed);
        let _ = watcher.join();
        loop_result
    });

    match loop_result {
        Ok(false) => {}
        Ok(true) => {
            abort_handle.kill();
            drop(reader);
            return Err(OcrError::Cancelled);
        }
        Err(err) => {
            abort_handle.kill();
            drop(reader);
            if is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            return Err(err);
        }
    }
    reader.finish()?;
    if non_finite_count > 0 {
        tracing::warn!(
            non_finite_count,
            total_samples,
            "VAD 音频采样包含非有限值（NaN/Inf），已置零清洗"
        );
    }

    Ok(chunks.finish(duration_ms, cfg))
}

/// 将逐分块概率序列经迟滞双阈值、最短语音过滤、前后留白与区间合并后转为毫秒区间。
pub fn postprocess_vad_probs(
    probs: &[f32],
    chunk_ms: f64,
    total_duration_ms: u64,
    cfg: &VadConfig,
) -> Vec<SpeechSegment> {
    postprocess_vad_probs_with_audio_end(probs, chunk_ms, total_duration_ms, total_duration_ms, cfg)
}

/// 同 [`postprocess_vad_probs`]，但区分有效音频终点与片长裁剪边界：
///
/// - 状态机与语音段收口、最短语音时长均以 `audio_duration_ms` 为有效音频终点，
///   末块零填充不产生额外有效语音时长；
/// - EOF 时仍处于语音态但已进入静音累计的尾段不计入最短语音时长（短静音仍桥接保留）；
/// - 最后应用 `pad_ms` 留白时按 `clip_duration_ms` 截断（允许留白延伸进零填充尾）。
pub fn postprocess_vad_probs_with_audio_end(
    probs: &[f32],
    chunk_ms: f64,
    audio_duration_ms: u64,
    clip_duration_ms: u64,
    cfg: &VadConfig,
) -> Vec<SpeechSegment> {
    if probs.is_empty()
        || audio_duration_ms == 0
        || clip_duration_ms == 0
        || !chunk_ms.is_finite()
        || chunk_ms <= 0.0
        || cfg.validate().is_err()
    {
        return Vec::new();
    }

    let neg_threshold = (cfg.threshold - cfg.hysteresis).clamp(0.01, cfg.threshold);
    let min_silence_ms = cfg.min_silence_ms as f64;
    let audio_ms_f = audio_duration_ms as f64;
    let clip_ms_f = clip_duration_ms as f64;

    let mut raw_segments: Vec<(f64, f64, f64)> = Vec::new();
    let mut in_speech = false;
    let mut speech_start_ms = 0.0f64;
    let mut silence_run_ms = 0.0f64;
    let mut silence_start_ms = 0.0f64;

    for (i, &raw_prob) in probs.iter().enumerate() {
        let prob = if raw_prob.is_finite() { raw_prob } else { 0.0 };
        let chunk_start_ms = i as f64 * chunk_ms;
        if chunk_start_ms >= audio_ms_f {
            break;
        }
        let covered_ms = (audio_ms_f - chunk_start_ms).min(chunk_ms);
        if !in_speech {
            if prob >= cfg.threshold {
                in_speech = true;
                speech_start_ms = chunk_start_ms;
                silence_run_ms = 0.0;
            }
        } else if prob >= neg_threshold {
            silence_run_ms = 0.0;
        } else {
            if silence_run_ms == 0.0 {
                silence_start_ms = chunk_start_ms;
            }
            silence_run_ms += covered_ms;
            if silence_run_ms >= min_silence_ms {
                // 连续静音达到门限：语音段在静音串起点收口。
                raw_segments.push((speech_start_ms, silence_start_ms, silence_start_ms));
                in_speech = false;
                silence_run_ms = 0.0;
            }
        }
    }
    if in_speech {
        let eof_ms = (probs.len() as f64 * chunk_ms).min(audio_ms_f);
        let speech_end_ms = if silence_run_ms > 0.0 {
            silence_start_ms
        } else {
            eof_ms
        };
        raw_segments.push((speech_start_ms, eof_ms, speech_end_ms));
    }

    let min_speech_ms = cfg.min_speech_ms as f64;
    let pad_ms = cfg.pad_ms as f64;

    let mut padded: Vec<(u64, u64)> = Vec::new();
    for (start, end, speech_end) in raw_segments {
        let clamped_end = end.min(audio_ms_f);
        let speech_duration = (speech_end.min(audio_ms_f) - start).max(0.0);
        if speech_duration < min_speech_ms || clamped_end <= start {
            continue;
        }
        let start_ms =
            ((start - pad_ms).clamp(0.0, clip_ms_f).round() as u64).min(clip_duration_ms);
        let end_ms =
            ((clamped_end + pad_ms).clamp(0.0, clip_ms_f).round() as u64).min(clip_duration_ms);
        if end_ms > start_ms {
            padded.push((start_ms, end_ms));
        }
    }

    padded.sort_unstable_by_key(|&(start, end)| (start, end));
    let mut merged: Vec<SpeechSegment> = Vec::with_capacity(padded.len());
    for (start, end) in padded {
        if let Some(last) = merged.last_mut() {
            if start <= last.end_ms {
                if end > last.end_ms {
                    last.end_ms = end;
                }
                continue;
            }
        }
        merged.push(SpeechSegment {
            start_ms: start,
            end_ms: end,
        });
    }
    merged
}

/// 单次时间戳采样的最大点数上限，避免极端入参导致容量溢出。
pub const MAX_SAMPLE_TIMESTAMPS: usize = 4096;

/// 在全片/人声区间内采样最多 `count` 个严格递增的时间戳（ms）。
///
/// - 返回点数不超过 `count`，也不超过 `[win_start, win_end)`（即 `[0, duration_ms)`）
///   内可容纳的整数毫秒点数，并且始终不超过 [`MAX_SAMPLE_TIMESTAMPS`]；
/// - `segments` 有效且人声总覆盖达到全片至少 10% 时，按各段时长权重分配采样数量，
///   在每个段去掉 `trim_edge_ratio` 边缘后的内部均匀取材；
/// - `segments` 为空或人声覆盖过少时，平滑回退为全片等分采样；
/// - 若人声段过短导致去重后不足 `target` 个，先尽量从仍有可用整数点的人声段补齐；
///   仍不足时在全片有效窗口 `[win_start, win_end)` 内按最大间隙中点逐步补齐，
///   使补点覆盖全片而不是偏向片头；
/// - 结果全部落在 `[0, duration_ms)`，严格递增且去重。
pub fn sample_timestamps_in_speech(
    segments: &[SpeechSegment],
    duration_ms: u64,
    count: usize,
    trim_edge_ratio: f64,
) -> Vec<u64> {
    let win_start = 0u64;
    let win_end = duration_ms;
    if count == 0 || win_end <= win_start {
        return Vec::new();
    }
    let max_points = usize::try_from(win_end - win_start).unwrap_or(usize::MAX);
    let target = count.min(max_points).min(MAX_SAMPLE_TIMESTAMPS);
    if target == 0 {
        return Vec::new();
    }

    let valid_segments = sanitize_segments(segments, duration_ms);
    if valid_segments.is_empty() {
        return uniform_timestamps(duration_ms, target);
    }
    let speech_total: u64 = valid_segments.iter().map(|&(start, end)| end - start).sum();
    if (speech_total as f64) < duration_ms as f64 * MIN_SPEECH_COVERAGE_RATIO {
        return uniform_timestamps(duration_ms, target);
    }

    let trim_ratio = if trim_edge_ratio.is_finite() {
        trim_edge_ratio.clamp(0.0, 0.49)
    } else {
        0.0
    };
    let weights: Vec<f64> = valid_segments
        .iter()
        .map(|&(start, end)| {
            let len = (end - start) as f64;
            let trim = len * trim_ratio;
            (len - 2.0 * trim).max(1.0)
        })
        .collect();
    let total_weight: f64 = weights.iter().sum();
    if total_weight <= 0.0 {
        return uniform_timestamps(duration_ms, target);
    }

    let mut allocations = vec![0usize; valid_segments.len()];
    let mut remainders: Vec<(f64, usize)> = Vec::with_capacity(valid_segments.len());
    let mut assigned = 0usize;
    for (i, weight) in weights.iter().enumerate() {
        let exact = target as f64 * *weight / total_weight;
        let base = exact.floor() as usize;
        allocations[i] = base;
        assigned += base;
        remainders.push((exact - base as f64, i));
    }
    remainders.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    let mut cursor = 0usize;
    while assigned < target && !remainders.is_empty() {
        let idx = remainders[cursor % remainders.len()].1;
        allocations[idx] += 1;
        assigned += 1;
        cursor += 1;
    }

    let mut timestamps: Vec<u64> = Vec::with_capacity(target);
    for (i, &(seg_start, seg_end)) in valid_segments.iter().enumerate() {
        let n = allocations[i];
        if n == 0 {
            continue;
        }
        let len = (seg_end - seg_start) as f64;
        let trim = len * trim_ratio;
        let lo_f = seg_start as f64 + trim;
        let hi_f = seg_end as f64 - trim;
        let (lo_f, hi_f) = if hi_f > lo_f {
            (lo_f, hi_f)
        } else {
            let mid = (seg_start + seg_end) as f64 / 2.0;
            (mid, mid)
        };
        let lo = (lo_f.ceil() as u64).max(seg_start).min(duration_ms - 1);
        let hi = (hi_f.floor() as u64)
            .min(seg_end.saturating_sub(1))
            .min(duration_ms - 1);
        if lo > hi {
            continue;
        }
        for j in 0..n {
            let pos = lo_f + (j as f64 + 0.5) * (hi_f - lo_f) / n as f64;
            let ts = (pos.round() as u64).clamp(lo, hi);
            timestamps.push(ts);
        }
    }

    timestamps.sort_unstable();
    timestamps.dedup();
    if timestamps.len() < target {
        supplement_timestamps(&mut timestamps, &valid_segments, win_start, win_end, target);
    }
    timestamps
}

fn sanitize_segments(segments: &[SpeechSegment], duration_ms: u64) -> Vec<(u64, u64)> {
    let mut clipped: Vec<(u64, u64)> = segments
        .iter()
        .filter_map(|seg| {
            let start = seg.start_ms;
            let end = seg.end_ms.min(duration_ms);
            (end > start && start < duration_ms).then_some((start, end))
        })
        .collect();
    clipped.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(clipped.len());
    for (start, end) in clipped {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                if end > last.1 {
                    last.1 = end;
                }
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn uniform_timestamps(duration_ms: u64, count: usize) -> Vec<u64> {
    if count == 0 || duration_ms == 0 {
        return Vec::new();
    }
    let max_unique = usize::try_from(duration_ms).unwrap_or(usize::MAX);
    let target = count.min(max_unique);
    let mut out = Vec::with_capacity(target);
    for i in 0..target {
        let pos = ((i as f64 + 0.5) * duration_ms as f64 / target as f64).floor() as u64;
        out.push(pos.min(duration_ms - 1));
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn supplement_timestamps(
    out: &mut Vec<u64>,
    valid_segments: &[(u64, u64)],
    win_start: u64,
    win_end: u64,
    target: usize,
) {
    if out.len() >= target || win_end <= win_start {
        return;
    }
    let mut set: BTreeSet<u64> = out.iter().copied().collect();

    // 先尽量从仍有可用整数毫秒点的人声段补齐，并在各段间轮转保持均衡。
    // 仅保留尚有未占用整数点的段，避免每轮重复空扫已耗尽的段。
    let mut segments: VecDeque<(u64, u64)> = valid_segments
        .iter()
        .map(|&(start, end)| (start, end))
        .collect();
    while set.len() < target {
        let Some((mut cursor, seg_end)) = segments.pop_front() else {
            break;
        };
        while cursor < seg_end && set.contains(&cursor) {
            cursor = cursor.saturating_add(1);
        }
        if cursor < seg_end {
            set.insert(cursor);
            cursor = cursor.saturating_add(1);
            if cursor < seg_end {
                segments.push_back((cursor, seg_end));
            }
        }
    }

    // 仍不足时，在全片有效窗口内按最大间隙中点逐步补齐，避免偏向片头。
    if set.len() < target {
        // 堆元素：(未占用闭区间长度, Reverse(lo), lo, hi)，长度最大优先，
        // 长度相同时较早的 lo 优先。
        let mut heap: BinaryHeap<(u64, Reverse<u64>, u64, u64)> = BinaryHeap::new();
        fn push_gap(heap: &mut BinaryHeap<(u64, Reverse<u64>, u64, u64)>, lo: u64, hi: u64) {
            if lo <= hi {
                heap.push((hi - lo + 1, Reverse(lo), lo, hi));
            }
        }
        let mut prev = win_start;
        for &point in &set {
            if point < prev {
                continue;
            }
            if point >= win_end {
                break;
            }
            if point > prev {
                push_gap(&mut heap, prev, point - 1);
            }
            prev = point + 1;
            if prev >= win_end {
                break;
            }
        }
        if prev < win_end {
            push_gap(&mut heap, prev, win_end - 1);
        }
        while set.len() < target {
            let Some((_, Reverse(_), lo, hi)) = heap.pop() else {
                break;
            };
            let mid = lo + (hi - lo) / 2;
            set.insert(mid);
            if mid > lo {
                push_gap(&mut heap, lo, mid - 1);
            }
            if mid < hi {
                push_gap(&mut heap, mid + 1, hi);
            }
        }
    }
    *out = set.into_iter().collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha256_hex(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    /// 旧版出厂默认参数，用于固定既有边界测试的语义。
    fn base_cfg() -> VadConfig {
        VadConfig {
            enabled: true,
            threshold: 0.50,
            hysteresis: 0.15,
            min_speech_ms: 250,
            min_silence_ms: 100,
            pad_ms: 30,
        }
    }

    /// 生成带类人声基频（~220 Hz）、共振峰加权谐波与音节包络的合成信号。
    fn synthetic_voiced_signal(seconds: f64) -> Vec<f32> {
        let sample_rate = SAMPLE_RATE as f64;
        let n = (seconds * sample_rate) as usize;
        let f0 = 220.0f64;
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f64 / sample_rate;
            let mut sample = 0.0f64;
            for k in 1..=20 {
                let f = f0 * k as f64;
                if f >= sample_rate / 2.0 {
                    break;
                }
                let formant = 1.0
                    + 2.0 * (-((f - 600.0) / 300.0).powi(2)).exp()
                    + 1.5 * (-((f - 1500.0) / 400.0).powi(2)).exp()
                    + 1.0 * (-((f - 2500.0) / 500.0).powi(2)).exp();
                sample += (1.0 / k as f64) * formant * (2.0 * std::f64::consts::PI * f * t).sin();
            }
            let env = 0.6 + 0.4 * (2.0 * std::f64::consts::PI * 3.5 * t).sin();
            out.push((sample * env) as f32);
        }
        let rms = (out.iter().map(|v| v * v).sum::<f32>() / out.len().max(1) as f32).sqrt();
        let scale = if rms > 1e-6 { 0.12 / rms } else { 0.0 };
        for v in &mut out {
            *v *= scale;
        }
        out
    }

    #[test]
    fn embedded_model_length_and_sha256_match_manifest() {
        assert_eq!(DEFAULT_MODEL_BYTES.len(), DEFAULT_MODEL_BYTES_LEN);
        assert_eq!(sha256_hex(DEFAULT_MODEL_BYTES), DEFAULT_MODEL_SHA256);
    }

    #[test]
    fn vad_config_defaults_and_validation() {
        let cfg = VadConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.threshold, 0.35);
        assert_eq!(cfg.hysteresis, 0.12);
        assert_eq!(cfg.min_speech_ms, 64);
        assert_eq!(cfg.min_silence_ms, 100);
        assert_eq!(cfg.pad_ms, 100);
        cfg.validate().expect("默认配置应通过校验");

        let mut bad = cfg.clone();
        bad.threshold = f32::NAN;
        assert!(bad.validate().is_err());
        bad.threshold = 0.0;
        assert!(bad.validate().is_err());
        bad.threshold = 1.1;
        assert!(bad.validate().is_err());

        let mut bad = cfg.clone();
        bad.hysteresis = f32::INFINITY;
        assert!(bad.validate().is_err());
        bad.hysteresis = -0.1;
        assert!(bad.validate().is_err());
        bad.hysteresis = 1.1;
        assert!(bad.validate().is_err());

        let mut hysteresis_below_threshold_floor = cfg.clone();
        hysteresis_below_threshold_floor.threshold = 0.1;
        hysteresis_below_threshold_floor.hysteresis = 0.15;
        hysteresis_below_threshold_floor
            .validate()
            .expect("退出阈值由 clamp 到 threshold 兜底，hysteresis 可大于 threshold");

        let mut bad = cfg.clone();
        bad.min_speech_ms = MAX_WINDOW_MS + 1;
        assert!(bad.validate().is_err());
        bad = cfg.clone();
        bad.min_silence_ms = MAX_WINDOW_MS + 1;
        assert!(bad.validate().is_err());
        bad = cfg.clone();
        bad.pad_ms = MAX_PAD_MS + 1;
        assert!(bad.validate().is_err());

        let mut ok = cfg;
        ok.threshold = 1.0;
        ok.hysteresis = 1.0;
        ok.validate()
            .expect("hysteresis == threshold 仍可用下限阈值");
    }

    #[test]
    fn model_loads_and_silence_returns_no_speech() {
        let cfg = base_cfg();
        let silence = vec![0.0f32; SAMPLE_RATE as usize * 2];
        let mut session = SileroVadSession::new().expect("加载 Silero VAD 全局模型");
        let segments = session
            .detect_pcm_f32(&silence, Some(2000), &cfg)
            .expect("静音推理应成功");
        assert!(segments.is_empty(), "静音不应产生人声段：{segments:?}");

        let mut probe = SileroVadSession::new().expect("创建探针会话");
        let mut max_prob = 0.0f32;
        for _ in 0..20 {
            let p = probe
                .infer_chunk(&[0.0f32; CHUNK_SAMPLES])
                .expect("静音分块推理");
            assert!(p.is_finite());
            max_prob = max_prob.max(p);
        }
        assert!(max_prob < 0.15, "静音概率应保持很低，实际峰值 {max_prob}");
    }

    #[test]
    fn model_responds_to_voiced_signal_without_nan() {
        let silence = vec![0.0f32; CHUNK_SAMPLES];
        let voiced_full = synthetic_voiced_signal(0.75);
        let mut session = SileroVadSession::new().expect("创建会话");
        let mut silence_max = 0.0f32;
        for _ in 0..8 {
            let p = session.infer_chunk(&silence).expect("静音推理");
            assert!(p.is_finite());
            silence_max = silence_max.max(p);
        }

        session.reset();
        let mut voiced_max = 0.0f32;
        for chunk in voiced_full.chunks(CHUNK_SAMPLES) {
            let mut padded = [0.0f32; CHUNK_SAMPLES];
            padded[..chunk.len()].copy_from_slice(chunk);
            let p = session.infer_chunk(&padded).expect("类人声推理");
            assert!(p.is_finite(), "概率输出不应为 NaN/Inf");
            voiced_max = voiced_max.max(p);
        }
        assert!(
            voiced_max > silence_max,
            "类人声信号响应应高于静音：voiced={voiced_max}, silence={silence_max}"
        );
        assert!(
            voiced_max > 0.10,
            "类人声信号应产生可观测置信度：{voiced_max}"
        );

        let mut detect_session = SileroVadSession::new().expect("创建检测会话");
        let pcm = synthetic_voiced_signal(1.0);
        let segments = detect_session
            .detect_pcm_f32(&pcm, None, &base_cfg())
            .expect("整段推理不应 panic");
        for seg in segments {
            assert!(seg.start_ms < seg.end_ms);
            assert!(seg.end_ms <= 1_000);
        }
    }

    #[test]
    fn reset_restores_initial_state_for_identical_results() {
        let cfg = VadConfig {
            enabled: true,
            threshold: 0.35,
            min_speech_ms: 64,
            ..VadConfig::default()
        };
        let pcm = synthetic_voiced_signal(1.0);
        let mut session = SileroVadSession::new().expect("创建会话");
        let first = session
            .detect_pcm_f32(&pcm, Some(1000), &cfg)
            .expect("首次推理");
        assert!(session.state.iter().any(|&v| v != 0.0));
        session.reset();
        assert!(session.state.iter().all(|&v| v == 0.0));
        assert!(session.context.iter().all(|&v| v == 0.0));
        let second = session
            .detect_pcm_f32(&pcm, Some(1000), &cfg)
            .expect("重置后推理");
        assert_eq!(first, second, "reset 后两次推理结果应完全一致");

        let raw_chunk: Vec<f32> = synthetic_voiced_signal(0.032)[..CHUNK_SAMPLES].to_vec();
        let mut a = SileroVadSession::new().expect("创建会话 A");
        let p1 = a.infer_chunk(&raw_chunk).expect("首次分块");
        let _ = a.infer_chunk(&raw_chunk).expect("改变状态");
        a.reset();
        let p1_again = a.infer_chunk(&raw_chunk).expect("reset 后分块");
        assert_eq!(p1, p1_again, "reset 后同一分块概率应一致");
    }

    #[test]
    fn detect_pads_tail_short_chunk_and_validates_input() {
        let mut session = SileroVadSession::new().expect("创建会话");
        let cfg = base_cfg();
        let samples = vec![0.0f32; CHUNK_SAMPLES + 100];
        let segments = session
            .detect_pcm_f32(&samples, None, &cfg)
            .expect("非整块尾部应零填充处理");
        assert!(segments.is_empty());

        assert!(session.detect_pcm_f32(&[f32::NAN], Some(10), &cfg).is_err());
        assert!(session.infer_chunk(&[0.0f32; 100]).is_err());

        let mut invalid_cfg = cfg;
        invalid_cfg.threshold = f32::NAN;
        assert!(session
            .detect_pcm_f32(&samples, None, &invalid_cfg)
            .is_err());
    }

    #[test]
    fn vad_config_rejects_low_threshold_and_deserializes_partial_json() {
        let low = VadConfig {
            threshold: 0.03,
            ..VadConfig::default()
        };
        assert!(
            low.validate().is_err(),
            "threshold 低于 0.05 应被 validate 拦截"
        );

        let empty: VadConfig = serde_json::from_str("{}").expect("空 JSON 应使用默认值");
        assert_eq!(empty, VadConfig::default());

        let partial: VadConfig =
            serde_json::from_str(r#"{"enabled": true}"#).expect("局部 JSON 应补齐默认值");
        let expected = VadConfig {
            enabled: true,
            ..VadConfig::default()
        };
        assert_eq!(partial, expected);
    }

    #[test]
    fn postprocess_recalls_soft_short_interjections_under_tuned_defaults() {
        let tuned = VadConfig::default();
        let legacy = base_cfg();
        assert!(legacy.is_legacy_v1_params());
        assert!(!tuned.is_legacy_v1_params());

        // 80ms / 112ms / 160ms（3–5 块）轻声、气声短叹词（如「哼」「哎」），
        // 概率处于 0.38–0.48，低于旧阈值 0.50 但高于新阈值 0.35。
        for (chunk_count, prob) in [(3usize, 0.38f32), (4, 0.42), (5, 0.48)] {
            let probs = vec![prob; chunk_count];
            let audio_ms = chunk_count as u64 * 32;
            let clip_ms = audio_ms + 100;
            assert!(
                postprocess_vad_probs(&probs, 32.0, audio_ms, &legacy).is_empty(),
                "旧默认参数应丢弃 {audio_ms}ms 轻声短叹词"
            );
            assert_eq!(
                postprocess_vad_probs_with_audio_end(&probs, 32.0, audio_ms, clip_ms, &tuned),
                vec![SpeechSegment {
                    start_ms: 0,
                    end_ms: audio_ms + 100,
                }],
                "新默认参数应召回 {audio_ms}ms 轻声短叹词并附加 pad_ms=100 留白"
            );
        }

        // 两段短叹词中间静音 128ms >= min_silence_ms(100) 会先断开，
        // 但前后各 100ms 留白使区间重叠，最终应合并为一段。
        let mut split_probs = vec![0.42f32; 4];
        split_probs.extend([0.10f32; 4]);
        split_probs.extend([0.42f32; 4]);
        let audio_ms = split_probs.len() as u64 * 32;
        let segs = postprocess_vad_probs_with_audio_end(
            &split_probs,
            32.0,
            audio_ms,
            audio_ms + 100,
            &tuned,
        );
        assert_eq!(
            segs,
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: audio_ms + 100,
            }],
            "重叠的 pad 区间应合并为单段"
        );
    }

    #[test]
    fn postprocess_tuned_min_speech_keeps_two_chunks_and_drops_single_pulse() {
        let cfg = VadConfig::default();
        // 64ms（2 块）恰好达到 min_speech_ms=64：保留并附加 100ms 尾部留白。
        let two_chunks = [0.9f32; 2];
        assert_eq!(
            postprocess_vad_probs_with_audio_end(&two_chunks, 32.0, 64, 200, &cfg),
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: 164,
            }]
        );
        // 32ms（1 块）孤立脉冲仍短于 min_speech_ms=64：过滤。
        let one_chunk = [0.9f32; 1];
        assert!(
            postprocess_vad_probs_with_audio_end(&one_chunk, 32.0, 32, 200, &cfg).is_empty(),
            "单块 32ms 孤立噪声脉冲仍应被过滤"
        );
    }

    #[test]
    fn postprocess_eof_trailing_silence_cannot_satisfy_min_speech() {
        let cfg = VadConfig::default();
        // 32ms 高概率语音 + 32ms 低概率尾段：低概率尾段不能补足 min_speech_ms=64。
        assert!(
            postprocess_vad_probs_with_audio_end(&[0.9f32, 0.1], 32.0, 64, 300, &cfg).is_empty(),
            "EOF 静音尾段不应让 32ms 短脉冲通过最短语音过滤"
        );
        // 两块高概率语音仍应保留。
        assert_eq!(
            postprocess_vad_probs_with_audio_end(&[0.9f32, 0.9], 32.0, 64, 300, &cfg),
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: 164,
            }],
            "两块高概率语音应及时长 64ms 并附加 pad_ms=100 留白"
        );
    }

    #[test]
    fn is_legacy_v1_params_matches_only_exact_legacy_factory_values() {
        let legacy = base_cfg();
        assert!(legacy.is_legacy_v1_params());
        assert!(
            VadConfig {
                enabled: false,
                ..legacy.clone()
            }
            .is_legacy_v1_params(),
            "辅助方法只比较 5 个数值参数，不受 enabled 影响"
        );
        assert!(!VadConfig::default().is_legacy_v1_params());
        assert!(!VadConfig::with_tuned_defaults(false).is_legacy_v1_params());
        assert!(
            !VadConfig {
                threshold: 0.5000005,
                ..legacy.clone()
            }
            .is_legacy_v1_params(),
            "仅落入旧容差内的自定义 threshold 不应视为旧默认"
        );
        assert!(
            !VadConfig {
                hysteresis: 0.1500005,
                ..legacy.clone()
            }
            .is_legacy_v1_params(),
            "仅落入旧容差内的自定义 hysteresis 不应视为旧默认"
        );

        let mutations: [(&str, VadConfig); 5] = [
            (
                "threshold",
                VadConfig {
                    threshold: 0.49,
                    ..legacy.clone()
                },
            ),
            (
                "hysteresis",
                VadConfig {
                    hysteresis: 0.14,
                    ..legacy.clone()
                },
            ),
            (
                "min_speech_ms",
                VadConfig {
                    min_speech_ms: 251,
                    ..legacy.clone()
                },
            ),
            (
                "min_silence_ms",
                VadConfig {
                    min_silence_ms: 99,
                    ..legacy.clone()
                },
            ),
            (
                "pad_ms",
                VadConfig {
                    pad_ms: 31,
                    ..legacy.clone()
                },
            ),
        ];
        for (field, mutated) in mutations {
            assert!(
                !mutated.is_legacy_v1_params(),
                "修改 {field} 后不应再被识别为旧版默认参数"
            );
        }

        let mut applied = legacy.clone();
        applied.enabled = false;
        applied.apply_tuned_defaults();
        assert_eq!(applied, VadConfig::with_tuned_defaults(false));
    }

    #[test]
    fn postprocess_hysteresis_keeps_speech_alive_at_040() {
        let cfg = base_cfg();
        let mut probs = vec![0.9f32; 8];
        probs.extend([0.40f32; 6]);
        probs.extend([0.9f32; 8]);
        let total = probs.len() as u64 * 32;
        let segments = postprocess_vad_probs(&probs, 32.0, total, &cfg);
        assert_eq!(
            segments,
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: total
            }],
            "0.40 高于退出阈值 0.35，不应中断语音"
        );

        // 未进入语音时，0.40 < threshold(0.50) 不应触发语音。
        let below_entry = vec![0.40f32; 20];
        assert!(postprocess_vad_probs(&below_entry, 32.0, 640, &cfg).is_empty());
    }

    #[test]
    fn postprocess_bridges_short_silence_and_breaks_long_silence() {
        let cfg = base_cfg();
        // 96ms < min_silence_ms(100)：桥接
        let mut bridged = vec![0.9f32; 8];
        bridged.extend([0.10f32; 3]);
        bridged.extend([0.9f32; 8]);
        let total = bridged.len() as u64 * 32;
        let segs = postprocess_vad_probs(&bridged, 32.0, total, &cfg);
        assert_eq!(
            segs,
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: total
            }]
        );

        // 128ms >= min_silence_ms(100)：断开为两段
        let mut split = vec![0.9f32; 8];
        split.extend([0.10f32; 4]);
        split.extend([0.9f32; 8]);
        let total = split.len() as u64 * 32;
        let segs = postprocess_vad_probs(&split, 32.0, total, &cfg);
        assert_eq!(
            segs,
            vec![
                SpeechSegment {
                    start_ms: 0,
                    end_ms: 256 + 30
                },
                SpeechSegment {
                    start_ms: 384 - 30,
                    end_ms: total
                }
            ]
        );
    }

    #[test]
    fn postprocess_filters_short_noise_pulses() {
        let cfg = base_cfg();
        // 224ms < min_speech_ms(250)：丢弃
        let short = vec![0.9f32; 7];
        assert!(postprocess_vad_probs(&short, 32.0, 224, &cfg).is_empty());

        // 256ms >= 250：保留
        let long = vec![0.9f32; 8];
        assert_eq!(
            postprocess_vad_probs(&long, 32.0, 256, &cfg),
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: 256
            }]
        );

        // 精确边界：250ms 保留、249ms 丢弃
        let cfg_boundary = VadConfig {
            enabled: true,
            min_speech_ms: 250,
            min_silence_ms: 100,
            pad_ms: 0,
            ..VadConfig::default()
        };
        assert_eq!(
            postprocess_vad_probs(&[0.9f32; 10], 25.0, 250, &cfg_boundary),
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: 250
            }]
        );
        assert!(postprocess_vad_probs(&[0.9f32; 9], 25.0, 225, &cfg_boundary).is_empty());
    }

    #[test]
    fn postprocess_does_not_count_zero_padded_tail_as_valid_audio() {
        let cfg = VadConfig {
            enabled: true,
            min_speech_ms: 250,
            pad_ms: 30,
            ..VadConfig::default()
        };
        // 240ms 真实音频 = 8 个 32ms 分块（末块仅半块真实样本，其余零填充），全高概率。
        let probs = vec![0.9f32; 8];
        let segs = postprocess_vad_probs_with_audio_end(&probs, CHUNK_MS, 240, 1000, &cfg);
        assert!(
            segs.is_empty(),
            "240ms < min_speech_ms=250 不应因末块零填充凑成 256ms 误通过：{segs:?}"
        );

        // 对照：有效音频达到 256ms 时保留，留白按 clip_duration_ms 截断而非按音频终点。
        let segs = postprocess_vad_probs_with_audio_end(&probs, CHUNK_MS, 256, 1000, &cfg);
        assert_eq!(
            segs,
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: 286
            }],
            "256ms 语音 + 30ms 留白 = 286ms，未超过片长 1000ms"
        );

        // 留白超过片长时按 clip_duration_ms 截断。
        let clipped = postprocess_vad_probs_with_audio_end(&probs, CHUNK_MS, 256, 270, &cfg);
        assert_eq!(
            clipped,
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: 270
            }]
        );

        // 状态机在 audio_duration_ms 处提前忽略后续分块。
        let long = vec![0.9f32; 16];
        let ignored = postprocess_vad_probs_with_audio_end(&long, CHUNK_MS, 240, 1000, &cfg);
        assert!(
            ignored.is_empty(),
            "超过有效音频终点的分块不应计入：{ignored:?}"
        );
    }

    #[test]
    fn postprocess_applies_padding_clips_and_merges_overlap() {
        let cfg = base_cfg();
        // 中间段前后各扩展 30ms，不触边
        let mut probs = vec![0.0f32; 8];
        probs.extend([0.9f32; 8]);
        probs.extend([0.0f32; 4]);
        let total = probs.len() as u64 * 32;
        let segs = postprocess_vad_probs(&probs, 32.0, total, &cfg);
        assert_eq!(
            segs,
            vec![SpeechSegment {
                start_ms: 256 - 30,
                end_ms: 512 + 30
            }]
        );

        // 前后留白把两段间隙桥接成重叠区间并合并
        let merge_cfg = VadConfig {
            enabled: true,
            threshold: 0.50,
            hysteresis: 0.15,
            min_speech_ms: 50,
            min_silence_ms: 50,
            pad_ms: 30,
        };
        let mut merge_probs = vec![0.9f32; 4];
        merge_probs.extend([0.0f32; 2]);
        merge_probs.extend([0.9f32; 4]);
        let total = merge_probs.len() as u64 * 25;
        let segs = postprocess_vad_probs(&merge_probs, 25.0, total, &merge_cfg);
        assert_eq!(
            segs,
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: total
            }],
            "两段经 30ms 留白后重叠应合并为一段"
        );
    }

    #[test]
    fn postprocess_ignores_chunks_after_total_duration() {
        let cfg = VadConfig {
            enabled: true,
            min_speech_ms: 50,
            min_silence_ms: 20,
            pad_ms: 0,
            ..VadConfig::default()
        };
        // 96ms 语音后进入跨越 total_duration_ms(100) 的低概率分块，后续还有更多低概率块。
        let mut probs = vec![0.9f32; 3];
        probs.extend([0.0f32; 5]);
        let segs = postprocess_vad_probs(&probs, 32.0, 100, &cfg);
        assert_eq!(
            segs,
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: 100
            }],
            "截断点后的低概率块不应累计静音或影响段尾"
        );
    }

    #[test]
    fn postprocess_closes_eof_segment_and_clips_to_total_duration() {
        let cfg = VadConfig {
            enabled: true,
            min_speech_ms: 100,
            pad_ms: 30,
            ..VadConfig::default()
        };
        // 3 个静音块后开始语音，EOF 时仍处于语音中，总时长人为截断为 300ms
        let mut probs = vec![0.0f32; 3];
        probs.extend([0.9f32; 10]);
        let segs = postprocess_vad_probs(&probs, 32.0, 300, &cfg);
        assert_eq!(
            segs,
            vec![SpeechSegment {
                start_ms: 96 - 30,
                end_ms: 300
            }],
            "EOF 进行中语音段应正常收口并裁剪到 total_duration_ms"
        );

        // 段起始处贴近 0 时，左留白裁切到 0
        let mut lead = vec![0.0f32; 1];
        lead.extend([0.9f32; 8]);
        let segs = postprocess_vad_probs(&lead, 32.0, 288, &cfg);
        assert_eq!(
            segs,
            vec![SpeechSegment {
                start_ms: 2,
                end_ms: 288
            }]
        );
        let from_zero = vec![0.9f32; 8];
        let segs = postprocess_vad_probs(&from_zero, 32.0, 256, &cfg);
        assert_eq!(
            segs,
            vec![SpeechSegment {
                start_ms: 0,
                end_ms: 256
            }],
            "左留白扩展为负时应裁切到 0"
        );
    }

    #[test]
    fn sample_timestamps_empty_segments_falls_back_to_uniform() {
        let ts = sample_timestamps_in_speech(&[], 1000, 5, 0.1);
        assert_eq!(ts.len(), 5);
        assert!(ts.windows(2).all(|w| w[0] < w[1]), "应严格递增：{ts:?}");
        assert!(ts.iter().all(|&t| t < 1000), "应落在合法范围：{ts:?}");
        assert_eq!(ts, vec![100, 300, 500, 700, 900]);

        assert!(sample_timestamps_in_speech(&[], 0, 5, 0.1).is_empty());
        assert!(sample_timestamps_in_speech(&[], 1000, 0, 0.1).is_empty());
    }

    #[test]
    fn sample_timestamps_weights_multiple_speech_segments() {
        let segments = vec![
            SpeechSegment {
                start_ms: 100,
                end_ms: 300,
            },
            SpeechSegment {
                start_ms: 600,
                end_ms: 900,
            },
        ];
        let ts = sample_timestamps_in_speech(&segments, 1000, 10, 0.0);
        assert_eq!(ts.len(), 10);
        assert!(ts.windows(2).all(|w| w[0] < w[1]), "应严格递增：{ts:?}");
        assert!(ts.iter().all(|&t| t < 1000));
        let in_first = ts.iter().filter(|&&t| (100..300).contains(&t)).count();
        let in_second = ts.iter().filter(|&&t| (600..900).contains(&t)).count();
        assert_eq!(in_first, 4, "第一段权重 200/500 应分得 4 个：{ts:?}");
        assert_eq!(in_second, 6, "第二段权重 300/500 应分得 6 个：{ts:?}");
        assert_eq!(in_first + in_second, ts.len());
    }

    #[test]
    fn sample_timestamps_supplements_tiny_speech_and_respects_trim() {
        // 人声覆盖仅 1%，回退全片均匀采样
        let tiny = vec![SpeechSegment {
            start_ms: 10,
            end_ms: 20,
        }];
        let ts = sample_timestamps_in_speech(&tiny, 1000, 6, 0.1);
        assert_eq!(ts.len(), 6);
        assert!(ts.windows(2).all(|w| w[0] < w[1]));
        assert!(ts.iter().all(|&t| t < 1000));

        // 采样数超过段内可用毫秒数时，先由人声段可用点补齐，再在全片按最大间隙补点且保持严格递增
        let small = vec![SpeechSegment {
            start_ms: 10,
            end_ms: 13,
        }];
        let ts = sample_timestamps_in_speech(&small, 20, 10, 0.0);
        assert_eq!(ts.len(), 10);
        assert!(ts.windows(2).all(|w| w[0] < w[1]));
        assert!(ts.iter().all(|&t| t < 20));

        // trim_edge_ratio 将采样限制到段内部（避开边界）
        let one = vec![SpeechSegment {
            start_ms: 200,
            end_ms: 800,
        }];
        let ts = sample_timestamps_in_speech(&one, 1000, 5, 0.2);
        assert_eq!(ts.len(), 5);
        assert!(ts.iter().all(|&t| (320..=680).contains(&t)), "{ts:?}");
        assert!(ts.windows(2).all(|w| w[0] < w[1]));

        // 重叠输入段应先去重合并再采样
        let overlapping = vec![
            SpeechSegment {
                start_ms: 100,
                end_ms: 400,
            },
            SpeechSegment {
                start_ms: 300,
                end_ms: 600,
            },
        ];
        let ts = sample_timestamps_in_speech(&overlapping, 1000, 5, 0.0);
        assert_eq!(ts.len(), 5);
        assert!(ts.windows(2).all(|w| w[0] < w[1]));
        assert!(ts.iter().all(|&t| (100..600).contains(&t)), "{ts:?}");
    }

    #[test]
    fn sample_timestamps_count_max_does_not_panic() {
        let segments = vec![SpeechSegment {
            start_ms: 0,
            end_ms: 3,
        }];
        let ts = sample_timestamps_in_speech(&segments, 20, usize::MAX, 0.0);
        assert_eq!(ts.len(), 20);
        assert!(ts.windows(2).all(|w| w[0] < w[1]));
        assert!(ts.iter().all(|&t| t < 20));

        let fallback = sample_timestamps_in_speech(&[], 64, usize::MAX, 0.0);
        assert_eq!(fallback.len(), 64);
        assert!(fallback.windows(2).all(|w| w[0] < w[1]));

        let edge = sample_timestamps_in_speech(
            &[SpeechSegment {
                start_ms: 1,
                end_ms: 2,
            }],
            2,
            2,
            0.0,
        );
        assert_eq!(edge, vec![0, 1]);
    }

    #[test]
    fn sample_timestamps_gap_padding_includes_zero_head() {
        let segments = vec![SpeechSegment {
            start_ms: 2,
            end_ms: 3,
        }];
        let ts = sample_timestamps_in_speech(&segments, 4, 4, 0.0);
        assert_eq!(ts, vec![0, 1, 2, 3]);
    }

    #[test]
    fn sample_timestamps_extreme_duration_and_count_capped() {
        let ts = sample_timestamps_in_speech(&[], u64::MAX, usize::MAX, 0.0);
        assert_eq!(ts.len(), MAX_SAMPLE_TIMESTAMPS);
        assert!(ts.windows(2).all(|w| w[0] < w[1]), "应严格递增");
        assert!(ts.iter().all(|&t| t < u64::MAX));
    }

    #[test]
    fn sample_timestamps_supplement_spreads_across_full_window() {
        // 人声仅在片头 [0, 3)，覆盖 15% 进入人声权重采样；补点应按最大间隙分布到全片。
        let segments = vec![SpeechSegment {
            start_ms: 0,
            end_ms: 3,
        }];
        let ts = sample_timestamps_in_speech(&segments, 20, 10, 0.0);
        assert_eq!(ts.len(), 10);
        assert!(ts.windows(2).all(|w| w[0] < w[1]), "{ts:?}");
        assert!(ts.iter().all(|&t| t < 20), "{ts:?}");
        let latter_half = ts.iter().filter(|&&t| t >= 10).count();
        assert!(latter_half >= 3, "补点应覆盖全片而非偏向片头：{ts:?}");
        assert!(ts.last().copied().unwrap_or(0) >= 15, "{ts:?}");
    }

    #[test]
    fn streaming_truncation_prevents_out_of_clip_samples_from_polluting_last_chunk() {
        // 1024 样本 = 64ms；duration_ms = 33ms → max_samples = 528。
        // 前 528 样本完全相同，528..1024 一组为 0、一组为大幅振荡；
        // 末块（512..1024）仅前 16 样本有效，其余界外样本必须推理前置零。
        let clip_duration_ms = 33;
        let source = synthetic_voiced_signal(0.5);
        let prefix = source[..528].to_vec();
        let mut zero_tail = prefix.clone();
        zero_tail.resize(1024, 0.0);
        let mut loud_tail = prefix;
        loud_tail.extend((528..1024).map(|i| (i as f32 * 0.37).sin() * 0.9));
        assert_eq!(zero_tail.len(), 1024);
        assert_eq!(loud_tail[..528], zero_tail[..528]);

        let mut session_a = SileroVadSession::new().expect("创建会话 A");
        let mut chunks_a = StreamingVadChunks::new(clip_duration_ms);
        chunks_a
            .push_pcm_slice(&mut session_a, &zero_tail)
            .expect("推理 A");

        let mut session_b = SileroVadSession::new().expect("创建会话 B");
        let mut chunks_b = StreamingVadChunks::new(clip_duration_ms);
        chunks_b
            .push_pcm_slice(&mut session_b, &loud_tail)
            .expect("推理 B");

        assert_eq!(chunks_a.probs.len(), 2, "末块应被部分保留并推理");
        assert_eq!(chunks_b.probs.len(), 2, "末块应被部分保留并推理");
        assert_eq!(chunks_a.valid_samples, 528);
        assert_eq!(chunks_b.valid_samples, 528);
        assert_eq!(
            chunks_a.probs[1].to_bits(),
            chunks_b.probs[1].to_bits(),
            "界外非零样本必须在推理前截断置零：a={} b={}",
            chunks_a.probs[1],
            chunks_b.probs[1]
        );
    }

    /// 持续高置信人声信号（变化基频 + 共振峰 + 音节包络 + 轻微噪声），
    /// 使真实 Silero VAD 在全部 32ms 分块上都保持高于阈值的概率。
    fn synthetic_continuous_speech_240ms() -> Vec<f32> {
        let sr = SAMPLE_RATE as f64;
        let n = 240 * SAMPLE_RATE as usize / 1000;
        let mut out = Vec::with_capacity(n);
        let mut seed: u32 = 12345;
        for i in 0..n {
            let t = i as f64 / sr;
            let f0 = 150.0 + 60.0 * (2.0 * std::f64::consts::PI * 2.2 * t).sin();
            let mut sample = 0.0f64;
            for k in 1..=18 {
                let f = f0 * k as f64;
                if f >= sr / 2.0 {
                    break;
                }
                let formant = 1.0
                    + 2.5 * (-((f - 650.0) / 220.0).powi(2)).exp()
                    + 2.0 * (-((f - 1300.0) / 300.0).powi(2)).exp()
                    + 1.2 * (-((f - 2600.0) / 400.0).powi(2)).exp();
                sample += (1.0 / k as f64) * formant * (2.0 * std::f64::consts::PI * f * t).sin();
            }
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = ((seed >> 8) as f64 / 16777216.0 - 0.5) * 0.05;
            let syll = 0.35 + 0.65 * (2.0 * std::f64::consts::PI * 4.0 * t).cos().abs();
            out.push(((sample * syll) * 0.05 + noise) as f32);
        }
        out
    }

    #[test]
    fn detect_pcm_f32_last_chunk_zero_padding_is_not_counted_as_audio_duration() {
        let cfg = VadConfig {
            enabled: true,
            threshold: 0.35,
            hysteresis: 0.15,
            min_speech_ms: 100,
            min_silence_ms: 100,
            pad_ms: 0,
        };
        let pcm = synthetic_continuous_speech_240ms();
        assert_eq!(pcm.len(), 3840, "240ms@16kHz 应为 3840 样本");
        let mut session = SileroVadSession::new().expect("创建会话");
        let segments = session
            .detect_pcm_f32(&pcm, Some(1000), &cfg)
            .expect("推理 240ms PCM");
        assert!(!segments.is_empty(), "持续人声 240ms 应产生语音段");
        let last_end = segments.iter().map(|s| s.end_ms).max().expect("至少一段");
        assert_eq!(
            last_end, 240,
            "有效终点应为真实音频 240ms 而非末块零填充 256ms：{segments:?}"
        );
        assert!(segments.iter().all(|s| s.end_ms <= 240), "{segments:?}");
    }
}
