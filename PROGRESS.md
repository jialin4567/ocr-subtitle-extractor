# 项目进度日志（PROGRESS）

> 更新时间：2026-12-15（Auto-ROI 全链路打通、PP-OCRv6_tiny_det 入库、去重增强与 HTTP/SOCKS5 代理设置落地；详见「2026-12-15 进展」）

## 2026-12-15 进展

### 1. 权限修复（NFS4 挂载）
- 修复 NFS4 挂载下 `.git`（**536 个文件**）与工作区（**63 个文件**）出现 `0000` 权限异常的问题，git 与构建读写恢复正常。

### 2. 模型升级实测与入库
- 对 `PP-OCRv5_mobile_det` / `PP-OCRv6_tiny_det` / `PP-OCRv6_small_det` 完成实测对比，最终选定并入库 **`PP-OCRv6_tiny_det`**（`crates/ocr-core/assets/models/ppocrv6_tiny_det.onnx`）。
- 模型大小 **1.70 MiB**（1,780,590 bytes），SHA256 已校验：`193bab7a04fca699a6c82e6abb5b81bdb28177f0abd4062552b04908dafb19f8`（`sha256sum -c SHA256SUMS` 通过）。
- 推理引擎沿用 `tract-onnx 0.23.11`：加载时使用 **`.with_ignore_value_info(true)`**，与 ONNX Runtime 数值对齐，二值前景 mask **IoU = 1.0000**。
- 性能与准确度：窄条 **64×640 单线程 5.2 ms**；窄条 ROI 实测 **15/15 零漏检 + 0/8 零误放**。

### 3. Auto-ROI 全链路打通
- `ocr-core`：落地 `TractTextDetector::global()`（全帧文本检测）并接入自动框选流程。
- Tauri 后端：`regions` 多区域配置全链路下发，新增 `auto_detect_roi` 命令。
- 前端：`RegionSettingsBar` 新增自动框选按钮，并支持多区域入队。

### 4. 根治漏短字幕与空帧浪费（基于 `v1.0.3` 实测 `第002集.mp4`）
- 将 `PP-OCRv6_tiny_det` 前置进 `DedupStream::push_with_text_boxes`：
  - **真空白判别**：先区分真正无字幕的空帧，避免空帧进入后续识别/拼图造成浪费；
  - **DB 框抖动绝对容差死区**：抑制检测框微小抖动导致的误判；
  - **框内水平分格最差相似度**：防止只差一个字的短字幕被误判为重复而漏切。
- 该能力**默认开启**，可在设置页关闭。

### 5. HTTP / HTTPS / SOCKS5 代理设置
- 全链路新增代理配置（`proxy_url`）：
  - `ocr-core`：`reqwest` 启用 `socks` 特性，新增统一 `build_http_client`；
  - Tauri 后端：识别、测试连接、AI 审阅统一复用同一代理客户端；
  - 前端：设置页新增代理输入与保存接线，兼容旧配置缺省空值（直连）。

### 6. 后续版本规划
- **下个版本**：
  - **MCP Server 接口**；
  - **繁体中文一键转简体**；
  - 带标准 SRT 标注的真实视频「**字幕事件召回率 + 冗余保留率**」量化回归基准。
- **下下个版本：软件内部自动更新**：
  - 基于 **Tauri 2 `tauri-plugin-updater` + GitHub Releases `latest.json` 签名校验**；
  - 无需手动打开浏览器去 GitHub，应用内自动检测并同步更新；
  - 天然复用已内置的 **HTTP / SOCKS5 代理**。

---

## 版本状态（最新）

- **`v1.0.3` 热修**：
  - **VLM 高频误拆批**：移除「相邻重复文本 / 多行 / 中英混排」触发二分拆批的误判，仅非法 JSON、ID 缺失/重复/越界、缺 `content` 等结构性错误才拆批；`BatchOutcome` / `PipelineReport` 新增 `splits` / `retries`，批次日志区分「拆批 N 次」与「重试 N 次」。
  - **导入视频 + 手动加载已有 SRT 无法显示字幕对照与字号调节**：字幕文档新增绑定的 `videoPath`，任务自动载入与手动导入均记录，画面叠加按绑定视频判定，兼容旧文档的任务关系推断。
  - **最新基线**：Rust `cargo test --workspace` **253 passed**；前端 `npm test` **37 个测试文件 / 308 passed**（`npm run build` 通过）。
