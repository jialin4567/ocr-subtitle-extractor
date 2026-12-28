mod cli;

use clap::Parser;
use cli::{ApiArgs, Cli, Command, ProbeArgs, RunArgs, SmokeArgs};
use ocr_core::config::{ApiConfig, RunConfig};
use ocr_core::error::{OcrError, Result};
use ocr_core::stitch::StitchConfig;
use ocr_core::store::TaskStore;
use ocr_core::vad::VadConfig;
use ocr_core::vlm::{RetryConfig, VlmClient};
use ocr_core::{ffmpeg, pipeline, prompt, vlm};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    if let Err(err) = dispatch(cli) {
        eprintln!("错误：{err}");
        std::process::exit(err.exit_code());
    }
}

fn dispatch(cli: Cli) -> Result<()> {
    let ffmpeg_path = cli.ffmpeg.clone();
    let ffprobe_path = cli.ffprobe.clone();
    match cli.command {
        Command::Run(args) => cmd_run(*args, ffmpeg_path, ffprobe_path),
        Command::Probe(args) => {
            let tools = ffmpeg::FfmpegTools::detect_with(ffmpeg_path, ffprobe_path)?;
            cmd_probe(args, tools)
        }
        Command::Smoke(args) => cmd_smoke(args),
    }
}

fn merge_api(args: &ApiArgs) -> Result<ApiConfig> {
    let mut api = ApiConfig::from_env();
    if let Some(v) = &args.api_base {
        api.base_url = v.clone();
    }
    if let Some(v) = &args.api_key {
        api.api_key = v.clone();
    }
    if let Some(v) = &args.model {
        api.model = v.clone();
    }
    if let Some(v) = args.concurrency {
        api.concurrency = v;
    }
    if let Some(v) = args.timeout {
        api.timeout_secs = v;
    }
    if args.no_json_object {
        api.json_object = false;
    }
    if args.allow_thinking {
        api.disable_thinking = false;
    }
    if let Some(v) = args.rpm {
        // 0 与省略语义一致：不限速。
        api.rpm = (v > 0).then_some(v);
    }
    if let Some(raw) = args
        .extra_body
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let value: serde_json::Value = serde_json::from_str(raw)
            .map_err(|e| OcrError::Config(format!("--extra-body 不是合法 JSON：{e}")))?;
        let object = value.as_object().cloned().ok_or_else(|| {
            OcrError::Config("--extra-body 必须是 JSON 对象，例如 '{\"top_k\":1}'".into())
        })?;
        api.extra_body = Some(object);
    }
    Ok(api)
}

fn build_run_config(
    args: RunArgs,
    ffmpeg_path: Option<std::path::PathBuf>,
    ffprobe_path: Option<std::path::PathBuf>,
) -> Result<(RunConfig, Option<bool>)> {
    let vad_override = args.explicit_vad_override();
    let vad_enabled = args.vad_enabled();
    let RunArgs {
        input,
        roi,
        primary_alignment,
        secondary_roi,
        secondary_alignment,
        primary_prefix,
        primary_suffix,
        secondary_prefix,
        secondary_suffix,
        mode,
        target_language,
        fps,
        no_text_det_dedup,
        pixel_diff_thresh,
        min_duration_ms,
        end_time_mode,
        min_gap_ms,
        anchor_expand_x,
        anchor_expand_y,
        dedup_mode,
        stitch_width,
        batch_size,
        export,
        encoding,
        output,
        resume,
        task_dir,
        pgs_track,
        proxy,
        dry_run,
        vad: _,
        no_vad: _,
        vad_threshold,
        vad_hysteresis,
        vad_min_speech_ms,
        vad_min_silence_ms,
        vad_pad_ms,
        pre_ocr_mode,
        box_visual_gate,
        api,
    } = args;
    if anchor_expand_x.is_some() || anchor_expand_y.is_some() {
        return Err(OcrError::Config(
            "当前未配置锚点，无法使用锚点拓展系数（--anchor-expand-x / --anchor-expand-y）".into(),
        ));
    }
    let defaults = RunConfig::default();
    let mut pre_ocr_filter = defaults.pre_ocr_filter.clone();
    if let Some(mode) = pre_ocr_mode {
        pre_ocr_filter.mode = mode.into();
    }
    if let Some(gate) = box_visual_gate {
        pre_ocr_filter.box_visual_gate = gate.into();
    }
    Ok((
        RunConfig {
            input,
            roi,
            primary_alignment,
            secondary_roi,
            secondary_alignment,
            primary_wrap: ocr_core::types::SubtitleWrap::new(primary_prefix, primary_suffix),
            secondary_wrap: ocr_core::types::SubtitleWrap::new(secondary_prefix, secondary_suffix),
            regions: Vec::new(),
            mode,
            target_language,
            fps,
            text_det_dedup: !no_text_det_dedup,
            pixel_diff_thresh,
            min_duration_ms: min_duration_ms.unwrap_or(defaults.min_duration_ms),
            end_time_mode: end_time_mode.into(),
            min_gap_ms,
            anchor_expand_x: anchor_expand_x.unwrap_or(defaults.anchor_expand_x),
            anchor_expand_y: anchor_expand_y.unwrap_or(defaults.anchor_expand_y),
            dedup_mode,
            dedup_iou_threshold: None,
            dedup_mad_threshold: None,
            stitch_width,
            batch_size,
            export,
            encoding,
            output,
            resume_dir: resume,
            task_dir,
            api: merge_api(&api)?,
            proxy_url: proxy
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            ffmpeg_path,
            ffprobe_path,
            pgs_subtitle_index: pgs_track,
            dry_run,
            vad: VadConfig {
                enabled: vad_enabled,
                threshold: vad_threshold,
                hysteresis: vad_hysteresis,
                min_speech_ms: vad_min_speech_ms,
                min_silence_ms: vad_min_silence_ms,
                pad_ms: vad_pad_ms,
            },
            // 从 core 默认（`Observe` + `Off`）出发，仅当 CLI 显式传参时覆盖。
            pre_ocr_filter,
        },
        vad_override,
    ))
}

