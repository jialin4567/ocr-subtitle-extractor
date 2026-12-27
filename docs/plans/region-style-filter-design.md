# 区域级 AI 视觉样式筛选规则（`style_rule`）设计文档（v2.1 参谋盲审终稿）

- **状态**：v2.1 终稿（已通过 `方案参谋` 盲审并吸收全部 P0/P1 修订及中性特征模板方案）
- **关联缺陷**：[bugs.md](../../bugs.md) — Bug 1（区域框 OCR 误识别侵入的 OST 歌词 / 多重区域框互相串扰）
- **日期**：2026-12-25
- **定稿依据**：
  - `v1.0.18` 实机全集（`1920x1080`，`7,433,472ms`，顶部框 80 批 / 640 帧）MCP 精确统计数据；
  - 多轮产品/技术讨论（先用数据定盘、不写死字体/颜色/位置、贴 1~3 张同样式图由 AI 跨图去噪自动提炼特征）；
  - `方案参谋`（`opencode/acp/gpt-6.3-astra`，`mcp:82cfcd46-3592-45e1-9e4d-21dd798d7a3d`）盲审修订（已全部吸收 P0-1、P0-2、P1-1 ~ P1-6 及中性特征+模板方案）。

---

## 1. 背景与 `v1.0.18` 实测数据定盘

### 1.1 真实素材与多框串扰场景

- **素材**：`[记得你][蓝光导剪版双语.E07-08][小玩剧].mp4`（`1920x1080 @30fps`，时长 `7,433,472 ms`）
- **典型三框需求**：
  1. **底部主字幕框**（如 `an2`）：常规印刷体对白字幕；
  2. **顶部居中注释框**（如 `an8`，`{x: 0.2123, y: 0.0136, w: 0.5822, h: 0.0715}`）：常规印刷体画面注释（低饱和白字芯 + 紧贴硬黑描边）；
  3. **顶部偏左 / 偏右任意位置 OST 歌词框**（如 `an7` 或 `an9`）：常与注释框处于同一纵向高度带且水平区域必然大面积重叠（如倾斜连笔手写花体 + 柔和暗色外发光阴影）。
- **核心痛点**：
  - 注释框会截入并误识侵入的 OST 歌词残片；
  - 若同时开启 OST 框，在重叠区域里 OST 框又会反向误识常规印刷体注释；
  - 不同剧集的字体、颜色、描边、位置（左上/右上/居中）各不相同，**绝不能将过滤规则写死为固定枚举（如“黑体 vs 花体”）或固定位置（如“上左”）**。

### 1.2 `v1.0.18` 全集 640 帧实测分布（决定技术路线）

通过 MCP 读取任务 `1798184401154-000000` 顶部框（`region_index=0`）全部 80 批 / 640 帧 `results.jsonl` 精确统计：

| 分类 | 帧数 | 占总 640 帧比例 | 占非空 73 帧比例 | 结论 |
|---|---:|---:|---:|---|
| 1. 纯空（`zh=""` 且 `en=""`） | **567** | **88.59%** | - | 真正白烧 Token 的大头，单列为 **Bug 3** 专项排查（普通区域框本地 det 误检穿透） |
| 2. 纯 OST 歌词残片 | **33** | **5.16%** | 45.21% | 合并产出 8 条脏字幕（`#710/#994 不由被你吸引`、`#716 色我`、`#719 看花眼里`、`#1001 疯狂`、`#1022 记忆`、`#1024 片刻`、`#1025 是好`） |
| 3. 真注释 + 歌词混合 | **0** | **0.00%** | 0.00% | 全片 2 小时无同帧混叠（注：不足以证明 OST 框召回或混合帧上限，需单独补测） |
| 4. 纯真注释（对照） | **40** | **6.25%** | 54.79% | 合并产出 25 条正常注释 |

**定盘结论**：
- 纯 OST 歌词残片仅占总帧数 **5.16%**（33/640），为这 5% 去做复杂的 FFmpeg 全宽外扩抽帧 + 跨边界坐标重映射 + manifest 缓存失效得不偿失；
- 采用 **区域级 `style_rule: Option<String>` + 一次性样本视觉特征分析 + 批量 OCR 零额外参考图** 方案，性价比与稳定性最优。

---

## 2. 已讨论并明确否决 / 暂缓的思路

