# P1：OCR 前静音帧 + 视觉/弱人声双向反校验过滤策略设计

- **状态**：已定稿（经 `方案参谋` 盲审修订）
- **关联文档**：[vad-post-alignment-design.md](/home/wxkk/paseo/ocr/docs/plans/vad-post-alignment-design.md)、[unified-region-selection-design.md](/home/wxkk/paseo/ocr/docs/plans/unified-region-selection-design.md)
- **核心目标**：在调用云端 VLM OCR 之前，基于音频（Silero VAD 逐块概率 + 有效时间覆盖）与视觉（DBNet 几何与置信度特征）的双向证据互验，安全过滤静音无字空帧，降低 VLM token 费用与空识别，同时严格守住召回率底线（`第002集.mp4` 53/53 零漏字，含 `#4「哎」`、`#23「飞升」`）。

---

## 1. 架构裁决与核心原则

1. **召回率绝对优先（Fail-Open）**：宁可漏拦，绝不误杀。接受部分视频拦截率为 0，严禁通过提高弱人声放行门槛或放宽视觉反证条件来硬凑节省率。
2. **插入位置**：不改抽帧阶段的跳帧逻辑（保持 `ExtractEngine` / `process_anchor` / `process_free` / `DedupStream` pending 生命周期零破坏），在 **`run_single` 抽帧完成后、阶段三 VLM OCR 批次切分之前**插入独立纯函数过滤层 `pre_ocr_filter.rs`。
3. **显式三态运行模式（`Off / Observe / Enforce`，默认 `Observe`）**：
   - `Off`：完全不执行前置过滤。
   - `Observe`（默认）：照常发送全部待 OCR 帧，同时运行双向判定并落盘逐帧诊断 `pre_ocr_decisions.jsonl` 与区域统计，利用同一次真实 OCR 输出建立零额外成本的数据对照。
   - `Enforce`：对满足双负确证的帧实际跳过 VLM OCR 请求，并同样输出诊断与区域统计。
4. **`RegionKind::Box`（自由区域框）P1 全量豁免静音过滤**：
   - 自由框常用于无声短信弹窗、屏幕注释、标题卡，文本出现与音频人声天然弱相关。
   - P1 仅对 `RegionKind::Anchor`（字幕行）启用静音双向拦截；`RegionKind::Box` 一律放行，但同步采集视觉特征与诊断数据，为后续纯视觉过滤任务提供依据。
5. **不做高概率人声段反向补抽帧**：反向补抽涉及新增帧身份与去重稳定性，不在 P1 范围内。
6. **旧缓存与配置 100% 向下兼容**：
   - `PreOcrFilterConfig` 挂载在 `RunConfig.pre_ocr_filter`（而非 `VadConfig` 内部），确保既有 `VadConfig` 5 参数迁移指纹与 `vad_segments.json` 缓存指纹零变化。
   - 新增旁路特征缓存（`vad_timeline.json`、`frame_features.json`）均为独立、可选、版本化文件，原子写入（临时文件 + rename）；缺失/损坏/指纹不匹配时一律降级为 `Unknown`（放行），**禁止将缺字段反序列化为零置信度**。

---

## 2. 双向证据状态机与裁决矩阵

禁止将「视觉证据不够强（`!Strong`）」等同于「视觉证据足够弱」。音频与视觉均显式区分 `Unknown` / 模糊态，**仅在 `Audio::Silent ∧ Visual::ConfidentNegative` 双负确证时允许拦截**：

| 音频证据 (`AudioEvidence`) | 视觉证据 (`VisualEvidence`) | 裁决 (`PreOcrDecision`) |
|---|---|---|
| `Speech` / `WeakSpeech` | 任意 | **放行**（音频/弱人声豁免） |
| `Unknown` | 任意 | **放行**（音频不可信/覆盖不全降级） |
| `Silent` | `Strong` / `Ambiguous` / `Unknown` | **放行**（视觉正证据/不确定豁免） |
| `Silent` | `ConfidentNegative` | **允许拦截**（`Enforce` 跳过 / `Observe` 记为 `WouldFilter`） |

