# Bug 记录清单

用于记录实机测试中发现的 Bug、复现线索、代码定位与候选修复方案，便于按编号逐项跟进与闭环。

---

## Bug 1：区域框 OCR 误识别侵入的 OST 歌词 & 多框重叠互相串扰

- **状态**：已完成开发与全链路审查（待 v1.0.19 整仓 CI 门禁与实片回归）
- **记录日期**：2026-12-23（2026-12-25 结合 `v1.0.18` 实测 640 帧数据定稿 v2）
- **发现版本**：`v1.0.16`（`v1.0.18` 复现并完成全集 640 帧量化统计）
- **关联素材**：`[记得你][蓝光导剪版双语.E07-08][小玩剧].mp4`（`1920x1080 @30fps`），任务 `1798184401154-000000`

### 1. 现象与实测量化数据

- **区域配置**：底部主字幕 + 顶部居中注释框（`region_index=0`, `an8`, `{x: 0.2123, y: 0.0136, w: 0.5822, h: 0.0715}`）；若用户同时希望新增第 3 框单独识别左上/右上 OST 歌词，该框与顶部注释框在空间上必然大面积重叠。
- **全集 640 帧（80 批）实测分布**：
  - 纯空（背景误触发穿透）：`567` 帧（`88.59%`，单列为 Bug 3）；
  - 纯 OST 歌词残片：`33` 帧（`5.16%`，占非空帧 `45.21%`，产出 8 条脏字幕：`不由被你吸引`、`色我`、`看花眼里`、`疯狂`、`记忆`、`片刻`、`是好`）；
  - 真注释 + 歌词混合：`0` 帧（`0%`）；
  - 纯真注释：`40` 帧（`6.25%`，产出 25 条正常注释）。

### 2. 定稿方案（v2：不写死字体/颜色/位置）

完整定稿见：[docs/plans/region-style-filter-design.md](docs/plans/region-style-filter-design.md)。核心设计：

- **区域级 `style_rule: Option<String>`**：在 `SubtitleRegionConfig` 平铺新增可选自定义视觉筛选规则（默认 `None` = 不限制，原有 `SYSTEM_PROMPT` 逐字节不变），不写死任何固定字体枚举或左上/右上位置。
- **贴 1~3 张截图 / 截取当前预览帧 → AI 一键提炼规则**：支持用户在区域框中粘贴/拖入或截取当前帧的 `1~3` 张同样式截图（加可选对比样本），选择「仅识别这类样式」或「排除这类样式」，调 1 次 VLM（单张拼接样本图，兼容所有中转 API）跨图去噪自动提炼出精准视觉筛选规则回填到 `style_rule`，整集批量 OCR 运行期 **0 额外图片 Token**。
- **全链路同步与硬不变量**：协议隔离块防破坏 `[NN]` JSON 输出格式；多区域非主框显式传参；续跑策略冻结校验；单帧试识别改命名结构体逐框透传 `mode` 与 `style_rule`；`VlmClient` 降级重建/重试不丢规则；MCP 同步对齐。
- **暂缓 FFmpeg 外扩检测与像素涂黑**：因纯歌词帧仅占总帧数 `5.16%`，优先落零抽帧风险的 VLM 区域样式规则。

### 3. 实现闭环摘要

- `ocr-core`（`types.rs` / `prompt.rs` / `vlm.rs` / `stitch.rs` / `pipeline.rs`）：新增 `SubtitleRegionConfig.style_rule`、`normalize_style_rule`（500 Unicode 标量上限）、单图拼接视觉样本分析 `analyze_region_style_rule`（支持 JPEG/PNG/WebP 与协作取消）、续跑冻结校验、共享 RPM 限流器下的异构分组预览。
- `ocr-desktop`（`dto.rs` / `commands.rs` / `runner.rs` / `task_service.rs` / `mcp/*`）：Tauri IPC `analyze_region_style_rule` 与 MCP 工具全链路对齐。
- 前端 UI（`RegionStyleRulePanel.tsx` / `UnifiedRegionBar.tsx` / `App.tsx` / `lib/regions.ts`）：区域级样式筛选折叠面板、零额外 AI 调用的「一键同步反向规则到其他框」（含已有规则内联覆盖确认）。

