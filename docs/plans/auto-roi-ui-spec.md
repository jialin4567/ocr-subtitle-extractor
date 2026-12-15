# 「自动框选 + 多字幕框管理 + 就近字幕对照」UI / 交互 / 数据模型设计规范

全程只读。我读了 [App.tsx](/home/wxkk/paseo/ocr/apps/desktop/src/App.tsx)、[PreviewCanvas.tsx](/home/wxkk/paseo/ocr/apps/desktop/src/components/preview/PreviewCanvas.tsx)、[RegionSettingsBar.tsx](/home/wxkk/paseo/ocr/apps/desktop/src/components/preview/RegionSettingsBar.tsx)、[RoiLayer.tsx](/home/wxkk/paseo/ocr/apps/desktop/src/components/preview/RoiLayer.tsx)、[RoiLayer.module.css](/home/wxkk/paseo/ocr/apps/desktop/src/components/preview/RoiLayer.module.css)、[PreviewOcrBar.tsx](/home/wxkk/paseo/ocr/apps/desktop/src/components/preview/PreviewOcrBar.tsx)、[AlignmentPicker.tsx](/home/wxkk/paseo/ocr/apps/desktop/src/components/preview/AlignmentPicker.tsx)、[SubtitleWrapPicker.tsx](/home/wxkk/paseo/ocr/apps/desktop/src/components/preview/SubtitleWrapPicker.tsx)、[RoiPresets.tsx](/home/wxkk/paseo/ocr/apps/desktop/src/components/preview/RoiPresets.tsx)、[useProject.ts](/home/wxkk/paseo/ocr/apps/desktop/src/store/useProject.ts)、[useToast.ts](/home/wxkk/paseo/ocr/apps/desktop/src/store/useToast.ts)、[types.ts](/home/wxkk/paseo/ocr/apps/desktop/src/ipc/types.ts)、[QueuePanel.tsx](/home/wxkk/paseo/ocr/apps/desktop/src/components/queue/QueuePanel.tsx)、[tokens.css](/home/wxkk/paseo/ocr/apps/desktop/src/styles/tokens.css) 和 [auto-roi-design.md](/home/wxkk/paseo/ocr/docs/plans/auto-roi-design.md)。

---

## 0. 落地前必须确认的冲突和依赖

| # | 问题 | 现状 | 建议 |
|---|---|---|---|
| R1 | **自动填充语言** | auto-roi-design.md §2 非目标第 1 条写的是「不做语种分类 `cls`」，只用检测模型 det 拿不到语言 | 前端按可选字段 `detected_language?` 设计。后端不返回就保持「自动」。macOS 可以用 `VNRecognizeTextRequest` 的识别结果顺带判断语种，Win/Linux 要另外加一步轻量识别。**由主控决定是否把语种判断纳入范围** |
| R2 | **3～6 个框需要后端支持** | `EnqueueTasksRequest` / `TaskDto` 只有 `roi` + `secondary_roi` 两个框 | 新增可选字段 `regions?: SubtitleRegionDto[]`。前端先探测后端能力，**后端不支持时 `MAX_REGIONS = 2`**，界面保持一致 |
| R3 | **对照字幕怎么对应到框** | SRT 不带标签；ASS 只有 `{\anN}`，两个框都是 `an2` 时分不出来 | 建议后端导出 ASS 时给每个框单独一个样式名 `Style: R1…R6`，前端按样式名精确对应；`\an` 和顺序只做兜底（见 §6.2） |
| R4 | **Delete 键冲突** | QueuePanel 已经用 Delete/Backspace 移除「待开始」里的视频 | 删框快捷键只在焦点位于 `RoiLayer` 或 `RegionList` 内时生效，并且要 `stopPropagation` |
| R5 | **撤销需要 Toast 支持按钮** | `toast.*` 只接受 `(message, details)` 两个参数 | 小幅扩展：`toast.success(msg, details?, { action?: { label, onClick } })`，5 秒后消失 |
| R6 | **等待中任务的区域不能改** | 任务入队后 ROI 就固定了 | 「应用到其他任务」覆盖等待中任务时，需要后端提供 `update_task_regions` IPC。没有这个接口时只覆盖待开始视频（见 §5） |

---

## 1. 布局总览

`RegionSettingsBar` 改成 **`RegionPanel`**，放在原位置（画布上方，选了 PGS 轨时照旧隐藏）。时间轴和试识别栏继续紧贴在画布下方。