- **`v1.0.2` 已提交并推送发版**：发布提交 `0749f65 chore(release): v1.0.2`，标签 `v1.0.2`。
- `v1.0.2` 包含：核心 OCR 健壮性增强（拼图/VLM 拆批/PGS 过滤）、SubtitleWrap 全链路（core/CLI/桌面端）、校对与结果行内编辑 + 右键菜单、预览「字幕对照」字号持久化。
- 后续规划见文末「后续规划 / 待办」；下方 2026-12-14 章节记录的是发版前的开发过程与当时基线。

## 2026-12-14 收工断点快照（约 16:15）

> 用户已暂停今日开发。本快照仅做只读盘点与文档写入，**未修改任何业务源码，未执行 `git commit` / `push` / `reset` / `checkout` / `clean`**。

### 1. 今日已发布

| 版本 | 提交 | 说明 |
| :--- | :--- | :--- |
| `v1.0.2` | `0749f65 chore(release): v1.0.2` | 标签已推送 |
| `v1.0.3` | `42d3252 chore(release): v1.0.3` | 标签已推送，含两个热修 |

`v1.0.3` 两个热修：

- `fb60346`：修复「导入视频 + 手动加载已有 SRT」时不显示字幕对照与字号调节（字幕文档记录 `videoPath`，旧文档回退任务关系推断）。
- `fcf561e`：修复 VLM 把正常相邻重复帧误判为解析异常、疯狂二分拆批的问题；仅结构性错误才拆批，批次日志区分「拆批 N 次」与「重试 N 次」。

### 2. 工作区已完成、待提交（清空字幕 + 清空队列）

- **清空当前字幕（字幕校对 + 识别结果）**：`ProofWorkbench` 与 `ResultsPanel` 标题栏新增「清空」；`useProof.closeFile()` 同时清空文档与绑定的 `videoPath`，画面字幕对照即时隐藏；有未保存修改时走 `UnsavedConfirmDialog`（新增 `intent="close"` 文案分支）。
- **清空任务队列**：`QueuePanel` 新增「清空队列 / 清空已结束」；`useQueue.clearFinished()` 只移除 `done / partial / error / paused`，运行中/等待任务与断点目录均保留，按钮文案与禁用态随队列状态切换。
- 完成时前端基线：**37 个测试文件 / 316 passed**（随后并入 Auto-ROI 前端改动，当前为 39 / 358，见 §4）。

### 3. Auto-ROI 自动框选：已定案里程碑

- **UI / 交互 / 数据模型规范已完整落盘**：[docs/plans/auto-roi-ui-spec.md](docs/plans/auto-roi-ui-spec.md)（33 KB，已核对为完整正文，非空）：
  - 6 个字幕框独立槽位与固定 6 色配色列表（删除后不重排、槽位可复用）；
  - 每框一键删除、自动识别语言（`detected_language`，缺失时保持「自动」）；
  - 「应用到其他任务」（含宽高比告警与等待中任务限制）；
  - 按框就近定位字幕对照：**优先贴框正下方，底部空间不足时整组翻到框正上方**；相邻框的对照条合并成组；多框同屏按槽位色条区分。
- **Spike 0 实测定案（引擎 + 模型）**：
  - 模型：`PP-OCRv5_mobile_det.onnx`，4,748,769 bytes / **4.53 MiB**，4 个场景（中/韩/中韩手写/日英）**0 漏检**，逐行覆盖率约 **0.91–0.99**（明细见 `docs/spikes/2026-12-14-auto-roi-spike0/boxes_appendix.md`；截图中的 ROI 手柄/时间码会产生额外框，纯视频帧会消失）。
  - 引擎：`tract-onnx 0.23.11`（纯 Rust、**零 DLL**），**20/20** 推理配置零算子错误（Resize / ConvTranspose / HardSwish / 动态 shape 全通过），二值前景 mask **IoU = 1.0000**，框坐标与 ORT 完全一致。
  - 性能（CPU 单线程）：**960×544 约 146 ms/帧**，**640×384 约 70 ms/帧**（36 帧抽样预算约 2.5 s）。
  - 结论：**无需回退 `ort`**；`ort` 已完成对照验证（数值一致、静态链接可用），作为备选保留。

### 4. 当前工作区未提交文件分类 & 编译状态

