# Spike 0 归档：Auto-ROI 文本检测（2026-12-14）

> 原始工作目录：`/tmp/auto-roi-spike`（临时目录，已于归档后清理）
> 目的：保留 Auto-ROI 引擎/模型选型的报告、质量数据与复现脚本，避免 `/tmp` 重启丢失。
> 默认模型已入库：`crates/ocr-core/assets/models/ppocrv5_mobile_det.onnx`
> （SHA256 `d7fe3ea74652890722c0f4d02458b7261d9f5ae6c92904d05707c9eb155c7924`）

## ⚠️ 结论以 `spike0a_summary.json` 为准

`REPORT.md`（16:09）基于带 UI 的应用截图样本，结论是 **v4 @640×384**；
`spike0a_summary.json` / `spike0a_summary`（16:40）改用纯视频帧并修正了坐标映射，结论是
**v5 @960×544：15/15 行全命中，0 漏检，覆盖率 0.87–0.99**，与 `PROGRESS.md` 一致。
阅读 `REPORT.md` 时请以本说明与 `spike0a_summary.json` 覆盖其第 4/6 节结论。

## 文件清单

| 文件 | 内容 |
| :--- | :--- |
| `REPORT.md` | Spike 0 完整报告（引擎兼容性、数值对齐、耗时、逐行框坐标；结论段已被 spike0a 更新） |
| `spike0a_summary.json` | **最终评测数据**：3 模型 × 5 配置 × 4 纯视频场景，含逐行 coverage/IoU/extras 与模型 SHA |
| `boxes_appendix.md` / `detection_tables.md` | 各模型逐行检出框坐标与可视化附录 |
| `quality.json` | 早期截图样本的逐行检出/碎片化/额外框统计 |
| `eval_lang.json` / `eval_lang.log` | 早期多语种汇总（截图 + 视频帧过渡版本） |
| `models.json` / `model_info.json` | 三个候选模型的来源 URL、SHA256、opset、I/O 张量、算子统计 |
| `timing_map.json` | ORT / tract 逐配置耗时与数值差 |
| `results_raw.json` | 20 个对齐配置的原始概率图/框对比数据 |
| `analysis.txt` | 逐配置 max diff、mask IoU、框数/框 IoU 文本表 |
| `run_spike2.log` / `run_log.txt` | tract 对照运行日志（含 parse/opt 耗时） |
| `vis_result.png` | 3 模型 × 4 样本的检测框可视化 |
| `samples/` | 4 张纯视频帧/合成样本（video1_zh、video2_ko、video3_ko2、ja_en_synth） |
| `py/` | 复现脚本：`spike.py`、`run_spike2.py`、`spike0a_eval.py`、`spike0a_verify.py` 等 |

## 关键结论速查

- **模型**：`PP-OCRv5_mobile_det`（HF `bukuroo/PPOCRv5-ONNX`），4.53 MiB，FP32，opset 14，动态 H/W；
- **引擎**：`tract-onnx 0.23.11`，20/20 配置零算子错误，与 ORT 二值 mask IoU = 1.0000；
- **精度**：纯视频帧 15/15 行命中；v4@640 与 v5@640 均 14/15；ml 14/15；
- **耗时**：tract 单线程 v5@960×544 ≈ 144–165 ms/帧，v5@640×384 ≈ 71 ms/帧；
- **未选**：v4（最新样本 14/15）、ml（固定 960×960、最慢、碎片化最重）、ort（无精度收益、额外原生依赖）。

## 复现

脚本中的 `ROOT` 仍指向 `/tmp/auto-roi-spike`，重跑前需把本目录内容还原到该路径，
并按 `models.json` 的 URL 重新下载模型、核对 SHA256。归档未包含
`rust-spike/target`（1.2 GB）、`work/` 与 `baseline*`（约 1 GB 的 f32/npy 中间数据）。