fn apply_resume_manifest(
    cfg: &mut RunConfig,
    manifest: &ocr_core::types::Manifest,
    min_duration_explicit: bool,
    vad_override: Option<bool>,
) {
    cfg.mode = manifest.mode;
    cfg.target_language = manifest.target_language.clone();
    cfg.fps = manifest.fps;
    cfg.dedup_mode = manifest.dedup_mode;
    cfg.stitch_width = manifest.stitch_width;
    cfg.batch_size = manifest.batch_size;
    // 最短字幕时长：CLI 未显式指定时沿用 manifest；旧 manifest 缺字段回退默认值。
    if !min_duration_explicit {
        cfg.min_duration_ms = manifest
            .min_duration_ms
            .unwrap_or_else(|| RunConfig::default().min_duration_ms);
    }
    // 包装：CLI 未显式指定时沿用 manifest 持久化的配置。
    if cfg.primary_wrap.is_empty() {
        cfg.primary_wrap = manifest.primary_wrap.clone();
    }
    if cfg.secondary_wrap.is_empty() {
        cfg.secondary_wrap = manifest.secondary_wrap.clone();
    }
    // PGS 任务续跑：以 manifest 记录的轨道为准，避免丢失直出模式。
    cfg.pgs_subtitle_index = manifest.pgs_subtitle_index.or(cfg.pgs_subtitle_index);
    // VAD 开关：CLI 显式覆盖优先；否则恢复 manifest；旧 manifest 缺省保持新默认开启。
    cfg.vad.enabled = match vad_override {
        Some(flag) => flag,
        None => manifest.vad_enabled.unwrap_or(true),
    };
}

