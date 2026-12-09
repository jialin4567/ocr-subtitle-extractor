# ocr — 跨平台长视频硬字幕 OCR 提取工具

阶段 1：Rust CLI 原型（方案见 `ocr_v3_0.md`，v3.0 定稿）。

## 工程结构

```
Cargo.toml            # workspace
crates/ocr-core/      # 核心引擎（不依赖 clap / Tauri，阶段 2 直接复用）
  tests/ffmpeg_media.rs # 用动态生成的测试视频做探针/预览/抽帧/去重集成测试
  src/types.rs        # ROI / VideoMeta / Manifest / FrameEntry / OcrResponse / Segment
  src/config.rs       # ApiConfig（OpenAI 兼容）/ RunConfig（校验与计划）
  src/prompt.rs       # §4 定稿 System / User Prompt
  src/ffmpeg.rs       # ffmpeg 发现、ffprobe 探针、单帧预览、硬解抽帧管道（含静默回退）
  src/dedup.rs        # Otsu+前景 IoU（MAD 对照）、空白帧过滤、关键帧内存/磁盘切换与区间收集
  src/stitch.rs       # 纵向拼图：等比缩放 + 内置 5x7 点阵编号 + 4px 分隔线 + JPEG
  src/vlm.rs          # OpenAI 兼容调用、信号量并发、429/网络退避、有界二分拆图
  src/store.rs        # manifest 原子写 / results.jsonl 追加 fsync / 半截行容忍
  src/srt.rs          # 时间轴合并、双语排版、UTF-8(BOM) 导出
  src/pipeline.rs     # 四段式流水线：进度回调/取消钩子、逐批落盘、断点续跑、导出
  tests/pipeline_e2e.rs # 真 FFmpeg + mock API：完整 run / resume / 取消恢复
crates/ocr-cli/       # CLI 入口（run / probe / smoke）
  tests/cli_e2e.rs    # 实测 ocr run / --resume / smoke --send 与退出码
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

- [x] 阶段 1 ①：workspace 骨架、CLI 参数（文档 §5 全量）、数据结构、Prompt 模板
- [x] 阶段 1 ②：ffprobe 探针 + 单帧预览 + 硬解抽帧管道（自动回退 CPU）+ 去重/关键帧落盘
- [x] 阶段 1 ③：纵向拼图、VLM 并发/退避/二分拆图、原子 manifest 与 JSONL 续跑、SRT 导出
- [x] 阶段 1 ④：pipeline 串联（真断点续跑/取消/逐批 fsync）+ 端到端 CLI 测试
- [ ] 阶段 1 ⑤：8 类测试集基准实测（CER / Token / 耗时）
- [x] 阶段 2 ①：`apps/desktop` Tauri v2 工程、完整 Rust IPC 后端、样式 Token/IPC/Store 层
- [x] 阶段 2 ②：基础 UI 控件、单帧预览 + 8 点 ROI 框选、时间轴与设置抽屉（API / 运行 / 导出 / 高级）
- [x] 阶段 2 ③：任务队列/断点进度、宽高比告警、实时日志抽屉、全局快捷键与启动恢复

## 桌面端（阶段 2）

```bash
source scripts/dev-env.sh          # 注入本地 webkit/gtk 依赖（不入库）
cd apps/desktop
npm install
npm run build                      # tsc --noEmit + vite build
npm run test                       # vitest
npm run tauri dev                  # 需要 @tauri-apps/cli（下一步接入）
cargo check --workspace --all-targets
cargo test --workspace
```

## 本地测试用 FFmpeg（不入库）

```bash
# 已安装在 ~/.local/ffmpeg（静态构建），scripts/dev-env.sh 会注入 PATH；
# 也可通过 --ffmpeg/--ffprobe 或 OCR_FFMPEG_PATH/OCR_FFPROBE_PATH 显式指定。
```