1. **否决硬编码字体枚举（如写死 `standard_print_only` / `stylized_only`）与硬编码位置（如“上左”）**：换剧后字体/颜色/位置变化即失效，改为 `style_rule: Option<String>` + AI 看图自动提炼视觉特征。
2. **否决“边缘忽略宽度”物理裁剪**：长句正常翻译注释左边缘本就贴近 ROI 边界，物理裁切会误裁真字幕开头。
3. **否决同帧像素涂黑掩码**：复杂背景下易抹残真字，且 `stitch.rs:288-300` 的近黑空白检测会引发连锁误删。
4. **暂缓 FFmpeg 外扩检测 + 行级外侵比例本地拦截**：实测纯歌词帧仅占 5.16%，当前 ROI 极低；若未来遇到纯歌词帧占比 >30% 的片源，可将“行级外侵特征”挂入现有 `pre_ocr_filter`（天然支持 `observe → enforce`）而不改动主裁剪与去重链路。
5. **暂缓本地像素/CV 颜色与描边锐度前置拦截**：两类文字均为低饱和白芯，低码率缩放会破坏描边锐度。
6. **否决用现有 Silero VAD v6.3 自动定位 OST 歌段**：Silero VAD 仅输出人声概率，无法区分歌声与对白（相关诉求归入独立增强“手动跳过时间段 / Skip Ranges”）。
7. **暂缓“每批 OCR 随拼图附带参考原图（Few-Shot）”**：作为 Phase 2 可选增强保留；Phase 1 先用一次性视觉分析提炼特征并生成 `style_rule`，批量 OCR 零额外图片 Token。

---

## 3. 代码现状与关键坐标

实施前核对相关模块（行号以当前仓库实际为准）：

1. **Prompt 层（`crates/ocr-core/src/prompt.rs`）**：`SYSTEM_PROMPT`（`:4-33`，含第 5/6/7/9 条规则）与 `user_message_with_language`（`:45-69`）。
2. **区域模型与清单（`crates/ocr-core/src/types.rs`）**：`SubtitleRegionConfig`（`:656-691`）、`Manifest`（`:796-844`）。
3. **VLM 客户端（`crates/ocr-core/src/vlm.rs`）**：`build_chat_request_with_language`（`:46-85`）、`VlmClient`（`:611-652`）、`make_body`（`:1021-1067`）、`smoke`（`:1214+`）。
4. **批量流水线（`crates/ocr-core/src/pipeline.rs`）**：多区域循环（`:2268-2339`，非首框清空 `region_cfg.regions`）与续跑清单加载/校验（`:2595-2616`、`:2758-2798`）。
5. **桌面端后端与试识别（`apps/desktop/src-tauri/src/`）**：`dto.rs:218-236`、`commands.rs`（单帧试识别 `PreviewOcrTarget`/`PreviewOcrSprite` 实际位置在实施时按符号精准定位）、`mcp/tools_vision.rs:842-955`、`mcp/tools_read.rs:1121-1134`、`mcp/tools_control.rs`。
6. **前端区域模型与 UI（`apps/desktop/src/`）**：`ipc/types.ts`、`ipc/commands.ts`、`lib/regions.ts`、`components/preview/UnifiedRegionBar.tsx`。

---

## 4. Phase 1 最终定稿架构（吸收全部 P0/P1/P2 修订）

### 4.1 核心数据模型与唯一规范化函数（P1-5）

1. **区域字段**：在 `SubtitleRegionConfig` 平铺新增：
   ```rust
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub style_rule: Option<String>,
   ```
   - 命名约定：Rust core / MCP 使用 `style_rule`；Desktop DTO（`#[serde(rename_all = "camelCase")]`）与前端 TS 使用 `styleRule`。
   - 旧单框 `roi` 入口若不支持规则不得静默丢弃（要么映射到第一个区域，要么显式报错）。
2. **清单持久化载体（P0-1）**：
   - 主清单 `Manifest.regions` 保存各区域完整策略；
   - 在 `Manifest` 顶层新增可选字段：
     ```rust
     #[serde(default, skip_serializing_if = "Option::is_none")]
     pub effective_style_rule: Option<String>,
     ```
     用于保存**当前任务目录实际执行的归一化规则**，使非首框子目录在继续保持 `regions = []` 的同时拥有独立的持久化真源，与旧清单 100% 向后兼容（缺字段按 `None` 处理）。