```
┌─ RegionPanel ───────────────────────────────────────────────────────────────┐
│ ⚙区域设置 1920×1080 │ [✨自动框选] [＋添加字幕框] [预设▾] │ [⧉应用到其他任务]  │
│                                              ☐隐藏检测结果   3/6  [⌃收起] │  ← Toolbar 32px
├─────────────────────────────────────────────────────────────────────────────┤
│▌■1 框1  [简体中文▾·检测]  X[ 192] Y[ 918] 宽[1536] 高[ 130]px  [框1:下中▾] [包装:无▾] [🗑删除] │ ← 激活行
│ ■2 框2  [英语    ▾]       X[ 192] Y[ 806] 宽[1536] 高[ 100]px  [框2:下中▾] [包装:()▾] [🗑删除] │
│ ■3 框3  [自动    ▾]       X[  96] Y[  43] 宽[1728] 高[ 108]px  [框3:上中▾] [包装:无▾] [🗑删除] │
└─────────────────────────────────────────────────────────────────────────────┘  ← 列表最多显示 3.5 行，超出后内部滚动
┌─ PreviewCanvas ─────────────────────────────────────────────────────────────┐
│        ┌─框3────────────────────────┐                        00:12 / 23:40  │
│        └────────────────────────────┘                                      │
│        ▌框3 对照文本（贴在框正下方）                                         │
│                                                                             │
│        ▌框2 对照文本 ┐ 两框相邻，对照条合并成一组                            │
│        ▌框1 对照文本 ┘ 下方空间不够，整组翻到框上方                          │
│        ┌─框2────────────────────────┐                                      │
│        ├─框1────────────────────────┤                                      │
│        └────────────────────────────┘                                      │
└─────────────────────────────────────────────────────────────────────────────┘
  Timeline / VideoInfoBar / PreviewOcrBar（试识别·框1 ●）   ← 位置不变
```

- **收起状态**：点 `⌃收起` 后列表折叠成一行摘要 `■1 ■2 ■3`（彩色小方块，点击即选中对应框），把高度留给画布。收起状态存 `localStorage`。
- **列表高度**：`max-height: calc(3.5 * var(--region-row-h))`，露出半行提示还能往下滚。

### 1.1 窄窗口适配（RegionPanel 上用 `container-type: inline-size`）

| 容器宽度 | 工具栏 | 列表行 |
|---|---|---|
| ≥ 820px | 图标 + 文字 | 单行（如上图） |
| 560–819px | 图标 + 文字；「预设」并入 `…` 菜单 | **两行**：第 1 行是色块、名称、语言、对齐、包装、删除；第 2 行缩进 22px 放 X/Y/宽/高 |
| < 560px | 只显示图标，Tooltip 给出完整名称；`3/6` 保留 | 两行；删除按钮只显示图标；语言下拉宽度降到 72px |

---

## 2. 视觉规范

### 2.1 6 色调色板（追加到 tokens.css，浅色/深色共用一套）

画布永远是深色底，所以描边统一用 Apple 深色系的高亮色。列表色块加一圈 1px `--border-strong` 描边，保证白底上也看得清。

| 槽位 | 名称 | `--region-N` | `--region-N-weak`（行底色 / 检测框填充） | `--region-N-on`（色块里的数字颜色） |
|---|---|---|---|---|
| 1 | 蓝 | `#0A84FF` | `rgba(10,132,255,.14)` | `#FFFFFF` |
| 2 | 橙 | `#FF9F0A` | `rgba(255,159,10,.16)` | `#1D1D1F` |
| 3 | 绿 | `#30D158` | `rgba(48,209,88,.16)` | `#1D1D1F` |
| 4 | 紫 | `#BF5AF2` | `rgba(191,90,242,.16)` | `#FFFFFF` |
| 5 | 红 | `#FF453A` | `rgba(255,69,58,.16)` | `#FFFFFF` |
| 6 | 青 | `#64D2FF` | `rgba(100,210,255,.18)` | `#1D1D1F` |

- 兼容：`--roi-stroke` 改为 `var(--region-1)`，`--roi-secondary-stroke` 改为 `var(--region-2)`，旧样式不受影响。
- 红色框和删除按钮的危险色看起来接近，所以删除按钮**平时是中性灰**，只在悬停时显示 `--danger`。

### 2.2 其他新增 token

