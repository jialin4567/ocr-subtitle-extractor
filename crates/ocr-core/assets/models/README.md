# 内置模型资产（Auto-ROI 检测与行级语种分类）

本目录存放 Auto-ROI 自动框选使用的 PaddleOCR 文本检测（DBNet）ONNX 模型，以及行级语种分类使用的 PaddleOCR 轻量文本识别（SVTR/CTC）ONNX 模型与词表。
两套模型均通过 `include_bytes!` / `include_str!` 内嵌进 `ocr-core`，供文本检测与轻量语种判定使用；完整高精度字幕识别仍走现有 VLM 管线。

## 默认文本检测模型（Auto-ROI）

| 项 | 值 |
| :--- | :--- |
| 文件 | `ppocrv6_tiny_det.onnx` |
| 模型 | `PP-OCRv6_tiny_det`（PP-OCRv6 tiny det ONNX） |
| 大小 | 1,780,590 bytes / 1.70 MiB |
| SHA256 | `193bab7a04fca699a6c82e6abb5b81bdb28177f0abd4062552b04908dafb19f8` |
| 来源 | <https://huggingface.co/PaddlePaddle/PP-OCRv6_tiny_det_onnx/resolve/main/inference.onnx>（官方仓库 `PaddlePaddle/PP-OCRv6_tiny_det_onnx`） |
| 格式 | ONNX，IR 10，opset 14，FP32（未量化） |
| 输入 | `x`，float32，`[N, 3, H, W]`，H/W 动态（按 32 的倍数） |
| 输出 | `fetch_name_0`，float32，`[N, 1, H, W]` 概率图 |
| 许可证 | Apache-2.0（官方 HF 模型卡标注） |

## 默认文本识别模型（行级语种分类）

| 项 | 值 |
| :--- | :--- |
| 模型文件 | `ppocrv6_tiny_rec.onnx` |
| 词表文件 | `ppocrv6_tiny_rec_dict.txt`（6,904 个字符，每行 1 个字符） |
| 模型 | `PP-OCRv6_tiny_rec`（PP-OCRv6 tiny rec ONNX） |
| 大小 | `4,462,639` bytes / 4.26 MiB（模型）；`27,156` bytes（词表） |
| 模型 SHA256 | `9ef676d6ed3c88256a2d92c640c44f25b0c40947e111b14b8be8f594091563e6` |
| 词表 SHA256 | `c5cbe34ef40c29c4df07ed012bf96569cb69a2d2a01a07027e9f13cb832bd9cd` |
| 来源 | <https://huggingface.co/PaddlePaddle/PP-OCRv6_tiny_rec_onnx/resolve/main/inference.onnx>（词表提取自同仓 `inference.yml` 的 `PostProcess.character_dict`） |
| 格式 | ONNX FP32（CTCLabelDecode，总类别数 `6906` = `blank(0)` + `6904` 词表 + 末尾空格 `' '(6905)`） |
| 输入 | `x`，float32，`[N, 3, 48, W]`，固定高 `48`，宽 `W` 动态 |
| 输出 | `fetch_name_0`，float32，`[N, T, 6906]` softmax 概率序列 |
| 许可证 | Apache-2.0（官方 HF 模型卡标注） |

### 识别模型动态宽度预处理与 `tract-onnx` 加载说明

- **裁剪与缩放**：将归一化文本框映射到像素坐标并外扩约框高 8%（至少 2 px，夹紧在图像边界内），按固定高度 `48` 等比缩放（不压扁长行；缩放后宽上限 `960`）。
- **动态宽度对齐**：`target_w = ceil_to_8(scaled_w).clamp(32, 960)`（向上对齐到 8 的倍数，最小 `32`、最大 `960`），右侧超出 `scaled_w` 部分在归一化前/后保持清零（与 PaddleOCR `RecResizeImg` 右侧补 0 一致）。
- **通道与归一化**：按 OpenCV **BGR** 通道顺序、`(x / 255.0 - 0.5) / 0.5` 归一化为 `[1, 3, 48, target_w]` CHW float32。
- **单计划符号宽度加载**：与检测模型相同，该模型由 PaddleOCR 导出，必须显式开启 `.with_ignore_value_info(true)`；使用 `m.symbols.sym("W")` 构造单个符号维度输入 `[1, 3, 48, TDim::Sym(w_sym)]`，即可编译一份 `RunnableModel` 复用任意动态宽度，无需按宽度缓存多份优化计划：

```rust
let mut model = tract_onnx::onnx()
    .with_ignore_value_info(true)
    .model_for_read(&mut cursor)?;
let w_sym = model.symbols.sym("W");
model.set_input_fact(
    0,
    InferenceFact::dt_shape(
        f32::datum_type(),
        tvec![1.into(), 3.into(), 48.into(), TDim::Sym(w_sym)],
    ),
)?;
let plan = model.into_optimized()?.into_runnable()?;
```

### 预处理 / 后处理约定（Spike 0 实测口径）

