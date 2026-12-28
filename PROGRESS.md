# 项目进度日志（PROGRESS）

> 更新时间：2026-12-28（**`v1.0.21` 发版准备完成（待总控紧接提交 `chore(release): v1.0.21`、打 annotated tag `v1.0.21` 并执行 `git push origin main v1.0.21`）**：本轮代码提交 `e6444d9` 新增区域语义角色（`主对白 / 注释字幕 / OST 歌词 / 通用`）与可选自定义名称（32 Unicode 码点校验 + 中文 IME 组合输入），`注释字幕 / OST 歌词` 强制跳过人声 VAD 精修与短句补帧、统一走纯视觉 `Box` 作用域并在全局 `box_visual_gate=off` 时自动按保守档评估，MCP `start_task` 同步暴露 `role` / `name` 并提前归一化指纹；同时彻底修复 Bug 7 残留（`UnifiedRegionBar` 同级节点共用 `key={selected.id}` 导致 `字幕行 ↔ 区域框` 切换永久泄漏重复 `中心 X / 中心 Y / 字高` 行）、精简设置抽屉过滤模式按钮文案并允许窄抽屉换行、修正非主字幕 `Box` 及跳过 VAD 区域诊断日志由 `静音拦截` 改为 `视觉拦截 / 视觉观察可拦截`；补录 `v1.0.20` `E05-06` 全集实片验收结果（Bug 3/6/8/9/10 验收关闭）；**全仓门禁基线**：`cargo fmt --check` / `cargo clippy -D warnings` / `cargo test --workspace` **1,096 passed** / `npm run build` / `npm test` **50 文件 887 passed**，合计 **1,983 passed / 0 failed**；5 个版本文件与 `CHANGELOG.md` 已同步至 `1.0.21`。详见 `docs/worklog/2026-12-28.md`）

## 2026-12-28 v1.0.21 交付与待发版（区域语义角色/自定义名称、Bug 7 残留根治与日志文案修正）

- **核心代码提交**：`e6444d9` `feat(ocr,desktop): 新增区域语义角色与自定义名称并修复重复像素行、设置溢出与日志文案`（本轮交付均在此提交）。
- **交付内容**：
  1. **区域语义角色与可选自定义名称**：新增 `general / dialogue / note / ost` 四档角色（界面展示 `通用 / 主对白 / 注释字幕 / OST 歌词`）与可选自定义名称（去首尾空白、上限 32 个 Unicode 码点校验、支持中文 IME 组合输入），列表行、画布角标与诊断日志同步展示；`注释字幕 / OST 歌词` 强制跳过人声 VAD 精修与 `vad_gap_rescue` 短句补帧、统一走纯视觉 `Box` 作用域，并在全局 `box_visual_gate=off` 时自动升级为 `conservative` 保守档评估（保留全局 `观察记录 / 启用拦截 / 关闭` 显式开关、绝不改写全局 `mode`、不改动识别 Prompt）；MCP `start_task` 同步暴露 `role` / `name` 并在幂等指纹计算前归一化名称（超长名称返回 `invalid_params` 且零副作用）。
  2. **彻底修复 Bug 7 残留**：`UnifiedRegionBar` 同级节点共用 `key={selected.id}` 导致 `字幕行 ↔ 区域框` 切换时永久泄漏重复 `中心 X / 中心 Y / 字高` 行；改为按命名空间隔离 `key` 并补齐多轮切换回归测试。
  3. **设置抽屉过滤模式按钮溢出修复**：`OCR 前静音双向过滤 -> 过滤模式` 右侧按钮文案过长被截断，精简标签并将完整说明移入悬浮提示，同时允许 `Segmented` 在窄抽屉内换行。
  4. **非主字幕 `Box` 诊断日志文案修正**：`Box`（及跳过 VAD 的 `注释 / OST`）区域由误导性的 `静音拦截` 改为 `视觉拦截 / 视觉观察可拦截`（附带 `视觉通过 / 视觉未知放行`）。
  5. **补录 `v1.0.20` 实片验收结果**：`v1.0.20` `E05-06` 全集实片验收数据与基线已补录入 `bugs.md` 与本轮记录。
- **总控审查裁决豁免记录**：本轮代码提交 `e6444d9` 已经总控审查裁决，对非阻断性审查意见予以豁免并按既定实现放行，作为 `v1.0.21` 发版代码提交（豁免范围与裁定以总控记录为准，不改变代码实现）。
- **`v1.0.20` `E05-06` 全集实片验收数据（已关闭 Bug 3/6/8/9/10）**：
  - 主对白召回 `99.80%`（漏检 `16 → 3`）、重复误拆 `91 → ~11`、单字抖动 `4 → 0`、结尾平均偏差 `-338.6ms → -177.8ms`、`0` 重叠 / `0` 闪帧 / `0` 超长；
  - 注释框 `129 → 26` 批省 `80%`、OST 框 `107 → 37` 批省 `65%` 且多捞回 `2` 句真歌词、整集直省 `30.7%` Token（实费约 `¥0.345`）；
  - Bug 3/6/8/9/10 验收关闭。
- **全量门禁基线（全部通过）**：
  - `cargo fmt --all -- --check`：PASS；
  - `cargo clippy --workspace --all-targets -- -D warnings`：PASS；
  - `cargo test --workspace`：**1,096 passed / 0 failed**；
  - `apps/desktop npm run build`：PASS；
  - `apps/desktop npm test`：**50 文件 887 passed / 0 failed**；
  - 合计 **1,983 passed / 0 failed**。
- **版本与发版准备**：5 个版本文件（`Cargo.toml`、`Cargo.lock` 仅 workspace 成员、`apps/desktop/package.json`、`apps/desktop/package-lock.json` 根包、`apps/desktop/src-tauri/tauri.conf.json`）已同步至 `1.0.21`；`CHANGELOG.md` 新增 `## [v1.0.21] - 2026-12-28`；本次将由总控紧接提交 `chore(release): v1.0.21`、打 annotated tag `v1.0.21` 并执行 `git push origin main v1.0.21`，触发 GitHub Actions `release.yml` 构建安装包。
- **下次开工交接起点（2026-12-29）**：
  1. 确认 GitHub Actions `v1.0.21` Release 构建产物，并在 Windows 真机复验 Bug 7 重复行根治、设置页按钮排版、Box `视觉拦截` 日志文案以及 `注释字幕 / OST 歌词` 角色与自定义名称（含中文 IME）；
  2. **下一版本核心新需求（用户已明确排期）**：支持 **VobSub（外挂 `.sub + .idx` 与内封 `dvd_subtitle`）图形字幕直出 OCR**（与现有 `PgsRenderedFrame` 管线对接，顺带评估外部独立 `.sup` 导入入口，以及多 PGS 轨道下拉切轨体验优化）。

## 2026-12-28 v1.0.20 正式发版（Bug 8/9/10、前端 Bug 6/7 与 Bug 3 纯视觉门控）

- **核心提交与文档（已推送 `origin/main` `278e473..b91f519`，`tag v1.0.20` 远端已同步）**：
  - 前置文档提交：`ab4adae` `docs: 补录 v1.0.19 验收复盘、Bug 3 定盘及 v1.0.20 排期`；
  - 功能提交：`2d6a817` `feat(ocr,desktop): 修复 Bug 8/9/10、前端 Bug 6/7 并落地 Bug 3 非主字幕纯视觉门控`；
  - 发版提交：`5daf2ce` `chore(release): v1.0.20`；
  - 开关暴露提交：`c0162c4` `feat(desktop,cli): 暴露 Bug 3 非主字幕纯视觉门控设置开关与 CLI 参数`；
  - 文档补录提交：`b91f519` `docs: 补录 v1.0.20 Bug 3 桌面端与 CLI 开关及最新 1942 基线`。
- **六项交付**：
  1. **Bug 8（P0，`merge` 跨 VAD 静音误拆）**：收窄阻断条件——仅超短台词（语义字符 `<= 4`）、真实抽帧视觉断档（排除 `vad_gap_rescue` 合成时间轴）或静音断档 `>= 1500ms` 阻断合并，连续挂屏长句句中换气恢复合并，语义标点 / 引号差异（`E11-12` `是吗` / `"是吗"`）继续阻断；
  2. **Bug 9（P1，结尾偏早消失）**：`VadAlignPolicy::asymmetric_for_frame_step` 默认 `end_tail_pad_ms` 由 `0` 调优至 `200ms`，缩尾资格改用未加尾缓冲的 `safe_tail_end` 判定，保持防重叠夹紧不变量；
  3. **Bug 10（P1，极短台词漏检）**：新增纯逻辑 `vad_gap_rescue` 模块，主字幕 `anchor` 区域扫描 `>= 350ms` 未覆盖 VAD 语音空窗并在中点补抽帧，标记 `source=vad_gap_rescue` 与合成时间轴，`vad_gap_rescued_frames` 透传报告与桌面端日志；同期修复 90°/270° 旋转视频显示方向宽高与单帧 ROI 自动旋转裁剪；
  4. **Bug 6（前端，叠加层隐藏）**：`hiddenRegionIds` + `hideAllRegionOverlays`（仅 UI 层，不影响 OCR 数据），每框独立隐藏 / 显示与全局隐藏全部框，隐藏后撤除叠加层与暗色遮罩；
  5. **Bug 7（前端，配置区收起与视口保底）**：显性「收起配置 / 展开配置」、`max-height` + 内部滚动保持预览区高度、`RegionStyleRulePanel` 醒目收起按钮，并修复 Free 框误渲染重复 `中心 X / 中心 Y / 字高` 行；
  6. **Bug 3（P2，非主字幕纯视觉门控）**：`pre_ocr_filter.box_visual_gate`（`off` 默认 / `conservative` / `balanced` / `strict`）与 `mode` 协同，`Box` 区域跳过 `evaluate_window` 且与音频 / VAD 解耦，零/缺失/非法视觉证据 Fail-Open，`h_ratio` 双边界与 `h_cov` 受 `det_conf >= 0.95` 高置信豁免，新增 `pre_ocr_box_visual_passed` / `pre_ocr_box_visual_unknown` 诊断透传；Desktop UI 与 CLI 开关已接通（`c0162c4`）：桌面端「高级设置 → 非主字幕空帧门控（Box）」独立四档控件、MCP `run_settings_summary` 透出 `pre_ocr_filter.box_visual_gate`，`ocr-cli` 新增 `--pre-ocr-mode` / `--box-visual-gate`。
- **质量门禁基线（全绿）**：
  - `cargo fmt --all -- --check`：PASS；
  - `cargo clippy --workspace --all-targets -- -D warnings`：PASS（0 warnings）；
  - `cargo check --workspace --all-targets`：PASS；
  - `cargo test --workspace`：**1,083 passed / 0 failed**（`ocr-core` 661 = lib 645 + `ffmpeg_media` 11 + `pipeline_e2e` 5；`ocr-cli` 20；`ocr-desktop` 402）；
  - `apps/desktop npm run build`（`tsc --noEmit && vite build`）：PASS；
  - `apps/desktop npm test`：**50 文件 859 passed / 0 failed**；
  - 合计 **1,942 passed / 0 failed**（较 `v1.0.19` 净增 **+82**）。
- **版本同步与发版准备**：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员 `ocr-cli`/`ocr-core`/`ocr-desktop`）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包）、`apps/desktop/src-tauri/tauri.conf.json` 已同步至 `1.0.20`；`CHANGELOG.md` 新增 `## [v1.0.20] - 2026-12-28`；`bugs.md` 已更新 Bug 3/6/7/8/9/10 状态与实现摘要；`PROGRESS.md` 与 `docs/worklog/2026-12-28.md` 已更新。
- **当前状态与下一步**：**`v1.0.20` 已正式打标并推送（`main` `b91f519` + `tag v1.0.20`，远端已同步，GitHub Actions Release 构建已触发）**；下一步确认 Release 产物并下载 Windows 安装包，在 Windows 真机复跑 `E05-06` + `E11-12` 实片验收（Bug 8/9/10/3 与前端 Bug 6/7）。详见 `docs/worklog/2026-12-28.md`。
- **下次开工交接起点**：
  1. 确认 GitHub Actions `v1.0.20` Release 产物构建成功并下载 Windows 安装包；
  2. 在 Windows 真机用 `v1.0.20` 复跑 `E05-06` 全集（开启「前置过滤模式 = 启用拦截 / 仅观测」+「非主字幕空帧门控（Box）= 保守」）与 `E11-12` 引号片段，按 `bugs.md` 逐项核对 Bug 3/6/7/8/9/10 实测指标（含 Bug 3 实测省费与零误杀、Bug 7 自由框重复行现场确认、Bug 8 `92` 处拆条清零、Bug 9 结尾误差改善、Bug 10 `16` 条极短台词召回）；
  3. 验收通过后回填 `bugs.md` 关闭状态，再视实测结果决定是否推进后续优化（如 Bug 8 可选 1 字抖动容错 / Bug 3 默认档位评估）。

## 2026-12-27 v1.0.19 正式发布、E05-06 实片验收复盘与 v1.0.20 排期定盘

- **核心提交与发版**：
  - 功能与修复提交：`a088f68` `feat(ocr): 落地区域视觉样式筛选规则、非对称 VAD 精修与引号/宽扁 ROI 修复`；
  - 发版提交：`278e473` `chore(release): v1.0.19`（`main` 与 tag `v1.0.19` 已推送至 `origin`，触发 GitHub Release 打包）。
- **四项交付（已随 `v1.0.19` 发布）**：
  1. **Bug 1 v2.1（区域级视觉样式筛选规则与截图 AI 一键提炼）**：区域独立 `style_rule`、1~3 张主样本 + 可选对比样本单图拼接提炼、前端零额外 AI 调用「一键同步反向规则到其他框」、续跑冻结校验、共享 RPM 异构分组预览与 MCP 全链路对齐。
  2. **Bug 2（VAD 非对称两阶段精修与非底部区隔离）**：`VadAlignPolicy`（尾缩 `1500ms` / 起吸与尾延 `frame_step.clamp(1,500)` / 额外尾留白 `0ms`）+ 两阶段解耦精修，非底部 `An4..An9` 默认跳过 VAD。
  3. **Bug 4（`merge` 保留语义引号与 VAD 静音断档阻断）**：保留引号/角括号并排除裸空壳，预计算不可变原始段 VAD 静音阻断边界。
  4. **Bug 5（极宽扁 ROI 离散宽度分桶检测）**：`width > 640 && baseline_scaled_h < 32 && height >= 36` 时分桶 `[960, 1088, 1280]`（封顶 `1280`），隔离 `1118×77` 零回归。
- **全仓 7 项 CI 门禁基线**：Rust **1,025 passed / 0 failed**（`ocr-core` 609 + `ocr-cli` 15 + `ocr-desktop` 401）+ 前端 **50 文件 835 passed / 0 failed**，合计 **1,860 passed / 0 failed**（较 `v1.0.18` 净增 **+162**）。
- **`v1.0.19` 实片验收复盘（`E05-06` 任务 `1798361048714-000000` 对照 1,493 条人工校对基准）**：
  - **已验收通过**：Bug 1 三框分离（`27` 条 `{\an8}` `0` 条 OST 残片、`64` 条 `{\an5}` 完整）；Bug 2 开头中位数误差 `51ms`、`end_snapped_count` `22.6% -> 84.4%`、`0` 重叠；Bug 5 `00:35:36 你..` 成功召回（开头仅差 `31ms`）。
  - **新暴露待修清单（均已入 `bugs.md`）**：
    - **Bug 6（UI 阻塞）**：`字幕行 1 / 区域框 2 / 区域框 3` 叠加层与全屏暗色遮罩缺少单框独立隐藏 + 全局一键隐藏开关，导致截图取样变暗且把黄框截入；
    - **Bug 7（UI 阻塞）**：展开「视觉样式筛选」后缺少醒目收起按钮且高度失控把视频预览区挤出视口（并顺带发现选中 Free 框时属性区渲染重复 `中心 X / 中心 Y / 字高` 行）；
    - **Bug 8（P0）**：`merge` 跨 VAD 静音阻断过宽，全集 `91` 条句中换气单句被拆成 `92` 处重复字幕；
    - **Bug 9（P1）**：`end_tail_pad_ms = 0` 导致字幕普遍偏早约 `338.6ms` 消失、短句 `0.5~0.6s` 闪灭；
    - **Bug 10（P1）**：全集仍漏检 `16` 条 1~2 字符极短台词（VAD 已检出人声但本地 det 判空），需主字幕 `anchor` 区域 VAD 人声空窗兜底补帧；
    - **Bug 3（P2 降本，已完成 1,886 帧实测取证）**：`#2` 空帧 `94.5%`（`974/1,031`，真帧 `63.2%` 纯静音）+ `#3` 空帧 `77.8%`（`665/855`），白耗约 `72 万` token（占整集近 `40%`）；实测证伪一刀切丢弃 `valid_det_frames == 1`（会误杀真字幕），纯视觉保守组合 A 即可拦 `83.4%` 空帧且帧级 `0` 误杀，确立按 `anchor`/`box` 严格分流、主字幕永不降级、兼顾大框 `h_cov` 边界的降噪路线。