```css
--region-row-h: 32px;            /* 列表单行高度（控件 28px + 上下各 2px） */
--region-stroke: 1.5px;          /* 未激活框描边 */
--region-stroke-active: 2px;     /* 激活框描边 + 1px 白色内描边（沿用 --roi-inner） */
--det-miss-stroke: rgba(255,255,255,.55);  /* 未命中检测框 */
--det-miss-fill: rgba(255,255,255,.06);
--cmp-gap: 6px;                  /* 对照条与框的间距 */
--cmp-stack-gap: 4px;            /* 同组对照条之间的间距 */
--cmp-bar-w: 3px;                /* 对照条左侧色条宽度 */
```

### 2.3 画布层级（z-index，从低到高）

| 层 | 内容 | z | pointer-events |
|---|---|---|---|
| 0 | `<img>` 帧 | 0 | none |
| 1 | `RegionMask`（SVG 暗色遮罩，每个框处挖洞，规则 evenodd） | 1 | none |
| 2 | `DetectionLayer`（检测框叠加） | 2 | none（P1 阶段） |
| 3 | 未激活的框 | 3 | auto |
| 4 | 激活框 + 8 个控制点 + 尺寸气泡 | 4 | auto |
| 5 | `ComparisonLayer` 对照条 | 5 | **none**，不妨碍拖拽 |
| 6 | 时间戳徽章 | 6 | none |

> 现在只有主框用 `box-shadow: 0 0 0 9999px` 做遮罩。框多了以后改成单个 SVG 遮罩，避免叠加多层后画面越来越黑。

---

## 3. 多字幕框列表（`RegionList` / `RegionRow`）

### 3.1 行结构（从左到右）

| 元素 | 规格 | 交互 |
|---|---|---|
| 激活指示 | 左侧 3px 色条，颜色 `--region-N`，只在激活行显示；激活行背景 `--region-N-weak` | — |
| 色块 + 序号 | 14×14、圆角 4px，数字 10px/600，颜色 `--region-N-on`；后面跟文字 `框N`（12px） | 点击行内任意空白处 = 选中 |
| 语言 | 用 `ui/Select`，宽 96px；选项：`自动 / 简体中文 / 繁体中文 / 英语 / 日语 / 韩语` | 值来自自动检测时，后面跟一个 `·检测` 小字（`--text-2`, 10px），Tooltip 显示「由自动框选检测，可修改」；用户手动改过就不再显示 |
| X / Y / 宽 / 高 | 复用 `RoiPixelInputs` 现有逻辑（不打断输入、失焦时夹紧到合法范围），每个输入框宽 56px，隐藏数字步进箭头，后面跟单位 `px` | 输入框获得焦点时自动选中这一行；`aria-label` 写成 `框N X (px)` |
| 对齐 | `<AlignmentPicker label="框N">`，现有组件直接复用 | — |
| 首尾包装 | `<SubtitleWrapPicker label="框N">`（原来的「主语 / 副语」标签统一改成「框N」） | — |
| 删除 | `ghost` 按钮，`Trash2` 14px + 文字「删除」（窄宽度时只显示图标），24px 高，`aria-label="删除框N"` | **一键删除，不弹确认**，用撤销 Toast 兜底（§3.4） |
| 告警（条件出现） | `⚠` 图标，放在序号后面 | 与其他框 IoU > 0.5：「与框2 高度重叠，可能重复识别」。宽或高 < 8px：「框太小，可能无法识别」 |

### 3.2 编号和颜色：按固定槽位分配

- 每个框有一个固定槽位 `slot ∈ 0..5`，**颜色和名称 `框{slot+1}` 都跟着槽位走，不随列表位置变化**。
- 删除框2 后剩下框1、框3，**框3 的颜色和名称都不变**（画布、ASS 样式和对照条的对应关系保持稳定）。
- 新增的框占用**最小的空闲槽位**（刚才删掉框2，下一个新框就是框2 / 橙色）。
- 列表按槽位升序排列。

### 3.3 选中和画布联动

- 状态 `activeRegionId`：点击某行或画布上的某个框就选中它，按 Esc 或点击画布空白处取消选中。
- **只有激活框显示 8 个控制点和尺寸气泡**；未激活框只显示描边和角标，仍然可以按住整体拖动（按下时先选中再移动）。6 个框同时显示控制点会很乱，所以这样处理。
- 角标沿用现有 `.label` 样式，`border-color` 改为 `--region-N`；激活框的角标背景用 `--region-N`，文字用 `--region-N-on`。
- 键盘：Tab 在各个框之间切换；方向键微调激活框（Shift 加大步长，沿用现有逻辑）；Delete/Backspace 删除获得焦点的框（注意 R4）。
- 新建框：
  - 没有任何框时，在画布上拖拽 = 新建框1（等同现有行为）；
  - 已经有框时，**Alt/Option + 拖拽**新建（还没满 6 个的前提下），避免点空白处取消选中时误建框；
  - 提示文案：「Alt + 拖拽可新增字幕框」，只在第一次选中框时出现一次。