### 2.1 全局 Fail-Open 守卫（命中任一即整区域全放行）
- PGS 字幕模式；
- `pre_ocr_filter.mode == Off`；
- `vad.enabled == false`；
- 视频无音轨 / VAD 推理失败 / `VadTimeline` 缺失或标记不完整；
- 全片有效语音覆盖率 `speech_coverage_ratio < min_speech_coverage`（默认 `0.02`，纯默片/无对白兜底，注意该条件仅作附加保护，高于 2% 不代表局部无音频缺失）；
- 当前区域类型为 `RegionKind::Box`（逐区域独立裁决，不受同任务其他 `Anchor` 区域影响）。
- 注意：任务取消（`OcrError::Cancelled`）继续向上传播，严禁当作 VAD 失败静默降级后继续请求云端 OCR。

### 2.2 音频证据判定（`VadTimeline`）
- 在 `vad.rs` 现有 32ms（512 样本 @ 16kHz）流式推理循环中零额外解码开销地同步采集：
  - `prob_u8: u8`：逐块 Silero 概率量化值（`round(prob * 255.0).clamp(0, 255)`）；
  - `rms_db_i8: i8`：逐块短时 RMS 能量（dBFS 截断到 `[-120, 0]`），**P1 首版仅记录用于诊断，不作全片 SNR 独立豁免（避免连续 BGM 导致拦截率归零）**；
  - 完整性元数据：`sample_rate`、`chunk_ms`（32）、`video_duration_ms`、`audio_covered_end_ms`、`valid_samples`、`complete: bool`、`speech_coverage_ratio: f32`。
- 量化阈值一致性：比较 `weak_speech_prob_thresh` 与 `vad.threshold` 时统一按量化后的 `prob_u8`（或统一反量化 `prob_u8 as f32 / 255.0`）执行，确保首次运行与缓存续跑裁决 100% 一致。
- 窗口查询（针对帧区间 `[start_ms, end_ms]`）：
  - 审计窗 `[win_start, win_end]` 按 `[0, video_duration_ms]` 裁剪（扩展边距 `audio_window_margin_ms`，默认 `150ms`；若已检查与 `speech_segments` 重叠，注意 `SpeechSegment` 已含 `pad_ms`，避免在 `speech_segments` 上叠加二次扩窗，原始块概率窗口仅用 `audio_window_margin_ms`）。
  - 若 `!timeline.complete` 或 `win_end > timeline.audio_covered_end_ms` 或窗口内无有效块样本 → 返回 **`AudioEvidence::Unknown`**（放行，杜绝音轨提前结束/截断/尾块补零被误判为静音）。
  - 若窗口命中既有 `speech_segments` 或窗口内 `max_prob >= vad_threshold` → **`AudioEvidence::Speech`**。
  - 否则若窗口内 `max_prob >= weak_speech_prob_thresh`（默认 `0.10`，保守优先保护 `#4「哎」`/`#23「飞升」`）→ **`AudioEvidence::WeakSpeech`**。
  - 否则 → **`AudioEvidence::Silent`**。

### 2.3 视觉证据判定（`FrameVisualFeatures`）
- 数据来源：抽帧阶段（`ExtractEngine` + `text_detector::detect_roi_detail`）在去重区间内聚合，**保留代表帧与整个区间内的最强文字正证据（max 聚合，不被末尾单次弱检测覆盖）**：
  - `frame_id: u32`、`start_ms: u64`、`end_ms: u64`
  - `box_count: u32`（区间内单帧最大有效文本框数）
  - `max_det_confidence: f32`（区间内最高框置信度）
  - `max_prob: f32`（区间内最高概率图峰值）
  - `max_box_height_ratio: f32`（最高框高占 ROI 高度比）
  - `max_horizontal_coverage: f32`（单帧合并横向覆盖占比，0..1）
  - `valid_det_frames: u32`（区间内真实触发 DBNet 且检出框的次数，与 `frame_count` / `duration_ms` 区分）
  - `frame_count: u32`（去重区间总帧数）