- **明日（`v1.0.20`）开工顺序**：
  1. **算法方案快速联合盲审（可选 1 轮 `方案参谋`）** → 一次敲定 Bug 8/9/10/3 边界与防冲突规则；
  2. **第一枪（P0/P1 核心质量）**：**Bug 8**（收窄跨静音阻断清零 `92` 处重复拆分，保留 `E11-12` 引号拆分）+ **Bug 9**（`end_tail_pad_ms` 回调至 `~200ms` 区间收敛结尾偏差）；
  3. **第二枪（P1 单字召回）**：**Bug 10**（主字幕 `anchor` 区域 `vad_gap_rescue` 人声空窗补帧）；
  4. **第三枪（前端高优体验）**：**Bug 6 + Bug 7**（各框独立隐藏 + 全局纯净画面开关 + 配置/样式面板显性收起与视口高度保底 + 修复 Free 框重复 `中心 X/Y/字高` 行）；
  5. **第四枪（降本提速）**：**Bug 3**（`box` 区域纯视觉前置门控 + `observe` 诊断统计 / 档位落地）；
  6. **全仓 7 项 CI 门禁 → 发布 `v1.0.20` → `E05-06` + `E11-12` 实片回归**。详见 `docs/worklog/2026-12-27.md`。

## 2026-12-25 晚间交接：Bug 1 v2.1 终稿盲审闭环 & Bug 2 Step 1 完成（未提交，待明日续推）

## 2026-12-25 晚间交接：Bug 1 v2.1 终稿盲审闭环 & Bug 2 Step 1 完成（未提交，待明日续推）

- **实机全集取证（`v1.0.18`，任务 `1798184401154-000000`）**：
  - 顶部框（`region_index=0`，`an8`，80 批 / 640 帧）：纯空 **567 帧（88.59%）**（单列为 **Bug 3** 待专项取证）、纯 OST 歌词残片 **33 帧（5.16%，8 条脏字幕）**、混合帧 **0 帧**、纯真注释 **40 帧（6.25%，25 条正常注释）**；
  - 底部主字幕（`region_index=1`）：VAD 覆盖率 97.9%（1483/1515），但结尾对齐率仅 **22.6%（342 条）**，`#1491 ~ #1497` 实锤复现滞留 `544~1440ms` 超 500ms 放弃收缩并连锁顶死 `#1497` 开头前吸。
- **Bug 1 v2.1 方案定稿与盲审闭环**：
  - 设计文档：`docs/plans/region-style-filter-design.md`（v2.1 终稿）与 `bugs.md`；
  - 经 `方案参谋`（`opencode/acp/gpt-6.3-astra`，`mcp:82cfcd46-3592-45e1-9e4d-21dd798d7a3d`）盲审修订，全部吸收 2 项 P0（`Manifest.effective_style_rule` 子任务持久化 + 续跑全量前置冻结校验；单帧试识别按 `(mode, lang, style_rule)` 异构分组独立请求防污染 `None` 框）、6 项 P1 契约补强及 P2 中性视觉特征提炼 + 黑/白名单对称模板方案。
- **Bug 2（VAD 精修）Step 1 完成自检**：
  - `crates/ocr-core/src/srt.rs`（未提交，待明日第一步送 `代码审查`）：实现 `VadAlignPolicy` 非对称策略（默认尾缩 `1500ms`、起/延上限 `frame_step.clamp(1,500)`、额外尾留白 `0ms` 不与 `pad_ms=100` 双重叠加）、`VadAlignStats` 新增 `end_shrunk_count` / `end_extended_count`、Pass 1（安全收尾 + 句内短尾音保护 + 基线幸存校验）+ Pass 2（前吸 + 保守微延）两阶段精修；
  - 自检：`cargo test -p ocr-core srt::tests::` **60 passed / 0 failed**（含 `#1491 ~ #1497` 完整 7 段实机对照用例），`clippy -D warnings` 与 `cargo fmt --check` 通过。
- **明日接手清单**：
  1. Bug 2：`srt.rs` 送审 → Step 2 `pipeline.rs` 接入（含顶部 `an7/an8/an9` 跳过 VAD 精修、增强日志、解耦 VAD 音频指纹）→ 审查收口；
  2. Bug 1 v2.1：按 `docs/plans/region-style-filter-design.md` §5 四小步落地并逐审；
  3. 跑全仓 7 项 CI 门禁验收，准备 `v1.0.19`。

## 2026-12-25 v1.0.18 Windows MCP 实机三项热修（已正式发布）

- **核心提交**：`3456449` `fix(desktop): 修复 Windows MCP 目录同步报错、剪贴板权限与诊断日志缺失`；发版提交 `777927f` `chore(release): v1.0.18`（tag `v1.0.18` 已推送）。
- **三项实机 Bug 修复**：
  1. **Windows MCP Token / 撤权记录目录同步报错（`os error 5`）**：`token_store::sync_directory` 在非 Unix 平台改为 no-op（保留文件级 `sync_all()`），`config_store` 目录同步限定为 `#[cfg(unix)]`，消除 Windows 对目录句柄调用 `FlushFileBuffers` 返回 `ERROR_ACCESS_DENIED`；
  2. **全应用剪贴板复制按钮失效**：`capabilities/default.json` 显式补齐 Tauri v2 权限 `clipboard-manager:allow-write-text`（`clipboard-manager:default` 默认权限表为空），`clipboard.ts` 增加 `Tauri 插件 → navigator.clipboard → 临时 textarea + execCommand` 三级回退与全生命周期 DOM/焦点清理，并补齐静态通道诊断上报与 17 项单测；
  3. **MCP `query_logs` 关键诊断日志缺失**：`DEFAULT_LOG_FILTER` 显式补齐 `ocr_desktop_lib=info`；为应用启动、MCP 启停/配置/Token 读写与设置保存失败补齐脱敏 `tracing` 日志；新增 `report_client_log` 前端轻量脱敏上报 IPC（含 `SecretRegistry::redact_bounded_prefix` 有界前缀窗口脱敏与跨边界防泄露、零重复双写）。
- **审查与闭环**：3 项实机 Bug 排查 → 3 步编码 + 交叉审查闭环，全部核销。
- **版本同步（`1.0.17` → `1.0.18`）**：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员 `ocr-cli`/`ocr-core`/`ocr-desktop`）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包）、`apps/desktop/src-tauri/tauri.conf.json` 已同步至 `1.0.18`；已更新 `CHANGELOG.md`（新增 `## [v1.0.18] - 2026-12-25`，严格匹配 `release.yml` 提取正则）与 `PROGRESS.md`；准备提交 `chore(release): v1.0.18` 并推送 tag `v1.0.18` 触发 GitHub Release。
- **全仓 7 项门禁基线（实测）**：Rust **915 passed / 0 failed**（`ocr-core` 531 + `ocr-cli` 15 + `ocr-desktop` 369）+ 前端 **49 文件 783 passed / 0 failed**，合计 **1,698 passed / 0 failed**（较 `v1.0.17` 净增 **+24** 项单测）；7 项 CI 门禁全绿。
- **当前状态与下一步**：待提交 `chore(release): v1.0.18` 并推送 tag `v1.0.18`；下次接手入口为 `bugs.md` Bug 1 Phase 1（区域框 OCR 误识别侵入的 OST 歌词）。详见 `docs/worklog/2026-12-25.md`。

## 2026-12-25 v1.0.17 桌面端内嵌 Streamable HTTP MCP Server（已正式发布）

- **版本同步（`1.0.16` → `1.0.17`）**：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员 `ocr-cli`/`ocr-core`/`ocr-desktop`）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包）、`apps/desktop/src-tauri/tauri.conf.json` 已同步至 `1.0.17`；已更新 `CHANGELOG.md`（新增 `## [v1.0.17] - 2026-12-25`，严格匹配 `release.yml` 提取正则）与 `PROGRESS.md`；准备提交 `chore(release): v1.0.17` 并推送 tag `v1.0.17` 触发 GitHub Release 打包全平台客户端安装包。
- **核心提交**：
  - `912d07c` `feat(mcp): 实现桌面端内嵌 Streamable HTTP MCP Server（Slice 1–5）`；
  - `768657d` `fix(ci): 修复 Rust 1.101 clippy 报错并升级 CI Actions 至 v6`；
  - `350103f` `fix(cli): 将 cli.rs 测试模块移至文件末尾以通过 Rust 1.101 clippy`。
- **MCP Server Slice 1–5 成果**：
  - 16 个完整 MCP 工具：只读诊断查询、任务控制与写入、视觉 `auto_detect_roi` / `preview_ocr_frame`；`export_text_subtitle` 有界采集原子落盘与 `IdempotencyStore` 幂等（FIFO 淘汰跳过 `InFlight`，满载返回 `idempotency_busy`）；
  - 安全与运维机制：显式单地址监听（本机回环 / Tailscale / LAN 网卡枚举，拒绝 `0.0.0.0` / `::` / `::ffff:0.0.0.0`）、独立 `mcp_token` 持久化（32 位 hex、`0o600` 权限、防符号链接覆盖、日志密钥脱敏）、`McpServerManager` 串行生命周期与退出 3s 优雅停服；
  - 桌面端集成：设置抽屉新增 MCP 面板（独立草稿 + 显式「应用」、明文 HTTP 安全提示、Token 掩码/复制/二次确认轮换、IPv6 URL 校验）及顶栏实时状态药丸（`MCP · 本机` / `远程` / `异常`）。
- **Rust 1.101 适配与 CI 修复**：修复 `ocr-core` / `ocr-desktop` 中 `parse_ratio` 的 `unnecessary_lazy_evaluations` 与 `ocr-cli` 中 `cli.rs` 测试模块 `items_after_test_module`；`.github/workflows/ci.yml` 与 `.github/workflows/release.yml` 的 `actions/checkout`、`actions/setup-node` 升级至 `@v6`（原生 Node 24 运行时）。
- **全仓 7 项 CI 门禁基线**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`（0 warnings）、`cargo test --workspace` **908 passed / 0 failed**（`ocr-core` 531 + `ocr-cli` 15 + `ocr-desktop` 362，其中 `mcp::` 99）、`cargo check --workspace --locked`、`npx tsc --noEmit --incremental false`（0 errors）、`npx vitest run` **48 文件 / 766 passed**、`npm run build` 全部通过；合计 **1,674 passed / 0 failed**（较 `v1.0.16` 净增 **+217** 项单测）。
- **当前状态与下一步**：待提交 `chore(release): v1.0.17` 并推送 tag `v1.0.17`；下次接手入口为 `bugs.md` Bug 1（区域框 OCR 误识别侵入的 OST 歌词，需先与用户讨论方案后再实施）及 `v1.0.16` / MCP 实机验收。详见 `docs/worklog/2026-12-25.md`。

## 2026-12-25 桌面端内嵌 Streamable HTTP MCP Server（Slice 1–5 全部完成，已提交 `912d07c` 并推送）

- **Slice 4.2 + Slice 4 交叉审查闭环**：新建 `apps/desktop/src-tauri/src/mcp/tools_vision.rs`，实现最后 2 个 `ReadWrite` 工具 `auto_detect_roi` 与 `preview_ocr_frame`，抽离 `commands.rs` 共享核心逻辑，累计注册 **16 / 16** 个 MCP 工具；一审 3 High + 幂等 `InFlight` 淘汰整改并经二审/终审核销闭环：
  - High 1/2：`heavy_op_semaphore` 许可绑定后台 `tokio::spawn` 完整生命周期，`commands.rs` 接入可取消异步 VLM `select!` 中断；
  - High 3：`攻坚验收` 将 `export_text_subtitle` 改造为 FFmpeg `-f <muxer> pipe:1` 内存有界采集（10 MiB 上限 + 并发读写防死锁 + 超限回收子进程）+ `McpPathPolicy::atomic_write_subtitle_with_revision` 原子落盘，彻底消除导出父目录临时目录/路径替换风险；
  - `IdempotencyStore` FIFO 淘汰跳过 `InFlight`，满载返回 `idempotency_busy`。
- **Slice 5 后端（5A + 5B）+ 交叉审查闭环**：
  - 引入 `if-addrs = "0.13"`（锁定 `0.13.4`）；
  - `dto.rs` 新增 `McpSettings`、`McpBindMode`（拒绝 `0.0.0.0` / `::` / `::ffff:0.0.0.0`）、`McpServerState`、`McpStatusDto`、`McpTokenDto`（`Debug` 脱敏）、`NetworkInterfaceDto`，`Settings` 新增 `#[serde(default)] pub mcp: McpSettings`（绝不含 Token）；
  - 新建 `mcp/token_store.rs`（OS 密码学随机源 32 位 hex、`0o600`、拆分首次无覆盖发布与显式轮换、目录 `sync_all` 显式上报、Linux 按架构精确 `O_NOFOLLOW`）、`mcp/network.rs`（Tailscale `100.64.0.0/10` 推荐 + LAN 分类 + 异常降级保底 `127.0.0.1`）、`mcp/manager.rs`（`McpServerManager` 串行生命周期、跨重启撤权守护记录 `mcp_revocation_guard` 及目录同步错误语义区分、提交前不开放新监听/升权、HTTP drain 边界 `generation` / `accepting` 拦截、轮换先登记 `SecretRegistry`、Token 异常不阻断启动、退出 3s 统一期限且不取消 OCR 任务）；
  - `event_sink.rs` 新增 `mcp://status`；`commands.rs` 新增 5 个 IPC（`get_mcp_status`、`apply_mcp_config`、`get_mcp_token`、`rotate_mcp_token`、`list_network_interfaces`）并保护常规 `save_settings` 不覆写已生效 `mcp` 配置；`lib.rs` 接入 `.setup` 恢复与 `RunEvent::Exit` 3s 优雅停服；
  - 经一审（4 High + 4 Medium）、整改、二审、`攻坚验收` 根治 High 1 目录同步传播、终审核销全部通过。
- **Slice 5 前端（5C）+ 交叉审查闭环**：
  - `src/ipc/{types,commands,events}.ts`、`src/store/useSettings.ts` 补齐全部 MCP 类型/IPC/事件与旧配置默认合并；
  - 新建 `src/components/settings/McpSection.tsx`（独立草稿 + 显式「应用」+ `draftVersionRef` 保护、IP/Tailscale 推荐/普通局域网明文 HTTP 警告、端口校验、Token 掩码/显隐/复制/行内二次确认轮换及版本与重置期间竞态保护、无有效监听地址时禁用连接配置复制 + 严格 IPv6 URL 校验），接入 `SettingsDrawer.tsx`（支持 `focusSection="mcp"`）；
  - `TopBar.tsx/.module.css` 仅在 `running` / `failed` 渲染轻量药丸（`MCP · 本机` / `远程` / `异常`，支持裸 `::1` 回环识别），`App.tsx` 先订阅再拉快照防乱序覆盖并支持点击直达 MCP 分组；
  - 经一审（4 Medium）、整改、二审、二次收敛、终审核销全部通过。
- **全仓 7 项 CI 门禁全部通过（含真实本地 `127.0.0.1` TCP HTTP 握手/鉴权/工具调用端到端测试）**：
  - `cargo fmt --all -- --check`：通过；
  - `cargo clippy --workspace --all-targets -- -D warnings`：0 warnings；
  - `cargo test --workspace`：**908 passed / 0 failed**（其中 `ocr-desktop --lib` 362 passed，`mcp::` 99 passed）；
  - `cargo check --workspace --locked`：通过；
  - `npx tsc --noEmit --incremental false`：0 errors；
  - `npx vitest run`：**48 文件 / 766 passed**；
  - `npm run build`：通过（`vite build` 2.95s）。
