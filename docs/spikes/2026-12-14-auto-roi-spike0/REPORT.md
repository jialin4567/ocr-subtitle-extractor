# Spike 0 前置技术验证报告：Auto-ROI 文本检测（PaddleOCR det）

> 日期：2026-12-14
> 工作目录：`/tmp/auto-roi-spike`（未修改 `/home/wxkk/paseo/ocr` 任何文件）
> 依据：`docs/plans/auto-roi-design.md` 的 Spike 0 退出条件（引擎 + 模型）
> 结论先行：**`ch_PP-OCRv4_det`（640×384 输入）+ `tract-onnx 0.23.11`**；无需回退 `ort`。

---

## 1. 模型获取与元信息

三个模型均来自 HuggingFace 的官方权重/社区预转换 ONNX。全部下载成功，`onnx.checker`/ORT 均可直接加载。

| 代号 | 模型 | 来源 URL | 大小 (bytes / MiB) | SHA256 |
|---|---|---|---|---|
| v4 | `ch_PP-OCRv4_det` | https://huggingface.co/SWHL/RapidOCR/resolve/main/PP-OCRv4/ch_PP-OCRv4_det_infer.onnx | 4,745,517 / 4.53 | `d2a7720d45a54257208b1e13e36a8479894cb74155a5efe29462512d42f49da9` |
| v5 | `PP-OCRv5_mobile_det` | https://huggingface.co/bukuroo/PPOCRv5-ONNX/resolve/main/ppocrv5-mobile-det.onnx | 4,748,769 / 4.53 | `d7fe3ea74652890722c0f4d02458b7261d9f5ae6c92904d05707c9eb155c7924` |
| ml | `Multilingual_PP-OCRv3_det` | https://huggingface.co/cycloneboy/Multilingual_PP-OCRv3_det_infer/resolve/main/model.onnx | 2,421,639 / 2.31 | `710f794f8920a3dc63537ad87060f0ad9997c50894d64c07fae7bd11eca61797` |

> v5 / ml 为社区导出的 ONNX（权重语义与 PaddleOCR 官方一致，但非 Paddle 官方 ONNX 发布）；v4 为 RapidOCR 使用的社区转换。生产落地建议把模型文件与 SHA256 一并入库校验。

### 1.1 输入/输出张量与算子集

| 模型 | input | output | H×W | opset | 关键算子（计数） |
|---|---|---|---|---|---|
| v4 | `x` float32 `[N,3,H,W]` | `sigmoid_0.tmp_0` `[N,1,H,W]` | **动态** | 12 | Conv×62, ConvTranspose×2, Resize×6, HardSigmoid×10, BatchNorm×3, Clip×24, Concat×1, GlobalAveragePool×10, Relu×12, Add/Div/Mul, Sigmoid×1 |
| v5 | `x` float32 `[N,3,H,W]` | `fetch_name_0` `[N,1,H,W]` | **动态** | 14 | Conv×62, ConvTranspose×2, Resize×6, **HardSwish×24**, HardSigmoid×10, Reshape×54, BatchNorm×3, Concat×1, GlobalAveragePool×10, Relu×12 |
| ml | `x` float32 `[N,3,960,960]` | `sigmoid_0.tmp_0` `[N,1,960,960]` | **固定 960×960** | 14 | Conv×72, ConvTranspose×2, Resize×6, **HardSwish×20**, HardSigmoid×8, BatchNorm×49, Relu×22 |

要点：
- v4/v5 支持任意 32 倍数动态分辨率，可直接跑 640×384 / 960×544；
- **ml 的 H/W 是静态 960×960**，不能跑 640×384/960×544，只能把画面 letterbox 到 960×960（本次按此处理）；
- 三者均含 `Resize` + `ConvTranspose`；v5/ml 额外含 `HardSwish`，正是 `tract` 兼容性最需要验证的算子。

---

## 2. `tract-onnx` vs 标准 ONNX Runtime：兼容性与数值对齐