3. **核心唯一规范化函数 `normalize_style_rule(raw: Option<&str>) -> Result<Option<String>, String>`**：
   - 统一 `CRLF/CR` 为 `LF`；
   - 清理每行行尾空白并整体 `trim()`；保留内部有意义的空格与换行；
   - 结果为空则返回 `Ok(None)`；
   - 拒绝 `\0` 及异常 ASCII/Unicode 控制字符（仅允许 `\n` 与常规可见字符/空格）；
   - 按 Unicode 标量值（`.chars().count()`）校验 `<= 500`，超限显式返回错误；
   - 存盘、续跑比对、Prompt 生成、试识别分组均强制使用同一规范化结果（不可只依赖只读 `validate(&self)`）。

### 4.2 动态 `SYSTEM_PROMPT`、User 消息协同与协议隔离（P1-1）

- **`style_rule` 为 `None`**：原 `SYSTEM_PROMPT` 与 `user_message_with_language` **逐字节保持不变**，默认行为零变化。
- **`style_rule` 为 `Some(rule)`**：使用专门的**筛选版 System + User 模板**：
  1. 保留原第 5 条对场景文字、招牌、台标水印的排除约束，同时放开“不得按字体/样式排除字幕”的冲突条款；
  2. 明确原第 6、7、9 条（以及 `bilingual` / `auto` 的 User 消息）中的“全部字幕 / 绝不能丢弃”**均仅指通过本区域视觉样式筛选后剩余的字幕**，彻底消除规则打架；
  3. 明确固定执行顺序：**识别后期字幕候选 → 逐 `[NN]` 格、逐文字行判断视觉样式（禁止按整格一刀切排除混合文字） → 对保留内容执行语言分槽 → 输出全部 `1..=n` 编号**；仅有被排除文字时仍返回该编号，`zh` 与 `en` 均为空字符串；
  4. **协议隔离**：将归一化并转义的 `style_rule` 仅作为视觉样式数据块嵌入，**在其之后由程序硬性重申固定输出协议**（行编号恰为 `1..=n`、JSON 结构、双语分槽规则不可被筛选规则覆写），不将 AI 分析器的原始自由回复直接拼入 System；
  5. **输出端强校验**：保留/强化响应校验（编号集合恰为 `1..=n`、唯一、字段类型及单语空槽），协议异常走既有重试/拆批路径，最终失败显式标记 `OCR_FAILED`，严禁把解析失败静默当作真实空字幕。

### 4.3 一次性样本视觉分析器：中性特征提炼 + 差异化模板（P1-2 / P1-3 / P1-4 / P2）

采用 **“AI 提炼中性视觉特征 + 程序按意图套用差异化动作与兜底模板”** 的双层设计：

1. **输入契约与资源护栏（P1-2）**：
   - `intent`: `KeepMatching`（「仅识别这类样式」白名单）| `ExcludeMatching`（「排除这类样式」黑名单）；
   - `sample_images`: 统一契约为 **`1..=3` 张**主样本图；`contrast_images`: **`0..=2` 张**可选对比样本图；
   - **视觉质量与解码安全护栏**：
     - 当前帧采集默认按当前区域 ROI 裁剪；外部粘贴/拖入截图在发送前于前端预览展示（引导用户只裁目标文字及少量上下文）；
     - 后端解码前检查格式（JPEG/PNG/WebP）、单图压缩体积（≤ 2MB）、单图宽高上限、单图与总解码像素预算（防解压炸弹 OOM）；
     - 纵向拼接为 1 张分析图时保持各自宽高比、限制拼图总高度与总像素，使用**独立分析标签**（如 `样本1` / `对比1`，不复用 OCR 的 `[NN]` 编号语义）；若缩放后文字过小或样本明显模糊/矛盾，允许模型返回 `usable=false` 并提示重裁。
2. **独立的结构化 JSON 请求/响应契约（P1-3）**：
   - 不复用 OCR 的 `make_body`（防止降级重建后变回 OCR Prompt），仅复用 `VlmClient` 的 HTTP、鉴权、RPM 限速、取消、网络退避与能力降级通道；明确处理 `extra_body.response_format` 冲突；关闭 `response_format` 降级后仍在 Prompt 要求 JSON；仅容忍完整外层 Markdown 代码围栏。
   - **说明**：一次样式分析为“一次逻辑分析请求”，遇网络重试或能力降级可能额外发包。
   - 响应结构化 JSON：
     ```json
     {
       "usable": true,
       "visual_traits": "倾斜连笔的手写艺术花体，白色字芯配柔和暗色外发光阴影，笔画较瘦长、无硬实心黑描边",
       "contrast_traits": "端正规整的无衬线黑体印刷体，白芯配紧贴硬黑描边",
       "warning": ""
     }
     ```
   - 解析失败、`usable=false`、`visual_traits` 为空或拼装后规则超 500 字时，**返回明确错误/警告，绝不覆盖用户已有 `style_rule`**。