- 图像 letterbox 到目标画布（`640x384` 或 `960x544`），resize 尺寸取 32 的倍数，空白补 0；
- `/255` 后按 ImageNet mean `[0.485, 0.456, 0.406]`、std `[0.229, 0.224, 0.225]` 归一化，CHW float32；
- **脚本按 OpenCV BGR 顺序喂入**（PaddleOCR det 默认口径），Rust 侧实现必须保持一致；
- 框回映射分别使用 `sx = nw / w0`、`sy = nh / h0`（resize 后宽高可能各向异性）；
- 整帧检测默认概率阈值 `0.3`、框内平均置信度阈值 `0.5`、DB unclip `1.6`；
- 轻量 ROI 有无文本判定（`detect_roi_has_text`）：宽等比缩放到 ≤640，右下补零到 32 倍数且最小高 64，使用宽松阈值 `prob_thresh=0.2`、`box_thresh=0.3`。

### `tract-onnx` 加载注意事项

该模型由 PaddlePaddle 2.x 导出为 ONNX IR 10，输出 `value_info` 中带有 `ConvTranspose_459_o0__d0` 等非常规符号维度。
使用 `tract-onnx 0.23.11` 加载时**必须显式设置 `.with_ignore_value_info(true)`**：

```rust
tract_onnx::onnx()
    .with_ignore_value_info(true)
    .model_for_read(&mut cursor)?
    .with_input_fact(0, InferenceFact::dt_shape(f32::datum_type(), tvec![1, 3, h, w]))?
    .into_optimized()?
    .into_runnable()?
```

否则 tract 会因输出 value_info 与图内推导 shape 不一致而解析/检查失败。忽略 value_info 后实际推理输出仍为
`[1, 1, H, W]`，与 ONNX Runtime 数值一致。

### 实测对比结论（`/tmp/auto-roi-v6-bench`）

- **模型横评**（4 个纯视频/合成样本、15 条 GT 行）：
  - 整帧 `640x384`（`thresh=0.3, box_thresh=0.5, unclip=1.6`）：`v6_tiny` 14/15 命中、平均覆盖率 0.887、ORT 单线程约 17.7 ms/帧；
    旧 `v5_mobile` 14/15、覆盖率 0.905、约 36.6 ms/帧；`v6_small` 14/15、覆盖率 0.932、约 51.6 ms/帧。
  - 窄 ROI 条带（原生分辨率）：`v6_tiny` 在 4 组阈值/pad 配置下均 **15/15 召回、0/8 负样本误报**；
    `v5_mobile` 为 14/15 召回、0–2/8 误报；`v6_small` 为 15/15 召回但 1–3/8 误报。
  - 结论：选择 **`PP-OCRv6_tiny_det`** —— 体积仅 1.70 MiB（较 v5_mobile 4.53 MiB 减少约 62%）、
    推理更快、ROI 过滤零误报，整帧精度与 v5 持平（均仅漏 1 条极短 overlay，可由后续聚类/人工微调兜底）。
- **tract-onnx 0.23.11 vs ONNX Runtime 数值对齐（v6_tiny）**：
  - 4 个输入尺寸（`640x384` / `960x544` / `640x96` / `640x64`）二值前景 mask（阈值 0.3）**IoU 全部 = 1.0000**；
  - 概率图最大绝对误差 ≤ `2.34e-5`，平均绝对误差 ~`1e-7`；
  - tract 单线程 release 实测约 **36 ms/帧 @640x384**、**78 ms/帧 @960x544**（首次加载+优化约 100 ms，之后按画布尺寸缓存 plan）；
  - 未发现算子兼容问题，零原生依赖，因此继续使用纯 Rust `tract-onnx`。
- 归档报告：`docs/spikes/2026-12-14-auto-roi-spike0/REPORT.md`（Spike 0 方法论与样本）；
  v6 对比原始数据位于 `/tmp/auto-roi-v6-bench/`（临时目录，未入库）。

## 备选模型（未入库，按需下载并核对 SHA256）

| 代号 | 模型 | 大小 | SHA256 | 来源 |
| :--- | :--- | ---: | :--- | :--- |
| v4 | `ch_PP-OCRv4_det_infer.onnx` | 4,745,517 B / 4.53 MiB | `d2a7720d45a54257208b1e13e36a8479894cb74155a5efe29462512d42f49da9` | <https://huggingface.co/SWHL/RapidOCR/resolve/main/PP-OCRv4/ch_PP-OCRv4_det_infer.onnx> |
| ml | `Multilingual_PP-OCRv3_det_infer.onnx`（固定 960×960） | 2,421,639 B / 2.31 MiB | `710f794f8920a3dc63537ad87060f0ad9997c50894d64c07fae7bd11eca61797` | <https://huggingface.co/cycloneboy/Multilingual_PP-OCRv3_det_infer/resolve/main/model.onnx> |

## 许可证

模型权重来自 PaddleOCR 官方体系（`PaddlePaddle/PP-OCRv6_tiny_det_onnx` 与 `PaddlePaddle/PP-OCRv6_tiny_rec_onnx`，Apache-2.0）；
随应用分发前请复核上游仓库的许可证与署名要求。

## 校验

```bash
cd crates/ocr-core/assets/models
sha256sum -c SHA256SUMS
```