- `tract-onnx = 0.23.11`（纯 Rust，release 构建）
- 基准：Python `onnxruntime 1.32.0`（CPU, intra_op=1），另用 Rust `ort 2.0.0-rc.15` 交叉复核
- 输入完全相同：RGB → letterbox 到目标画布 → `(x/255 - mean)/std`（ImageNet mean/std）→ CHW f32，两个引擎读同一份 `.f32`
- 后处理完全相同：`prob > 0.3` → 连通域 → 均值置信度 > 0.55 → DB unclip 1.5 → 外接框 → 映射回原图归一化坐标

### 2.1 算子兼容性结论

**全部通过。** 三个模型均被 `tract-onnx` 完整解析并成功推理，没有出现不支持算子、fallback 或 shape 推断失败。动态 H/W（v4/v5）与固定 960×960（ml）都正常。`Resize`、`ConvTranspose`、`HardSwish`、`HardSigmoid`、动态 `Reshape` 均覆盖。

### 2.2 数值对齐（每个配置 4 张真实/合成帧，5 次推理取输出）

| 模型 | 画布 | max abs diff | mean abs diff | 二值 mask IoU@0.3 | 框数 ORT/tract | 框匹配 mean best IoU |
|---|---|---|---|---|---|---|
| v4 | 640×384 | 2.15e-5 ~ 4.72e-5 | ≤ 4.7e-7 | **1.0000** | 3/3, 5/5, 7/7, 3/3 | 1.000 |
| v4 | 960×544 | 3.11e-5 ~ 4.43e-5 | ≤ 4.6e-7 | **1.0000** | 4/4, 7/7, 7/7, 3/3 | 1.000 |
| v5 | 640×384 | 3.35e-5 ~ 3.77e-5 | ≤ 1.4e-7 | **1.0000** | 6/6, 10/10, 8/8, 7/7 | 1.000 |
| v5 | 960×544 | 3.78e-5 ~ 9.43e-5 | ≤ 1.3e-7 | **1.0000** | 5/5, 13/13, 7/7, 3/3 | 1.000 |
| ml | 960×960 | 1.02e-4 ~ 4.10e-4 | ≤ 4.9e-7 | **1.0000** | 4/4, 11/11, 11/11, 7/7 | 1.000 |

- 最大绝对误差最坏 **4.1e-4**（ml 在含大量手写笔画的 ko 帧），比设计判据（框坐标 1–2px、IoU ≥ 0.95）低 1–2 个数量级；
- 二值化后前景 mask **逐像素 IoU = 1.0000**；后处理框数量与坐标完全一致，框 IoU = 1.000；
- Rust `ort` 与 Python ORT 输出 max diff 6.4e-6 ~ 1.25e-5，交叉确认基准本身稳定。

> 结论：数值上没有可观察漂移，`tract` 输出可直接作为生产结果。

### 2.3 单帧耗时（CPU，单线程，5 次均值；4 核机器）

| 模型 | 画布 | ORT 1 线程 (ms) | tract 1 线程 (ms) | tract/ORT | 36 帧 tract 预算 |
|---|---|---|---|---|---|
| v4 | 640×384 | 38.8 | **69.9** | 1.80× | **2.52 s** |
| v4 | 960×544 | 95.1 | 149.8 | 1.58× | 5.39 s |
| v5 | 640×384 | 36.8 | 68.9 | 1.87× | 2.48 s |
| v5 | 960×544 | 86.2 | 141.0 | 1.63× | 5.08 s |
| ml | 960×960 | 114.4 | 217.3 | 1.90× | 7.82 s |

- `tract` 单线程比 ORT 单线程慢约 1.6–1.9×，但 **69.9 ms/帧 @640×384**，最坏 36 帧约 2.5 s，远低于验收要求 `< 10 s`；
- 一次性开销：模型 parse 4–6 ms，`into_optimized()` 80–107 ms（进程启动时做一次，之后复用 runnable plan，不进单帧预算）；
- ORT 若放开 4 线程，960×544 约 53 ms（Rust ort 默认线程池实测），仅作为对照。

### 2.4 Rust `ort` 构建与产物（备选方案实测）

