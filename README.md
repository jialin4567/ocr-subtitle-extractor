# ocr — 跨平台长视频硬字幕 OCR 提取工具

面向电影、电视剧等长视频的硬字幕提取：外部 FFmpeg 抽帧 + 智能去重 + 拼图 OCR，输出双语 SRT。
提供 **Tauri v2 桌面端**（Win / macOS）与 **Rust CLI**，不依赖 Python，安装包保持轻量。

## 界面预览

### 主界面：视频同屏对照、双 ROI 框选与批量队列

![主界面同屏对照工作区](docs/screenshots/main-workspace.png)

### 字幕校对工作台：时间轴编辑、离线拼写检查与独立 AI 审阅

![字幕校对工作台](docs/screenshots/proofread-workbench.png)

## 核心特性

- **抽帧去重**：按固定 FPS 抽帧，Otsu + 前景 IoU（可切换 MAD）过滤静帧，仅识别字幕变化帧。
- **拼图识别**：多帧纵向拼接为 Sprite Sheet，一次请求识别一批（默认 12 行），显著降低 Token 成本。
- **OpenAI 兼容接口**：支持任意中转站/自建网关，可关闭 `response_format=json_object`。
- **断点续跑**：`manifest.json` 原子写入、`results.jsonl` 逐批 fsync；暂停/崩溃/取消后从已完成批次继续，进度不回退。
- **双语导出**：中文、英文或双语 SRT，UTF-8（可带 BOM）。
- **桌面端**：单帧预览与 8 点 ROI 框选、批量任务队列、宽高比告警、实时日志、全局快捷键。
- **轻量分发**：Tauri + 外部 FFmpeg，Windows `.msi/.exe` 与 macOS `.dmg` 目标约 10MB。

## 架构

```
apps/desktop/          Tauri v2 桌面端（React + Vite 前端 / Rust IPC 后端）
crates/ocr-core/       核心引擎：ffmpeg · dedup · stitch · vlm · store · srt · pipeline
crates/ocr-cli/        CLI（run / probe / smoke），与桌面端复用同一核心
scripts/dev-env.sh     本机无 root 工具链的环境注入（开发用）
scripts/gen-icons.mjs  由源 PNG 生成 ICO/ICNS 及多尺寸 PNG
```

四段式流水线：**探针 → 抽帧去重 → 拼图识别 → 合并导出**。任务目录结构：

```
<task-dir>/
  manifest.json          # ROI/参数/帧表（原子写）
  frames/                # 关键帧 JPEG
  results.jsonl          # 逐批识别结果（可续跑）
  dedup_decisions.jsonl  # 去重决策日志（调参用）
  output.srt             # 最终字幕
```

## 外部 FFmpeg（必需）

桌面端与 CLI 都依赖系统已安装的 `ffmpeg` 与 `ffprobe`，程序不内置二进制。

