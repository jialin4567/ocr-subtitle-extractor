# 项目进度日志（PROGRESS）

> 更新时间：2026-12-11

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

## 当前全量测试基线（2026-12-11 实测）

- **Rust 工作区（`cargo test --workspace`）**：**191** 项测试全部通过
  - `ocr-cli` 集成测试（`cli_e2e`）：2 通过
  - `ocr-core` 单元测试：107 通过
  - `ocr-core` 集成测试（`ffmpeg_media`）：4 通过
  - `ocr-core` 集成测试（`pipeline_e2e`）：5 通过
  - `ocr-desktop` 单元测试：73 通过
- **前端工作区（`npm --prefix apps/desktop test`）**：**32** 个测试文件 / **192** 项测试全部通过（`tsc --noEmit && vite build` 构建通过）
- **代码格式与静态检查**：`cargo fmt --all -- --check` 与 `cargo clippy --workspace --all-targets -- -D warnings` 全部通过

---

## 明天待续计划（2026-12-12）

1. **Windows 真机实测 `ocr-windows-test-7`**：重点验证中韩双语 + 多行换行、双框区 `{\an8}`、MKV 软字幕导出与 PGS 直出、字幕校对工作台及独立模型 AI 审阅全流程。
2. **真机体验微调**：根据实测反馈评估词典 `.aff` 词缀展开、`.ass` 原位无损保留样式头/样式字段等可选增强项。
3. **基准测试与发版准备**：跑完 8 类视频片段基准测试并准备 `v0.1.0` / `v0.2.0` 正式发布。