### 3.4 空状态和删除

- **允许删到 0 个框。** 空列表显示一行虚线占位：
  > 暂无字幕框 · 点击「✨自动框选」或「＋添加字幕框」，也可以直接在画面上拖拽框选
- 0 个框时的联动：画布显示现有提示「在画面上拖拽，框选字幕区域」；`开始提取` 的 `startHint` 显示「请至少保留 1 个字幕框」；试识别禁用。
- 删除后弹出 Toast：「已删除框2」+【撤销】（只保留最近一次快照）。
- 「重置」（在预设菜单里）= **清空全部框**，同样弹出撤销 Toast。

### 3.5 顶部工具栏

| 动作 | 规格 | 禁用 / 状态 |
|---|---|---|
| ✨自动框选 | `secondary` 按钮 | 运行中变成「取消 · 12/36」并显示环形进度（开启减少动效时只显示文字）；详细状态机见 §4 |
| ＋添加字幕框 | `ghost` | 满 6 个时禁用，Tooltip「最多 6 个字幕框」；自动框选运行中禁用 |
| 预设 ▾ | 下拉菜单：`底部单行` / `底部双语区` / 分隔线 / `重置（清空全部）` | 预设**只改激活框的位置和大小**，保留它的语言、对齐和包装；没有框时直接新建框1。和当前框位置一致的预设显示 ✓ |
| ⧉应用到其他任务 | `ghost` | 禁用条件见 §5.4 |
| ☐隐藏检测结果 | 复选框（不用 Switch，和「隐藏」的语义一致） | 还没跑过自动框选时禁用，Tooltip「先运行自动框选」 |
| `3/6` | 等宽字体、`--text-2` | 后端不支持多框时显示 `2/2` |

> 原来的「双框区」开关**移除**，改为由框数推导 `dualRoi = regions.length >= 2`。费用估算文案改成「N 个框区（N 套识别）」，需要同时修改 App.tsx 里的 `estimateDetail`。

### 3.6 新框的默认位置

按顺序找第一个与现有框 IoU < 0.1 的位置：
1. `{0.1, 0.86, 0.8, 0.1}`（底部）
2. `{0.05, 0.04, 0.9, 0.1}`（顶部，与 `DEFAULT_SECONDARY_ROI` 一致）
3. `{0.1, 0.45, 0.8, 0.1}`（中部）
4. `{0.1, 0.72, 0.8, 0.1}`

都占用了就取中部再错开 +0.03。默认对齐按框中心 y 决定：小于 0.33 为 `an8`，大于 0.66 为 `an2`，其余为 `an5`。语言为「自动」，包装为空，新框自动成为激活框。

---

## 4. 自动框选

### 4.1 状态机（按视频分别保存：`autoRoiByVideo[path]`）

```
            点击自动框选
  idle ───────────────────▶ running{phase, done, total}
   ▲                          │  │  │  │
   │       用户取消/切换视频    │  │  │  └─ 出错 ─────▶ error{message}   保留原有框，工具栏内显示红字 + toast.error
   ├──────── cancelled ◀──────┘  │  │
   │                             │  └─ 0 条字幕带 ────▶ empty            toast.info「未检测到字幕区，请手动框选」
   │                             └──── ≥1 条字幕带 ───▶ success{bands, samples}
   │                                                     │ 替换当前视频的框（保存撤销快照）
   └────────────── 再次点击 / 换视频 ◀───────────────────┘ 自动显示检测结果（复选框取消勾选）
```

- `phase` 文案：`抽帧中` / `检测中` / `聚类中`，按钮 Tooltip 显示「检测中 · 12/36 帧」。
- **运行中锁定区域编辑**：列表行、画布拖拽、添加、预设和应用全部禁用（降低不透明度，`aria-disabled`），但**允许拖动时间轴看画面**。理由是结果返回后会替换整组框，锁定比事后解决冲突更清楚。
- 切换视频时自动取消；回到这个视频时保留它的 `success` 结果和检测框。

### 4.2 结果怎么写回