fn cmd_run(
    args: RunArgs,
    ffmpeg_path: Option<std::path::PathBuf>,
    ffprobe_path: Option<std::path::PathBuf>,
) -> Result<()> {
    let min_duration_explicit = args.min_duration_ms.is_some();
    let (mut cfg, vad_override) = build_run_config(args, ffmpeg_path, ffprobe_path)?;
    // 续跑：执行计划必须展示 manifest.json 中实际生效的参数，而非 CLI 默认值。
    if let Some(dir) = cfg.resume_dir.clone() {
        let store = TaskStore::open(&dir)?;
        if store.has_manifest() {
            let manifest = pipeline::load_and_validate_manifest(&store, &dir)?;
            apply_resume_manifest(&mut cfg, &manifest, min_duration_explicit, vad_override);
        }
    }
    // 对最终生效参数（含 manifest 恢复值与显式覆盖值）统一校验。
    cfg.validate()?;
    println!("执行计划：\n{}", cfg.plan_text());

    if cfg.dry_run {
        println!("\n[dry-run] 参数校验通过，未执行媒体与 API 操作。");
        return Ok(());
    }

    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| OcrError::Config(format!("初始化异步运行时失败：{e}")))?;
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let signal_flag = cancel.clone();
    let hooks = pipeline::PipelineHooks::default()
        .with_cancel(cancel)
        .with_progress(|event| {
            use pipeline::PipelineStage;
            // 结构化统计日志与桌面端 `task://log` 共用同一 message，直接打印。
            if let Some(message) = &event.message {
                eprintln!("[{}] {message}", event.stage.as_str());
            }
            match event.stage {
                PipelineStage::Extract if event.message.is_none() && event.frames_extracted > 0 => {
                    eprintln!(
                        "[抽帧] 已读 {} 帧，保留 {} 关键帧",
                        event.frames_extracted, event.frames_kept
                    )
                }
                PipelineStage::Recognize
                    if event.message.is_none()
                        && event.batches_done > 0
                        && event.batches_done % 10 == 0 =>
                {
                    eprintln!(
                        "[识别] 批次 {}/{}，累计 tokens {}",
                        event.batches_done, event.batches_total, event.tokens
                    )
                }
                PipelineStage::Export => {}
                PipelineStage::Done if event.message.is_none() => eprintln!(
                    "[完成] 批次 {}/{}，tokens {}",
                    event.batches_done, event.batches_total, event.tokens
                ),
                _ => {}
            }
        });
    rt.spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            eprintln!("\n[取消] 收到 Ctrl-C，正在收尾已完成的批次…");
        }
    });
    let report = rt.block_on(pipeline::run_with(&cfg, hooks))?;

    if report.cancelled {
        if report.frames_kept == 0 {
            eprintln!("已取消：抽帧尚未完成，未写入 manifest，请重新运行。");
        } else {
            eprintln!(
                "已取消：完成批次 {}/{} 已写入 results.jsonl，可用 --resume {} 继续",
                report.batches_skipped + report.batches_run,
                report.batches_total,
                report.task_dir.display()
            );
        }
        return Ok(());
    }

    eprintln!(
        "汇总：关键帧 {}（读取 {}）/ 批次 新跑 {} 跳过 {} 共 {} / 请求 {} / tokens {} / 失败行 {}",
        report.frames_kept,
        report.frames_extracted,
        report.batches_run,
        report.batches_skipped,
        report.batches_total,
        report.requests,
        report.usage.total_tokens,
        report.failed_rows
    );
    eprintln!(
        "耗时：总计 {} ms（探针 {} / 抽帧 {} / 识别 {} / 导出 {}）",
        report.total.as_millis(),
        report.stages.probe.as_millis(),
        report.stages.extract.as_millis(),
        report.stages.recognize.as_millis(),
        report.stages.export.as_millis()
    );
    if report.batch_errors > 0 {
        eprintln!(
            "注意：{} 个批次整批失败（429/网络耗尽），相关条目未导出",
            report.batch_errors
        );
    }
    match &report.output {
        Some(path) => println!(
            "SRT  : {}（{} 条字幕）",
            path.display(),
            report.segments_exported
        ),
        None => println!("SRT  : <未生成>"),
    }
    println!("任务 : {}", report.task_dir.display());
    if report.batch_errors > 0 {
        eprintln!(
            "可用 --resume {} 重试失败的 {} 个批次",
            report.task_dir.display(),
            report.batch_errors
        );
        return Err(OcrError::Api(format!(
            "{} 个批次整批失败（429/网络耗尽）",
            report.batch_errors
        )));
    }
    Ok(())
}