- **当前状态与下一步**：MCP Server Slice 1–5 全部代码与文档已提交（主功能提交 `912d07c`）并推送至 `origin/main`；下一步（需先与用户讨论方案后再实施）：`bugs.md` Bug 1（区域框 OCR 误识别侵入的 OST 歌词）及 `v1.0.16` / MCP 实机验收。详见 `docs/worklog/2026-12-25.md`。

## 2026-12-24 桌面端内嵌 Streamable HTTP MCP Server（进行中：Slice 1–3 已收口，Slice 4.1 已自检，未提交）

- **设计文档**：`docs/plans/desktop-mcp-server-design.md`（经 `方案参谋` `opencode/acp/gpt-6.3-astra` 盲审修订，确立 `axum 0.8` 传输栈、精准 IP 绑定本地/Tailscale/局域网、V1 观测+控制共 16 工具、`McpPathPolicy`、独立 `Cancelled` 终态、`EventSink`+`TaskService`、无锁 `SecretSnapshot` 脱敏及独立 `McpServerManager` 显式应用）。
- **Slice 1（持久化日志与动态脱敏底座，已收口）**：新建 `apps/desktop/src-tauri/src/logging.rs`（`SecretRegistry`、`LogPipeline` 5 MiB×5 JSONL 轮转、`log_id.meta` 块预留单调 ID、`TracingLogLayer`、`install_panic_hook`），接入 `AppState::apply_settings` 与预览安全诊断日志；经三审 + `攻坚验收` 收口（`ocr-desktop` 221 passed / `clippy` 0）。
- **Slice 2（`TaskService`、`EventSink`、独立 `Cancelled` 终态与 `McpPathPolicy`，已收口）**：新建 `mcp_path_policy.rs` / `event_sink.rs` / `task_service.rs`，恢复单对象 `TaskStatePayload` 并加入 `cancelling` / `state_seq`、`.cancelled` 标记与 `RemoveDirGuard`，跨平台 `hard_link` 原子不覆盖发布与 SHA-256 `expected_revision` 乐观锁；前端 14 文件同步接入 `cancelled`/`cancelling` 与统一 `state_seq` 门控；经三审 + `攻坚验收` 收口（`ocr-desktop` 255 passed / 前端 47 files / 729 passed）。
- **Slice 3（`axum 0.8` MCP 传输、鉴权与 10 个只读诊断工具，已收口）**：新建 `apps/desktop/src-tauri/src/mcp/{mod.rs, auth.rs, protocol.rs, server.rs, tools_read.rs, tools_media_sub.rs}`，实现 Streamable HTTP（`2025-06-18`）、SHA-256 常量时间 Bearer 校验、`Origin`/`Host` 防护、热切换 `McpAuthSnapshot` 及 10 个只读工具（`get_app_status`、`query_logs`、`list_tasks`、`get_task_detail`、`get_pre_ocr_diagnostics`、`read_task_results`、`extract_frame_preview`、`probe_video`、`load_subtitle_file`、`spellcheck_subtitles`），补齐 1 MiB/64 MiB JSONL 预算、有界 SRT 分页、受管子进程收割器与解码前图像炸弹防护；经三审 + `攻坚验收` 收口（`mcp::` 41 passed，`ocr-desktop` 296 passed / `clippy` 0）。
- **Slice 4.1（4 个业务控制/写入工具 + `IdempotencyStore`，已自检待合并送审）**：新建 `apps/desktop/src-tauri/src/mcp/tools_control.rs`，实现 `IdempotencyStore` 与 `start_task`、`control_task`、`save_subtitle_file`、`export_text_subtitle`（累计注册 14 / 16 工具）；`cargo test -p ocr-desktop --lib mcp::` **48 passed / 0 failed**，`clippy --tests -- -D warnings` 0 warnings。
- **待续（2026-12-25）**：Slice 4.2（`auto_detect_roi`、`preview_ocr_frame`）→ Slice 4 审查 → Slice 5（`McpServerManager` + Token 持久化 + 网卡枚举 + 前端 `McpSection`/`TopBar`）→ Slice 5 审查 → 全仓 7 项 CI 门禁与 HTTP 冒烟。详见 `docs/worklog/2026-12-24.md`。

## 2026-12-23 v1.0.16 P1 OCR 前静音帧 + 视觉/弱人声双向反校验过滤策略（已正式发布）

- **版本同步（`1.0.15` → `1.0.16`）**：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员 `ocr-cli`/`ocr-core`/`ocr-desktop`）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包）、`apps/desktop/src-tauri/tauri.conf.json` 已同步至 `1.0.16`；更新 `CHANGELOG.md`；已提交发版 `chore(release): v1.0.16`（commit `febc86e`）、打附注标签 `v1.0.16` 并推送至 `origin/main` 与 `origin/v1.0.16`。
- **核心提交**：`0a9b7db` `feat(pre-ocr): 实现 OCR 前静音帧与视觉/弱人声双向反校验过滤策略`。
- **设计文档**：`docs/plans/pre-ocr-bidirectional-filter-design.md`（经 `方案参谋` 盲审修订）。
- **核心架构裁决**：
  - 召回率绝对优先（Fail-Open）：音频与视觉均显式区分 `Unknown` / `Ambiguous`，仅在 `Audio::Silent ∧ Visual::ConfidentNegative` 双负确证时允许拦截（严禁把 `!Strong` 当作负证据）；
  - `Off / Observe / Enforce` 三态切换（默认 `Observe`，照常发送全部 OCR 并落盘逐帧 `pre_ocr_decisions.jsonl` 建立零额外成本实测对照）；
  - `RegionKind::Box`（自由区域框）P1 全量豁免静音拦截（保护无声短信/标题卡），同步采集视觉诊断；
  - 帧级续跑状态真源：`manifest.json`（完整抽帧）与 `results.jsonl`（真实 OCR 结果）原语义不变，过滤裁决每次运行重算，支持 `Enforce ↔ Off/Observe` 切换无损补跑与 100% 旧缓存兼容。
- **全 7 步完成明细**：
  - **Step 1（核心配置 + 纯函数双向过滤引擎）**：`crates/ocr-core/src/config.rs`、`pre_ocr_filter.rs`（新建）、`lib.rs`；一审 3 项 Medium 打回修复后二审通过。
  - **Step 2（VAD 同趟 Timeline 采集 + 独立旁路缓存 `vad_timeline.json`）**：`crates/ocr-core/src/vad.rs`、`pipeline.rs`；零额外解码/推理，统一结构校验与源视频元信息/时长绑定，排除 `pad_ms` 留白计算覆盖率；终审通过。
  - **Step 3（视觉特征聚合 + 区域级旁路缓存 `frame_features.json`）**：`crates/ocr-core/src/frame_features.rs`（新建）、`lib.rs`、`pipeline.rs`；`ExtractEngine` 低侵入 max 聚合（`process_anchor` 还原 `source_roi` 坐标分母）、正文完整性摘要 `content_digest`、非法峰值粘性 `poisoned` 降级 `Unknown`；二审通过。
  - **Step 4（流水线 `Observe`/`Enforce` 接入 + 帧级续跑 + 诊断落盘与统计）**：`crates/ocr-core/src/pipeline.rs`；`C/S/Q` 帧级续跑兼容经典整批与乱序记录、子集批号溢出预检、`pre_ocr_decisions.jsonl` 原子写、空队列零请求导出、`cloud_keyframes` 扣除实际拦截数；新增 17 项离线 mock VLM 与边界回归单测；终审通过。
  - **Step 5a（CLI 与 Tauri 后端 DTO / Runner 透传）**：`crates/ocr-cli/src/main.rs`、`apps/desktop/src-tauri/src/dto.rs`、`runner.rs`；配置透传、区域报告 5 项前置过滤字段与中文诊断文案；一审直接通过。
  - **Step 5b（前端类型 / 校验 / Store）**：`apps/desktop/src/ipc/types.ts`、`lib/settings.ts`、`store/useSettings.ts` 及单测；补齐 `u32::MAX` 上界校验与旧配置深度合并；二审通过。
  - **Step 5c（前端高级设置 UI）**：`apps/desktop/src/components/settings/AdvancedSection.tsx` 及单测；接入三态模式切换、说明文案、VAD 关闭降级提示与校验错误展示；一审无 Blocker/High（共享 `Segmented` 方向键 Medium 由主控裁决放行）。
  - **全仓 7 项 CI 门禁验收**：Rust **739 passed / 0 failed**（`ocr-core` 531 + `ocr-cli` 15 + `ocr-desktop` 193）+ 前端 **47 test files / 718 passed / 0 failed** = **1,457 passed / 0 failed**；`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`cargo check --workspace --locked`、`npx tsc --noEmit --incremental false`、`npx vitest run`、`npm run build` 全部通过。详见 `docs/worklog/2026-12-23.md`。

## 2026-12-22 v1.0.15 P2 统一混合区域选区重构（已正式发布）

- **版本同步（`1.0.14` → `1.0.15`）**：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员 `ocr-cli`/`ocr-core`/`ocr-desktop`）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包）、`apps/desktop/src-tauri/tauri.conf.json` 已同步至 `1.0.15`；更新 `CHANGELOG.md`；已提交发版 `chore(release): v1.0.15`（commit `a1bd70e`）、打附注标签 `v1.0.15` 并推送至 `origin/main` 与 `origin/v1.0.15`。
- **核心提交**：`2ceecb1` `feat(regions): 实现同画布混合区域选区、跨区域去重排序与分区域诊断统计`。
- **前置确认**：用户已确认 `v1.0.14` Windows 安装包实机验收无问题；更换硬盘挂载后昨日遗留的 `0000` 权限文件全部恢复正常读写。
- **全 7 步完成明细（底层 `process_free` / `process_anchor` 识别逻辑零改动）**：
  - **Step 1（数据模型与迁移/重叠检测）**：`apps/desktop/src/lib/regions.ts` + `regions.test.ts` + `ipc/types.ts` 严格化 `SubtitleRegion.anchor?: RegionAnchorLineDto`、`isValidRegionAnchor`（`u32` ID 上限与 `f32` 归一化安全宽带校验）、`migrateLegacySelectionToMixedRegions`（6 上限、唯一 `region.id`/`anchor.id`、预滤非法旧锚点防幽灵框）、`computeRoiIoU` / `findOverlappingRegions`（`IoU > 0.5`）。
  - **Step 2（`useProject` 单一真源）**：`apps/desktop/src/store/useProject.ts` + `useProject.test.ts` 新增 `addAnchorRegion`、`updateAnchorRegion`、`addBoxRegion`、`replaceAnchorRegions`（支持 `preferExistingBoxes`）、`migrateLegacySelection`（支持 `silent`）、`showAuxiliaryBoxes`、`playbackFrameEpoch`、`regionInstanceEpoch`/`regionInstanceTokens` 与 `isEffectiveRegion` 统一判据，全路径深拷贝保留 `anchor`。
  - **Step 3（画布同画布混合渲染）**：`AnchorLayer` / `PreviewCanvas` / `RoiLayer` 实现 `unifiedSelection` 同画布共存、按 `activeBoxSelected` 动态叠放优先级、`ocr_roi` 外层虚框默认隐藏且仅选中/悬停/全局开关时淡显、空区域单层逐帧白框，并补齐 `ensureUniqueAnchorIds` 与悬停实例绑定。
  - **Step 4（统一顶栏与列表控件）**：新建 `UnifiedRegionBar.tsx` / `.module.css` / `.test.tsx`（`分析字幕` / `+ 字幕行` / `+ 区域框` / `显示辅助框`、混合列表 `● 字幕行` / `■ 区域框`、上限 6、非阻塞 `IoU > 0.5` 重叠提示、外部拖动同步防草稿覆盖），并为 `AlignmentPicker` / `SubtitleWrapPicker` / `RoiPresets` 补齐 `disabled` 透传。
  - **Step 5（`App.tsx` 全面接线）**：取消 `selectionMode` 互斥，全面切换 `PreviewCanvas unifiedSelection` + `UnifiedRegionBar`；打通混合区域单批次入队、成本预估、试识别、`preferExistingBoxes` 分析字幕提示、`selectTask` 任务区域恢复（严格 `videoActivationId` + 路径所有权防护）、`playbackFrameEpoch` 探测防快进/往返旧回写、拖动会话实例戳绑定（`攻坚验收` 根治 High-1 并终审通过）。
  - **Step 6（后端跨区域去重排序与分区域 5 项诊断统计）**：
    - `ocr-core`（`srt.rs`、`pipeline.rs`）：新增 `RegionSegmentEntry`、`dedup_and_sort_cross_region`（冲突图连通分量 + Kosaraju 源 SCC 局部仲裁、`anchor > box`、未包装正文 + 双语分侧比较、`u128` 精确 60% 重叠率、排除倒挂区间、纵向从上到下/同行从左到右确定性全序排序）及 `RegionPipelineReport`（单区/多区/取消均保留 5 项诊断）；
    - `src-tauri` + 前端 DTO（`dto.rs`、`runner.rs`、`state.rs`、`ipc/types.ts`）：新增 `RegionPipelineReportDto` 与 `PipelineReportDto.regions` 透传、终态 `task://state` 携带完整 `report`、任务开始/完成按区域 5 项诊断摘要日志（对齐 PGS 与旧续跑 `secondary/manifest.json`、区分总量/计划量文案、异步收尾后复核 `run_id`）。
  - **Step 7（全仓门禁验收）**：Rust **675 passed / 0 failed**（`ocr-core` 469 + `ocr-cli` 15 + `ocr-desktop` 191）+ 前端 **47 test files / 707 passed / 0 failed** = **1,382 passed / 0 failed**；`cargo fmt`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`cargo check --workspace --locked`、`npx tsc --noEmit --incremental false`、`npx vitest run`、`npm run build` 全部通过。详见 `docs/worklog/2026-12-22.md`。

## 2026-12-21 v1.0.14 VAD 后置对齐热修交付（已正式发布）

- **版本同步（`1.0.13` → `1.0.14`）**：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包）、`apps/desktop/src-tauri/tauri.conf.json` 已同步至 `1.0.14`；已提交发版 `chore(release): v1.0.14`（commit `20fafaa`）、打 tag `v1.0.14` 并推送至 `origin/main`。
- **核心提交**：`b22b45c` `fix(vad): 过滤VAD蹭尾蹭头擦边重叠并以共享收口基线保护幸存字幕`。
- **交付状态**：
  - 修复 `v1.0.13` 实测 `第002集.mp4` 中 `id=86`「嗯」（`85000..85500`）已成功抽帧并经 OCR 识别后，因蹭到前句 VAD 段 `33ms` 尾巴被吸扁为 `[85000, 85033]`、随后被 `apply_timeline_rules`（`min_duration_ms=100`）误删的问题；
  - 护栏 1（有效重叠过滤）：在 `srt::align_segments_with_vad` 过滤 `< min(100ms, max(1, orig_dur/3))` 的极短擦边，以及纯蹭前句尾巴/纯蹭后句开头且重叠 `< min(200ms, orig_dur/2)` 的 VAD 段，同时不误伤长句内 300ms 停顿分段与正常短语音吸附；
  - 护栏 2（共享收口基线幸存者不变量）：抽取 `apply_timeline_rules_indexed` 与 `timeline_survivor_mask`，向 `align_segments_with_vad` 传入与最终收口一致的 `video_duration_ms`、`min_duration_ms`、`min_gap_ms`，确保任何不经 VAD 本可存活的字幕（含乱序、零时长 `[OCR_FAILED]` 占位、片尾截断、`min_gap_ms=0` 与 `>0` 场景）都不会因 VAD 吸附而丢失；
  - 新增 9 个针对性边界与端到端回归单测（`ocr-core` 测试增至 454 项）；
  - 编码 + 一审打回（High-1 / Medium-1 / Medium-2）+ 二审核销通过，实机排查与审查详情见 `docs/worklog/2026-12-21.md` 第八节。