1. 最多取 **4 条**字幕带（按 `score` 从高到低）。多出的给提示：「另有 N 条低置信候选未添加，可在检测结果中查看」。
2. **槽位分配**：框1 = 底部主字幕带（和旧的「主框 = 底部」保持一致），其余按 y 从上到下依次分配框2、框3、框4。
3. 每个框的属性：
   - `language` = `detected_language ?? "auto"`；有检测值时 `languageSource = "detected"`。
   - `alignment` = 后端的 `alignment_hint`，没有就按 §3.6 的 y 规则推导。
   - `wrap`：和旧框 IoU > 0.3 的沿用旧框的包装设置，否则为空（符合原方案「自动结果不改用户包装」）。
4. 整组替换后弹出 Toast：「已自动框选 3 个字幕框」+【撤销】。
5. 底部紧邻的双语两行：沿用 auto-roi-design.md §5.7「能合则合」，**默认合并成一个框**，这一行显示一个小标签 `双语合并`，点击标签菜单中的「拆分为两个框」（需要后端返回 `sub_rois`，P2）。

### 4.3 检测结果叠加层（`DetectionLayer`）

- 显示哪一帧的检测框：取离当前 `timeMs` 最近的抽样帧，**时间差 ≤ 1.5s** 时显示它的检测框；超出时只用虚线显示字幕带外框，并在画布左下角给出小提示「当前帧无检测样本」。
- **命中框**：1.5px 实线，颜色 `--region-N`（N = 它所属框的槽位），填充 `--region-N-weak`。
- **未命中框**（台标、杂字）：1px `--det-miss-stroke`，填充 `--det-miss-fill`。
- P2：工具栏在检测完成后显示「样本 3/16 ‹ ›」用来跳转抽样帧；Alt + 点击检测框可以剔除误命中，前端用剩余命中框重新算外接矩形（不重新推理）。

---

## 5. 「应用到其他任务」

### 5.1 覆盖范围

| 目标 | 是否覆盖 | 说明 |
|---|---|---|
| **待开始视频**（`videos` 里还没入队的） | ✅ 默认勾选 | 写入目标视频自己的区域配置 |
| **队列中·等待中**（`status === "waiting"`） | ✅ 默认勾选（**后端有 `update_task_regions` 时才出现**） | 没有这个接口时不显示这一组，只在底部注明一行 |
| probing / extracting / recognizing / paused / partial / done / error | ❌ 不显示 | 汇总成一行：「进行中/已完成的 K 个任务不受影响」。**暂停（paused）和部分失败（partial）明确排除**，因为改区域会破坏续跑 |
| 选了 PGS 轨的视频 | 显示，默认**不勾选** | 标注「PGS 直出，不使用框区」 |
| 当前视频本身 | 不显示 | — |

### 5.2 交互：确认浮层（锚定在按钮下方，宽 360px，不是全屏模态）

```
┌ 应用到其他任务 ──────────────────────────────┐
│ 将复制 3 个字幕框（位置/语言/对齐/包装）       │
│ ■1 ■2 ■3   来源：EP01.mkv 1920×1080           │
├──────────────────────────────────────────────┤
│ [全选] [仅同比例]                             │
│ 待开始 (4)                                    │
│  ☑ EP02.mkv   1920×1080                       │
│  ☑ EP03.mkv   1440×1080  ⚠ 比例差 25.0%       │
│  ☑ EP04.mkv   1920×1080                       │
│  ☐ EP05.mkv   PGS 直出，不使用框区             │
│ 队列中·等待中 (2)                              │
│  ☑ EP06.mkv   1920×1080                       │
│  ☑ EP07.mkv   1920×1080                       │
├──────────────────────────────────────────────┤
│ ⚠ 1 个视频宽高比差异 >5%，按比例复制后位置可能偏移，建议逐个检查 │
│ 进行中/已完成的 2 个任务不受影响               │
│                      [取消]  [应用到 5 个视频]  │
└──────────────────────────────────────────────┘
```

- 列表最大高度 240px，超出滚动；Esc 或点击外部关闭；打开时焦点落在主按钮上。
- **宽高比判断**：`dev = |(tw/th) / (sw/sh) − 1| > 0.05`，前端直接用 `VideoMetaDto` 计算，不需要调 IPC。这里以**当前来源视频**为基准，不是导入时的首个视频。告警只提示、不拦截；「仅同比例」会一键取消勾选这些视频。
- 复制方式：按**归一化坐标**原样复制（不做 letterbox 换算）。每个框生成新的 `id`，`slot`、语言、对齐、包装不变。目标视频原有配置**整组覆盖**。
- 已覆盖的待开始视频在 QueuePanel 里显示一排小彩点 `●●●`（P2），方便识别哪些视频是自定义区域。