统计：**26 个已修改 + 38 个新增未跟踪 = 64 个文件**（含 17:30 入库的模型资产与 Spike 归档）；已跟踪文件 `git diff --stat` 约 **+1955 / -233**（不含新文件，随后续文档更新略增）。

**A. 已完工待提交（清空字幕 / 清空队列，10 个文件 + `App.test.tsx` 共用）**

- `apps/desktop/src/components/proof/ProofWorkbench.tsx` / `ProofWorkbench.test.tsx`
- `apps/desktop/src/components/proof/UnsavedConfirmDialog.tsx`
- `apps/desktop/src/components/queue/QueuePanel.tsx` / `QueuePanel.module.css` / `QueuePanel.test.tsx`
- `apps/desktop/src/components/queue/ResultsPanel.tsx` / `ResultsPanel.test.tsx`
- `apps/desktop/src/lib/queue.ts`
- `apps/desktop/src/store/useQueue.ts`

**B. Auto-ROI 前端（代码已落地、前端测试通过，但后端 IPC 尚未接通 → 半成品断点）**

- 新增：`apps/desktop/src/lib/regions.ts` / `regions.test.ts`、`apps/desktop/src/lib/comparison.ts` / `comparison.test.ts`
- 修改：`apps/desktop/src/store/useProject.ts` / `useProject.test.ts`、`apps/desktop/src/App.tsx`、`apps/desktop/src/App.test.tsx`、`apps/desktop/src/components/preview/PreviewCanvas.tsx` / `.module.css` / `.test.tsx`、`apps/desktop/src/styles/tokens.css`（6 色区域调色板与对照条变量）
- 说明：多框状态、6 色列表、就近字幕对照、`findActiveCues` 多 cue 同屏等已实现并有单测；`ipc/types.ts` 与 `src-tauri` **尚无 `regions` 字段**，前端目前只能按旧双框能力工作。

**C. Auto-ROI 后端 / `ocr-core`（P1-a1 超时、任务被主动暂停的半成品断点，7 个文件）**

- 新增：`crates/ocr-core/src/auto_roi.rs`（DBNet 后处理 + `TextDetector` trait + 时空聚类 + Spike 0 默认阈值，含 Mock 检测器单测与三框 pipeline 集成测试）
- 修改：`crates/ocr-core/src/types.rs`（`SubtitleRegionConfig`、`MAX_SUBTITLE_REGIONS = 6`、`effective_regions`）、`config.rs`（`RunConfig.regions` 与校验/兼容回退）、`pipeline.rs`（多区域逐框识别、批次号偏移与报告合并）、`lib.rs`（导出 `auto_roi`）、`crates/ocr-cli/src/main.rs`（`regions: Vec::new()` 兼容）、`crates/ocr-core/tests/pipeline_e2e.rs`
- **明确缺口**：`apps/desktop/src-tauri/src/runner.rs` 的 `RunConfig` 初始化未补 `regions` 字段（`dto.rs` / `commands.rs` 也尚未接 `regions`），导致整仓 Rust 编译中断。

**D. 文档（3 个文件）**：`docs/plans/auto-roi-ui-spec.md`（新增）、`PROGRESS.md`、`docs/worklog/2026-12-14.md`。

**编译 / 测试实测状态（2026-12-14 16:2x）：**

| 检查 | 结果 |
| :--- | :--- |
| `cargo check --workspace` | ❌ **失败**：`E0063`，`apps/desktop/src-tauri/src/runner.rs:92` 的 `RunConfig` 初始化缺少字段 `regions`（唯一错误） |
| `cargo check -p ocr-core --all-targets` | ✅ 通过（仅 2 个 `dead_code` 警告：`MockDetector::call_count`、`RecordingDetector`） |
| `crates/ocr-cli` | ✅ 通过 |
| `npx tsc --noEmit` | ✅ 通过 |
| `npx vitest run` | ✅ **39 个测试文件 / 358 passed** |
| `cargo test -p ocr-core --lib` | ❌ **165 passed / 2 failed**（失败均在新 `auto_roi` 模块：`clustering_extracts_top_and_bottom_and_filters_low_frequency_and_corner_logo` 断言失败 @ `auto_roi.rs:1189`；`two_stage_sampling_refines_when_initial_hits_are_insufficient` 越界 panic「len is 6 but index is 18500」@ `auto_roi.rs:427`） |
| `cargo test --workspace` | ⏸ 未跑（整仓编译被 `runner.rs` 阻断；`ocr-core` 测试目标可编译） |