- **自动化基线**：全仓 **1,269 passed / 0 failed**——Rust **649 passed / 0 failed**（`ocr-core` 454 + `ocr-cli` 15 + `ocr-desktop` 180）+ 前端 **46 test files / 620 passed / 0 failed**；`cargo fmt`、`cargo clippy --workspace --all-targets -- -D warnings`、`npx tsc --noEmit`、`npm run build`、`cargo check --workspace --locked` 全绿。
- **更新日志与工作日志**：`CHANGELOG.md` 新增 `## [v1.0.14] - 2026-12-21`；详见 `docs/worklog/2026-12-21.md` 第八节。

## 2026-12-21 v1.0.13 四项交付完成（待正式发版）

- **版本同步（`1.0.12` → `1.0.13`）**：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包）、`apps/desktop/src-tauri/tauri.conf.json` 已同步至 `1.0.13`，待提交 `chore(release): v1.0.13` 并打 tag。
- **核心提交**：
  - `5ea57e5` `docs(plans): 定稿 v1.0.13 视觉先行与 VAD 后置精修及 v1.0.14 混合框选设计方案`；
  - `1ac0cd1` `feat(desktop): 窗口标题栏动态拼接当前版本号`；
  - `8abc8d7` `fix(preview): 修复暂停态拖动进度条时字幕对照叠层混入历史选中字幕 (Bug 2)`；
  - `d68024c` `fix(auto-roi): 修复角落同行孤立单字被预合并水印过滤误杀与锚点水印复核 (Bug 3)`；
  - `719d076` `feat(vad): 视觉先行抽帧、Silero VAD 后置 32ms 时间轴精修与按区域诊断日志 (Bug 1)`。
- **交付状态**：
  - **Bug 1（`719d076`，已完成）**：抽帧/去重改为视觉先行（不再由 VAD 预筛砍掉「哎」「行」等短促低能量人声帧），VAD 收口为纯后置 32ms 精度时间轴精修（仅在 `±500ms` 窗口内存在人声段时吸附并做相邻防交叉保护，永不删除字幕条目）；新增跨平台原子写入的 `vad_segments.json` 缓存（按视频路径/大小/mtime/VAD 参数指纹复用，Windows 使用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` 原子覆盖，`pgs_mode` 与关闭 VAD 时前置跳过不误删缓存），确保续跑/重试同样可精修；新增按区域结构化诊断日志（每区域候选帧数、OCR 批次数、VAD 吸附统计等）。
  - **Bug 2（`8abc8d7`，已完成）**：修复暂停态拖动进度条时历史选中字幕与当前播放时间命中字幕同时叠加显示的重叠问题。
  - **Bug 3（`d68024c`，已完成）**：将单帧白框预合并前的组件拆分为 `primary` 与 `attachable` 并实施单向吸附，解决左上角同行孤立单字（如 `哈 还以为是五花肉呢..` 中的 `哈`）被角落水印过滤误杀的问题，同时保持角落台标水印（如 `小玩剧`）过滤与双语上下行不粘连；并补齐锚点探测链路的水印复核。
  - **窗口标题栏动态版本号（`1ac0cd1`，已完成）**：Tauri 启动阶段根据 `app.package_info().version` 动态设置主窗口标题为 `OCR 字幕提取 v{version}`（本版显示 `OCR 字幕提取 v1.0.13`）。
- **方案文档与清理（`5ea57e5`）**：沉淀 `docs/plans/vad-post-alignment-design.md`（v1.0.13）与 `docs/plans/unified-region-selection-design.md`（v1.0.14 混合框选方案）；移除临时复用说明文档 `docs/mp4-player-reuse-guide.md`。
- **自动化基线**：全仓 **1,260 passed / 0 failed**——Rust **640 passed / 0 failed**（`ocr-core` 445 + `ocr-cli` 15 + `ocr-desktop` 180）+ 前端 **46 test files / 620 passed / 0 failed**；`cargo fmt`、`cargo clippy --workspace --all-targets -- -D warnings`、`npx tsc --noEmit`、`npm run build` 全绿。
- **更新日志与工作日志**：`CHANGELOG.md` 新增 `## [v1.0.13] - 2026-12-21`；详见 `docs/worklog/2026-12-21.md`。

### `v1.0.13` 实机验收清单（待真机执行）

1. **Bug 1 零漏字与 VAD 时间轴**：`第002集.mp4` 默认开启 VAD 下达成 **53/53 零漏字**（重点确认 `#4 00:00:09,433`「哎」与 `#23 00:00:57,833`「飞升」召回），并核对后置 32ms 时间轴精修结果与 `±500ms` 护栏、`vad_segments.json` 续跑复用与按区域诊断日志；
2. **Bug 2 预览不重叠**：右侧选中旧字幕后暂停态拖动进度条到其他时刻，预览字幕对照叠层仅显示当前时间命中字幕，不再出现双条重叠/串台；
3. **Bug 3 角落同行单字与双语/台标水印**：`01.mp4` `32:32` 左上角 `哈 还以为是五花肉呢..` 中的「哈」被白框完整保留，双语上下行不粘连，右下角「小玩剧」等角落台标水印仍正常过滤，锚点探测链路水印复核生效；
4. **窗口标题动态版本号**：桌面端主窗口原生标题栏显示 `OCR 字幕提取 v1.0.13`。

### `v1.0.15` 待办（纯交互与混合区域编排重构）

- 挂载设计文档 `docs/plans/unified-region-selection-design.md`（`5ea57e5`），保持底层识别引擎不变：
  - 取消「字幕行 / 自由框」模式切换，同一画布混合「字幕行 + 区域框」且总数 `<= 6`；
  - 双语 1/2 行自动判断与用户可微调；
  - 跨区域重叠提示、同时间重复去重与冲突仲裁、不同文本确定性排序规则（画面纵向从上到下、同行从左到右）；
  - 按区域成本统计（送云端关键帧/批次、产出条数等）；
  - 外层虚框仅在选中/悬停时显露，保留全局「显示辅助框 / 隐藏检测框」开关；
  - 旧工程区域配置兼容迁移。

## 固定发版与日志收工 SOP（每次开工必读，严禁遗漏）

1. **推送 GitHub 必须连带打客户端安装包（除非用户明确说“只推代码不发版”）**：
   - 普通 `git push origin main` 只会触发 `.github/workflows/ci.yml`（仅跑检查，**不会生成 Windows/macOS 客户端安装包**），用户无法下载测试。
   - 凡是完成功能/修复并经用户同意推送 GitHub 时，**直接查上一个 `v*` tag（`git tag --sort=-v:refname | head -n 5`），默认自动自增修订位一位**（如 `v1.0.8` → `v1.0.9` → `v1.0.10`，无需反问用户版本号），一次性完成以下全部动作：
     1. 同步 5 个版本文件：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包）、`apps/desktop/src-tauri/tauri.conf.json`；
     2. 在 `CHANGELOG.md` 顶部补充 `## [vX.Y.Z] - YYYY-MM-DD`（严格匹配 `.github/workflows/release.yml` 提取正则）；
     3. 同步更新 `PROGRESS.md` 与当日 `docs/worklog/YYYY-MM-DD.md`；
     4. 快速自检（`cargo fmt --all -- --check` + `cargo clippy --workspace --all-targets -- -D warnings` + `cargo check --workspace` + 前端 `npm run build`）并通过审查后，提交 `chore(release): vX.Y.Z`，打 annotated tag `git tag -a vX.Y.Z -m "Release vX.Y.Z"`，并执行 **`git push origin main vX.Y.Z`**，自动触发 `release.yml` 打包全平台客户端安装包并发布至 GitHub Releases。
2. **每日开工与收工日志闭环**：
   - 开工先读 `PROGRESS.md` 与最新一份 `docs/worklog/*.md`；
   - 收工必须记录最新版本号/tag、提交哈希、全仓测试基线、Release 打包状态与下次接手入口，并同步提交推送保持 `main` 干净。

## 2026-12-21 v1.0.12 三项交付完成（待正式发版）

- **版本同步（`1.0.11` → `1.0.12`）**：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包）、`apps/desktop/src-tauri/tauri.conf.json`，待正式发版提交与打 tag。
- **核心提交**：
  - `b4fe6ec` `docs: 补充 2026-12-20 收工复盘与 v1.0.12 规划`；
  - `3c674ef` `refactor(auto-roi): 抽取私有类型别名消除 clippy::type_complexity 告警`（`FrameTextBoxes` / `AnchorLinesWithFrameBoxes`）；
  - `c2a9527` `fix(preview): 默认字幕行模式、自由框与逐帧白框严格互斥及顶栏交互减法 (Bug 3)`；
  - `3387ff8` `fix(vad): 默认开启 Silero VAD、调优短叹词召回参数及旧配置一次性迁移 (Bug 1)`。
- **交付状态**：CI Clippy、Bug 1、Bug 3 三项均已完成并通过独立交叉审查与全仓门禁验收（审查闭环修复 Bug 3 补框竞态、Bug 1 前端 `stepMismatch`、Rust EOF 静音尾段、旧默认精确匹配及 CLI 续跑恢复）。
- **自动化基线**：全仓 **1,237 passed / 0 failed**——Rust **618 passed / 0 failed**（`ocr-core` 426 + `ocr-cli` 15 + `ocr-desktop` 177）+ 前端 **46 test files / 619 passed / 0 failed**；`cargo fmt`、`cargo clippy --workspace --all-targets -- -D warnings`、`npx tsc --noEmit`、`npm run build` 全绿。
- **更新日志与工作日志**：`CHANGELOG.md` 新增 `## [v1.0.12] - 2026-12-21`；详见 `docs/worklog/2026-12-21.md`。
- **待办**：真机实片验证（`第002集.mp4` 短叹词召回、Bug 2 水印与代表帧、Bug 3 字幕行与自由框互斥、内置播放器）；远期规划：标题栏动态版本号、软件内自动更新、MCP Server 等。

### `v1.0.12` 真机实测反馈（2026-12-21，按 `v1.0.13` / `v1.0.15` 隔离分期修复）

> 用户 `v1.0.12` 真机实测反馈；修复严格按下方分期隔离推进：`v1.0.13` 只收口算法与 Bug（不动框选模型），`v1.0.15` 只做交互与混合区域编排重构（保持底层识别引擎不变）。

- **设计方案索引**：
  - Bug 1 采用「视觉先行 + Silero VAD 后置 32ms 时间轴精修（±500ms 护栏、不做删除）+ 按区域诊断日志」，详见 [`docs/plans/vad-post-alignment-design.md`](docs/plans/vad-post-alignment-design.md)；
  - 交互与混合区域重构详见 [`docs/plans/unified-region-selection-design.md`](docs/plans/unified-region-selection-design.md)。

1. **Bug 1（P0 · 仍漏 2 条）— 已在 `v1.0.13` 完成修复（`719d076`）**：
   - **完成状态**：已改为视觉先行抽帧 + Silero VAD 后置 32ms 时间轴精修（`±500ms` 护栏、永不删除字幕条目）+ `vad_segments.json` 原子缓存 + 按区域诊断日志，待真机验收 53/53。
   - `v1.0.12` 开启默认 VAD 调优参数后，`第002集.mp4` 识别条数从 **50 → 51**（标准答案 `第002集-正确.srt` 共 **53 条**），`#3 00:00:05,500`「哼」已成功召回，但仍漏 2 处：
     - `#4 00:00:09,433 --> 00:00:10,200`「哎」（截图实证 `00:10` 处红框已准确框住「哎」，但未进入最终 SRT）；
     - `#23 00:00:57,833 --> 00:00:58,600`「飞升」（紧邻 `#22 00:00:56,900` 与 `#24 00:00:58,966`）。
   - **待排查方向**：核实本机配置是否已生效新默认参数；核查该两处音频在 Silero VAD 中的概率分布；评估是否需要在 VAD 窗口外引入低频视觉保底扫描（避免轻声/气音/无声字幕因纯音频门控硬跳帧而漏检）。
2. **Bug 2（P1 · 预览「字幕对照」暂停态双条重叠）— 已在 `v1.0.13` 完成修复（`8abc8d7`）**：
   - **完成状态**：暂停态拖动进度条时不再无条件混入历史选中字幕，仅展示当前时间命中字幕。
   - **复现**：右侧识别结果中曾选中某条旧字幕（如 `#6 00:00:21,000`「云玄宸」），之后在暂停态拖动进度条到另一时刻（如 `01:48`「糯糯会把师兄们都带回来的」），预览区黑底「字幕对照」叠层会同时显示两条不同时间的字幕，导致重叠/串台。
   - **已知代码位置**：`apps/desktop/src/App.tsx:1316-1325`（`comparisonCues` 在暂停态无条件将 `proofViewerIndex` 对应字幕 `unshift` 进当前时间命中的字幕列表）。
3. **Bug 3（P0 · 单帧白框漏掉角落同行单字）— 已在 `v1.0.13` 完成修复（`d68024c`）**：
   - **完成状态**：单帧白框预合并组件拆分为 `primary` 与 `attachable` 并实施单向吸附，保留左上角同行孤立单字「哈」，同时保持台标水印过滤与双语上下行不粘连，并补齐锚点探测链路水印复核。
   - **现象**：单帧逐帧探测时，`01.mp4` `32:32` 左上角同行文字 `哈 还以为是五花肉呢..` 中，被空格分隔的孤立单字「哈」漏出白框（其余同行文字正常出框）。
   - **精准根因**：
     - `crates/ocr-core/src/auto_roi.rs:651-656` 的 `is_regular_corner_watermark`（四角判据 `(cx < 0.22 || cx > 0.78) && (cy < 0.18 || cy > 0.82)` 且 `w < 0.12 && h <= 0.065`）与 `:1171-1181` 的 `filtered_single_frame_boxes` 在 `merge_same_line_boxes` 之前逐框执行，导致左上角带空格分隔的孤立单字框被先误判为角落水印删除，后续同行合并无法再把它拼回行框；
     - 叠加 `is_edge_noise`（`:667-669`）的 `w < 0.015`（1920 宽下 `< 28.8px`）预过滤，以及 `crates/ocr-core/src/text_detector.rs:176-182` 中 `detect_high_res` 的小字面积门槛（`thresh: 0.20` / `min_area: 6.0` / `min_side: 2.0`），孤立单字在检测/过滤早期更易被丢弃。
   - **修复思路**：
     - 对存在同行兼容近邻的碎片框豁免角落水印与窄宽度预过滤（复用 `merge_same_line_boxes` 的同行兼容判据：高度比 `>= 0.45`、中心纵向差 `<= 0.55 * max_h`、水平间距 `<= 3.2 * max_h`），先做同行合并，再对合并后的行框做水印判断；
     - 适当放宽单字宽度下限，保证 1920 宽下孤立单字（如「哈」）可进入同行合并；
     - 保持右下角孤立水印「小玩剧」过滤不回归（无同行兼容近邻仍按角落水印拦截），并补回归单测覆盖「左上角同行单字保留」「右下角孤立水印过滤」「孤立噪点仍拦截」。
4. **产品交互待重构（框选逻辑与多行/屏幕注释场景割裂）**：
   - 实片（如韩剧 `01.mp4` `32:32`）出现**左上角 3 行手机短信翻译**等低频多行屏幕注释时：
     - 默认「字幕行（工字锚点）」是按“全片高频单行字幕”设计的：全片自动分析不会自动捕获偶发角落注释；即便用户手动放一个工字锚点拉高去包住 3 行字，当前帧探测也不会把 3 行当作单个锚点行自动出框；
     - 自由框模式虽可一次框住多行区域，但与默认工字锚点模式完全割裂，用户对“何时用工字锚点、何时切自由框、最多 6 个框/行分别管什么”容易混淆。
   - **重构方向**：按 `v1.0.15` 统一区域/字幕行心智模型，详见 [`docs/plans/unified-region-selection-design.md`](docs/plans/unified-region-selection-design.md)。
5. **窗口标题栏动态版本号 — 已在 `v1.0.13` 完成（`1ac0cd1`）**：
   - Tauri 启动阶段根据 `app.package_info().version` 动态设置主窗口标题为 `OCR 字幕提取 v{version}`（本版显示 `OCR 字幕提取 v1.0.13`）。

#### 隔离分期路线