---

## Bug 2：VAD 后置时间轴精修结尾大量失效，导致字幕空拖静音并连锁顶死下句开头

- **状态**：已完成开发与全链路审查（待 v1.0.19 整仓 CI 门禁与实片回归）
- **记录日期**：2026-12-25
- **发现版本**：`v1.0.18`
- **关联素材**：`[记得你][蓝光导剪版双语.E07-08][小玩剧].mp4`（`fps=2.0`、`end_time_mode="next_frame"`、`vad.enabled=true`）

### 1. 现象与实锤日志

- 全片统计（`region_index=1`）：`vad_covered_segments = 1483 / 1515`（97.9%），`start_snapped_count = 1009`（66.6%），但 **`end_snapped_count = 342`（仅 22.6%）**。
- `01:54:51 ~ 01:55:21` 样本段（`#1491 ~ #1497`）：因影视硬字幕说完后画面常滞留 `0.5~1.5s`，`#1491(-740ms)`、`#1492(-676ms)`、`#1493(-1440ms)`、`#1494(-544ms)`、`#1496(-576ms)` 均因超过 `500ms` 上限放弃结尾收缩；且 `#1496` 未缩回的尾巴 `18.500` 直接顶死 `#1497` 原本合法的 `-328ms` 开头前吸（`18.172`）。

### 2. 已确认根因与定稿方案

1. `crates/ocr-core/src/pipeline.rs:3628-3629` 将 `max_snap_ms` 写死为对称上限 `frame_step_ms.clamp(1, 500)`；
2. `crates/ocr-core/src/srt.rs:254-449` 为单遍扫描，未先释放尾部静音再执行前吸；
3. `crates/ocr-core/src/pipeline.rs:2334-2340` 多区域无差别共享 VAD 精修，顶部注释区（`an7/an8/an9`）也受人声精修影响；
4. `crates/ocr-core/src/vad.rs:1017-1035` 生成 VAD 段时已施加 `pad_ms=100ms`，后置精修不得默认双重叠加。

**改造方案**：
- **Step 1（`crates/ocr-core/src/srt.rs`）**：引入 `VadAlignPolicy` 非对称阈值（`max_start_snap_ms=frame_step.clamp(1,500)`、`max_end_extend_ms=frame_step.clamp(1,500)`、`max_end_shrink_ms=1500`、`end_tail_pad_ms=0`）与两阶段解耦精修（Pass 1 先安全缩尾、保留句内短尾音保护与基线幸存不变量；Pass 2 再对齐起点与保守微延），补齐 `#1491 ~ #1497` 回归单测。
- **Step 2（`crates/ocr-core/src/pipeline.rs`）**：接入 `VadAlignPolicy`，非底部注释/顶部区（`an7/an8/an9` 等）默认跳过 VAD 精修，与 `vad_segments.json` 音频缓存指纹解耦，并在统计日志补齐 `end_shrunk_count` / `end_extended_count` 与非对称上限。

**实施状态**：Step 1（`crates/ocr-core/src/srt.rs` 非对称 `VadAlignPolicy` 与两阶段解耦精修）与 Step 2（`crates/ocr-core/src/pipeline.rs` 接入，且非底部区域 `An4..An9` 跳过 VAD 精修、保持音频缓存指纹不变）均已完成开发与全链路审查，待 `v1.0.19` 整仓 CI 门禁与实片回归验证。

---

## Bug 3：顶部普通区域框（Free 模式）88.59% 纯空帧穿透本地文本检测，白烧云端 Token