- 状态判定（任何明确正证据均可单独否决 `ConfidentNegative`）：
  - 缺少该帧的 `FrameVisualFeatures`（例如旧任务续跑无 `frame_features.json`）或字段非有限值 → **`VisualEvidence::Unknown`**（放行）。
  - 存在明确正证据（满足任一：`max_det_confidence >= strong_det_conf` 默认 `0.60`，或 `valid_det_frames >= 2 && max_det_confidence >= 0.45`，或 `box_count >= 2 && max_det_confidence >= 0.45`）→ **`VisualEvidence::Strong`**（放行）。
  - 满足严格的独立反证条件（全部同时满足才判定为可信无字误检）：
    1. `valid_det_frames <= max_neg_valid_det_frames`（默认 `1`，仅单次瞬态触发，非多帧持续检出）；
    2. `max_det_confidence < neg_det_conf_max`（默认 `0.42`，紧贴 `box_thresh=0.30` 边缘的低置信孤立误检）；
    3. `max_prob < neg_max_prob_max`（默认 `0.50`，排除概率图存在高响应尖峰的清晰小字）；
    4. `box_count <= 1` 且 `max_horizontal_coverage < neg_horizontal_coverage_max`（默认 `0.15`，排除跨行宽字幕）。
    → **`VisualEvidence::ConfidentNegative`**（允许在 `Audio::Silent` 时拦截）。
  - 其余介于两者之间的灰区 → **`VisualEvidence::Ambiguous`**（放行）。

---

## 3. 断点续跑、缓存与 `results.jsonl` 状态真源

| 产物 | 作用域 | 权威语义 |
|---|---|---|
| `manifest.json` | 区域目录 | 完整抽帧集合，保留所有原始帧及 `frame.id`（零破坏） |
| `results.jsonl` | 区域目录 | 仅记录真实完成 VLM OCR 的帧（含真实空识别，绝不写入策略跳过占位） |
| `vad_segments.json` | 任务根目录 | 原有 VAD 语音段缓存，格式与指纹保持 100% 不变 |
| `vad_timeline.json` | 任务根目录 | 新增版本化旁路缓存（`schema_version = 1`），绑定视频路径/元信息与 VAD 配置指纹 |
| `frame_features.json` | 区域目录 | 新增版本化旁路缓存（`schema_version = 1`），绑定区域身份与抽帧产物（`frames.len` + 首尾帧 id/ts 指纹） |
| `pre_ocr_decisions.jsonl` | 区域目录 | 可丢弃的本次运行逐帧诊断记录，每次运行覆写，不参与永久完成判定 |

### 阶段三帧级续跑与切批算法（解决 `batch_index` 错位问题）
1. **恢复真实已完成帧集 `C`**：
   - 从 `results.jsonl` 加载全部记录，兼容两类合法记录：
     - 既有整批记录（满足 `record_in_manifest`）；
     - 帧级子集记录（`record.mode == mode && !record.items.is_empty()` 且全部 `item.id` 均存在于 `manifest.frames` 中，无重复无效 id）。
   - 按写入顺序合并（后写覆盖先写），排除单条含 `[OCR_FAILED]` 的失败项（或含失败项的记录按既有规则不视为已完成），得到真实已完成帧映射 `completed_items: BTreeMap<u32, OcrItem>` 与集合 `C`。
   - 保留 `pub fn record_in_manifest(...)` 原签名不变；同步更新 `count_valid_batches` 或增加兼容帧级进度的辅助函数，确保桌面端与核心进度统计一致。
2. **仅对未完成帧计算策略跳过集 `S`**：
   - 对 `remaining = manifest.frames − C` 逐帧运行 `pre_ocr_filter::evaluate_frame`：
     - 全量写入 `pre_ocr_decisions.jsonl`（同时记录 `Observe` 下的 `would_filter` 与 `Enforce` 下的 `filtered`）；
     - 仅在 `Enforce` 模式下将判定为 `Filter` 的帧加入跳过集合 `S`；`Off` / `Observe` 模式下 `S = ∅`。