### 5.3 结果反馈

- 全部成功：`toast.success("已应用到 5 个视频", "其中 1 个宽高比不同，请检查")`，第二句只在有告警时出现。
- 部分失败（等待中任务更新失败）：`toast.error("3 个已应用，2 个失败", "<第一条错误>")`。
- 这个操作不提供撤销，靠确认浮层把关。

### 5.4 禁用状态（按优先级取第一条显示在 Tooltip）

1. 只有 1 个视频：「当前项目只有 1 个视频」
2. 0 个框：「请先添加字幕框」
3. 自动框选运行中：「自动框选进行中」
4. 没有可应用的目标：「没有可应用的视频（其余任务已开始）」

---

## 6. 字幕对照：多条同时显示，贴在各自框旁

### 6.1 数据：从单条改成多条

- 现在 `comparisonCue` 用 `find` 只取一条。改为 `cues.filter(c => t >= c.start_ms && t <= c.end_ms)`。在校对视图里有选中条目时，选中条目必须显示，其余同时间的条目也一起显示。
- 新组件 `ComparisonLayer`，接收 `items: { regionId; slot; text; alignment }[]`（旧的 `comparisonText` 先保留，作为只有单框时的兼容入口）。

### 6.2 对照条怎么对应到框（`routeCuesToRegions`，纯函数，放在 `lib/comparison.ts`）

按优先级依次尝试：
1. ASS 样式名 `R1…R6` 或 `框1…框6` → 精确匹配槽位（依赖 R3）。
2. 从原始文本解析 `{\anN}`（**在 `stripAssTags` 之前**）→ 找对齐方式相同的框：
   - 只有 1 个 → 直接对应；
   - 有多个（比如框1、框2 都是 `an2`）→ 同一 `\an` 的多条字幕按在文件里的顺序，对应到按 y 从上到下排序的这几个框。
3. 没有标签（SRT 或旧任务）：
   - 只有 1 条 → 激活框，没有激活框时取槽位最小的框；
   - 多条 → 按顺序依次分配到按 y 排序的框；
   - 比框多的条目合并到最后一个框，用换行拼接。
4. 同一个框收到多条字幕 → 合并成一个对照条，用 `\n` 分隔。

### 6.3 定位算法（`layoutComparison`，纯函数，可单独测试）

输入：画面尺寸 W×H（px），每个有文字的框的像素矩形，以及**实测**的对照条宽高。实测流程：第一次以 `visibility:hidden` 渲染并用 `useLayoutEffect` 读取尺寸，算好位置后再显示；`ResizeObserver` 或字号变化时重新测量。

```
1. 按 roi.y 升序排列有文字的框 B[]
2. 分组：相邻两框 Bi、Bi+1 满足以下两条就归为同一组
      · 水平重叠 ≥ 30%（以较窄的框为基准）
      · 上下间距 < Bi 对照条高度 + 2×gap      // 两框之间放不下一个对照条
3. 每组堆叠高度 S = Σh + (n−1)·stackGap，组内对照条按框的上下顺序排列
4. 先尝试放在下方：top = 组的最下沿 + gap
      能放下的条件：top + S ≤ H − 4，且不碰到下一组的框或已经放好的对照条
   放不下就翻到上方：bottom = 组的最上沿 − gap
      能放下的条件：组的最上沿 − gap − S ≥ 4，且不碰到其他框或对照条
   两边都放不下：选空间大的一边，把位置夹紧到画面内（允许压住视频画面，但不压其他对照条）
5. 水平方向：每个对照条以自己框的中心 x 居中
      max-width = clamp(框宽, 40%W, 92%W)，left 夹紧到 [4, W−4−宽度]
6. 再检查一遍和已放好的对照条有没有重叠：有重叠就沿当前方向推开，最后再夹紧一次
```

对照场景检查：
- **顶部框、中部框**：放在正下方。
- **底部单框**（y + h ≈ 0.95）：下方空间不够，翻到正上方。
- **底部双行**（框2 紧贴框1）：归为一组，下方放不下，整组放在框2 上方，从上到下依次是 `框2 对照`、`框1 对照`，顺序和框一致。
- **顶部框 + 底部双行**：分成两组，各自按上面的规则放，互不干扰。

> ⚠ 行为变化：现在的规则是框中心 > 0.55 就放上方，新规则改为「优先放下方，放不下才翻上方」。框在 y = 0.8 左右、下方还有空间时，对照条会从上方改到下方。[PreviewCanvas.test.tsx](/home/wxkk/paseo/ocr/apps/desktop/src/components/preview/PreviewCanvas.test.tsx) 里相关断言需要同步更新。