- **状态**：待数据取证（下个小版本专项优化）
- **记录日期**：2026-12-25
- **发现版本**：`v1.0.18`
- **现象与初步线索**：
  - 任务 `1798184401154-000000` 顶部框 `640` 帧中高达 **`567` 帧（`88.59%`）** VLM 返回纯空；
  - 调研初步定位：`pipeline.rs:758-766` Free 模式将 DBNet `detail.boxes` 原样送入 `push_with_text_boxes`，缺少 Anchor 模式的 `hard_valid_boxes` / 小碎片过滤，且极扁窄 ROI（`1118×77` 缩至 `640×44`）易在背景纹理产生误检框。
  - 下一步：先通过 MCP 拉取该任务顶部框 `frame_features.json` / `decisions.jsonl` 对比 567 空帧与 40 真注释帧的置信度与几何特征分布，再定针对性降本方案。
  - 回归隔离说明：Bug 5 的宽 ROI 分桶触发条件（`baseline_scaled_h < 32`）显式排除 `1118×77`（`baseline_scaled_h = 44`），确保该区域内零回归影响。

---

## Bug 4：后处理 `merge` 激进剥离引号且无视 VAD 静音断档，导致相邻同词/引号对话误合并

- **状态**：已完成开发与全链路审查（待 v1.0.19 整仓 CI 门禁与实片回归）
- **记录日期**：2026-12-27
- **发现版本**：`v1.0.18`
- **关联素材**：`[记得你][蓝光导剪版双语.E11-12][小玩剧]`（`01:54:26 ~ 01:54:32`）
- **现象与复现证据**：
  - `id=3358 "是吗"` 与 `id=3359 "\"是吗\""` 跨 `568ms` VAD 静音断档仍被误合并；
  - 同时保底行为：`id=228/229` 仅差空格仍正常合并、`id=3360/3361` 同人声段仍正常合并。
- **根因**：
  1. `normalize_for_compare` 激进剥离引号，使「是吗」与「"是吗"」比较结果相同；
  2. `merge_adjacent_with_meta` 未考虑 VAD 静音断档，跨静音边界的相邻同词仍被合并。
- **经 Advisor 确认的修复方案（`crates/ocr-core/src/srt.rs` + `crates/ocr-core/src/pipeline.rs`）**：
  - 收紧 `normalize_for_compare` 保留语义引号与角括号（`"`/`“`/`”`/`'`/`‘`/`’`/`「`/`」`/`『`/`』`），同时在 `has_real_text_normalized` 中排除裸引号/裸角括号空壳；
  - 在 `merge_adjacent_with_meta` 前基于不可变原始段预计算 VAD 静音阻断边界（复用 `summarize_vad_attribution` 含后继竞争排除，`>= 300ms` 静音且允许尾音落在正视觉间隙内则阻断合并，防止链式顺序依赖）。

---

## Bug 5：极宽扁 ROI 下极短单字字幕（如 `你..`）被本地文本检测误判空框漏检

- **状态**：已完成开发与全链路审查（待 v1.0.19 整仓 CI 门禁与实片回归）
- **记录日期**：2026-12-27
- **发现版本**：`v1.0.18`
- **关联素材**：`[记得你][蓝光导剪版双语.E05-06][小玩剧]`（`00:35:34 ~ 00:35:40`，`region_index=1`）
- **现象与复现证据**：
  - 该区域 ROI 为 `1601×72`（宽高比 `22.3:1`），极短单字字幕 `你..` 连续 `12` 帧本地文本检测 `score=0.0` 被丢弃。
- **根因**：
  - 固定 `ROI_MAX_WIDTH=640` 将 `1601×72` 压缩为 `640×29`，导致单字笔画/特征坍缩，DBNet 无法检出。
- **经 Advisor 确认的修复方案（`crates/ocr-core/src/text_detector.rs`）**：
  - 采用单次离散宽度分桶（不采用双遍切片方案，避免 `5.5×` 算力开销与 IoU 抖动）；
  - 严格仅在 ROI 满足 `width > 640 && baseline_scaled_h < 32 && height >= 36` 时，按离散桶 `[960, 1088, 1280]`（封顶 `1280` 保护 16-plan 缓存、绝不放大原图）提升有效高度至 `>= 48px`（`1601×72 -> 1088×49 on 1088×64`）；
  - 精确隔离 Bug 3 的 `1118×77`（`baseline_scaled_h = 44` 不触发），并保持 DBNet 阈值与有效区坐标反映射不变。