- `ort = 2.0.0-rc.15`, feature `download-binaries`，Linux x86_64 直接构建成功，**无需 cmake/本地编译 ONNX Runtime**；
- 构建期从 `~/.cache/ort.pyke.io/...` 下载静态库 `libonnxruntime.a`（107 MB）；最终 **stripped 可执行文件 23.6 MB**；
- `readelf -d` 的 NEEDED 只有 `libstdc++ / libgcc_s / libm / libc`，**没有 `libonnxruntime.so`**（本机为静态链接），因此运行期不需要额外的 ONNX Runtime DLL；
- 依赖数（unique crate）：`ort` 13 个；`tract` 95 个；
- 作为对照，`tract` stripped 可执行文件 23.6 MB（同一 hello-world 基线约 0.3 MB，二者净增量接近）；tract 的 NEEDED 甚至不需要 `libstdc++`；
- Windows 绿色版仍需在 Windows 上单独确认 `ort` 静态库与 MSVC 运行库行为（本次未做 Windows 构建）；`tract` 为纯 Rust，跨平台确定性更好。

---

## 3. 多语种真实画面检出验证

### 3.1 样本

| 样本 | 内容 | 来源/处理 |
|---|---|---|
| `zh` | 中文动画字幕（两行 + 单字行） | 从真实 App 截图裁剪视频区 1042×635 |
| `ko` | 中韩双语蓝光字幕 + 中文占位字 + 顶部台标/ROI | 真实截图裁剪 1405×683 |
| `ko2` | 顶部中文 + 中部手写韩文 3 行 + 底部中韩双语 + 台标 | 真实截图裁剪 1139×680 |
| `ja_en_synth` | 日文假名 2 行 + 英文描边 1 行 | Pillow + `DroidSansFallbackFull.ttf` / `NotoSansMono-Bold` 生成 1280×720 |

> 注意：三张真实样本本身是 App 截图，画面里带有 ROI 框手柄、时间码、台标等 **UI 叠加层**；这些不是视频内容，但在“误检”统计中会被计入。真实落地时应只输入纯视频帧，UI 类误检会消失。

### 3.2 检出率汇总（每个模型 15 条目标文本行）

| 模型 | 画布 | 中文 ZH | 韩文 KO（含手写） | 日文 JA | 英文 EN | 合计 | 用于命中的框数 | 额外框（UI/背景） |
|---|---|---|---|---|---|---|---|---|
| **v4** | **640×384** | **7/7** | **5/5** | **2/2** | **1/1** | **15/15** | **16** | **2** |
| v4 | 960×544 | 7/7 | 5/5 | 2/2 | 1/1 | 15/15 | 16 | 5 |
| v5 | 640×384 | 7/7 | 5/5 | 2/2 | 1/1 | 15/15 | 22 | 9 |
| v5 | 960×544 | 7/7 | 5/5 | 2/2 | 1/1 | 15/15 | 16 | 12 |
| ml | 960×960 | 7/7 | 5/5 | 2/2 | 1/1 | 15/15 | 26 | 7 |

- **三个模型的召回率均为 100%**（15/15），包括描边字、半透明底、手写韩文、日文假名与英文。
- 差异在**框的完整度/碎片化与误检**：
  - **v4 @640×384 最干净**：15 行文本只产生 16 个框（仅手写韩文一行被拆成 2 个），额外框仅 2 个（ROI 手柄），没有视频内容误检；
  - **v5**：韩文/英文通常一行一框，但在中文动画帧把**人物左上方的竹节/人物边缘误检为一个大文本框**（0.085, 0.117, 0.168, 0.318，score 0.98），且对截图里的 ROI 手柄/时间码更敏感（640 画布 9 个额外框）；
  - **ml**：召回同样 100%，但**碎片化最重**：英文 1 行拆成 5 个框、韩文双语行拆成 3 个框、手写 3 行拆成 11 个框；并把顶部时间码 `01:17 / 2:07:31` 识别为文本（7 个额外框）；固定 960×960 还带来 1.9× 耗时。
- 降分辨率到 640×384 对 v4 没有损失（仍 15/15），反而比 960×544 少 3 个 UI 误检（低分辨率抑制了时间码/手柄这类小字）。