- **`v1.0.13`（纯算法与 Bug 收口，不动框选模型）— 已完成（待真机验收）**：
  - Bug 1（`719d076`）：按 [`docs/plans/vad-post-alignment-design.md`](docs/plans/vad-post-alignment-design.md) 落地视觉先行 + Silero VAD 后置 32ms 时间轴精修（含 ±500ms 护栏、不做删除），并补齐 `vad_segments.json` 原子缓存与按区域诊断日志；
  - Bug 2（`8abc8d7`）：修复预览「字幕对照」暂停态双条重叠（当前时间未命中的旧选中字幕不得无条件叠加）；
  - Bug 3（`d68024c`）：修复单帧白框角落同行单字误杀（`primary` / `attachable` 拆分与单向吸附，保留角落同行单字并保持水印过滤与双语不粘连）；
  - 窗口标题栏动态版本号（`1ac0cd1`）；方案文档与清理（`5ea57e5`）；
  - 验收：完成 **3~5 个多片源召回/精度对照验收**（含 `第002集.mp4` 标准答案 53/53 零漏字对照、`01.mp4` 角落同行注释单帧白框等），记录各片源召回率/精度与按区域诊断数据（实机验收清单见顶部 `v1.0.13` 章节）。
- **`v1.0.15`（纯交互与混合区域编排重构，保持底层识别引擎不变）**：
  - 挂载设计文档 [`docs/plans/unified-region-selection-design.md`](docs/plans/unified-region-selection-design.md)，实施：
    - 取消「字幕行 / 自由框」模式切换，同一画布混合「字幕行 + 区域框」且总数 `<= 6`；
    - 双语 1/2 行自动判断与用户可微调；
    - 跨区域重叠提示、同时间重复去重与冲突仲裁、不同文本确定性排序规则（画面纵向从上到下、同行从左到右）；
    - 按区域成本统计（送云端关键帧/批次、产出条数等）；
    - 外层虚框仅在选中/悬停时显露，保留全局「显示辅助框 / 隐藏检测框」开关；
    - 旧工程区域配置兼容迁移。
  - 约束：不改 `process_anchor` / `process_free` 底层识别逻辑，保证与 `v1.0.13` 基线可独立对照回归与回滚。

## 2026-12-20 v1.0.11 正式发布

- **版本同步（`1.0.10` → `1.0.11`）**：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员 `ocr-core` / `ocr-cli` / `ocr-desktop`，未升级第三方依赖）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包及 `packages[""]` 中 `ocr-desktop`）、`apps/desktop/src-tauri/tauri.conf.json`。
- **核心修复提交**：`cafecf3` `fix(auto-roi): 修复全片自动框选水印误检、支持代表帧跳转与逐帧紧贴白框 (Bug 2)`：
  - 后端全片/单帧/锚点探测统一前置过滤常规角落水印（如右下角「小玩剧」）与孤立顶部极薄贴边台标（不误伤多碎片或居中顶部字幕）；新增底部角落水平聚类分离与居中主字幕带有效包络防拉偏；
  - 新增同源单帧紧贴行框输出 `SingleFrameDetectionResult`（保持双语紧邻两行独立紧贴白框并与语种过滤一致），并为全片自动框选与锚点分析输出 `representative_time_ms`；
  - 前端「全片自动框选」与「分析字幕行」完成后自动跳转代表帧（不再停留在片头黑屏 `00:00`）；切帧 200ms 防抖实时绘制望言式紧贴当前字幕白色细框（长句宽框、空帧消失、短句缩窄）并补齐「隐藏检测框」双模式开关联动。
- **核心功能提交**：`38b5351` `feat(player): 新增内置音画同步视频播放器、本地Range与FFmpeg流媒体服务及OCR字幕实时对照`：
  - 扩展 `VideoMeta` / `VideoMetaDto` 探测容器 `container` 与默认音轨编码 `audio_codec`；
  - 新增本机回环随机端口 HTTP Range & FFmpeg 流媒体模块（`media_server.rs`，OS 加密随机 token + 64 项注册白名单 + `Direct` 206 按块流式读取 / `Remux` MKV 轻量换壳转 AAC / `Transcode` HEVC 兜底转流 + `RunEvent::Exit` 阻塞等待子进程回收）；
  - 新增 `prepare_video_playback` / `stop_video_playback` IPC 命令（统一 `epoch` 提交边界与结构化 `IpcError` 透传）；
  - 预览画布 `.frame` 原位嵌入 `<video>` 与抽帧图无跳变切换，完整复用框选/白框/OCR 字幕对照层；时间轴补齐播放/暂停、倍速（0.5x–2x）、静音/音量与全局 `Space` 快捷键；播放态彻底隔离抽帧与 200ms 检测防抖，画面与右侧识别结果列表随播放时间实时对照高亮且支持点字幕跳转续播，播放出错自动尝试一次转码兜底。
- **更新日志**：`CHANGELOG.md` 新增 `## [v1.0.11] - 2026-12-20`（匹配 `.github/workflows/release.yml` 自动提取正则 `^##\s+\[v1\.0\.11\](?:\s|$)`）。
- **自动化基线**：Rust **604 passed / 0 failed**（`ocr-cli` 12 + `ocr-core` 422 + `ocr-desktop` 170）+ 前端 **46 个测试文件 610 passed / 0 failed** = **1,214 passed / 0 failed**。
- **发版校验**：版本 JSON（`tauri.conf.json` / `package.json` / `package-lock.json`）均为 `1.0.11`、`CHANGELOG.md` 命中发布工作流提取正则；`cargo check --workspace` 通过；`apps/desktop` `npm run build` 通过。
- **正式发布与已知 CI 待修（下个版本必修）**：已提交 `aed1802` `chore(release): v1.0.11` 并推送 `origin main v1.0.11` 触发 `release.yml` 打包。推送后 `.github/workflows/ci.yml` 的 `Rust (fmt + clippy + tests)` 因 `crates/ocr-core/src/auto_roi.rs:3236` 的 `clippy::type_complexity`（`Result<(BuiltAnchorLines, usize, Vec<(u64, Vec<TextBox>)>)>`，在 `-D warnings` 下报退出码 `101`）失败（不影响 `release.yml` 打包，前端与 macOS/Windows `cross-check` 均已通过）；**已登记下个版本必修复**：抽取类型别名消除该告警，并跑通全仓 `cargo clippy --workspace --all-targets -- -D warnings` 一并清查 `ocr-desktop` / `ocr-cli` 潜在同类告警。
- **下次接手入口**：
  1. **下个版本（`v1.0.12`）P0 必修 Bug 1（根因已实锤，保持 VAD 默认开启、调优参数与短语音处理）**：真机关闭「Silero VAD 人声预筛」后，`第002集.mp4` 识别条数从 **50 → 53**，`#3 00:00:05,500`「哼」与 `#4 00:00:09,500`「哎」全部精准召回（同时验证 `v1.0.10` 局部像素差分修补有效）。**用户明确要求保留 VAD 默认开启以保障时间轴准确性与抗道具杂字能力，不可一刀切关闭**；下版重点调优 Silero VAD 默认参数（下调 `min_speech_duration_ms` 250ms、下调 `threshold` 0.5 / `neg_threshold` 0.15、检查 `speech_pad_ms` 与 `vad.rs` 短语音窗口后处理，并兼顾老配置迁移），既保 VAD 精度又不漏短叹词；
  2. **下个版本（`v1.0.12`）必修 Bug 3 & 交互减法（`v1.0.11` 真机实测，方案已拍板）**：消除自由框下大蓝框套小白框的“双框选”，整体向望言极简体验看齐——默认切为「字幕行（工字锚点）」模式（平时画面仅展示单层紧贴文字白框，点「分析字幕行 / 添加字幕行」放极简工字定位线）；精简顶部区域栏，将旧「自由框」及 `底部双语区 / 底部单行 / X Y 宽 高` 收纳至低调的「高级：自由框」兜底入口，且切入自由框时自动隐藏逐帧白框（严格互斥，任何时候画面不出现双框）；
  3. **下个版本（`v1.0.12`）必修 CI Clippy 报错**：修复 `crates/ocr-core/src/auto_roi.rs:3236` `clippy::type_complexity`，并全仓通过 `cargo fmt --all -- --check` + `cargo clippy --workspace --all-targets -- -D warnings`；
  4. 后续版本规划：标题栏动态版本号、软件内自动更新（`tauri-plugin-updater`）、MCP Server、真实视频字幕量化回归基准。
- **工作日志**：详见 `docs/worklog/2026-12-20.md`。

## 2026-12-18 v1.0.10 正式发布

- **版本同步（`1.0.9` → `1.0.10`）**：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员 `ocr-core` / `ocr-cli` / `ocr-desktop`，未升级第三方依赖）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包 `ocr-desktop`）、`apps/desktop/src-tauri/tauri.conf.json`。
- **更新日志**：`CHANGELOG.md` 新增 `## [v1.0.10] - 2026-12-18`（匹配 `.github/workflows/release.yml` 自动提取正则），汇总 Bug 1（OCR 独立单字字幕丢失）修复：`frame_local_pixel_diff` 改为 `64×64`（步长 `32px`）2D 重叠滑窗 + 第 `k` 大顺序统计量；`PREFILTER_UNCONFIRMED_RECHECK_FRAMES` `2 → 1`；Free/Anchor 双模式基于 `pending_boxes` 的帧间局部支撑变化复核；补齐 13 项回归测试（Rust 542 passed）。
- **核心修复提交**：`649c7ad` `fix(ocr): 修复 1080p 宽 ROI 下像素预筛稀释与空白复检导致孤立单字丢失 (Bug 1)`。
- **自动化基线**：Rust **542 passed / 0 failed** + 前端 **552 passed / 0 failed** = **1,094 passed / 0 failed**。
- **发版校验**：版本 JSON（`tauri.conf.json` / `package.json` / `package-lock.json`）均为 `1.0.10`、`CHANGELOG.md` 命中发布工作流提取正则；`CARGO_TARGET_DIR=/home/wxkk/.cache/ocr-cargo-target cargo check --workspace` 通过；`apps/desktop` `npm run build` 通过。
- **正式发布**：提交 `chore(release): v1.0.10` 并打 annotated tag `v1.0.10` 推送至 `origin`，触发 GitHub Actions `release.yml` 自动打包 Windows `.exe`/`.msi`/绿色便携 `.zip`、macOS Apple Silicon/Intel `.dmg` 及全平台 CLI 发布至 GitHub Releases。
- **工作日志**：详见 `docs/worklog/2026-12-18.md`。

## 2026-12-18 v1.0.9 正式发布

- **版本同步（`1.0.8` → `1.0.9`）**：`Cargo.toml`、`Cargo.lock`（仅 workspace 成员 `ocr-core` / `ocr-cli` / `ocr-desktop`，未升级第三方依赖）、`apps/desktop/package.json`、`apps/desktop/package-lock.json`（仅根包 `ocr-desktop`）、`apps/desktop/src-tauri/tauri.conf.json`。
- **更新日志**：`CHANGELOG.md` 新增 `## [v1.0.9] - 2026-12-18`（匹配 `.github/workflows/release.yml` 自动提取正则），汇总 PGS 零成本直出（Phase 1）、Silero VAD 语音引导与工字锚点交互（Phase 2）、字幕引擎 v2 精准时间轴与两级双轨去重（Phase 3）、自然场景/道具文字拒识强化与绑定语种输出后过滤（防线 2/3）。
- **发版校验**：版本 JSON（`tauri.conf.json` / `package.json` / `package-lock.json`）均为 `1.0.9`、`CHANGELOG.md` 命中发布工作流提取正则；`CARGO_TARGET_DIR=/home/wxkk/.cache/ocr-cargo-target cargo check --workspace` 通过；`apps/desktop` `npm run build` 通过。
- **正式发布**：已提交 `a203e33` `chore(release): v1.0.9`，标签 `v1.0.9` 已推送至 `origin`；已触发 GitHub Actions `release.yml` 自动打包 Windows `.exe`/`.msi`/绿色便携 `.zip`、macOS Apple Silicon/Intel `.dmg` 及全平台 CLI 并发布至 GitHub Releases。
- **工作日志**：详见 `docs/worklog/2026-12-18.md`。

## 2026-12-18 16:07 近期优先：v1.0.9 真机实测待排查 Bug 清单（下次接手入口）

> 用户 `v1.0.9` 真机实测反馈；详细复现与排查切入点见 `docs/worklog/2026-12-18.md` 末尾「16:07 补充」「17:17 补充」。

> **Bug 2（片头「全片自动框选」结果异常 & 拖动进度条框选不随画面变化）已在 `v1.0.11` 修复（提交 `cafecf3`），待真机验证。**

1. **Bug 1（`v1.0.9` → `v1.0.10` 修复像素预筛 → **`v1.0.11` 真机实测 100% 实锤真根因：Silero VAD 默认硬过滤误杀** → **已在 `v1.0.12` 完成修复（`3387ff8`），待真机验证**）：OCR 丢失孤立单字字幕（「哼」「哎」）**
   - 状态：**已在 `v1.0.12` 完成修复（`3387ff8`）并通过独立交叉审查与全仓门禁，待真机实片验证**。修复摘要：全链路默认开启 Silero VAD，默认参数调优为 `threshold=0.35` / `hysteresis=0.12`（退出阈值 `0.23`）/ `min_speech_ms=64` / `min_silence_ms=100` / `pad_ms=100`，EOF 排除低概率尾段防 32ms 孤立脉冲；CLI 新增互斥 `--no-vad` 且续跑恢复 `manifest.vad_enabled`；桌面端 `vad_defaults_version = 1` 精确匹配旧 5 项工厂默认一次性迁移，不覆写自定义参数；设置页输入框 `step="any"`。
   - `v1.0.11` 对比实锤证据（样本 `第002集.mp4`，`1920×1080`，`01:53`，自由框 `框1`=`X=230, Y=940, W=1459, H=127`）：
     - **开启默认 Silero VAD（`threshold=0.5`, `min_speech_duration_ms=250`）**：结果 **50 条**，`#2` `00:00:04,000`「你也没问」直接跳至 `#3` `00:00:19,000`「先找你大师兄」，`00:05`「哼」与 `00:09`「哎」及另 1 条共 3 条字幕被整段跳过（尽管预览 DBNet 白框已清晰框住「哼」「哎」）；
     - **关闭 Silero VAD 后重跑同一视频**：结果增至 **53 条**，`#3 00:00:05,500`「哼」与 `#4 00:00:09,500`「哎」全部精准召回！同时验证了 `v1.0.10`（`649c7ad`）的局部像素差分修复本身是有效的。
   - **已确认根因**：Silero VAD 默认参数过于严苛（`threshold = 0.5`、`min_speech_duration_ms = 250`），发声时间短于 250ms 或偏轻声/气声的孤立叹词（「哼」「哎」）被 VAD 判定为非语音段跳过，未能进入后续 OCR 链路。
   - **`v1.0.12` 根治方案（用户明确要求：保留 VAD 默认开启，通过参数与算法调优解决，严禁一刀切关闭）**：
     1. **保持 Silero VAD 默认开启**（保留时间轴贴合人声与过滤安静场景道具杂字的核心优势）；
     2. **深度排查 `vad.rs` 后处理并科学调优默认参数**：重点核查 `min_speech_duration_ms`（当前 `250ms` 极易误杀 80–200ms 短叹词）、`threshold`（当前 `0.5` 对气声/轻声偏严）、`neg_threshold` 与 `speech_pad_ms`（前后留白）以及 `pipeline.rs` 语音窗口保护逻辑，必要时同步处理老用户持久化配置文件中的旧默认参数更新；
     3. 补充短促气声/短时长语音段的针对性单元测试，确保短叹词稳定召回且不引入多余噪音误检。
   - 切入点：`crates/ocr-core/src/{vad.rs,config.rs,pipeline.rs}`、`crates/ocr-cli/src/cli.rs`、`apps/desktop/src-tauri/src/{config_store.rs,dto.rs}`、`apps/desktop/src/{lib/settings.ts,store/useSettings.ts,components/settings/AdvancedSection.tsx}`。
