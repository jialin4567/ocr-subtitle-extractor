mod cli;

use clap::Parser;
use cli::{ApiArgs, Cli, Command, ProbeArgs, RunArgs, SmokeArgs};
use ocr_core::config::{ApiConfig, RunConfig};
use ocr_core::error::{OcrError, Result};
use ocr_core::{ffmpeg, pipeline, prompt, vlm};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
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
    let tools = || ffmpeg::FfmpegTools::detect_with(cli.ffmpeg.clone(), cli.ffprobe.clone());
    match cli.command {
        Command::Run(args) => cmd_run(args),
        Command::Probe(args) => cmd_probe(args, tools()?),
        Command::Smoke(args) => cmd_smoke(args),
    }
}

fn merge_api(args: &ApiArgs) -> ApiConfig {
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
    api
}

fn cmd_run(args: RunArgs) -> Result<()> {
    let cfg = RunConfig {
        input: args.input,
        roi: args.roi,
        mode: args.mode,
        fps: args.fps,
        dedup_mode: args.dedup_mode,
        stitch_width: args.stitch_width,
        batch_size: args.batch_size,
        export: args.export,
        encoding: args.encoding,
        output: args.output,
        resume_dir: args.resume,
        api: merge_api(&args.api),
        dry_run: args.dry_run,
    };

    cfg.validate()?;
    println!("执行计划：\n{}", cfg.plan_text());

    if cfg.dry_run {
        println!("\n[dry-run] 参数校验通过，未执行媒体与 API 操作。");
        return Ok(());
    }

    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| OcrError::Config(format!("初始化异步运行时失败：{e}")))?;
    let summary = rt.block_on(pipeline::run(&cfg))?;
    println!(
        "完成：帧 {} / 批次 {}/{} / 条目 {}",
        summary.frames_kept,
        summary.batches_done,
        summary.batches_total,
        summary.items_parsed
    );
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
            "meta": meta,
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
        meta.bit_depth.map(|b| b.to_string()).unwrap_or_else(|| "?".into())
    );
    Ok(())
}

fn cmd_smoke(args: SmokeArgs) -> Result<()> {
    if !(1..=200).contains(&args.rows) {
        return Err(OcrError::Config(format!(
            "--rows 应在 1~200，实际 {}",
            args.rows
        )));
    }
    if let Some(img) = &args.image {
        let bytes = vlm::check_image(img)?;
        println!("拼图    : {} ({bytes} 字节)", img.display());
    } else {
        println!("拼图    : <未提供，仅渲染 Prompt>");
    }

    if args.prompt_only {
        println!("{}", prompt::preview(args.rows, args.mode));
        return Ok(());
    }

    let api = merge_api(&args.api);
    let body = vlm::build_chat_request(&api, args.rows, args.mode);
    let endpoint = if api.base_url.trim().is_empty() {
        "<未设置>".to_string()
    } else {
        api.chat_completions_url()
    };
    let model = if api.model.trim().is_empty() { "<未设置>".to_string() } else { api.model.clone() };
    println!(
        "endpoint: {endpoint}\nkey     : {}\nmodel   : {model}\n",
        api.masked_key()
    );
    println!("----- PROMPT -----\n{}", prompt::preview(args.rows, args.mode));
    println!("\n----- REQUEST BODY -----\n{}", serde_json::to_string_pretty(&body).unwrap());
    println!("\n提示    : 本命令只做本地渲染与校验，不发网络请求。");
    Ok(())
}