### 3.3 各模型逐行归一化框坐标

坐标均为相对原图（sample 裁剪图）的 `x, y, w, h`，由 ORT 输出后处理得到；`fragments` 表示该行由几个框拼成。

### ch_PP-OCRv4_det

| sample | line | lang | detected | fragments | x | y | w | h |
|---|---|---|---|---|---|---|---|---|
| zh | zh_top | ZH | yes | 1 | 0.2722 | 0.6378 | 0.4694 | 0.0626 |
| zh | zh_mid | ZH | yes | 1 | 0.4815 | 0.7240 | 0.0497 | 0.0815 |
| zh | zh_bottom | ZH | yes | 1 | 0.2840 | 0.8631 | 0.4424 | 0.0568 |
| ko | ko_center | ZH | yes | 1 | 0.4791 | 0.4863 | 0.4147 | 0.1246 |
| ko | ko_bottom_zh | ZH | yes | 1 | 0.4115 | 0.9044 | 0.2155 | 0.0469 |
| ko | ko_bottom_ko | KO | yes | 1 | 0.3882 | 0.9635 | 0.2611 | 0.0365 |
| ko2 | ko2_top | ZH | yes | 1 | 0.4124 | 0.0235 | 0.2265 | 0.0449 |
| ko2 | ko2_hand1 | KO | yes | 1 | 0.4380 | 0.2888 | 0.1655 | 0.1227 |
| ko2 | ko2_hand2 | KO | yes | 2 | 0.6777 | 0.4164 | 0.1928 | 0.1097 |
| ko2 | ko2_hand3 | KO | yes | 1 | 0.5000 | 0.5470 | 0.3324 | 0.1835 |
| ko2 | ko2_bottom_zh | ZH | yes | 1 | 0.4529 | 0.8726 | 0.1477 | 0.0618 |
| ko2 | ko2_bottom_ko | KO | yes | 1 | 0.4632 | 0.9359 | 0.1282 | 0.0437 |
| ja_en_synth | ja_line1 | JA | yes | 1 | 0.2136 | 0.7223 | 0.5770 | 0.0665 |
| ja_en_synth | ja_line2 | JA | yes | 1 | 0.2789 | 0.8199 | 0.4432 | 0.0564 |
| ja_en_synth | en_line | EN | yes | 1 | 0.1851 | 0.9198 | 0.6288 | 0.0512 |

### PP-OCRv5_mobile_det

| sample | line | lang | detected | fragments | x | y | w | h |
|---|---|---|---|---|---|---|---|---|
| zh | zh_top | ZH | yes | 1 | 0.2678 | 0.6287 | 0.4772 | 0.0734 |
| zh | zh_mid | ZH | yes | 1 | 0.4810 | 0.7231 | 0.0496 | 0.0777 |
| zh | zh_bottom | ZH | yes | 1 | 0.2802 | 0.8532 | 0.4501 | 0.0731 |
| ko | ko_center | ZH | yes | 1 | 0.4712 | 0.4721 | 0.4316 | 0.1550 |
| ko | ko_bottom_zh | ZH | yes | 1 | 0.4094 | 0.8979 | 0.2823 | 0.0556 |
| ko | ko_bottom_ko | KO | yes | 1 | 0.3874 | 0.9641 | 0.2585 | 0.0347 |
| ko2 | ko2_top | ZH | yes | 1 | 0.4107 | 0.0187 | 0.2311 | 0.0526 |
| ko2 | ko2_hand1 | KO | yes | 1 | 0.4361 | 0.2801 | 0.1704 | 0.1401 |
| ko2 | ko2_hand2 | KO | yes | 1 | 0.6605 | 0.3858 | 0.2154 | 0.1365 |
| ko2 | ko2_hand3 | KO | yes | 2 | 0.4968 | 0.5399 | 0.3426 | 0.1951 |
| ko2 | ko2_bottom_zh | ZH | yes | 1 | 0.4479 | 0.8679 | 0.1544 | 0.0693 |
| ko2 | ko2_bottom_ko | KO | yes | 1 | 0.4618 | 0.9352 | 0.1289 | 0.0450 |
| ja_en_synth | ja_line1 | JA | yes | 1 | 0.2079 | 0.7158 | 0.5822 | 0.0831 |
| ja_en_synth | ja_line2 | JA | yes | 1 | 0.2760 | 0.8128 | 0.4471 | 0.0670 |
| ja_en_synth | en_line | EN | yes | 1 | 0.1829 | 0.9158 | 0.6322 | 0.0591 |