2. **Bug 2（v1.0.9 → 已在 `v1.0.11` 修复，提交 `cafecf3`，待真机验证）：片头执行「全片自动框选」结果异常，且拖动进度条后框选不随画面变化更新**
   - 状态：**已在 `v1.0.11` 修复（`cafecf3`），待真机验证**。修复摘要：后端统一前置过滤角落水印与孤立顶部极薄贴边台标、底部角落水平聚类分离与居中主字幕带有效包络防拉偏；新增同源单帧紧贴行框输出 `SingleFrameDetectionResult` 与 `representative_time_ms`；前端自动框选/分析字幕行后自动跳转代表帧、切帧 200ms 防抖实时绘制紧贴白框并联动「隐藏检测框」开关。
   - 样本 `01.mp4`（`1920×1080`，`1:10:54`，中韩双语硬字幕 + 右下角「小玩剧」水印）；片头黑屏 `00:00` 点击「全片自动框选」（自由框模式）后预览未跳转代表帧，生成 `框1`=`X=230, Y=929, W=1690, H=150`（贴右边界、左右不对称、框入水印）且顶部左上角多出细长 `框2`；拖进度条至 `06:16` 后框选坐标与数量完全不变。
   - 排查切入点：`crates/ocr-core/src/{auto_roi.rs,text_detector.rs}`（全片采样点选择、水印并入致宽度偏右贴边、片头/左上角误检 `框2`）、`apps/desktop/src/App.tsx` 与 `apps/desktop/src/components/preview/{RegionSettingsBar.tsx,PreviewCanvas.tsx,Timeline.tsx}`（自动框选后跳转代表帧、拖动进度条时框选交互预期与刷新机制）。
3. **Bug 3（`v1.0.11` 真机实测，方案已拍板 → **已在 `v1.0.12` 完成修复（`c2a9527`），待真机验证**）：自由框模式下画面出现“双框选”（大蓝框套小白框）且顶部区域栏过重**
   - 状态：**已在 `v1.0.12` 完成修复（`c2a9527`）并通过独立交叉审查与全仓门禁，待真机实片验证**。修复摘要：默认选择模式改为「字幕行（工字锚点）」单层紧贴白框；顶部栏移除平铺两段式切换，自由框与预设/像素坐标收纳进「高级：自由框」兜底入口并提供「返回字幕行」一键返回，移除自由框下不再适用的「隐藏检测框」开关；渲染层、后台逐帧探测防抖与「+ 补框当前帧」全路径严格互斥，修复补框竞态且不污染隐藏检测框偏好。
   - 复现现象：测试视频 `第002集.mp4`（`1920×1080`，`01:48 / 01:53`），处于默认「自由框」模式且「隐藏检测框」未勾选时，画面底部同时渲染外层蓝色全片 ROI 框（`框1`：`X=230, Y=940, W=1459, H=127`，带半透明高亮与 8 个控制点）和内层紧贴文字「糯糯会把师兄们都带回来的」的白色逐帧检测框，视觉上形成“大框套小框”的双重框选；且顶部同时堆砌两套模式控件，相比望言 OCR 极简交互过重。
   - 根因：历史兼容导致默认模式仍停留在旧「自由框」，与 `v1.0.11`（`cafecf3`）新增默认开启的逐帧紧贴白框直接叠加渲染。
   - **已拍板改造方案（方案 1：默认极简向望言看齐 + 自由框折叠兜底 + 永不同时双框）**：
     1. **默认模式改为「字幕行（工字锚点）」**：打开视频与拖动进度条时画面干净，**仅显示单层紧贴文字的白色检测框**（无大蓝框）；点击「分析字幕行 / 添加字幕行」后仅呈现极简工字定位线；
     2. **精简顶部区域控制栏**：主界面只保留核心高频操作（`分析字幕行`、`添加字幕行`、`隐藏检测框` 等），把 `自由框` 模式及 `底部双语区 / 底部单行 / X Y 宽 高` 收进低调的「高级：自由框」折叠兜底入口（供极端异形画面使用）；
     3. **严格单框互斥**：切换进入「高级：自由框」手动调框时，自动隐藏逐帧白色检测框（两者互斥，保证任何状态下画面都不会出现“双框套娃”）。
   - 切入点：`apps/desktop/src/store/useProject.ts`（默认模式与视频切换初始化）、`apps/desktop/src/components/preview/{RegionSettingsBar.tsx,RegionSettingsBar.module.css,PreviewCanvas.tsx,PreviewCanvas.module.css}` 与 `apps/desktop/src/App.tsx`。

## 2026-12-18 收工交接（Phase 2 收尾 + Phase 3 全量 + 防线 2/3 完成）

### 一、今日已完成并提交推送（`8a5c495..dc56e32` 共 16 个提交全部已同步远端，含今日 11 个代码提交）

| 阶段 | Commit | 内容 |
| :--- | :--- | :--- |
| **Phase 2-C3b-2** | `b1e3059` | `apps/desktop/src/{App.tsx,App.test.tsx}` 完成工字锚点全链路接线与边界防御（收口 H1–H4） |
| **Phase 3-A1** | `7628f30` | `crates/ocr-core/src/{types.rs,config.rs,dedup.rs}` 新增 `EndTimeMode`、`pixel_diff_thresh=25`、`min_duration_ms=100`、`min_gap_ms=1`、`anchor_expand_x/y`、`fps` 扩展至 `1..=10`、`SubtitleRegionConfig.anchor`、`Manifest` Phase 3 字段、一级像素差分 `frame_local_pixel_diff`、`union_roi`、`f64` 精度子框裁切 |
| **Phase 3-A2** | `c78536e` | `crates/ocr-core/src/{pipeline.rs,dedup.rs,vad.rs,ffmpeg.rs}` 接入任务前共享 Silero VAD 预筛（500ms 保护、无音轨/报错优雅降级、可取消 `detect_speech_in_video_with_cancel` 与 FFmpeg 进程回收）、锚点两级双轨去重（`dedup_roi` 外扩 + `ocr_roi` 跨帧最大包络、像素↔文本恢复、慢渐入重检与跨 VAD 窗口重置） |
| **Phase 3-B1a** | `5fe5598` | `crates/ocr-core/src/{srt.rs,pipeline.rs}` 实现单轨道精细时间轴规则 `srt::apply_timeline_rules`（逆序扫描防误裁、保护 `[OCR_FAILED]`、按轨独立执行不互裁、PGS 豁免） |
| **Phase 3-B1b** | `e10c471` | `crates/ocr-core/src/ffmpeg.rs` + `crates/ocr-core/tests/ffmpeg_media.rs` 实现 `FrameReader` 基于 `showinfo` + `-fps_mode passthrough` 的真实帧 PTS 校准与 `-itsoffset`/VFR 真实 FFmpeg 集成测试 |
| **Phase 3-B2a** | `4fe8c00` | `apps/desktop/src-tauri/src/{dto.rs,runner.rs,config_store.rs,commands.rs,state.rs}` 打通 Phase 3 参数、`VadConfig` 与 `RegionAnchorLineDto` 透传、校验与重启续跑原子快照 `task_run_settings.json` |
| **Phase 3-B2b** | `b00c3e4` | `crates/ocr-cli/src/{cli.rs,main.rs}` + `crates/ocr-core/src/pipeline.rs` 对齐 Phase 3 & VAD 全量 CLI 参数、自由框一级像素差分预筛及续跑 `min_duration_ms` 恢复 |
| **Phase 3-B3a** | `582d93d` | `apps/desktop/src/{ipc/types.ts,store/useSettings.ts,lib/settings.ts}` 对齐前端请求/Store 类型、VAD 深合并与 `Math.fround()` Rust `f32` 精度一致校验 |
| **Phase 3-B3b** | `11df5a5` | `apps/desktop/src/components/settings/{RunSection.tsx,AdvancedSection.tsx,settings.module.css}` 设置页全量对齐 `1/2/3/5/10 fps` + 小数自定义帧率、草稿态防误存、时间轴规则、外扩比例与 VAD 开关及 5 项参数 |
| **Phase 3-B3c** | `0375130` | `apps/desktop/src/{App.tsx,App.test.tsx,store/useProject.ts}` 统一按视频独立 `buildEnqueuePlan`、探测去重键与快照校验、VAD 草稿回退、合法微高锚点 `RUST_ROI_MAX_END` 保护 |
| **防线 2/3** | `6d7a807` | `crates/ocr-core/src/{prompt.rs,lang_classifier.rs,pipeline.rs}` 补齐用户侧自然场景/道具文字拒识强化与绑定语种输出后过滤（三态显式锚点、原始 ASCII BCP-47 校验、Unicode 17.0 完整 `P` 标点表 856 码点 / 199 区间、独立失败占位段与双槽独立过滤、PGS 豁免） |

### 二、最新全仓自动化验收结果（2026-12-18）
- **Rust 工作区**（`CARGO_TARGET_DIR=/home/wxkk/.cache/ocr-cargo-target`）：
  - `cargo fmt --all -- --check`：通过；
  - `cargo clippy --workspace --all-targets -- -D warnings`：通过（0 警告）；
  - `cargo test --workspace`：**529 passed / 0 failed / 0 ignored**（`ocr-core` 375 lib + 11 `ffmpeg_media` + 5 `pipeline_e2e`；`ocr-cli` 10 lib + 2 `cli_e2e`；`ocr-desktop` 126 lib）。
- **前端桌面端（`apps/desktop`）**：
  - `npx tsc --noEmit`：通过；
  - `npx vitest run`：**45 test files / 552 passed, 0 failed**；
  - `npm run build`：通过（`vite build` 正常产出）。
- **全仓自动化测试合计**：**1,081 passed / 0 failed**。

### 三、下一步待办
1. **真机实片端到端验收**：中韩双语、纯中文、PGS 蓝光、VFR、无音轨、自然场景文字（如衣服印花/招牌干扰）实测。
2. **远端同步**：已完成（`8a5c495..dc56e32` 共 16 个提交全部推送至 `origin/main`；GitHub 远端重定向至 `https://github.com/jialin4567/ocr-subtitle-extractor.git`，本地 `origin` URL 按需更新）。
- **工作日志**：详见 `docs/worklog/2026-12-18.md`。

---

## 2026-12-17 17:02 收工交接（字幕引擎 v2 升级 Phase 1 + Phase 2）

### 一、今日已推送至 `origin/main`（上午基线）
- `7ce7a11`：`fix(ocr): 强化 VLM 拼图视觉分隔、默认批大小调为 8 并新增单层防串行复核`
- `8a5c495`：`docs: 更新 2026-12-17 工作日志与 VLM 防串行修复进度`（已推送至 `origin/main`）

### 二、今日已完成并本地提交（6 commits ahead of `origin/main`，均已通过交叉审查；后续已随 2026-12-18 `8a5c495..dc56e32` 全部推送至 `origin/main`）
1. **Phase 1（`a965b01`）**：`feat(vad): 集成 Silero VAD v6.3 ONNX 引擎与音视频对齐流式音频管道`
   - 内嵌官方 MIT `silero_vad_16k_op15.onnx`（v6.3，1,250,932 B，SHA256 已登记 `SHA256SUMS` 与 `README.md`）。
   - 新增 `crates/ocr-core/src/vad.rs`（`SileroVadModel::global()`、`VadConfig`、`SpeechSegment`、流式推理与后处理、语音段采样 `sample_timestamps_in_speech`、`detect_speech_in_video`）。
   - 更新 `ffmpeg.rs`（两级 `aresample` 音视频首帧 PTS 精确对齐，48kHz 与非零起点实测 0.000s 误差）与 `config.rs`（`RunConfig.vad`）；`tests/ffmpeg_media.rs` 10/10 全绿。
2. **Phase 2-A + 2-B（`c311748`）**：`feat(ocr): 修复 DBNet 有效区映射、新增工字锚点探测与 VAD 引导字幕行分析`
   - `text_detector.rs`：修复 letterbox 有效区整数边界 `V` 与浮点归一化分母 `L` 混淆。
   - `prompt.rs`：新增第 5 条拒识衣服印花/标牌/书页等自然场景文字规则，保留真实特效字幕。
   - `types.rs` / `auto_roi.rs`：新增工字锚点模型 `SubtitleAnchorLine`、左右连通域探测与**双轨防截断**（去重用紧凑 `dedup_roi`、喂给 VLM 用防截断安全宽带 `ocr_roi`）、VAD 引导独立字幕行分析与双语分行。
   - 全仓 Rust 验证通过：`cargo fmt` / `clippy -D warnings` 0 警告 / `cargo test --workspace` **438 passed / 0 failed**。
3. **Phase 2-C1（`b616790`）**：`feat(desktop): 新增 Tauri 工字锚点分析与单帧实时探测命令`（`analyze_subtitle_anchors`、`probe_frame_anchors`，`ocr-desktop` 117/117 通过）。
4. **Phase 2-C2（`b9c6478`）**：`feat(desktop): 对接前端工字锚点 IPC 与按视频隔离的锚点状态管理`（`anchorLinesByVideo`、代次保护 `expectedGeneration`，前端 450/450 通过）。
5. **Phase 2-C3a（`02a8262`）**：`feat(desktop): 新增可拖拽彩色工字锚点画布层 AnchorLayer 与实时探测框预览`（彩色工字手柄 + 实线 `dedup_roi` + 虚线 `ocr_roi`，经 `code-test` 加固与终审放行，前端 476/476 通过）。
6. **Phase 2-C3b-1（`e52970b`）**：`feat(desktop): 新增字幕行控制栏 AnchorControlsBar 与框选模式切换`（`X/Y/高度` 像素微调、语种选择、模式切换，前端 489/489 通过）。

### 三、当前断点（Phase 2 最后一步 `Phase 2-C3b-2`，工作区未提交）
- **改动文件**：`apps/desktop/src/App.tsx`、`apps/desktop/src/App.test.tsx`（全链路接线 + 一审 H1–H4 修复完成，当前前端 `tsc` 0 错误、`vitest` **45 文件 504/504 通过**、`npm run build` 通过）。
- **二审结论（`opencode/acp/gpt-6.2-sol`，`mcp:542e9dab-dcaf-464f-9409-7be836868c28`）**：不通过，路由建议「**可继续细化指导由 `code-exec` 二次收敛**」，剩余 4 项更深层边界收敛点（L1/L2 已核销）：
  1. **High · H1**：同一次 React 批量更新内同步 `A→B→A` 时 `[video?.path]` effect 不会触发，需在 store `selectVideo` 变更时同步失效请求序号；且成功/空结果 Toast 需按规范化后的 `sanitized.length` 判断。
  2. **Medium · H2**：`handleProbeFrameAnchors` 的 `catch` 分支需补充校验 `anchorProbeGeneration`（切帧/改锚点推进代次后，旧手动探测在新防抖发出前失败不得弹错 Toast），并补齐松手同态去重 + 手动强制重测用例。
  3. **Medium · H3**：`handleAnalyzeAnchors` 异步返回时需读取最新 `selectionMode`，若用户已切回自由框并修改自定义 ROI，仅更新锚点数据不得覆盖自由框；空锚点时 `startHint` 改为引导分析或添加字幕行。
  4. **High · H4**：`anchorLinesToRegions` 补高分支禁止用 `y1 - y0` 浮点减法回算高度（`cy=0.2, height=0.01` 时 `0.21 - 0.19 = 0.01999999999999999 < MIN_ROI` 会被 `hasRoi` 过滤），需直接确定最终 `h >= MIN_ROI` 再按高度约束起点 `y`。

### 四、明日优先待办清单（按顺序执行）
1. **收口 Phase 2-C3b-2**：将上述二审 4 项边界收敛点派发 `code-exec` 二次收敛（带齐反例单测，全量 `vitest` + `tsc` + `build`）→ 终审核销 → 本地 commit `Phase 2-C3b-2`（至此 Phase 2 彻底结项）。
2. **确认是否推送**：征得用户同意后将 Phase 1 + Phase 2 本地提交统一 `git push`。
3. **启动 Phase 3-A（后端高 FPS 两级去重 + 任务前 VAD 预筛）**：
   - 轻量像素/梯度差预筛（`pixel_diff_thresh` 默认 25）跳过 90%+ 静态帧，变化帧再跑 DBNet + `probe_anchor_line_box`，支撑 5–10fps 高帧率；
   - 去重用紧凑 `dedup_roi`，喂给 VLM 识别用安全宽带 `ocr_roi`（含跨帧时序并集）；
   - `pipeline.rs` 接入可选任务前 Silero VAD 语音段预筛，过滤静音画面道具杂字并提速。