| 平台 | 安装方式 |
| :-- | :-- |
| macOS | `brew install ffmpeg`（自动探测 `PATH` 与 `/opt/homebrew/bin`） |
| Windows | `winget install Gyan.FFmpeg` 或从 [gyan.dev](https://www.gyan.dev/ffmpeg/builds/) 下载后加入 `PATH` |
| Linux | `sudo apt install ffmpeg` / `sudo dnf install ffmpeg` |

也可通过以下方式显式指定：

- 环境变量：`OCR_FFMPEG_PATH` / `OCR_FFPROBE_PATH`
- CLI：`--ffmpeg <path> --ffprobe <path>`
- 桌面端：设置 → 高级 → FFmpeg 路径

## 下载与首次启动（未签名构建）

发布页提供 macOS（Apple Silicon / Intel）、Windows 安装包及各平台 CLI 压缩包。
当前不购买代码签名证书，首次运行需手动放行：

**macOS**（提示“已损坏，无法打开”或“无法验证开发者”）：

```bash
xattr -cr "/Applications/OCR Subtitle Extractor.app"
```

随后右键 App →“打开”；或前往 系统设置 → 隐私与安全性 → 仍要打开。

**Windows**：SmartScreen 提示“Windows 已保护你的电脑”时，点击 **更多信息 → 仍要运行**。
CLI 压缩包解压后直接运行，同样适用该提示。

## 桌面端

1. 拖入或选择视频（可批量），导入后自动探测元数据。
2. 在预览画面上拖动 8 点 ROI 框选字幕区域；`Esc` 取消当前拖拽，方向键微调。
3. 在设置中填写 Base URL / API Key / 模型，按需调整抽帧率、去重阈值、拼图宽度与导出模式。
4. 点击「开始提取」；任务串行执行，可暂停/继续/移除，断点自动保留。
5. 完成后可直接打开 SRT 或定位到文件；日志抽屉支持导出 `.txt/.log`。

快捷键：`Ctrl/Cmd+O` 导入、`Ctrl/Cmd+,` 设置、`Ctrl/Cmd+Enter` 开始、`Ctrl/Cmd+L` 日志、`Esc` 关闭浮层。

## CLI 用法

```bash
# 探针
ocr probe movie.mkv
ocr probe movie.mkv --json

# 完整提取（参数校验与执行计划）
ocr run movie.mkv --roi 0.08,0.86,0.84,0.10 --dry-run
ocr run movie.mkv --roi 0.08,0.86,0.84,0.10 \
  --mode bilingual --fps 2 --batch-size 12 --stitch-width 1024 \
  --export bilingual -o movie.srt

# 自动识别任意语言（单语/双语）
ocr run movie.mkv --roi 0.08,0.86,0.84,0.10 --mode auto

# 仅提取指定外语（如韩语）
ocr run movie.mkv --roi 0.08,0.86,0.84,0.10 --mode en --target-language 韩语

# 断点续跑
ocr run --resume ./tasks/movie-1700000000000

# Prompt / 请求体冒烟（不联网）
ocr smoke --rows 18 --mode bilingual --prompt-only

# 用真实拼图对中转站做一次冒烟请求
OCR_API_BASE=https://your-relay/v1 \
OCR_API_KEY=sk-xxx \
OCR_MODEL=your-vision-model \
ocr smoke --image sprite.jpg --rows 18 --send
```

API 配置环境变量：`OCR_API_BASE` / `OCR_API_KEY` / `OCR_MODEL`（兼容 `OPENAI_BASE_URL` /
`OPENAI_API_KEY`），也可用 `--api-base` / `--api-key` / `--model` 等参数覆盖。

常用参数：`--mode auto|zh|en|bilingual`、`--target-language <语言>`（仅 `en` 生效）、
`--fps 1..5`、`--dedup-mode iou|mad`、`--batch-size 4..30`、
`--stitch-width 512..4096`、`--task-dir <dir>`、`--timeout`、
`--concurrency`、`--no-json-object`。

## 推荐参数与速度/准确率说明

以下默认值为实战甜点区；旧 `settings.json` / 旧 CLI 参数完全兼容，未填写的字段仍按新默认值生效。

| 参数 | 范围 | 默认 | 说明 |
| :-- | :-- | :-- | :-- |
| 并发请求 `concurrency` | `1~32` | `12` | **不影响识别准确率**，只影响吞吐。按服务商配额调节；配合 RPM 限速可显著减少 429。 |
| 每批行数 `batch_size` | `4~30` | `12` | 行数越小（`8~12`）越准且单批返回更快；行数越大（`15~20`）越省输入 Token。一般不建议超过 `20`，过大易出现漏行、错位或整批重试。 |
| 拼图宽度 `stitch_width` | `512~4096` | `1024` | `1024px` 比 `1280px` 约省 30% 视觉 Token，且字幕依旧清晰；极低分辨率片源再考虑 `1280`。 |

- **并发**：多批并行请求，不改变单张拼图的识别结果。建议从 `12` 起，按中转站 RPM/TPM 与报错情况增减；遇到 429 优先降低并发或设置 `rpm`。
- **每批行数**：准确率优先选 `8~12`；长片想压成本可选 `15~20`，但需关注失败行与 429 重试。不要为了省 Token 盲目堆到 `30`。
- **拼图宽度**：`1024` 是清晰度与成本的最佳平衡；`1280` 仅适合小字号/低对比度片源。宽度越大，视觉 Token 与单请求耗时越高。
- **识别模式**：`auto` 自动识别画面中的任意语言（单语或双语）；`bilingual` 固定提取两种语言；`zh`/`en` 为指定单语。`en` 可再配合 `--target-language 韩语` 只提取某一种外语。

### 退出码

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

## 从源码构建

前置：Rust stable（≥1.80）、Node.js 22+、外部 FFmpeg。

```bash
# Linux（Debian/Ubuntu）额外依赖
sudo apt install libgtk-3-dev libwebkit2gtk-4.1-dev libjavascriptcoregtk-4.1-dev \
  libayatana-appindicator3-dev librsvg2-dev patchelf

npm ci --prefix apps/desktop
cargo check --workspace --all-targets
cargo test --workspace

cd apps/desktop
npm run build        # tsc --noEmit + vite build
npm test             # vitest
npm run tauri build  # 生成当前平台安装包
```

Linux / Windows 打包会分别合并 `apps/desktop/src-tauri/tauri.linux.conf.json` 与
`tauri.windows.conf.json`，将 `productName` 覆盖为 ASCII，避免中文包名导致 `.deb` 的 `Package`
字段非法或 Windows 安装包文件名/快捷方式出现编码问题；窗口标题与界面仍保持中文。

`source scripts/dev-env.sh` 会为无 root 的本机开发环境注入本地 rustc/webkit/ffmpeg 路径；
CI 与常规环境无需执行。

Release 构建启用 `strip + thin LTO + codegen-units=1`，进一步压缩体积。图标源文件为
`apps/desktop/src-tauri/icons/app-icon.svg`（同时供前端 TopBar 使用），将其栅格化为
1024px `icon.png` 后执行 `node scripts/gen-icons.mjs` 可重新生成全部 PNG / ICO / ICNS。

## CI / 发布

- `.github/workflows/ci.yml`：push / PR 运行前端构建+测试，Rust fmt/clippy/test（Ubuntu + FFmpeg），
  并在 macOS / Windows 上做全仓 `cargo check`（覆盖 Windows `CREATE_NO_WINDOW` 分支）。
- `.github/workflows/release.yml`：推送 `v*` tag 或手动触发，在 `macos-latest`（`aarch64` / `x86_64` 交叉编译）与
  `windows-latest`（`x86_64`）上构建桌面端安装包，并附带 `ocr-<tag>-<target>.tar.gz|zip` CLI 压缩包，自动上传 GitHub Release。
- `.github/workflows/windows-test-build.yml`：仅 `workflow_dispatch` 手动触发的 Windows 内部测试构建，
  上传 `ocr.exe`、`ocr-desktop.exe` 与 NSIS/MSI 安装包为 Actions Artifact（保留 14 天），不创建 Release。
  在仓库 Actions 页面选择该工作流点击 “Run workflow” 即可，产物在对应 run 页面底部下载。

## License

双许可：[MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE)，可任选其一。