3. **白名单 vs 黑名单差异化兜底（P1-4 + P2 亮点）**：
   - **程序由中性 `visual_traits`（+ 可选 `contrast_traits`）确定性组装最终规则**：
     - **`ExcludeMatching`（注释框黑名单，保召回优先）**：明确符合 `visual_traits` 的文字予以忽略；**难以确定或疑似常规字幕/注释时优先保留**，防止误删真字幕；
     - **`KeepMatching`（OST 框白名单，降低跨框重复优先）**：仅保留视觉样式明显匹配 `visual_traits`（允许同类花体/特效的合理变体择一匹配，不把所有细项焊死为硬性 AND）的文字，忽略明显属于常规印刷体或 `contrast_traits` 的字幕；难以确定时偏严格，前端同步展示提示“换歌/新样式/双语异字体可能漏识，可补充代表样本或微调规则”；
     - 单张样本时不得声称“跨帧稳定”，样本与对比图视觉不可区分时返回 `warning` 且不自动套用。
   - **一鱼两吃（P2 增值体验）**：因 AI 提炼的是中性的 `visual_traits`，前端缓存该次分析结果后，用户用同一组 2 张 OST 截图切换「排除这类 / 仅识别这类」或一键生成对称规则给注释框与 OST 框时，**无需再次调用 VLM、两条规则的特征词 100% 对称一致**，消除两次 AI 调用的随机偏差！

### 4.4 多区域透传与续跑策略冻结（P0-1）

- **单/多区域显式传参**：`run_with` 循环中将每个区域归一化后的 `style_rule` 显式传入 `run_single`，写入主清单 `Manifest.regions[i].style_rule` 与各任务目录清单的 `Manifest.effective_style_rule`（子目录继续保持 `regions = []`）。
- **续跑前置全量冻结校验（零区域启动前拦截）**：
  1. 续跑前先只读加载主清单及所有已存在子目录的清单；
  2. 按原区域顺序校验：区域数量、ROI、`slot`、归一化后的 `style_rule` 以及主清单 `regions[i].style_rule` 与对应子清单 `effective_style_rule` 的一致性——**任一不通过即在任何区域启动前显式拒绝续跑**，提示新建任务目录；
  3. 明确区分「未显式提交区域配置（继承清单冻结值）」与「显式提交空 `style_rule: None`（要求取消筛选，与冻结非空值冲突时拒绝续跑）」；
  4. 缺子清单且该子目录无 `results.jsonl` 等旧产物时，允许从主清单恢复该区域配置并重建；若缺子清单但已存在旧产物（`results.jsonl` 等），拒绝盲目复用；
  5. 旧清单缺 `style_rule` / `effective_style_rule` 字段均按 `None` 兼容。

### 4.5 单帧试识别异构多框隔离与 `VlmClient` 重试对齐（P0-2）

- **请求隔离单位**：因单次 VLM 请求只有一套 `SYSTEM_PROMPT`、`mode` 和 `target_language`，禁止把不同 `style_rule`（尤其是 `None` 主字幕框与有规则的注释/OST 框）混进同一次请求！
- **单帧试识别改造**：
  - 将 `PreviewOcrTarget` / `PreviewOcrSprite` 升级为命名结构体，携带稳定区域 ID、`effective_mode`、`effective_target_language`、`normalized_style_rule`；
  - 严格按 **`(effective_mode, effective_target_language, normalized_style_rule)` 分组拼图并独立请求**（异构三框各自独立请求，互不污染 `None` 框）；每组独立编号 `1..=k`，通过稳定区域 ID 与组内编号回填，单组失败不得把其他组结果错位或静默清空；
  - `VlmClient` 以不可变请求上下文贯穿 `make_body`、`send_chat`、`smoke`、拆批与降级重建路径，确保重试不丢 `style_rule`；
  - 补齐 `None + Exclude + Keep` 同帧混跑、不同语言、排序反转、单组失败隔离单测。

### 4.6 全链路同步与前端异步安全（P1-5）