fn cmd_probe(args: ProbeArgs, tools: ffmpeg::FfmpegTools) -> Result<()> {
    if !args.input.is_file() {
        return Err(OcrError::Config(format!(
            "输入视频不存在：{}",
            args.input.display()
        )));
    }
    let version = tools.version().unwrap_or_else(|| "<未知>".into());
    let meta = ffmpeg::probe_video(&tools, &args.input)?;

    if args.json {
        let payload = serde_json::json!({
            "ffmpeg": tools.ffmpeg,
            "ffprobe": tools.ffprobe,
            "version": version,
            "meta": &meta,
            "subtitle_streams": &meta.subtitle_streams,
        });
        println!("{}", serde_json::to_string_pretty(&payload).unwrap());
        return Ok(());
    }

    println!("ffmpeg    : {} ({version})", tools.ffmpeg.display());
    println!("ffprobe   : {}", tools.ffprobe.display());
    println!("输入      : {}", meta.path.display());
    println!(
        "分辨率    : {}x{}（宽高比 {:.3}）",
        meta.width,
        meta.height,
        meta.aspect_ratio()
    );
    println!("时长      : {} ms", meta.duration_ms);
    println!("帧率      : {:.3}", meta.fps);
    println!(
        "编码/像素 : {} / {}（{} bit）",
        meta.codec.as_deref().unwrap_or("?"),
        meta.pix_fmt.as_deref().unwrap_or("?"),
        meta.bit_depth
            .map(|b| b.to_string())
            .unwrap_or_else(|| "?".into())
    );
    if meta.subtitle_streams.is_empty() {
        println!("字幕轨    : <无内封字幕>");
    } else {
        for stream in &meta.subtitle_streams {
            let kind = stream.kind.as_str();
            let codec = if stream.codec_name.is_empty() {
                "?"
            } else {
                stream.codec_name.as_str()
            };
            let lang = stream.language.as_deref().unwrap_or("-");
            let title = stream.title.as_deref().unwrap_or("");
            let flags = [
                stream.is_default.then_some("default"),
                stream.is_forced.then_some("forced"),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(",");
            let flags = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{flags}]")
            };
            println!(
                "字幕轨 #{idx}: {kind} / {codec} / {lang}{flags} {title}",
                idx = stream.subtitle_index
            );
        }
    }
    Ok(())
}

fn cmd_smoke_send(args: &SmokeArgs, api: ApiConfig) -> Result<()> {
    let Some(image) = &args.image else {
        return Err(OcrError::Config("--send 需要 --image 指定拼图文件".into()));
    };
    api.validate()?;
    let jpeg = std::fs::read(image)?;
    if !jpeg.starts_with(&[0xFF, 0xD8]) {
        return Err(OcrError::Config(format!(
            "{} 不是 JPEG 拼图",
            image.display()
        )));
    }
    let client = VlmClient::new(api, RetryConfig::default(), StitchConfig::default())?
        .with_target_language(args.target_language.clone());
    println!(
        "endpoint: {}\n发送 {args} 行的一次真实请求…",
        client.endpoint(),
        args = args.rows
    );
    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| OcrError::Config(format!("初始化异步运行时失败：{e}")))?;
    let result = rt.block_on(client.smoke(&jpeg, args.rows, args.mode))?;
    println!(
        "请求数 : {}\n耗时   : {} ms\ntokens : prompt={} completion={} total={}",
        result.requests,
        result.latency.as_millis(),
        result.usage.prompt_tokens,
        result.usage.completion_tokens,
        result.usage.total_tokens
    );
    match (&result.parsed, &result.parse_error) {
        (Some(resp), _) => println!(
            "校验   : 通过，items={}（id 集合与 1..={} 完全一致）",
            resp.items.len(),
            args.rows
        ),
        (None, Some(err)) => println!("校验   : 失败（{}）", err),
        _ => {}
    }
    println!(
        "----- 模型原文（截断）-----\n{}",
        truncate_text(&result.content, 600)
    );
    Ok(())
}

fn truncate_text(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    format!("{}…", s.chars().take(max).collect::<String>())
}

