# ocr — 跨平台长视频硬字幕 OCR 提取工具

阶段 1：Rust CLI 原型（方案见 `ocr_v3_0.md`，v3.0 定稿）。

## 工程结构

```
Cargo.toml            # workspace
crates/ocr-core/      # 核心引擎（不依赖 clap / Tauri，阶段 2 直接复用）
  src/types.rs        # ROI / VideoMeta / Manifest / FrameEntry / OcrResponse / Segment
  src/config.rs       # ApiConfig（OpenAI 兼容）/ RunConfig（校验与计划）
  src/prompt.rs       # §4 定稿 System / User Prompt
  src/ffmpeg.rs       # 外部 ffmpeg 探测、抽帧参数、探针与预览（stub）
  src/dedup.rs        # Otsu 二值化 + 前景 IoU（MAD 对照）、空白帧过滤
  src/stitch.rs       # 纵向拼图批次规划与编号映射（渲染 stub）
  src/vlm.rs          # 请求体构造、``` 剥离、id 集合严格校验（HTTP stub）
  src/store.rs        # manifest 原子写 / results.jsonl 追加 fsync / 半截行容忍
  src/srt.rs          # 时间轴合并、双语排版、UTF-8(BOM) 导出
  src/pipeline.rs     # 四段式流水线编排入口
crates/ocr-cli/       # CLI 入口（run / probe / smoke）
scripts/dev-env.sh    # 本机无 root 工具链的环境变量
```

## 构建与运行

```bash
source scripts/dev-env.sh          # 本机本地工具链（rustc / cc）
cargo check --workspace
cargo test --workspace
cargo run -- run movie.mkv --roi 0.08,0.86,0.84,0.10 --dry-run
cargo run -- smoke --rows 18 --mode bilingual --prompt-only
cargo run -- probe movie.mkv
```

环境变量：`OCR_API_BASE` / `OCR_API_KEY` / `OCR_MODEL`（兼容 `OPENAI_BASE_URL` / `OPENAI_API_KEY`）。

## CLI 退出码

| 码 | 含义 |
| :-- | :-- |
| 0 | 成功 |
| 2 | 参数/配置错误 |
| 3 | 缺少 ffmpeg / ffprobe |
| 4 | 视频处理错误 |
| 5 | API 错误 |
| 6 | 模型输出解析错误 |
| 7 | 任务目录/续跑错误 |
| 8 | 本地 IO 错误 |
| 9 | 尚未实现的占位路径 |

## 当前进度

- [x] 阶段 1 ①：workspace 骨架、CLI 参数（文档 §5 全量）、数据结构、Prompt 模板、去重/SRT/存储纯逻辑单测
- [ ] 阶段 1 ②：Prompt 冒烟测试（需真实中转站凭据）
- [ ] 阶段 1 ③：ffprobe/抽帧/拼图/VLM 并发/端到端基准