> 结论：**前端可编译、可测全绿**；整仓 Rust 因 `runner.rs` 一处未接线而不可编译，且 `ocr-core` 新 `auto_roi` 模块仍有 **2 个单测失败**（聚类过滤与两阶段抽样），说明 P1-a1 的聚类实现尚未收敛。两者均为已知半成品断点，不是 `v1.0.3` 回归。

### 5. Spike 模型与资产：已入库 / 已归档（2026-12-14 17:30）

- **默认模型已入库**：`crates/ocr-core/assets/models/ppocrv5_mobile_det.onnx`（4,748,769 B / 4.53 MiB，SHA256 `d7fe3ea74652890722c0f4d02458b7261d9f5ae6c92904d05707c9eb155c7924`）。
- **校验**：`(cd crates/ocr-core/assets/models && sha256sum -c SHA256SUMS)` → OK；来源、许可证、预处理/后处理口径与备选模型 SHA 见同目录 `README.md`。
- **Spike 归档**：`docs/spikes/2026-12-14-auto-roi-spike0/`（README、REPORT、`spike0a_summary.json`、`quality.json`、`models.json`、逐行框表、耗时表、4 张纯视频样本、复现脚本、`vis_result.png`），共 **29 个文件 / 4.0 MB**。
- **`/tmp` 已清理**：`/tmp/auto-roi-spike`（2.8 GB）已删除，`/tmp` 占用从 2.9 GB 降到 80 MB；1.2 GB 的 `rust-spike/target` 与约 1 GB f32/npy 中间数据不再保留。
- **结论口径**：以 `spike0a_summary.json` 的 **v5 @960×544（15/15）** 为准；`REPORT.md` 的 v4@640 旧结论已在归档 README 中标注为被取代。
- 未删除：`~/.cache/ort.pyke.io`（107 MB，ORT 静态库缓存，属共享缓存，不影响仓库）。


### 6. 已记录的下版本规划

- **MCP Server 接口**：复用 `ocr-core`，提供 `ocr mcp` stdio 和/或桌面端本地 HTTP/SSE，暴露视频探测、Auto-ROI、单帧试识别、批量任务查询/导出、字幕校对等能力（已立项，待细化工具 schema）。
- **繁体中文一键转简体**：导出/校对面板提供繁转简（含单步撤销），基于 OpenCC（`t2s` / `hk2s` / `tw2s` 可选），可选导出时自动转换（已立项，待细化配置与词库内置方式）。

### 7. 明天工作建议（先补验证，再进入下一步）

> 模型入库与 Spike 归档已于 2026-12-14 17:30 完成（见 §5）。明天从“恢复编译 + 补验证”开始。

1. **恢复整仓可编译**：在 `apps/desktop/src-tauri/src/runner.rs` 的 `RunConfig { … }` 补 `regions`（临时 `Vec::new()` 即可解锁编译；继续 P1-a1 则在 `dto.rs` / `commands.rs` / `ipc/types.ts` 全链路接通），`cargo check --workspace` 必须归零。
2. **修完 `auto_roi` 的 2 个失败单测**（`cargo test -p ocr-core --lib auto_roi`）：
   - `clustering_extracts_top_and_bottom_and_filters_low_frequency_and_corner_logo`（`y∈(0.4,0.5)` 杂框未过滤/未归带，`auto_roi.rs:1189`）；
   - `two_stage_sampling_refines_when_initial_hits_are_insufficient`（时间戳→帧索引越界，`auto_roi.rs:427`）。
3. **补验证（明天重点）**：
   - 增加**模型资产校验**（`crates/ocr-core/assets/models/` 存在性 + SHA256），防止打包遗漏；
   - 用归档的 4 张纯视频样本补一条检测/聚类回归用例（重点覆盖手写韩文、顶部时间码、水印、竹节误检）；
   - 覆盖静止台标 MAD 过滤、两阶段抽样边界（空帧/单帧/超短视频）与 `MAX_SUBTITLE_REGIONS=6` 的上下文字幕带合并/拆分。
4. **全量回归 + 手工验收**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`npm test`、`npm run build`；手工验收清空字幕/队列、导入已有 SRT 对照、6 色区域与就近对照布局。
5. **拆分提交**：先提交已完工的「清空字幕 + 清空队列」，再按「模型资产 + Spike 归档」「Auto-ROI 前端」「Auto-ROI 后端」拆分；Auto-ROI 未接通前不混入发版提交。
6. **Spike 尾项（不阻塞 P1）**：macOS Apple Vision 对照需真机补测；按语种各 ≥5 个纯视频帧扩样，确认是否需要按语种切模型。