### Multilingual_PP-OCRv3_det

| sample | line | lang | detected | fragments | x | y | w | h |
|---|---|---|---|---|---|---|---|---|
| zh | zh_top | ZH | yes | 1 | 0.2702 | 0.6279 | 0.4659 | 0.0552 |
| zh | zh_mid | ZH | yes | 1 | 0.4816 | 0.7134 | 0.0451 | 0.0757 |
| zh | zh_bottom | ZH | yes | 1 | 0.2824 | 0.8480 | 0.4405 | 0.0579 |
| ko | ko_center | ZH | yes | 1 | 0.4786 | 0.4809 | 0.4157 | 0.1331 |
| ko | ko_bottom_zh | ZH | yes | 1 | 0.4129 | 0.9030 | 0.2127 | 0.0475 |
| ko | ko_bottom_ko | KO | yes | 3 | 0.3884 | 0.9650 | 0.2590 | 0.0329 |
| ko2 | ko2_top | ZH | yes | 2 | 0.4201 | 0.0248 | 0.2286 | 0.0410 |
| ko2 | ko2_hand1 | KO | yes | 1 | 0.4421 | 0.2887 | 0.1668 | 0.1171 |
| ko2 | ko2_hand2 | KO | yes | 2 | 0.6719 | 0.3909 | 0.2175 | 0.1410 |
| ko2 | ko2_hand3 | KO | yes | 4 | 0.5013 | 0.5431 | 0.3462 | 0.1909 |
| ko2 | ko2_bottom_zh | ZH | yes | 1 | 0.4583 | 0.8793 | 0.1511 | 0.0560 |
| ko2 | ko2_bottom_ko | KO | yes | 1 | 0.4720 | 0.9459 | 0.1268 | 0.0362 |
| ja_en_synth | ja_line1 | JA | yes | 1 | 0.2141 | 0.7232 | 0.5770 | 0.0666 |
| ja_en_synth | ja_line2 | JA | yes | 1 | 0.2807 | 0.8213 | 0.4406 | 0.0536 |
| ja_en_synth | en_line | EN | yes | 5 | 0.1839 | 0.9150 | 0.6327 | 0.0592 |



关键漏检情况：**无**。三模型在 15 条目标行上均未漏检。唯一“内容级误检”是 v5 在 `zh` 竹节处的大框。

---

## 4. 选型结论

### 4.1 引擎：`tract-onnx`（不回退 `ort`）

| 判据 | 结果 |
|---|---|
| 算子兼容（Resize / ConvTranspose / HardSwish / 动态 shape） | 全部通过，无 fallback |
| 概率图数值漂移 | max abs ≤ 4.1e-4，mean abs ≤ 5e-7 |
| 二值前景 IoU@0.3 | **1.0000** |
| 框数量/坐标一致性 | 完全一致（框 IoU 1.000） |
| 单帧性能 @640×384 | 69.9 ms（36 帧 ≈ 2.5 s） |
| 运行期原生依赖 | 纯 Rust，无 `onnxruntime` 动态库 |

结论：设计文档的“只要 tract 出现算子不支持或明显漂移就直接用 ort”的退路**不需要触发**。`tract` 在正确性上与 ORT 等价，性能满足预算，且依赖/分发最简单，**定案 `tract-onnx`**。

`ort` 作为已验证的备选：Rust 构建成功、数值与 Python ORT 一致（1.2e-5），静态链接后也只多一个 23.6 MB 自包含产物。若后续 tract 在 Windows 某机型出现未覆盖算子，可低成本切回 `ort`，接口层无需改。

### 4.2 模型：`ch_PP-OCRv4_det`，输入 **640×384**