4. **启动 Phase 3-B（时间轴精度规则 + 桌面端设置页对齐）**：
   - `dedup.rs` / `srt.rs` / `ffmpeg.rs` 落地 `min_duration_ms = 100`、`end_time_mode = next_frame`（含 EOF 截断与 VFR PTS 校准）、`min_gap_ms = 1`；
   - 设置页补齐并与后端贯通：检测 FPS、最短时间、结束时间判定、1ms 间隔、VAD 开关与 5 项参数（阈值/迟滞/最短语音/最短静音/段前后留白）、检测框横向/纵向拓展系数、检测像素阈值。
- **工作日志**：详见 `docs/worklog/2026-12-17.md`。

### 最新全仓测试基线（2026-12-17 收工）
- **Rust（`e52970b` 基线）**：`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` **0 警告**；`cargo test --workspace` **438 passed / 0 failed**（含 `ocr-desktop` 117 passed、`ffmpeg_media` 10 passed）。
- **前端（含当前工作区）**：`npx tsc --noEmit` **0 错误**；`npx vitest run` **45 文件 504 passed / 0 failed**；`npm run build` 通过。

---

## 2026-12-17 VLM 拼图防串行修复（上午已完成并推送 `8a5c495`）

### 已完成项
1. **拼图视觉分隔强化**：`stitch.rs` 左右双侧对称 `[NN]` 编号栏 + 6px 黑-黄-黑三层分隔带 + 极窄/零 `label_width` 裁剪防护；默认 `batch_size` 由 `12` 统一调优为 `8`（`config.rs`、`cli.rs`、`dto.rs`、`useSettings.ts` 及对应单测/断言）。
2. **防串行检测与有界复核**：`vlm.rs` 经多轮交叉审查与终审，最终采用「取消规则 B、规则 A 收窄为前部 trim 后含 `\n` 且末格双空、仅原始批允许 1 层有界二分复核、结构性拆分子批禁用复核、子批出错或新增 `FailedRow` 时回滚失败行并无损回退父批、与 `parse_failures` 日志/统计分离」；同步修正 `prompt.rs` 第 6/9 条与语言过滤一致及 `App.test.tsx` 默认 `batch_size = 8` 成本估算断言。
3. **仓库权限修复**：修复 `.git/refs/`、`.git/logs/`、`.git/objects/`、`.git/info/exclude` 及工作区异常权限。
4. **后续立项**：完成「独立字幕行收紧 + 高帧率轻量时间轴 + 可选 Silero VAD」三阶段升级架构摸底与方案立项。
- **工作日志**：详见 `docs/worklog/2026-12-17.md`。

### 最新全仓测试基线（2026-12-17）
- **Rust**：`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` **0 警告**；`cargo test --workspace` **356 passed / 0 failed**。
- **前端**：`tsc --noEmit` **0 错误**；`vitest run` **43 文件 434 passed / 0 failed**；`npm run build` 通过。

## 2026-12-16 v1.0.8 发版与全仓代码审查收口

### 今日已完成交付
1. **极轻量本地行级语种分类与识别模式联动自动框选**：
   - 内嵌 `PP-OCRv6_tiny_rec`（约 4.26 MiB / 4,462,639 bytes，Apache-2.0）与 6,904 字符词表，通过 `tract-onnx` 单符号动态宽度 `[1, 3, 48, W]` 计划与 `OnceLock` 懒加载实现纯 Rust 本地推理。
   - 在「同行合并之后、多行合并之前」完成单行语种判定（`Zh` / `En` / `Foreign` / `Neutral`）及多帧带级投票聚合（`aggregate_band_script`），并与 `settings.run.mode` 全链路联动（「全片自动框选」与「+ 补框当前帧」均生效）：「仅中文」仅框中文行、双语底部字幕跳过下方外文行并过滤纯外文道具/标题；「仅外文」仅框外文行；「自动/双语」全部保留并标注语种。
2. **修复字幕对照文本框宽度受限提前折行**：
   - 修复 `.comparison` 绝对定位缺少 `width: max-content` 及窄框体下对照条宽受框宽限制的问题；新增 `estimateComparisonWidth` 与左右对称安全边距夹紧逻辑，确保长字幕不提前折行且不越出画布。
3. **修复全仓代码审查确认的 27 项高/中/低危问题**：
   - 涵盖设置损坏防覆盖与自动备份（`settings.json.broken-*`）、缓存清理保留导出字幕与二次确认、暂停态删除等待超时防竞态、关闭窗口未保存保护、`Roi::to_pixels` 防 panic、兼容非 `/v1` API Base URL、VLM 400/422 误关 `json_object` 与 HTTP 200 错误体/数组 `content` 解析、`[OCR_FAILED]` 续跑重试、多区域 `slot` 与 `timeout_secs` 校验、`attached_pic` 封面流与异常 FPS 过滤、审阅 `cue_index` 防串台、词典裸符号/代理/20 MiB 上限、ASS/VTT 转义、短密钥脱敏、前端快捷键重入/模态屏蔽、清空队列保留暂停任务、并发导入防覆盖、行内编辑卸载提交、多框与单边费用提示、日志竞态/报错、过滤 `0×0` 占位框、审阅多处匹配提示与 API Key 默认密码框等。

### 最新全仓测试基线（2026-12-16 · v1.0.8）
- **Rust**：`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` **0 警告**；`cargo test --workspace` **342 passed / 0 failed**（`ocr-core` 225 + `ffmpeg_media` 4 + `pipeline_e2e` 5 + `ocr-cli` e2e 2 + `ocr-desktop` lib 106）；发版前 `cargo check --workspace` 一致性校验通过。
- **前端**：`npx tsc --noEmit` 通过；`npx vitest run` **43 个测试文件 / 434 passed**；`npm run build` 全部通过。
- **发版归档**：已同步升级工作区版本号至 `1.0.8`（`Cargo.toml`、`Cargo.lock`、`apps/desktop/package.json`、`apps/desktop/package-lock.json`、`apps/desktop/src-tauri/tauri.conf.json`），整理 `CHANGELOG.md` `## [v1.0.8] - 2026-12-16` 段并打标 `v1.0.8` 推送至 GitHub。
- **工作日志**：详见 `docs/worklog/2026-12-16.md`。

## 2026-12-16 17:00 收工交接

### 今日发版状态
- 已发布并推送 **`v1.0.8`**（`fcb4367`，`origin/main` 与标签 `v1.0.8` 均已推送至 GitHub），涵盖 27 项代码审查 Bug 修复、字幕对照框宽修复、极轻量本地行级语种分类（`PP-OCRv6_tiny_rec` + `tract-onnx`）与识别模式联动自动框选。

### 当前全仓基线
- **Rust**：`cargo fmt` / `cargo clippy --workspace --all-targets -- -D warnings` **0 警告**；`cargo test --workspace` **342 passed / 0 failed**。
- **前端**：`npx tsc --noEmit` 通过；`npx vitest run` **43 个测试文件 / 434 passed**；`npm run build` 通过。
- **模型资产**：`SHA256SUMS`（det / rec / dict）全部 `OK`。

### 明日优先待办清单
1. **实机复测 `v1.0.8`**：重点验证「仅中文」模式自动框选/补框当前帧双语只框中文行与过滤韩文道具、字幕对照大字号框宽、缓存清理二次确认与字幕保留、API Key 密码框与未保存关闭拦截，按实测反馈快速闭环。
2. **下个版本（`v1.0.9`）新增 UI**：主窗口原生标题栏显示当前版本号（`OCR 字幕提取 vX.Y.Z`，Rust 侧通过 `app.package_info().version` 动态拼接）。
3. **下个版本核心能力**：MCP Server 接口、带标准 SRT 标注的真实视频量化回归基准。
4. **下下个版本规划**：内置音画同步视频播放器（已在 `v1.0.11` 完成，提交 `38b5351`）、应用内自动更新（`tauri-plugin-updater` + GitHub Releases `latest.json`）。

### 环境备忘
- NFS4 `.git/objects` 偶发 `000` 权限用 `chmod u+r` 恢复。
- Rust 构建使用 `CARGO_TARGET_DIR=/home/wxkk/.cache/ocr-cargo-target`。

## 2026-12-15 17:30 收工交接

### 今日发版汇总
- 今日连续完成并推送 **4 个版本**：
  - `v1.0.4`（`4c4fdf9`）
  - `v1.0.5`（`8056831`）
  - `v1.0.6`（`4d976a7`）
  - `v1.0.7`（`ea01bfe`）
- 所有版本标签均已推送至 GitHub。
- 已建立根目录 `CHANGELOG.md` 与 `.github/workflows/release.yml` 自动发版说明及历史回填机制（推送 `v*` 标签时自动将对应版本文本填充至 GitHub Release Notes 顶部）。

### 当前全仓基线
- **Rust**：`cargo fmt` 通过；`cargo clippy --workspace --all-targets -- -D warnings` **0 警告**；`cargo test --workspace` **298 passed / 0 failed**。
- **前端**：`npx tsc --noEmit` 通过；`npx vitest run` **42 个测试文件 / 402 passed**；`npm run build` 全部通过。

### 明日优先待办清单
1. **【最高优先 · 用户反馈】修复「仅中文」模式下自动框选仍框出纯外文区域的问题**：
   - **用户反馈现象**：设置勾选「仅中文」后，自动框选（「全片自动框选」与「+ 补框当前帧」）仍会框出中文以外的纯外文区域（如韩文手机短信、韩文病历单、韩文大字标题）。
   - **明日修复方向**：接入极轻量本地语种分类（或轻量本地 rec / 脚本分类），让「全片自动框选」与「+ 补框当前帧」读取 `settings.run.mode`（`仅中文` / `仅外文` / `双语` / `自动识别`）。
   - **落地口径（设置与框选完全对齐）**：`自动识别 / 双语` 保留全部语种；`仅中文` 只保留含中文行、滤掉纯外文行；`仅外文` 只保留外语行、滤掉纯中文行。
   - **关键时机**：在「同行合并之后、多行合并之前」做本地语种判定，这样勾选「仅中文」时，不仅能滤掉画面中的纯韩文标题/病历/手机短信，**连底部中韩双语字幕也能精准只框出中文行、跳过下方韩文行**（进一步节省 VLM Token）。
2. **实机复测 `v1.0.7`**：重点验证 `40:18` 倾斜病历单、`32:31` 倾斜手机屏、`02:56` 集名标题下 PCA 倾角过滤、防雪球巨框、底部主字幕优先与去角标效果。
3. **启动下个版本两大核心能力**：
   - **极轻量本地语种分类**（框选阶段自动标出中文 / 韩语 / 英语，联动设置「仅中文」一键过滤纯外语框，即第 1 条修复方向）；
   - **MCP Server 接口**。
4. **建立量化回归基准**：带标准 SRT 标注的真实视频「字幕事件召回率 + 冗余保留率」量化回归基准。
5. **后续版本规划**：软件内部自动更新（`tauri-plugin-updater` + GitHub Releases `latest.json`，复用内置 HTTP / SOCKS5 代理）。

### 环境备忘
- NFS4 挂载偶发 `.git/objects` 文件权限为 `000`，可用 `chmod u+r` 恢复。
- Rust 构建建议使用本地 `CARGO_TARGET_DIR=/home/wxkk/.cache/ocr-cargo-target`。

## 2026-12-15 v1.0.7 交付（本轮完成）

### 修复
- 在 DBNet 连通域后处理新增 PCA 倾角过滤（剔除倾斜 >11° 的病历单/手机屏等道具文字）与极稀疏大空框填充率过滤。
- 修复「+ 补框当前帧」在满屏道具文字画面下合并出 366px/622px 巨框并挤掉底部主字幕的问题（单帧高度严格限制 ≤ 0.22、按「底部主字幕 → 顶部字幕 → 其余」排序保底 `框1`）。
- 修复「+ 补框当前帧」误框右下角极小水印（如 `小玩剧`）的问题，同时保留左上角宽行歌词/注释。
- 修复设置页「识别模式」切换为「仅中文 / 双语 / 仅外文」时下方说明文字仍写死显示「自动识别」的问题。

### 优化
- 微调高清单帧检测置信度阈值（`box_thresh = 0.42`），进一步减少暗淡纸面表格印刷字误检。

### 最新全仓测试基线（v1.0.7）
- **Rust**：`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 0 警告；`cargo test --workspace` **298 passed / 0 failed**。
- **前端**：`npx tsc --noEmit` 通过；`npx vitest run` **42 个测试文件 / 402 passed**；`npm run build` 通过。
- 工作区无遗留临时验证脚本或临时文件；已提交 `ea01bfe chore(release): v1.0.7` 并推送标签 `v1.0.7` 至 GitHub。

### 下个版本规划（v1.0.7 更新）
- **下个版本**：**MCP Server 接口** + 带标准 SRT 标注的真实视频「**字幕事件召回率 + 冗余保留率**」量化回归基准 + **极轻量本地语种分类**（框选阶段自动标出中文 / 韩语 / 英语，并联动「仅中文」模式一键过滤纯外语框）。
- **下下个版本**：**软件内部自动更新**（Tauri 2 `tauri-plugin-updater` + GitHub Releases `latest.json` 签名校验，复用内置 HTTP / SOCKS5 代理）。

## 2026-12-15 v1.0.6 交付（历史记录）

### 修复
- 修复 `text_detector` 整帧 letterbox 有效区域换算错误，消除纵向坐标压缩偏移。
- 修复全片自动框选底部主字幕因同行多碎片中位数统计导致框体过窄截断长句的问题：新增帧内同行碎片合并与 P10/P90 外包络居中展宽。
- 修复全片自动框选画面正中央误框出低频杂框，以及顶部左上角歌词/注释与右上角标混聚导致左端被截断的问题。
- 修复「补框当前帧」在细手写体 / 贴左歌词上漏检的问题：单帧升级为 960×544 高清检测 + 召回优先阈值 + 移除角落台标误删。
- 修复初始空白状态点「补框当前帧」或「+ 添加框」时残留 `0×0` 幽灵 `框1` 且禁用开始提取的问题。
- 修复区域工具栏「重置」按钮无法一键清空全部多框区的问题。

### 优化
- 按钮文案升级为自解释的「全片自动框选」与「+ 补框当前帧」并补充悬停说明；单帧非居中框右侧边距收紧至约 1 字符宽。

### 最新全仓测试基线（v1.0.6）
- **Rust**：`cargo test --workspace` **295 passed / 0 failed**。
- **前端**：`npm test` **42 个测试文件 / 401 passed**。

## 2026-12-15 v1.0.5 交付（历史记录）

### 1. 1～6 框完整多框管理与「框选当前帧」
- 支持最多 6 个字幕框的统一管理：6 色固定槽位、添加（占用最小空闲槽位）/删除（不重排、槽位可复用）/选中切换，每框独立维护 ROI、对齐方式与字幕首尾包装；预览画布多框叠加渲染、点选切换与拖拽/缩放微调。
- 区域设置栏新增「框选当前帧」：后端 `detect_frame_rois` 抽取当前时间点单帧并做文本检测，前端自动追加新框，跳过与现有框重叠度 > 0.6 的候选，满 6 框停止；无新增/未检测到时给出明确提示。

### 2. 自动框选双语 / 多行合并与左上角歌词注释识别
- 新增相邻字幕带合并（`merge_adjacent_bands`）：合并竖直紧贴、总高度 ≤ 0.28 且水平重叠/左对齐/同为居中的字幕带，支持底部中韩双语两行与左上角多行歌词/注释合并为一个干净整框，并处理左右交错相邻行。
- 抽样帧充足（≥ 8）时放宽低频字幕带阈值至 8%（`MIN_BAND_OCCURRENCE_RATIO_SAMPLED`），保留只占全片约 8%～15% 的歌词/注释；改进四角窄小台标/水印过滤，不再误杀左上角宽行歌词；偏左/偏右字幕带按实际检测边界贴合，居中字幕带保留对称安全外扩。
- 默认参数优化：`initial_samples` 16 → 24，`trim_edge_ratio` 0.08 → 0.02；新增单帧检测带入口 `detect_single_frame_bands` 与对应单测。

### 3. 试识别当前帧支持全部多框分组展示
- 后端 `preview_ocr_frame` 支持传入 `regions`：按槽位排序逐框裁剪+试识别，返回 `region_results`（框 id/槽位/主副字幕/Token/解析错误），Token 为各框合计；顶层解析错误按框号聚合且逐框脱敏。
- 前端试识别结果按框分组展示，带槽位颜色与「框N」标记，逐框显示空结果/解析失败提示；单框/旧调用保持兼容。

### 4. 代理地址一键开关
- 新增 `proxy_enabled` 开关（前后端全链路）：设置页提供「启用代理」开关，关闭时强制直连但保留已填写的代理地址，跳过代理 URL 校验；开启时沿用 HTTP / HTTPS / SOCKS5 代理。
- 旧配置迁移：后端自定义反序列化与前端设置规整均按 `proxy_url` 是否非空自动迁移缺失的 `proxy_enabled`；新建设置默认关闭。测试连接支持显式 `proxy_enabled: false` 强制直连。

### 5. 右侧识别结果栏排版挤压修复
- 结果工具栏拆分为文件名行与可换行操作按钮组，按钮 `flex: none` 不再被压缩；面板/列表修正 `flex`、`min-height`、`overflow` 与 `overscroll-behavior`，仅字幕列表滚动，顶部栏固定。
- 队列面板窄屏与折叠状态高度、标签栏高度同步修正。

### 6. 任务完成展示实际批数 / Token / 实费
- 新增 `computeActualUsage` / `formatActualUsage`，完成任务展示「实耗 N 批 · X万 tok · 实费 ¥…」，任务完成 Toast 附带同样摘要；运行中仍展示实时估算。
- 无 Token 消耗或缺单价时优雅省略费用，不显示 `¥0.00` 误导值。

### 7. 一键繁体转简体支持撤销
- 新增基于内置 OpenCC（`opencc-js` `t2cn`）的繁→简转换：校对工作台与识别结果工具栏均提供「繁→简」按钮；保护 ASS `{...}` / HTML `<...>` 样式标签，含日文假名的行保持原文，不误转外语。
- 整批转换作为单步进入撤销栈（可一键撤销），清理受影响条目的旧拼写问题标记，并 Toast 提示转换条数或「已是简体」。

### 8. 文档与发版自动化
- 新增根目录 `CHANGELOG.md`：按真实 git 历史补齐 `v1.0.5`、`v1.0.4`、`v1.0.3`、`v1.0.2`、`v1.0.1` 的用户向更新日志。
- `.github/workflows/release.yml` 新增 `Extract release notes from CHANGELOG` 步骤：推送 `v*` 标签时用 Node 提取 `CHANGELOG.md` 对应 `## [vX.Y.Z]` 段落写入 `GITHUB_OUTPUT`，拼接在 `releaseBody` 最前面（保留原有下载说明与便携版说明）；未匹配到版本时优雅回退为空前缀。

