mod cli;

use clap::Parser;
use cli::{ApiArgs, Cli, Command, ProbeArgs, RunArgs, SmokeArgs};
use ocr_core::config::{ApiConfig, RunConfig};
use ocr_core::error::{OcrError, Result};
use ocr_core::stitch::StitchConfig;
use ocr_core::store::TaskStore;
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

fn cmd_run(
    args: RunArgs,
    ffmpeg_path: Option<std::path::PathBuf>,
    ffprobe_path: Option<std::path::PathBuf>,
) -> Result<()> {
    let mut cfg = RunConfig {
        input: args.input,
        roi: args.roi,
        primary_alignment: args.primary_alignment,
        secondary_roi: args.secondary_roi,
        secondary_alignment: args.secondary_alignment,
        primary_wrap: ocr_core::types::SubtitleWrap::new(args.primary_prefix, args.primary_suffix),
        secondary_wrap: ocr_core::types::SubtitleWrap::new(
            args.secondary_prefix,
            args.secondary_suffix,
        ),
        regions: Vec::new(),
        mode: args.mode,
        target_language: args.target_language,
        fps: args.fps,
        text_det_dedup: !args.no_text_det_dedup,
        dedup_mode: args.dedup_mode,
        dedup_iou_threshold: None,
        dedup_mad_threshold: None,
        stitch_width: args.stitch_width,
        batch_size: args.batch_size,
        export: args.export,
        encoding: args.encoding,
        output: args.output,
        resume_dir: args.resume,
        task_dir: args.task_dir,
        api: merge_api(&args.api)?,
        proxy_url: args
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        ffmpeg_path,
        ffprobe_path,
        pgs_subtitle_index: args.pgs_track,
        dry_run: args.dry_run,
        vad: Default::default(),
        ..RunConfig::default()
    };

    cfg.validate()?;
    // 续跑：执行计划必须展示 manifest.json 中实际生效的参数，而非 CLI 默认值。
    if let Some(dir) = cfg.resume_dir.clone() {
        let store = TaskStore::open(&dir)?;
        if store.has_manifest() {
            let manifest = pipeline::load_and_validate_manifest(&store, &dir)?;
            cfg.mode = manifest.mode;
            cfg.target_language = manifest.target_language.clone();
            cfg.fps = manifest.fps;
            cfg.dedup_mode = manifest.dedup_mode;
            cfg.stitch_width = manifest.stitch_width;
            cfg.batch_size = manifest.batch_size;
            // 包装：CLI 未显式指定时沿用 manifest 持久化的配置。
            if cfg.primary_wrap.is_empty() {
                cfg.primary_wrap = manifest.primary_wrap.clone();
            }
            if cfg.secondary_wrap.is_empty() {
                cfg.secondary_wrap = manifest.secondary_wrap.clone();
            }
            // PGS 任务续跑：以 manifest 记录的轨道为准，避免丢失直出模式。
            cfg.pgs_subtitle_index = manifest.pgs_subtitle_index.or(cfg.pgs_subtitle_index);
        }
    }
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