| 维度 | v4 | v5 | ml |
|---|---|---|---|
| 体积 | 4.53 MiB | 4.53 MiB | **2.31 MiB** |
| 输入 | 动态，640×384 可用 | 动态，640×384 可用 | 固定 960×960 |
| 中文/韩文/日文/英文召回 | 15/15 | 15/15 | 15/15 |
| 框完整度 | **最好**（16 框/15 行） | 较好（22 框/15 行） | 差（26 框/15 行，碎片多） |
| 内容误检 | 无 | 1 处大误检（竹节） | 时间码误检 |
| 单帧 tract @推荐画布 | **69.9 ms** | 68.9 ms | 217.3 ms |

选 **v4 + 640×384**：
1. 四个语种 100% 召回，框最贴合且几乎不碎片化，便于后续 `(cx, cy, h)` 聚类与双字幕带判定；
2. 640×384 已足够，单帧 ~70 ms、36 帧 ~2.5 s，给两阶段抽样留足预算；
3. 比 ml 少 1.9× 耗时，且没有 ml 的固定 960×960 约束；
4. v5 虽然召回同样好，但在本批样本上出现内容级大误检，暂不作为默认；可作为后续 A/B 候选。

### 4.3 风险与后续建议

- 本批仅 4 个样本，且 3 个来自 App 截图（含 UI）。“中文模型通吃日韩”在本批成立，但不等于全语料成立；正式阶段建议按验收口径补 **中/英/日/韩各 ≥ 5 个纯视频帧**，再决定是否需要“按语种切模型”。
- 建议在 `TextDetector` 配置中把**模型路径 + 输入画布 + 阈值**做成可替换参数，默认 v4/640×384；保留 v5 作为可选后端，便于回归。
- 建议实际输入只取视频帧（不含 UI），预计 v4 的额外框会进一步降到接近 0。
- 本次未做 macOS Vision 对照（Spike 0 的另一项），该部分需要在 macOS 真机补测。

---

## 5. 产物与复现

```
/tmp/auto-roi-spike/
├── models_roi/                         # 三个 ONNX（SHA256 见上表）
├── samples/                            # zh.png ko.png ko2.png ja_en_synth.png
├── rust-spike/                         # tract-onnx 0.23.11 CLI 工程
├── rust-ort/                           # ort 2.0.0-rc.15 对照工程
├── roi_run/                            # 本次隔离运行的完整数据（防并发覆盖）
│   ├── py/spike.py                     # 预处理 + ORT 基准 + tract 调用 + 对齐
│   ├── py/quality.py                   # 语种行覆盖率/碎片化/额外框
│   ├── py/vis.py                       # 可视化
│   ├── results_raw.json                # 每个配置的 map/box 对比原始数据
│   ├── quality.json / quality.txt      # 逐行检出与漏检
│   ├── timing_map.json                 # 耗时/数值表
│   ├── detection_tables.md             # 逐行框坐标（本报告第 3.3 节）
│   └── vis_result.png                  # 3 模型 × 4 样本标注图
└── vis_result.png                      # 最终验证图（同上）
```

复现命令（关键步骤）：

```bash
# 1) 预处理 + ORT 基准 + tract 推理 + 对齐（20 个配置）
cd /tmp/auto-roi-spike/roi_run && python3 py/spike.py
# 2) 检出质量统计
python3 py/quality.py
# 3) 可视化
python3 py/vis.py
# 4) Rust 单模型手跑
/tmp/auto-roi-spike/rust-spike/target/release/rust-spike \
  models_roi/ch_PP-OCRv4_det_infer.onnx work/v4_zh_640x384_in.f32 640 384 5 /tmp/out.f32
```

---

## 6. 一句话结论

**Auto-ROI 的检测后端可用 `tract-onnx 0.23.11` + `ch_PP-OCRv4_det`（640×384）落地：算子全兼容、与 ORT 的二值前景 IoU=1.0000、框完全一致，单帧 ~70 ms；中/韩/日/英 15/15 行全部检出，且框最干净，无需引入 `ort` 原生依赖。**
