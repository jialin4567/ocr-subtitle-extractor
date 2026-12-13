# 项目进度日志（PROGRESS）

> 更新时间：2026-12-13

## v1.0.1 更新记录（2026-12-13）

### 1. 去重漏检修复（短字幕与视频末尾字幕）
- `crates/ocr-core/src/dedup.rs`：相似度比较改为「按高度保底降采样」（`SIMILARITY_TARGET_HEIGHT = 96` / `SIMILARITY_MIN_HEIGHT = 64`，仅高度 > 128px 才缩放），避免 2~4 字短字幕的细笔画被横向压扁后误判为重复。
- 流式去重收敛为单锚点（低于 `similarity_threshold` 必切段），移除历史双锚点中可能导致链式静默丢帧的放行规则；`prev_similarity_threshold` / `floor_similarity_threshold` 仅作公共 API 兼容保留。
- 空掩码 IoU 返回 `0.0` 而非 `1.0`（空掩码不构成“相似”证据），并回退 MAD 相似度；`blank_hold` 默认降为 1（2 fps 下仍可区分前后两句短字幕）。
- 补齐边缘/梯度笔画掩码与单元测试，修复视频末尾最后一句字幕被误判重复而漏检。

### 2. Windows 绿色免安装便携版 ZIP
- `.github/workflows/release.yml` 新增 `Package Windows portable ZIP` 步骤（`if: runner.os == 'Windows'`）：动态探测 Tauri 实际产物名（优先 `OCR Subtitle Extractor.exe`，兼容 `ocr-desktop.exe` / `ocr-subtitle.exe`，兜底取最新 exe）与 CLI `ocr.exe`，输出 `ocr-windows-x64-portable_<version>.zip`。
- 压缩包内为单层目录 `ocr-windows-x64-portable/`：`ocr-desktop.exe` + `ocr.exe` + `README-便携版说明.txt`（UTF-8 with BOM，含解压即用、便携模式、随包 FFmpeg 自动识别、WebView2 依赖说明），并通过 `gh release upload --clobber` 纳入 Release assets；Release 说明同步补充便携版下载入口。

### 3. 版本号统一至 `1.0.1`
- `Cargo.toml`（workspace）与 `Cargo.lock`（workspace crate）、`apps/desktop/package.json` 与 `package-lock.json`（仅 root package 自身版本）、`apps/desktop/src-tauri/tauri.conf.json` 统一升级为 **`1.0.1`**；全仓测试无硬编码 `1.0.0` 版本断言需同步。

## 2026-12-11 已完成工作汇总

### 1. 环境与跨平台打包修复
- 修复工作区 `node_modules` 权限与 Linux/Windows ASCII 包名问题。
- 修复 Windows `icon.ico` RC2176 编译问题（`3ab7c5a`，生成 `rc.exe` 兼容的 32bpp DIB 帧）。
- 配置 GitHub Actions `windows-test-build.yml` 自动构建，并补齐同目录/随包 `ffmpeg` 与 `ffprobe` 自动探测。

### 2. Milestone 1（`a21c169` + `f28a203`）
- 关闭 OCR 思考模式注入并支持自定义 `extra_body` JSON 透传与拒收自动降级。
- 修复任务运行状态、关键帧统计与实时日志推流；支持 Windows GPU 硬件加速自动探测与便携模式缓存管理。
- 新增单帧试识别预览、分段失败橙色进度条与「继续补齐」主按钮，并优化工具栏 Tooltip 与按钮样式。

### 3. Milestone 2（`bec5cbf`）
- 新增 MKV 内封字幕自动检测，文本软字幕支持零 Token 直接导出 SRT。
- 实现纯 Rust PGS `.sup` 解析与直出 OCR 管线（支持分片 ODS、流式落盘、PDS 增量更新、RLE 空行、32 位 PTS 回绕及全链路取消响应）。
- 修复「待开始」视频列表删除与键盘快捷移除边界。

### 4. Milestone 3A（`c1d17e4`）
- 升级多语双语 Prompt（支持韩语/日语等任意外语）并严格保留多行 `\n` 换行。
- 新增可取消的主动 RPM 限速器、多供应商配置档及输入/输出分离单价，支持单集跑前预估费用。
- 支持主/副双 ROI 框区与九宫格 `{\an1}`～`{\an9}` 对齐标签。