- **全链路同步**：`ocr-core/types.rs` ↔ `desktop/dto.rs`（`styleRule`） ↔ 前端 `ipc/types.ts` / `lib/regions.ts` / `UnifiedRegionBar.tsx` ↔ 任务 `region_config_json` / `manifest` ↔ MCP（`tools_vision.rs` / `tools_read.rs` / `tools_control.rs`，字段 `style_rule`）。
- **异步防覆盖**：前端每次调用 `analyze_region_style_rule` 绑定 `(regionId, sampleVersion, editVersion)`；若响应返回前用户已切换/删除区域、手改规则或改动样本，迟到响应直接丢弃，绝不覆写当前编辑内容。

---

## 5. 4 步原子实施拆解（每步均走 `代码审查`）

1. **Step 1（`ocr-core` 核心模型、规范化、Prompt、VLM 透传与样式分析器）**：
   - `types.rs`：`SubtitleRegionConfig.style_rule`、`Manifest.effective_style_rule`、`normalize_style_rule`；
   - `prompt.rs`：筛选版动态 `SYSTEM_PROMPT` / `user_message_with_language`（`None` 逐字节不变、`Some` 协议隔离与规则协同）+ 样式分析专用 Prompt + 中性特征到白/黑名单规则的确定性模板渲染；
   - `vlm.rs`：不可变请求上下文透传 `style_rule`（覆盖 `send_chat` / `smoke` / 降级重试）+ 独立的 `analyze_region_style_rule` 结构化 JSON 分析器（含拼图缩放、像素解码预算与错误处理）+ 完整单元测试。
2. **Step 2（`ocr-core` 流水线多区域透传与续跑全量冻结校验）**：
   - `pipeline.rs`：单/多区域显式透传并写入 `effective_style_rule`，续跑前置全量主/子清单只读一致性校验、旧产物保护与旧清单兼容 + 单元测试。
3. **Step 3（桌面端后端 DTO、单帧试识别异构分组、分析 IPC 与 MCP 对齐）**：
   - `dto.rs`、`commands.rs`、`lib.rs`：`SubtitleRegionDto.style_rule`（`styleRule`）、单帧试识别命名结构体与按 `(mode, lang, style_rule)` 异构分组独立请求及单组容错、新增 `analyze_region_style_rule` Tauri IPC（支持前端传图或按视频时间戳+ROI 裁图）；
   - `mcp/tools_vision.rs`、`mcp/tools_read.rs`、`mcp/tools_control.rs` 全链路对齐与等价测试。
4. **Step 4（前端 UI、防异步覆写、配置往返测试与 7 道全仓门禁）**：
   - `ipc/types.ts`、`ipc/commands.ts`、`lib/regions.ts`、`UnifiedRegionBar.tsx`（及样式规则编辑/AI 贴图生成面板：支持粘贴/拖入/截取当前帧 `1~3` 样本图 + `0~2` 对比图、裁剪/预览确认、同一组特征一键切换黑/白名单模板、防迟到覆盖）；
   - 补齐配置往返与 Vitest 单测，跑通全部 7 道全仓 CI 门禁。

---

## 6. 实片回归验收清单（P1-6）

1. **固定 640 帧离线 A/B 回放**：逐帧核对原 33 帧 OST 污染帧（精确到帧 ID 与时间戳，核对全部 8 条脏字幕）与 40 帧真注释帧，再做全集 SRT 对照确认 25 条正常注释完整保留；
2. **OST 框召回与未参与生成帧验证**：另补 OST 框人工标注集（覆盖换歌、双语不同字体、仅剩 2~3 字边缘残片）与真实/合成混合帧，分别统计注释误删率、歌词漏识率、跨框重复率；
3. **异构三框试识别一致性**：同帧同时验证 `底部主字幕(None)` + `顶部注释(Exclude)` + `顶部 OST(Keep)`，确认请求按分组隔离且不污染 `None` 框。

---

## 7. 后续独立优化与衍生需求

1. **Bug 3（高优先级独立优化）**：顶部普通区域框 88.59%（567/640）纯空帧穿透排查与降本（待取证 `frame_features.json` / `decisions.jsonl` 分布后再定阈值）。
2. **Phase 2（按需）**：每批携带视觉参考样图（Few-Shot，复用当前同一套截图采集入口）。
3. **独立增强**：手动跳过时间段 / OP·ED 屏蔽区间（Skip Ranges）。
