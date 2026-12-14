# 项目进度日志（PROGRESS）

> 更新时间：2026-12-14（v1.0.3 热修已发版；自动框选方案已定稿）

## 版本状态（最新）

- **`v1.0.3` 热修**：
  - **VLM 高频误拆批**：移除「相邻重复文本 / 多行 / 中英混排」触发二分拆批的误判，仅非法 JSON、ID 缺失/重复/越界、缺 `content` 等结构性错误才拆批；`BatchOutcome` / `PipelineReport` 新增 `splits` / `retries`，批次日志区分「拆批 N 次」与「重试 N 次」。
  - **导入视频 + 手动加载已有 SRT 无法显示字幕对照与字号调节**：字幕文档新增绑定的 `videoPath`，任务自动载入与手动导入均记录，画面叠加按绑定视频判定，兼容旧文档的任务关系推断。
  - **最新基线**：Rust `cargo test --workspace` **253 passed**；前端 `npm test` **37 个测试文件 / 308 passed**（`npm run build` 通过）。
- **`v1.0.2` 已提交并推送发版**：发布提交 `0749f65 chore(release): v1.0.2`，标签 `v1.0.2`。
- `v1.0.2` 包含：核心 OCR 健壮性增强（拼图/VLM 拆批/PGS 过滤）、SubtitleWrap 全链路（core/CLI/桌面端）、校对与结果行内编辑 + 右键菜单、预览「字幕对照」字号持久化。
- 后续规划见文末「后续规划 / 待办」；下方 2026-12-14 章节记录的是发版前的开发过程与当时基线。

## 2026-12-14 工作日志（发版前过程记录）

### 1. 工作区状态
- 基线提交：`3875d87 fix(dedup): 修复短字幕与末尾字幕漏检，新增 Windows 绿色便携版并发布 v1.0.1`
- 当前相对基线共 **53 个已修改文件 + 7 个新增未跟踪文件**，`git diff --stat` 合计 **4669 insertions / 199 deletions**（未含新增文件）。
- 分支 `main`；今日改动已按层次拆分提交，版本号已升版至 `1.0.2`，准备发布 `v1.0.2`。
- 重启原因记录：虚拟机内存因多项目并发 Rust 编译耗尽，残留 `cargo` / `rustc` / `clippy` 进程已优雅终止；工作区修改完整保留。

### 2. 今日已完成事项（均在工作区，尚未 `git commit`）
当前工作区相对 `3875d87 (v1.0.1)` 共 **53 个修改文件 + 7 个新增文件**（`git diff --stat` 为 `+4669 / -199`，未含新增文件）：
1. **修复 PGS 字幕 OCR 时间轴错位与串行 Bug**（已完成代码与单测）
   - 涉及：`crates/ocr-core/src/{pgs.rs, stitch.rs, vlm.rs, prompt.rs, pipeline.rs, srt.rs}`
2. **预览画面字幕对照字号调节与持久化**（已完成代码与单测）
   - 涉及：`apps/desktop/src-tauri/src/{config_store.rs, dto.rs, commands.rs}`、`apps/desktop/src/components/preview/{PreviewCanvas, PreviewOcrBar}.*`、`apps/desktop/src/{lib/settings.ts, store/useSettings.ts, ipc/types.ts, App.tsx}`
3. **完善字幕编辑：新增、删除、时间轴修改与自定义右键菜单**（已完成代码与前端单测）
   - 涉及：新增 `apps/desktop/src/components/ui/ContextMenu.{tsx,module.css}`，更新 `CueTable.*`、`ResultsPanel.*`、`ProofWorkbench.*`、`QueuePanel.tsx`、`lib/proof.*`、`store/useProof.*`

4. **框选区字幕首尾包装 `SubtitleWrap` 全链路完成（Part A + Part B + Part C）**
   - **Part A（core + CLI）已完成**：`crates/ocr-core/src/{types.rs, config.rs, lib.rs, srt.rs, pipeline.rs}`、`crates/ocr-core/tests/pipeline_e2e.rs`、`crates/ocr-cli/src/{cli.rs, main.rs}`；新增 `--primary-prefix/--primary-suffix/--secondary-prefix/--secondary-suffix`，包装在 `{\anN}` 注入前执行，双框区分别取各自包装。
   - **Part B（`apps/desktop/src-tauri`）已完成**：`dto.rs` 增加 `primary_wrap` / `secondary_wrap`（`#[serde(default)]` 向后兼容，试识别请求兼容 `wrap` 别名）、`runner.rs::cfg_from_task` 透传、`commands.rs` 在任务入队与 `preview_ocr_frame` 中同步应用包装、`state.rs` 同步。
   - **Part C（桌面端前端 UI、IPC/Store 接线与单测）已完成**：新增 `components/preview/SubtitleWrapPicker.{tsx,module.css,test.tsx}` 与 `lib/subtitleWrap.ts`；`RegionSettingsBar` 为「框1/框2」接入预设（无 / () / （） / [] / 【】 / 「」）与自定义前后缀，按钮回显当前预设；`ipc/types.ts`、`store/useProject.ts`、`store/useQueue.ts`、`App.tsx` 打通状态与透传；配套 `useProject.test.ts`、`useQueue.test.ts`、`RegionSettingsBar.test.tsx` 等用例。