### 9. 最新全仓测试基线（v1.0.5）
- **Rust**：`cargo test --workspace` **291 passed / 0 failed**。
- **前端**：`npm test` **42 个测试文件 / 397 passed**；`npm run build` 通过。
- 本轮文档/CI 变更未修改业务代码，未提交 git。

### 10. 永久发版规范
1. 每次发版前更新根目录 `CHANGELOG.md`，新增 `## [vX.Y.Z] - YYYY-MM-DD` 段落（按「新增 / 优化 / 修复」分类，内容基于真实提交与用户可感知变化）。
2. 创建详细说明的 Git Tag 附注（`git tag -a vX.Y.Z -m "..."`，包含版本要点与测试基线），再推送标签触发 `release.yml`。
3. CI 自动读取 `CHANGELOG.md` 对应段落并填充 GitHub Release Notes 顶部；本地发布前须验证提取逻辑对当前版本与上一版本均准确命中，且工作流 YAML 缩进合法。

### 11. 后续版本规划
- **下个版本**：**MCP Server 接口** + 带标准 SRT 标注的真实视频「**字幕事件召回率 + 冗余保留率**」量化回归基准 + **极轻量本地语种分类**（框选阶段自动标出中文 / 韩语 / 英语，并联动「仅中文」模式一键过滤纯外语框）。
- **下下个版本**：**软件内部自动更新**（Tauri 2 `tauri-plugin-updater` + GitHub Releases `latest.json` 签名校验，复用内置 HTTP / SOCKS5 代理）。

---

## 2026-12-15 v1.0.4 进展（已发布，历史记录）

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

### 6. 后续版本规划（v1.0.4 时点记录）
- **下个版本**：**MCP Server 接口** + 带标准 SRT 标注的真实视频「**字幕事件召回率 + 冗余保留率**」量化回归基准（原列在此的「繁体中文一键转简体」已在 `v1.0.5` 完成）。
- **下下个版本：软件内部自动更新**：
  - 基于 **Tauri 2 `tauri-plugin-updater` + GitHub Releases `latest.json` 签名校验**；
  - 无需手动打开浏览器去 GitHub，应用内自动检测并同步更新；
  - 天然复用已内置的 **HTTP / SOCKS5 代理**。

---

## 版本状态（最新）

- **`v1.0.10`（2026-12-18，发版准备中，未提交/未打标，包含 Bug 1 修复提交 `649c7ad`，待真机验证）**：修复 OCR 独立单字字幕丢失（Bug 1）：`frame_local_pixel_diff` 重构为 `64×64`（步长 `32px`）2D 重叠滑窗 + 第 `k` 大顺序统计量、收紧空白态无确认强制复检上限 `2 → 1`、Free/Anchor 双模式统一引入基于 `pending_boxes` 的帧间局部支撑变化复核、补齐 13 项回归测试；自动化测试基线 Rust **542 passed** / 前端 **45 文件 552 passed**，全仓合计 **1,094 passed / 0 failed**。
- **`v1.0.9`（2026-12-18，`a203e33` `chore(release): v1.0.9`，标签 `v1.0.9` 已推送至 `origin`，GitHub Actions `release.yml` 自动打包发布至 GitHub Releases）**：PGS 蓝光图形字幕零成本直出（Phase 1）、Silero VAD 语音引导与工字字幕行锚点分析与前端交互（Phase 2）、字幕引擎 v2 精准时间轴与两级双轨去重（Phase 3）、自然场景/道具文字拒识强化与绑定语种输出后过滤（防线 2/3）；自动化测试基线 Rust **529 passed** / 前端 **45 文件 552 passed**。
- **`v1.0.8`（2026-12-16，`fcb4367`，标签已推送）**：极轻量本地行级语种分类（`PP-OCRv6_tiny_rec` + `tract-onnx`）与识别模式联动自动框选、字幕对照框宽修复、27 项全仓代码审查 Bug 修复；基线 Rust **342 passed** / 前端 **43 文件 434 passed**。
- **`v1.0.7`（2026-12-15，`ea01bfe`，标签已推送）**：DBNet 连通域后处理新增 PCA 倾角过滤与极稀疏大空框填充率过滤；修复「+ 补框当前帧」巨框挤掉底部主字幕、误框右下角极小水印以及设置页识别模式说明文字写死问题；微调高清单帧检测阈值 `box_thresh = 0.42`；基线 Rust **298 passed** / 前端 **42 文件 402 passed**。
- **`v1.0.6`（2026-12-15，已交付并推送，`4d976a7`，标签已推送）**：修复 `text_detector` 整帧 letterbox 换算、全片自动框选底部主字幕截断与画面中央误框/左上角混聚、单帧补框漏检、空白状态幽灵 `框1` 与区域工具栏「重置」不彻底；优化按钮文案与单帧非居中框右侧边距；基线 Rust **295 passed** / 前端 **42 文件 401 passed**。
- **`v1.0.5`（2026-12-15，已交付并推送，`8056831`，标签已推送）**：1～6 框完整多框管理与「框选当前帧」、自动框选双语/多行合并与左上角歌词注释识别、试识别当前帧全部多框分组展示、代理地址一键开关、右侧识别结果栏排版挤压修复、任务完成展示实际批数/Token/实费、一键繁体转简体支持撤销；新增 `CHANGELOG.md` 与 CI 自动填充 Release Notes；基线 Rust **291 passed** / 前端 **42 文件 397 passed**。
- **`v1.0.4`（2026-12-15，已发布并推送，`4c4fdf9`，标签已推送）**：Auto-ROI 自动框选全链路、内置 `PP-OCRv6_tiny_det`、前置检测驱动防漏去重、HTTP/HTTPS/SOCKS5 代理设置、清空当前字幕与已结束任务队列。
- **`v1.0.3`（2026-12-14，已发布）**：修复 VLM 正常重复帧误拆批并区分拆批/重试日志；修复导入视频 + 手动加载已有 SRT 无法显示字幕对照与字号调节。
- **`v1.0.2`（2026-12-14，已发布）**：核心 OCR 健壮性与 PGS 管线增强、SubtitleWrap 全链路、校对与结果行内编辑 + 右键菜单、预览「字幕对照」字号持久化。
- **`v1.0.1`（2026-12-13，已发布）**：修复短字幕与末尾字幕漏检，新增 Windows 绿色便携版 ZIP。
- 完整用户向更新日志见根目录 `CHANGELOG.md`；永久发版规范见上方「2026-12-15 v1.0.5 交付」§10。下方 2026-12-14 章节记录的是当时发版前的开发过程与历史基线。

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

## 当前全量测试基线（2026-12-16 v1.0.8 基线）

- **Rust 工作区**：`cargo fmt` / `cargo clippy --workspace --all-targets -- -D warnings` **0 警告**；`cargo test --workspace` **342 passed / 0 failed**。
- **前端工作区**：`npx tsc --noEmit` 通过；`npx vitest run` **43 个测试文件 / 434 passed**；`npm run build` 通过。
- **模型资产**：`crates/ocr-core/assets/models/SHA256SUMS`（det / rec / dict）全部 `OK`。
- 历史基线：`v1.0.7` 为 Rust 298 passed / 前端 42 文件 402 passed；`v1.0.6` 为 Rust 295 passed / 前端 42 文件 401 passed；`v1.0.5` 为 Rust 291 passed / 前端 42 文件 397 passed；`v1.0.3` 为 Rust 253 passed / 前端 37 文件 308 passed；发版前为 Rust 252 passed / 前端 37 文件 305 passed。
- 说明：`v1.0.8` 已完成并推送标签；收工交接仅修改文档文件，未修改业务代码。

---

## 后续规划 / 待办

### 下个版本新增 UI 需求

- **标题栏显示版本号（UI）（已在 `v1.0.13` 完成，提交 `1ac0cd1`）**：Rust 侧 `lib.rs` 在 Tauri 启动阶段通过 `app.package_info().version` 动态拼接窗口标题 `OCR 字幕提取 v{version}`，升版本自动同步。
- **Phase 2 数据驱动 VAD 增强（远期规划，见 `docs/plans/vad-post-alignment-design.md` 第 3.2 节）**：收集 3~5 类真实片源诊断日志后，按数据落地静音段低置信背景伪框拦截、静音长空镜自适应降频与音频反向补漏（人声段中点补抽本地 DBNet 复核）。
- **OCR 前 VAD 静音帧 + 视觉/弱人声双向反校验过滤废帧（待规划，基于 `第002集` `results.jsonl` 实测 110 帧中 11 帧空帧、0 道具杂字的观察）**：探索在 OCR 前结合 VAD 静音帧与视觉/弱人声双向反校验识别并过滤无效空帧，降低空帧 OCR 与拼图开销。
- **远期规划**：软件内自动更新（`tauri-plugin-updater`）、MCP Server、真实视频字幕量化回归基准、`v1.0.15` 混合区域编排重构。

### 已完成（v1.0.5）

- **繁体中文一键转简体（含撤销）**：已基于 `opencc-js` `t2cn` 在 `apps/desktop/src/lib/traditionalToSimplified.ts` 落地，校对与识别结果工具栏均提供「繁→简」按钮，整批单步撤销，保护 ASS/HTML 标签与日文假名行，见 `CHANGELOG.md` `[v1.0.5]`。

### 1. 自动框选（Auto-ROI）

- **状态**：**已上线并持续增强**（`v1.0.4` 打通全链路并升级为 `PP-OCRv6_tiny_det`；`v1.0.5` 补齐 1～6 框多框管理、框选当前帧、双语/多行合并与左上角歌词注释识别）。
- **设计文档**：[docs/plans/auto-roi-design.md](docs/plans/auto-roi-design.md)、[docs/plans/auto-roi-ui-spec.md](docs/plans/auto-roi-ui-spec.md)
- **选型结果**：`tract-onnx 0.23.11` + **`PP-OCRv6_tiny_det`**（1.70 MiB，SHA256 已校验；`with_ignore_value_info(true)` 与 ORT 对齐 IoU=1.0000；窄条 64×640 单线程 5.2ms，窄条 ROI 15/15 零漏检 + 0/8 零误放）；模型已入库 `crates/ocr-core/assets/models/ppocrv6_tiny_det.onnx`，Spike 报告归档于 `docs/spikes/2026-12-14-auto-roi-spike0/`。
- **下一步**：macOS Apple Vision 对照留待真机补测；按语种补充真实纯视频样本扩样，验证低频歌词/注释与多行合并边界。

### 2. MCP（Model Context Protocol）接口支持（已完成并推送）

- **状态**：**已完成编码、交叉审查与全仓 7 项 CI 门禁验收，已提交 `912d07c` 并推送至 `origin/main`**（2026-12-25）。
- **落地成果**：
  - 采用桌面端内嵌 **Streamable HTTP MCP Server（`2025-06-18`）**，支持本地 `127.0.0.1` 与局域网 / Tailscale 精准绑定（拒绝 `0.0.0.0` / `::` / `::ffff:0.0.0.0`），设计文档见 `docs/plans/desktop-mcp-server-design.md`；
  - Slice 1（持久化 JSONL 日志与动态脱敏底座）、Slice 2（`TaskService` / `EventSink` / 独立 `Cancelled` 终态 / `McpPathPolicy` + 前端队列状态门控）、Slice 3（`axum 0.8` 传输层 / 鉴权 / 10 个只读工具）、Slice 4（`IdempotencyStore` + 6 个读写工具，累计 **16 / 16** 工具）、Slice 5（`McpServerManager`、独立 Token 持久化、网卡枚举、设置抽屉 `McpSection` 与 `TopBar` 状态药丸）全部完成并经交叉审查闭环；
  - 全仓 7 项 CI 门禁全部通过：`cargo test --workspace` **908 passed / 0 failed**（`mcp::` 99 passed），`npx vitest run` **48 文件 / 766 passed**。
- **下一步**：已提交推送；随后另开窗口讨论并推进 `bugs.md` Bug 1（区域框 OCR 误识别侵入的 OST 歌词）及 `v1.0.16` / MCP 实机验收。详见 `docs/worklog/2026-12-25.md`。

### 3. 真实视频字幕量化回归基准（下个版本）

- **状态**：已立项记录，待细化设计（下个版本第二项）
- **方向要点**：构建带标准 SRT 标注的真实视频基准集，量化回归「**字幕事件召回率 + 冗余保留率**」，作为后续改动的客观回归门槛。

### 4. 软件内部自动更新（下下个版本）

- **状态**：已立项记录，待细化设计
- **方向要点**：
  - 基于 **Tauri 2 `tauri-plugin-updater` + GitHub Releases `latest.json` 签名校验**；
  - 无需手动打开浏览器去 GitHub，应用内自动检测并同步更新；
  - 天然复用已内置的 **HTTP / SOCKS5 代理**设置。

### 5. 内置音画同步视频播放器（MP4 / MKV）（已在 `v1.0.11` 完成）

- **状态**：**已在 `v1.0.11` 完成（提交 `38b5351`），待真机实片验证**
- **已完成要点**：
  - 支持正常播放/暂停、倍速（0.5x–2x）、静音/音量、进度拖动、点字幕跳转续播及画面字幕实时对照高亮；
  - MP4 优先原生 `<video>` 播放，MKV 采用 `ffmpeg` 轻量换壳转 AAC（极少数编码自动实时转流兜底），本机回环随机端口 HTTP Range 流媒体服务（`media_server.rs`）。