### 5. Milestone 3B（本次提交）
- **字幕结果与校对工作台**：TopBar「提取 / 字幕校对」双视图切换、时间轴多行编辑与单步撤销、SRT/ASS/VTT 解析与导出。
- **纯 Rust 多语言词典与拼写检查**：支持 9 国常用词典下载管理、离线拼写检查、忽略词与词级替换。
- **独立模型 AI 审阅**：支持独立配置档/模型覆盖/分批审阅、实时进度与失败批次重试、6 类建议筛选胶囊、词级 Diff 与批量应用（单步可撤销）。
- **生命周期与数据安全加固（8 项审查修复）**：
  1. 后端 `proof_review.rs` 相对编号兜底匹配时写回真实 `cue.index`；
  2. AI 审阅事件严格绑定 `docGen`、`reviewReqGen` 与 `review_id`，切文档/重置自动取消旧任务、启动等待期间缓存匹配、终态 `done` 不回退、阻止重复并发启动；
  3. 存在未保存修改（`dirty`）时，经「打开字幕文件」或队列任务行「校对」替换当前文档前弹窗确认（保存并继续 / 不保存 / 取消），保存失败中止切换；
  4. 保存流程引入 `revision` 校验与并发锁，保存期间继续编辑不清 `dirty`，跨文档响应直接丢弃；
  5. 表格编辑框支持未失焦直接 `Ctrl/⌘ + S` 或点击「保存」先提交草稿再落盘；
  6. 拼写检查异步结果绑定 `(docGen, revision, langCode)`，词替换前校验 `[start_char, end_char]` 原词匹配；
  7. 失败批次重试锁定原始 `batchSize`，并在重试前按最新字幕刷新对应批次 `baselineTexts`；
  8. 打开 `.ass` 原文件时禁止直接原位覆盖「保存」，自动引导「另存为」并提示用户。

---

## v1.0.0 正式发版里程碑（2026-12-13）

### 1. 去重引擎优化与 5 条结构化诊断日志
- **去重引擎升级（`crates/ocr-core/src/dedup.rs`）**：落地防链式漂移双锚点（段首锚点 + 上一帧 + 下限保护）、内部 2x 降采样平滑（`SIMILARITY_MAX_WIDTH = 320`）、`u8::abs_diff` MAD 向量化、`u64` 位图 IoU、Otsu 有效双峰滑窗中位数（`OTSU_WINDOW = 5`）与 `DedupStats`。
- **全链路 5 条诊断日志（`pipeline.rs` / `vlm.rs` / `ocr-cli/main.rs` / `runner.rs`）**：通过 `ProgressEvent.message` 同时透传至桌面端 `task://log` 与 CLI stderr，涵盖 `dedup 统计`、`拼图`、`ocr 批次 i/N 完成`、`ocr 完成`（含 `parse_failures` 真实解析失败批次数）及 `merge 完成`，并补全单元测试与 `cli_e2e` 集成断言。

### 2. UI 排版与文档截图
- 修复 `RegionSettingsBar` 窄窗口下「双框区」标签与开关折行错位问题，使用 `inline-flex + nowrap` 容器包裹。
- 新增实机截图 [main-workspace.png](docs/screenshots/main-workspace.png) 与 [proofread-workbench.png](docs/screenshots/proofread-workbench.png)，并在 [README.md](README.md) 顶部展示主界面同屏对照与字幕校对工作台。

### 3. 版本升级至 `1.0.0` 与 Release 工作流加固
- 统一将 `Cargo.toml` / `Cargo.lock`、`apps/desktop/package.json` / `package-lock.json` 与 `apps/desktop/src-tauri/tauri.conf.json` 版本号升级至 **`1.0.0`**。
- 加固 `.github/workflows/release.yml`：触发器收敛为 `on.push.tags: ["v*"]`；macOS 双架构（`aarch64-apple-darwin` / `x86_64-apple-darwin`）均在 `macos-latest` 上通过 `rustup target add` 编译，并传入 `--config src-tauri/tauri.macos-test.conf.json` 覆盖 ASCII `productName` 以避免 `bundle_dmg.sh` 中文卷标问题；使用 PyYAML 校验工作流语法合法。

---

## 当前全量测试基线（2026-12-13 实测）

- **Rust 工作区（`cargo test --workspace`）**：**221** 项测试全部通过（0 failed / 0 ignored）
  - `ocr-cli` 集成测试（`cli_e2e`）：2 通过
  - `ocr-core` 单元测试：129 通过
  - `ocr-core` 集成测试（`ffmpeg_media`）：4 通过
  - `ocr-core` 集成测试（`pipeline_e2e`）：5 通过
  - `ocr-desktop` 单元测试：81 通过
- **前端工作区（`npm --prefix apps/desktop test`）**：**36** 个测试文件 / **253** 项测试全部通过（`tsc --noEmit && vite build` 构建通过）
- **代码格式与静态检查**：`cargo fmt --all -- --check` 与 `cargo clippy --workspace --all-targets -- -D warnings` 全部通过