3. **构造实际 OCR 队列 `Q = manifest.frames − C − S`**：
   - 当 `Q` 为空时：显式跳过 `VlmClient` 初始化与并发请求，正确上报进度与完成统计，直接进入导出；
   - 当 `Q` 非空时：按 `batch_size` 切分 `Q`，新写入 `results.jsonl` 的 `batch_index` 在已有最大 `batch_index` 基础上安全递增（不再强绑定 `manifest.frames` 下标）；
   - OCR 阶段进度以 `Q` 的待跑批次数 + 已完成折算清晰呈现，不出现分母为 0 或 done > total。
4. **导出阶段**：
   - `build_segments_with_meta` 按 `frame.id` 从真实合并结果映射读取，策略跳过的帧天然不在 `results` 中，不修改相邻字幕时间戳、不按数组下标回填。
   - **模式切换无损闭环**：`Enforce` 跳过的帧不写 `results.jsonl` → 切换为 `Off` / `Observe` 续跑时 `S = ∅`，`Q` 自动仅包含此前跳过的帧，零重复请求、零永久缺帧。

---

## 4. 可观测性与诊断字段

- `ExtractionDiagnostics` / `RegionPipelineReport` / `RegionPipelineReportDto` 扩展可选/默认 0 字段（向后兼容旧 JSON）：
  - `pre_ocr_mode`: 字符串（`off` / `observe` / `enforce`）
  - `pre_ocr_filtered`: `usize`（`Enforce` 实际跳过 VLM OCR 帧数）
  - `pre_ocr_would_filter`: `usize`（`Observe` 模拟可拦截帧数；`Enforce` 时等于 `pre_ocr_filtered`）
  - `pre_ocr_visual_rescued`: `usize`（音频静音但被视觉正证据/不确定态豁免的帧数）
  - `pre_ocr_weak_speech_rescued`: `usize`（常规 VAD 未命中但被弱人声豁免的帧数）
- 桌面端 `runner.rs` 区域诊断日志行追加展示（仅在非 `Off` 模式且有统计时显示，保持日志简洁）。

---

## 5. 分步实施计划（每步严格 ≤ 3 个文件，每步后逐轮 `代码审查`）

1. **Step 1（核心配置 + 纯函数双向过滤层）**：`crates/ocr-core/src/config.rs`、`crates/ocr-core/src/pre_ocr_filter.rs`（新建）、`crates/ocr-core/src/lib.rs`
2. **Step 2（VAD 同趟采集 Timeline + 独立旁路缓存）**：`crates/ocr-core/src/vad.rs`、`crates/ocr-core/src/pipeline.rs`
3. **Step 3（视觉特征聚合 + 区域级旁路缓存）**：`crates/ocr-core/src/text_detector.rs`、`crates/ocr-core/src/frame_features.rs`（新建）、`crates/ocr-core/src/pipeline.rs`
4. **Step 4（流水线 `Observe`/`Enforce` 接入 + 帧级续跑 + 诊断统计 + 完整回归测试）**：`crates/ocr-core/src/pipeline.rs`、`crates/ocr-core/src/pre_ocr_filter.rs`
5. **Step 5a（桌面端 Tauri DTO 与 Runner 日志透传）**：`apps/desktop/src-tauri/src/dto.rs`、`apps/desktop/src-tauri/src/runner.rs`
6. **Step 5b（前端类型 / 校验 / Store）**：`apps/desktop/src/ipc/types.ts`、`apps/desktop/src/lib/settings.ts`、`apps/desktop/src/store/useSettings.ts`
7. **Step 5c（前端高级设置 UI 控件）**：`apps/desktop/src/components/settings/AdvancedSection.tsx`（及对应单测）
8. **Step 6（全仓 7 项 CI 门禁验证 + 更新 `PROGRESS.md` 与 `docs/worklog/2026-12-23.md`）**