---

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

- **状态**：**2026-12-15 全链路打通（模型升级为 `PP-OCRv6_tiny_det`，`TractTextDetector::global()`、`auto_detect_roi`、`regions` 多区域下发、前端自动框选与多区域入队均已落地）**
- **设计文档**：[docs/plans/auto-roi-design.md](docs/plans/auto-roi-design.md)、[docs/plans/auto-roi-ui-spec.md](docs/plans/auto-roi-ui-spec.md)
- **选型结果**：`tract-onnx 0.23.11` + **`PP-OCRv6_tiny_det`**（1.70 MiB，SHA256 已校验；`with_ignore_value_info(true)` 与 ORT 对齐 IoU=1.0000；窄条 64×640 单线程 5.2ms，窄条 ROI 15/15 零漏检 + 0/8 零误放）；模型已入库 `crates/ocr-core/assets/models/ppocrv6_tiny_det.onnx`，Spike 报告归档于 `docs/spikes/2026-12-14-auto-roi-spike0/`。
- **一句话目标**：本地全帧文本检测 + `(cx, cy, h)` 字幕行空间聚类，一键自动填入主/副 ROI，并在预览区叠加可解释的检测框（命中高亮、杂字白框），保留 8 点手动微调。
- **关键约束**：
  - `ocr-core` 定义平台无关 `TextDetector`；macOS 走 Apple Vision（0 MB），Windows/Linux 用 PaddleOCR `det` ONNX（约 2.3–4.5 MB，仅检测）。
  - Windows/Linux 推理引擎先实测 `tract-onnx` 与 `ort` 的算子兼容性与数值对齐，任一不达标即定案 `ort`。
  - 7 项前置校验：多语言 det 模型横评、推理数值对齐、macOS Vision API 对照、跨平台框尺寸容差、静止台标 MAD 过滤、自适应两阶段抽样、双字幕带合并/拆分规则。
- **下一步**：先恢复 `cargo check --workspace` 并修完 2 个 `auto_roi` 单测，补模型/聚类回归验证，再接通 IPC；macOS Vision 对照留待真机补测。

### 2. MCP（Model Context Protocol）接口支持（下个版本）

- **状态**：已立项记录，待细化设计
- **方向要点**：
  - 复用 `ocr-core` 核心能力，对外提供标准 **MCP Server** 接口，让外部 AI Agent 可直接调用本项目的 OCR / 字幕能力。
  - 形态二选一或并行：`ocr mcp` 的 **stdio 模式**（CLI 集成，便于 Agent 直接拉起）与/或桌面端本地 **HTTP/SSE 服务**。
  - 计划暴露的能力：视频探测、自动框选（Auto-ROI）、单帧试识别、批量字幕提取任务查询与导出、字幕校对等。
- **下一步**：细化 MCP 工具清单与请求/响应 schema，确定 stdio / HTTP(SSE) 传输形态优先级后进入设计文档。

### 3. 繁体中文一键转简体（下个版本）

- **状态**：已立项记录，待细化设计
- **方向要点**：
  - 在 OCR 字幕输出/导出与校对面板提供「繁体中文一键转简体」能力（含单步撤销支持），便于处理港台繁体字幕源。
  - 可选支持导出时自动繁转简，基于 **OpenCC** 词库，兼顾港台/通用繁简转换（如 `t2s` / `hk2s` / `tw2s` 等配置可选）。
- **下一步**：细化转换配置项、词库内置方式与转换触发时机（导出对话框 / 校对面板按钮），再进入设计文档。

### 4. 真实视频字幕量化回归基准（下个版本）

- **状态**：已立项记录，待细化设计
- **方向要点**：构建带标准 SRT 标注的真实视频基准集，量化回归「**字幕事件召回率 + 冗余保留率**」，作为后续改动的客观回归门槛。

### 5. 软件内部自动更新（下下个版本）

- **状态**：已立项记录，待细化设计
- **方向要点**：
  - 基于 **Tauri 2 `tauri-plugin-updater` + GitHub Releases `latest.json` 签名校验**；
  - 无需手动打开浏览器去 GitHub，应用内自动检测并同步更新；
  - 天然复用已内置的 **HTTP / SOCKS5 代理**设置。