### 3. 今日 clippy 修复项
- `crates/ocr-core/src/pgs.rs`：修复 2 处 clippy 告警。
- `crates/ocr-cli/src/cli.rs`：`Command::Run(RunArgs)` 改为 `Command::Run(Box<RunArgs>)`，规避 `clippy::large_enum_variant`。
- `apps/desktop/src-tauri/src/config_store.rs`：测试构造改用 struct update 语法（`..Settings::default()`）。
- 整仓 `cargo clippy --workspace --all-targets -- -D warnings` 已全绿。

### 4. 最新测试与构建基线（2026-12-14 实测）
- **Rust**：`cargo fmt --all -- --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **252 passed / 0 failed**（含审查修复新增的单帧试识别双语包装单测）。
- **前端**：`npm test` **37 个测试文件 / 305 passed**；`npm run build`（`tsc --noEmit && vite build`）通过。

### 5. 待办收尾项

> 状态（发版后回填）：第 2、3 项已完成——改动已按主题拆分提交，`v1.0.2` 已发布（`0749f65` / tag `v1.0.2`）。第 1 项手工验收与第 4 项回归仍建议在实际使用中持续确认。

1. **手工验收**：真实视频跑一遍主/副框首尾包装、PGS 淡入淡出过滤与 50ms 同文合并、结果/校对表格行内编辑与右键菜单、预览字号 +/-。
2. ~~**按主题拆分 git commit**~~（已完成：核心 OCR 健壮性 → SubtitleWrap 全链路 → 前端行内编辑与右键菜单 → 预览字号设置 → 工作日志/进度）。
3. ~~**升版并发布 `v1.0.2`**~~（已完成：`Cargo.toml` / `Cargo.lock` / `package.json` / `package-lock.json` / `tauri.conf.json` 统一为 `1.0.2`，提交 `0749f65`，tag `v1.0.2` 已推送）。
4. 后续若再改源码，提交前重跑全量 `fmt` / `clippy` / `test` / `npm run build`，确认基线不回退。

---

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

## 当前全量测试基线（2026-12-14 实测）

- **Rust 工作区（`cargo test --workspace`）**：**252** 项测试全部通过（0 failed / 0 ignored）
  - `ocr-cli` 集成测试（`cli_e2e`）：2 通过
  - `ocr-core` 单元测试：157 通过
  - `ocr-core` 集成测试（`ffmpeg_media`）：4 通过
  - `ocr-core` 集成测试（`pipeline_e2e`）：5 通过
  - `ocr-desktop` 单元测试：84 通过
- **前端工作区（`npm --prefix apps/desktop test`）**：**37** 个测试文件 / **305** 项测试全部通过（`tsc --noEmit && vite build` 构建通过）
- **代码格式与静态检查**：`cargo fmt --all -- --check` 与 `cargo clippy --workspace --all-targets -- -D warnings` 全部通过

---

## 后续规划 / 待办

### 1. 自动框选（Auto-ROI）

- **状态**：**方案已定稿，待 Spike 0 验证**
- **设计文档**：[docs/plans/auto-roi-design.md](docs/plans/auto-roi-design.md)
- **一句话目标**：本地全帧文本检测 + `(cx, cy, h)` 字幕行空间聚类，一键自动填入主/副 ROI，并在预览区叠加可解释的检测框（命中高亮、杂字白框），保留 8 点手动微调。
- **关键约束**：
  - `ocr-core` 定义平台无关 `TextDetector`；macOS 走 Apple Vision（0 MB），Windows/Linux 用 PaddleOCR `det` ONNX（约 2.3–4.5 MB，仅检测）。
  - Windows/Linux 推理引擎先实测 `tract-onnx` 与 `ort` 的算子兼容性与数值对齐，任一不达标即定案 `ort`。
  - 7 项前置校验：多语言 det 模型横评、推理数值对齐、macOS Vision API 对照、跨平台框尺寸容差、静止台标 MAD 过滤、自适应两阶段抽样、双字幕带合并/拆分规则。
- **下一步**：执行阶段 0（Spike 0），产出引擎/模型/macOS 接口结论后再进入阶段 1 正式实现。