fn cmd_smoke(args: SmokeArgs) -> Result<()> {
    if !(1..=200).contains(&args.rows) {
        return Err(OcrError::Config(format!(
            "--rows 应在 1~200，实际 {}",
            args.rows
        )));
    }
    if let Some(img) = &args.image {
        let meta = std::fs::metadata(img)
            .map_err(|e| OcrError::Config(format!("拼图不可读 {}：{e}", img.display())))?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(OcrError::Config(format!(
                "拼图为空或不是文件：{}",
                img.display()
            )));
        }
        println!("拼图    : {} ({} 字节)", img.display(), meta.len());
    } else {
        println!("拼图    : <未提供，仅渲染 Prompt>");
    }

    if args.prompt_only {
        println!(
            "{}",
            prompt::preview_with_language(args.rows, args.mode, args.target_language.as_deref())
        );
        return Ok(());
    }

    let api = merge_api(&args.api)?;
    if args.send {
        return cmd_smoke_send(&args, api);
    }
    let body = vlm::build_chat_request_with_language(
        &api,
        args.rows,
        args.mode,
        &[],
        args.target_language.as_deref(),
        false,
    );
    let endpoint = if api.base_url.trim().is_empty() {
        "<未设置>".to_string()
    } else {
        api.chat_completions_url()
    };
    let model = if api.model.trim().is_empty() {
        "<未设置>".to_string()
    } else {
        api.model.clone()
    };
    println!(
        "endpoint: {endpoint}\nkey     : {}\nmodel   : {model}\n",
        api.masked_key()
    );
    println!(
        "----- PROMPT -----\n{}",
        prompt::preview_with_language(args.rows, args.mode, args.target_language.as_deref())
    );
    println!(
        "\n----- REQUEST BODY -----\n{}",
        serde_json::to_string_pretty(&body).unwrap()
    );
    println!("\n提示    : 本命令只做本地渲染与校验，不发网络请求。");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocr_core::config::EndTimeMode;
    use ocr_core::vad::VadConfig;

    fn parse_run_args(extra: &[&str]) -> RunArgs {
        let mut argv = vec!["ocr", "run"];
        argv.extend_from_slice(extra);
        let cli = Cli::try_parse_from(argv).expect("CLI 参数应合法");
        match cli.command {
            Command::Run(args) => *args,
            other => panic!("期望 Run 子命令，实际 {other:?}"),
        }
    }

    fn build_cfg(extra: &[&str]) -> RunConfig {
        build_run_config(parse_run_args(extra), None, None)
            .expect("构建 RunConfig 应成功")
            .0
    }

    #[test]
    fn build_run_config_defaults_match_run_config_default() {
        let cfg = build_cfg(&[]);
        let default = RunConfig::default();

        assert_eq!(cfg.fps, default.fps);
        assert_eq!(cfg.pixel_diff_thresh, default.pixel_diff_thresh);
        assert_eq!(cfg.min_duration_ms, default.min_duration_ms);
        assert_eq!(cfg.end_time_mode, default.end_time_mode);
        assert_eq!(cfg.min_gap_ms, default.min_gap_ms);
        assert_eq!(cfg.anchor_expand_x, default.anchor_expand_x);
        assert_eq!(cfg.anchor_expand_y, default.anchor_expand_y);
        assert_eq!(cfg.vad, default.vad);
        assert_eq!(cfg.vad, VadConfig::default());
        assert!(cfg.vad.enabled, "缺省应默认开启 Silero VAD");
        assert_eq!(
            cfg.pre_ocr_filter,
            ocr_core::config::PreOcrFilterConfig::default()
        );
        assert_eq!(
            cfg.pre_ocr_filter.mode,
            ocr_core::config::PreOcrFilterMode::Observe
        );
    }

    #[test]
    fn build_run_config_pre_ocr_filter_defaults_and_explicit_overrides() {
        use ocr_core::config::{BoxVisualGateProfile, PreOcrFilterConfig, PreOcrFilterMode};

        let dir = std::env::temp_dir();
        let dir_s = dir.display().to_string();
        let build_valid = |extra: &[&str]| {
            let mut args = vec!["--resume", &dir_s, "--dry-run"];
            args.extend_from_slice(extra);
            build_cfg(&args)
        };

        // 默认：保持 core 默认 Observe + Off。
        let cfg = build_cfg(&[]);
        assert_eq!(cfg.pre_ocr_filter, PreOcrFilterConfig::default());
        assert_eq!(cfg.pre_ocr_filter.mode, PreOcrFilterMode::Observe);
        assert_eq!(
            cfg.pre_ocr_filter.box_visual_gate,
            BoxVisualGateProfile::Off
        );

        // 显式模式覆盖仅改变 mode，gate 仍为默认 Off。
        for (raw, expected) in [
            ("off", PreOcrFilterMode::Off),
            ("observe", PreOcrFilterMode::Observe),
            ("enforce", PreOcrFilterMode::Enforce),
        ] {
            let cfg = build_valid(&["--pre-ocr-mode", raw]);
            assert_eq!(cfg.pre_ocr_filter.mode, expected, "mode={raw}");
            assert_eq!(
                cfg.pre_ocr_filter.box_visual_gate,
                BoxVisualGateProfile::Off
            );
            assert!(cfg.validate().is_ok(), "mode={raw} 应通过校验");
        }

        // 显式门控档位覆盖仅改变 box_visual_gate，mode 仍为默认 Observe。
        for (raw, expected) in [
            ("off", BoxVisualGateProfile::Off),
            ("conservative", BoxVisualGateProfile::Conservative),
            ("balanced", BoxVisualGateProfile::Balanced),
            ("strict", BoxVisualGateProfile::Strict),
        ] {
            let cfg = build_valid(&["--box-visual-gate", raw]);
            assert_eq!(cfg.pre_ocr_filter.box_visual_gate, expected, "gate={raw}");
            assert_eq!(cfg.pre_ocr_filter.mode, PreOcrFilterMode::Observe);
            assert!(cfg.validate().is_ok(), "gate={raw} 应通过校验");
        }

        // 两个开关可同时显式传入。
        let cfg = build_valid(&["--pre-ocr-mode", "enforce", "--box-visual-gate", "strict"]);
        assert_eq!(cfg.pre_ocr_filter.mode, PreOcrFilterMode::Enforce);
        assert_eq!(
            cfg.pre_ocr_filter.box_visual_gate,
            BoxVisualGateProfile::Strict
        );
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn build_run_config_rejects_unknown_pre_ocr_filter_values() {
        for (flag, value) in [("--pre-ocr-mode", "bogus"), ("--box-visual-gate", "bogus")] {
            let err = Cli::try_parse_from(["ocr", "run", flag, value])
                .expect_err("非法枚举值应在 clap 解析阶段被拒绝");
            let text = err.to_string();
            assert!(
                text.contains("bogus") || text.contains("invalid value"),
                "{flag}={value} 错误信息应说明非法取值：{text}"
            );
        }
    }

    #[test]
    fn build_run_config_no_vad_disables_vad() {
        let cfg = build_cfg(&["--no-vad"]);
        assert!(!cfg.vad.enabled, "--no-vad 应关闭 Silero VAD");
        let expected = VadConfig {
            enabled: false,
            ..VadConfig::default()
        };
        assert_eq!(cfg.vad, expected);

        let cfg = build_cfg(&["--vad"]);
        assert!(cfg.vad.enabled, "显式 --vad 应保持开启并向后兼容");
    }

    #[test]
    fn build_run_config_passes_through_explicit_phase3_and_vad_values() {
        let cfg = build_cfg(&[
            "--fps",
            "6.5",
            "--pixel-diff-thresh",
            "0",
            "--min-duration-ms",
            "333",
            "--end-time-mode",
            "last_frame",
            "--min-gap-ms",
            "42",
            "--vad",
            "--vad-threshold",
            "0.70",
            "--vad-hysteresis",
            "0.20",
            "--vad-min-speech-ms",
            "400",
            "--vad-min-silence-ms",
            "150",
            "--vad-pad-ms",
            "60",
        ]);

        assert_eq!(cfg.fps, 6.5);
        assert_eq!(cfg.pixel_diff_thresh, 0);
        assert_eq!(cfg.min_duration_ms, 333);
        assert_eq!(cfg.end_time_mode, EndTimeMode::LastFrame);
        assert_eq!(cfg.min_gap_ms, 42);
        assert_eq!(
            cfg.vad,
            VadConfig {
                enabled: true,
                threshold: 0.70,
                hysteresis: 0.20,
                min_speech_ms: 400,
                min_silence_ms: 150,
                pad_ms: 60,
            }
        );
    }

    #[test]
    fn phase3_dedup_options() {
        // 普通 ROI 无锚点，显式传入任一锚点拓展系数必须明确报配置错误而非静默接受。
        for args in [
            vec![
                "ocr",
                "run",
                "video.mp4",
                "--roi",
                "0,0.8,1,0.2",
                "--anchor-expand-x",
                "0.25",
                "--anchor-expand-y",
                "0.5",
            ],
            vec![
                "ocr",
                "run",
                "video.mp4",
                "--roi",
                "0,0.8,1,0.2",
                "--anchor-expand-x",
                "0.25",
            ],
            vec![
                "ocr",
                "run",
                "video.mp4",
                "--roi",
                "0,0.8,1,0.2",
                "--anchor-expand-y",
                "0.5",
            ],
        ] {
            let cli = Cli::try_parse_from(args).expect("clap 解析应成功");
            let Command::Run(run_args) = cli.command else {
                panic!("期望 Run 子命令");
            };
            let err = build_run_config(*run_args, None, None)
                .expect_err("无锚点路径显式传拓展系数必须报错");
            let text = err.to_string();
            assert!(
                text.contains("锚点") && text.contains("anchor-expand"),
                "错误应说明缺少锚点与拓展系数：{text}"
            );
        }

        // 缺省不传拓展系数时保持 RunConfig 默认值，build_run_config 成功。
        let default = build_cfg(&[]);
        assert_eq!(default.anchor_expand_x, 0.10_f32);
        assert_eq!(default.anchor_expand_y, 0.0_f32);
    }

    #[test]
    fn build_run_config_validates_boundary_and_invalid_values() {
        let dir = std::env::temp_dir();
        let dir_s = dir.display().to_string();

        // 合法边界：--fps 10、--end-time-mode last_frame。
        let ok = build_cfg(&[
            "--resume",
            &dir_s,
            "--dry-run",
            "--fps",
            "10",
            "--end-time-mode",
            "last_frame",
        ]);
        assert!(ok.validate().is_ok());

        // 合法 -0：clap 应解析成功，validate 应接受（-0.0 在范围内）。
        for extra in [vec!["--vad-hysteresis", "-0"], vec!["--vad-hysteresis=-0"]] {
            let mut argv = vec!["--resume", &dir_s, "--dry-run"];
            argv.extend_from_slice(&extra);
            let cfg = build_cfg(&argv);
            assert!(
                cfg.vad.hysteresis == 0.0 && cfg.vad.hysteresis.is_sign_negative(),
                "-0 应解析为负零"
            );
            assert!(cfg.validate().is_ok(), "--vad-hysteresis -0 应合法");
        }

        // --fps 11 / -1 超出 validate 区间，错误必须指向 --fps。
        for bad_fps in ["11", "-1"] {
            let fps = build_cfg(&["--resume", &dir_s, "--dry-run", "--fps", bad_fps]);
            let err = fps.validate().unwrap_err().to_string();
            assert!(
                err.contains("--fps"),
                "fps={bad_fps} 错误应对应 --fps：{err}"
            );
        }

        // --vad-threshold -0.1 经 clap 解析成功，由 validate 按 VAD threshold 报错。
        let vad = build_cfg(&["--resume", &dir_s, "--dry-run", "--vad-threshold", "-0.1"]);
        let err = vad.validate().unwrap_err().to_string();
        assert!(err.contains("VAD threshold"), "{err}");

        let vad = build_cfg(&["--resume", &dir_s, "--dry-run", "--vad-threshold", "2.0"]);
        assert!(vad
            .validate()
            .unwrap_err()
            .to_string()
            .contains("VAD threshold"));

        // --vad-hysteresis -0.1 由 validate 按 VAD hysteresis 报错。
        let hysteresis = build_cfg(&["--resume", &dir_s, "--dry-run", "--vad-hysteresis", "-0.1"]);
        let err = hysteresis.validate().unwrap_err().to_string();
        assert!(err.contains("VAD hysteresis"), "{err}");

        // 最短字幕时长超出上限。
        let duration = build_cfg(&[
            "--resume",
            &dir_s,
            "--dry-run",
            "--min-duration-ms",
            "99999",
        ]);
        assert!(duration
            .validate()
            .unwrap_err()
            .to_string()
            .contains("最短字幕时长"));

        // --anchor-expand-x -1 / -0 经 clap 解析成功；无锚点路径在 build 阶段明确报缺少锚点。
        let parsed = parse_run_args(&["--anchor-expand-x", "-1"]);
        assert_eq!(parsed.anchor_expand_x, Some(-1.0));
        let err = build_run_config(parsed, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("锚点"), "{err}");

        let parsed = parse_run_args(&["--anchor-expand-x", "-0"]);
        assert_eq!(parsed.anchor_expand_x, Some(-0.0));
        assert!(parsed
            .anchor_expand_x
            .is_some_and(|v| v == 0.0 && v.is_sign_negative()));
        assert!(build_run_config(parsed, None, None)
            .unwrap_err()
            .to_string()
            .contains("锚点"));

        // 直接校验 RunConfig 范围：负拓展系数应由 core validate 按锚点拓展系数报错。
        let mut bad_expand = RunConfig {
            resume_dir: Some(dir),
            dry_run: true,
            anchor_expand_x: -1.0,
            ..RunConfig::default()
        };
        let err = bad_expand.validate().unwrap_err().to_string();
        assert!(err.contains("锚点拓展系数"), "{err}");
        bad_expand.anchor_expand_x = -0.0;
        bad_expand.anchor_expand_y = 0.0;
        assert!(bad_expand.validate().is_ok(), "-0.0 应在合法范围内");
    }

    #[tokio::test]
    async fn resume_preserves_min_duration() {
        use ocr_core::types::{
            BatchRecord, DedupMode, FrameEntry, Manifest, OcrMode, Roi, SubtitleItem, VideoMeta,
        };

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (legacy, expect_kept) in [(false, true), (true, false)] {
            let dir = std::env::temp_dir().join(format!(
                "ocr-cli-resume-min-duration-{}-{unique}-{legacy}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("frames")).unwrap();
            std::fs::write(dir.join("frames/000001.jpg"), b"fake-jpeg").unwrap();

            let manifest = {
                let mut manifest = Manifest::new(
                    VideoMeta {
                        path: dir.join("dummy.mp4"),
                        width: 320,
                        height: 240,
                        duration_ms: 10_000,
                        fps: 10.0,
                        bit_depth: None,
                        codec: None,
                        pix_fmt: None,
                        subtitle_streams: Vec::new(),
                        container: None,
                        audio_codec: None,
                    },
                    Roi::new(0.0, 0.8, 1.0, 0.2),
                    OcrMode::Bilingual,
                    2.0,
                    DedupMode::Iou,
                    512,
                    8,
                    vec![FrameEntry {
                        id: 1,
                        start_ms: 0,
                        end_ms: 80,
                        image: "frames/000001.jpg".into(),
                        source: None,
                    }],
                );
                manifest.min_duration_ms = if legacy { None } else { Some(0) };
                manifest
            };
            let store = TaskStore::open(&dir).unwrap();
            store.save_manifest(&manifest).unwrap();
            store
                .append_result(&BatchRecord {
                    batch_index: 0,
                    first_id: 1,
                    last_id: 1,
                    mode: OcrMode::Bilingual,
                    attempts: 1,
                    items: vec![SubtitleItem {
                        id: 1,
                        zh: "八十毫秒".into(),
                        en: String::new(),
                    }],
                })
                .unwrap();

            let out = dir.join("out.srt");
            let mut cfg = RunConfig {
                resume_dir: Some(dir.clone()),
                output: Some(out.clone()),
                api: ApiConfig {
                    base_url: "http://127.0.0.1:9/v1".into(),
                    api_key: "k".into(),
                    model: "m".into(),
                    ..Default::default()
                },
                ..RunConfig::default()
            };
            apply_resume_manifest(&mut cfg, &manifest, false, None);
            assert_eq!(cfg.min_duration_ms, if legacy { 100 } else { 0 });
            cfg.validate().unwrap();

            pipeline::run_with(&cfg, pipeline::PipelineHooks::default())
                .await
                .expect("仅导出续跑应成功");
            let srt = std::fs::read_to_string(&out).unwrap_or_default();
            if expect_kept {
                assert!(
                    srt.contains("八十毫秒"),
                    "manifest min_duration_ms=0 续跑应保留 80ms 字幕：{srt:?}"
                );
            } else {
                assert!(
                    !srt.contains("八十毫秒"),
                    "旧 manifest 缺失 min_duration_ms 应回退 100ms 过滤 80ms 字幕：{srt:?}"
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn resume_preserves_vad_enabled_setting() {
        use ocr_core::types::{DedupMode, Manifest, OcrMode, Roi, VideoMeta};

        let make_manifest = |vad_enabled: Option<bool>| {
            let mut manifest = Manifest::new(
                VideoMeta {
                    path: std::path::PathBuf::from("dummy.mp4"),
                    width: 320,
                    height: 240,
                    duration_ms: 10_000,
                    fps: 10.0,
                    bit_depth: None,
                    codec: None,
                    pix_fmt: None,
                    container: None,
                    audio_codec: None,
                    subtitle_streams: Vec::new(),
                },
                Roi::new(0.0, 0.8, 1.0, 0.2),
                OcrMode::Bilingual,
                2.0,
                DedupMode::Iou,
                512,
                8,
                Vec::new(),
            );
            manifest.vad_enabled = vad_enabled;
            manifest
        };

        let cases: [(Option<bool>, &[&str], bool); 4] = [
            // manifest 记录关闭，未传开关：恢复 manifest 的 false。
            (Some(false), &[], false),
            // manifest 记录开启，显式 --no-vad：CLI 显式值优先。
            (Some(true), &["--no-vad"], false),
            // manifest 记录关闭，显式 --vad：CLI 显式值优先。
            (Some(false), &["--vad"], true),
            // 远古 manifest 缺省，未传开关：保持新默认 true。
            (None, &[], true),
        ];

        for (saved, extra, expected) in cases {
            let (mut cfg, vad_override) =
                build_run_config(parse_run_args(extra), None, None).expect("构建 RunConfig 应成功");
            let manifest = make_manifest(saved);
            apply_resume_manifest(&mut cfg, &manifest, false, vad_override);
            assert_eq!(
                cfg.vad.enabled, expected,
                "manifest.vad_enabled={saved:?}, args={extra:?}"
            );
        }
    }
}