### 6.4 对照条样式（在现有 `.comparison` 上增量修改）

- 左侧色条：`border-left: var(--cmp-bar-w) solid var(--region-N)`，同时 `padding-left` 加 2px。
- 同时显示 ≥ 2 条时，文字前加一个 12px 色块，里面是数字 N，作为序号标识；只有 1 条时不加，和现在的样子一致。
- 文字对齐跟随框的对齐方式：`an1/4/7` 左对齐，`an3/6/9` 右对齐，其余居中。
- 字号：所有对照条共用 `comparisonFontSize`。PreviewOcrBar 里的 `A- / xxpx / A+` 和持久化逻辑不变。
- 拖动某个框时，**隐藏这个框的对照条**，松手后重新计算位置，避免跟着抖动。
- 无障碍：`role="note"`，`aria-label="框N 字幕对照"`。

---

## 7. 数据模型（向后兼容）

### 7.1 前端类型（新增 `lib/regions.ts`）

```ts
export const MAX_REGIONS = 6;          // 运行时：后端不支持多框时为 2
export const AUTO_MAX_REGIONS = 4;
export type RegionSlot = 0 | 1 | 2 | 3 | 4 | 5;
export type RegionLanguage = "auto" | "zh-Hans" | "zh-Hant" | "en" | "ja" | "ko";

export interface SubtitleRegion {
  id: string;                 // 作为 React key 和选中标识；复制到其他视频时重新生成
  slot: RegionSlot;           // 决定颜色和「框N」名称
  roi: RoiDto;                // 归一化坐标 0..1
  language: RegionLanguage;
  languageSource: "default" | "detected" | "user";
  alignment: SubtitleAlignment;
  wrap: SubtitleWrap;
  origin: "manual" | "auto" | "preset" | "legacy" | "applied";
  autoScore?: number;
}

export interface VideoRegionConfig {
  regions: SubtitleRegion[];  // 按 slot 升序
  activeRegionId?: string;
  sourceAspect: number;       // 编辑时的宽/高，用于宽高比告警
  updatedAt: number;
  appliedFrom?: string;       // 来源视频路径
}
```

### 7.2 store 演进（`useProject`）

```ts
regionsByVideo: Record<string, VideoRegionConfig>;
projectDefault: VideoRegionConfig;   // 没有自己配置的视频显示这一份
autoRoiByVideo: Record<string, AutoRoiState>;
detectionHidden: boolean;
regionUndo?: { path: string; snapshot: VideoRegionConfig; label: string };

// 动作
addRegion(roi?) / removeRegion(id) / updateRegion(id, patch) / setActiveRegion(id?)
replaceRegions(regions, { undoLabel }) / undoRegions()
applyPresetToActive(roi) / clearRegions()
runAutoRoi() / cancelAutoRoi()
applyRegionsTo(paths: string[]): Promise<{ applied: string[]; failed: ImportFailure[]; warned: string[] }>
```

- **按视频保存，首次编辑时复制一份**：视频没有自己的配置时显示 `projectDefault`，**在这个视频上第一次编辑时**才复制成它自己的配置；每次编辑也同步更新 `projectDefault`。这样从不切换视频的用户，行为和现在「全局共用一个框」完全一样。
- `removeVideos` 时一起删掉对应的 `regionsByVideo` 和 `autoRoiByVideo`。
- **迁移期的兼容接口**：`roi` / `setRoi` / `secondaryRoi` / `dualRoi` 等旧字段保留为由当前视频的 regions 推导出来的值（`regions[0]` 对应主框，`regions[1]` 对应副框），这样旧测试和试识别栏可以分批迁移。
- 数据先只存在内存里（`videos` 本身也不持久化），后续需要时再把 `projectDefault` 写入 settings。

### 7.3 新旧字段映射

```ts
regionsFromLegacy({ roi, dualRoi, secondaryRoi, primaryAlignment, secondaryAlignment, primaryWrap, secondaryWrap })
  → [slot0 = roi（hasRoi 时）, slot1 = secondaryRoi（dualRoi 时）]，origin 为 "legacy"

regionsToLegacy(regions)  // 按 slot 排序
  → roi = r[0]?.roi;  primary_alignment / primary_wrap = r[0]
    secondary_roi = r[1]?.roi;  secondary_alignment / secondary_wrap = r[1]
```

- **入队**（`EnqueueTasksRequest`）：始终填写旧字段，供旧后端使用；同时附带 `regions?: SubtitleRegionDto[]`（snake_case：`slot, roi, language, alignment, wrap`）。后端收到 `regions` 时优先用它。
- **按配置分组入队**：沿用 App.tsx 里现有的 PGS 分组方式，把 `(pgsIndex, hash(regions))` 作为分组键，同一组调用一次 `startQueue`。
- **读取任务**：`task.regions ?? regionsFromLegacy(task)`，用于对照条对应关系和颜色显示。
- **试识别**：只识别**激活框**，按钮文字改为「试识别 · 框N ●」（彩色圆点），传入这个框的 `roi`、`wrap` 和 `language`，避免一次触发 6 次 API 调用。

### 7.4 自动框选 IPC（前端需要的格式）

```ts
detect_auto_roi(req: { path: string; max_regions: 4; ffmpeg_path?: string; ffprobe_path?: string })
  → { bands: { roi: RoiDto; score: number; detected_language?: RegionLanguage;
               alignment_hint?: SubtitleAlignment; kind: "single" | "bilingual_merged"; sub_rois?: RoiDto[] }[];
      samples: { time_ms: number; boxes: { x: number; y: number; w: number; h: number;   // 归一化坐标
                                           confidence: number; band_index: number | null }[] }[];
      backend: string; elapsed_ms: number }
event  "auto-roi://progress"  { path, phase: "sampling" | "detecting" | "clustering", done, total }
cancel_auto_roi({ path })
```

---

## 8. 组件拆分

| 组件 / 模块 | 职责 | 来源 |
|---|---|---|
| `RegionPanel` | 容器：工具栏 + 列表 + 收起状态 + 容器查询 | 替代 `RegionSettingsBar` |
| `RegionToolbar` | 自动框选、添加、预设、应用、隐藏检测、计数 | 新建；`RoiPresets` 改成下拉菜单 |
| `AutoRoiButton` | 按钮状态机和进度环 | 新建 |
| `RegionList` / `RegionRow` | 行布局、选中、空状态 | 新建；从 RegionSettingsBar 抽出 `RoiPixelInputs` 复用 |
| `RegionLanguageSelect` | 语言下拉 + 「·检测」标记 | 基于 `ui/Select` |
| `ApplyRegionsPopover` | 目标列表、比例告警、确认 | 新建 |
| `RegionLayer` | N 个框，只有激活框显示控制点，Alt + 拖拽新建 | 由 `RoiLayer` 泛化；`RoiBox` 的 `tone` 改为 `slot` |
| `RegionMask` | SVG 挖洞遮罩 | 新建 |
| `DetectionLayer` | 检测框叠加（命中 / 未命中） | 新建 |
| `ComparisonLayer` | 多条对照条，先测量再定位 | 从 PreviewCanvas 抽出 |
| `lib/regions.ts` | 类型、调色板、槽位分配、默认位置、新旧映射、IoU | 新建 |
| `lib/comparison.ts` | `routeCuesToRegions`、`layoutComparison`（纯函数） | 新建 |
| `useToast` | 增加 `action` 参数 | 小改 |

### 建议的落地顺序

1. **P1-a**（后端不变，`MAX_REGIONS = 2`）：数据模型 + 新旧映射，列表界面，RegionLayer / Mask，按视频保存，应用到其他任务（只覆盖待开始视频），多条对照条的定位。
2. **P1-b**（依赖 R2 / R3）：放开到 6 个框，加入 `regions` 字段和 ASS 样式名对应。
3. **P1-c**（依赖 auto-roi 阶段 1）：自动框选按钮 + DetectionLayer。
4. **P2**：剔除检测框、抽样帧跳转、双语合并后拆分、队列小彩点、覆盖等待中任务（依赖 R6）。

### 测试要点

- 槽位复用：删除框2 后新建的框还是框2。
- 列表输入和画布拖拽双向同步。
- 0 个框时的空状态，以及开始提取被拦截。
- 满 6 个时添加按钮禁用。
- 自动框选状态机：取消、出错时保留原有框、撤销。
- 应用到其他任务：过滤范围、宽高比告警、单视频时禁用。
- `layoutComparison` 覆盖这几个场景：顶部框、底部单框翻上方、底部双行合并成组、顶部 + 底部共存、窄画面夹紧。
- `routeCuesToRegions` 覆盖：按样式名、按 `\an`、多框同 `\an` 按顺序、SRT 无标签兜底。
- Delete 键只在区域范围内生效，不触发 QueuePanel 的删除。
