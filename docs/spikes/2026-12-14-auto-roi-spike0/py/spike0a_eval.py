#!/usr/bin/env python3
"""Spike 0A: Model metadata, DBNet preprocessing, ONNXRuntime inference,
postprocessing, multilingual recall evaluation, baseline dump, and visualization.
"""
import hashlib
import json
import os
import time

import cv2
import numpy as np
import onnx
import onnxruntime as ort
from PIL import Image, ImageDraw, ImageFont

ROOT = "/tmp/auto-roi-spike"
SAMPLES_DIR = os.path.join(ROOT, "samples")
MODELS_DIR = os.path.join(ROOT, "models")
BASE_DIR = os.path.join(ROOT, "baseline_0a")
os.makedirs(BASE_DIR, exist_ok=True)

MEAN = np.array([0.485, 0.456, 0.406], dtype=np.float32)
STD = np.array([0.229, 0.224, 0.225], dtype=np.float32)

MODEL_SPECS = [
    {
        "key": "v4",
        "name": "ch_PP-OCRv4_det_mobile",
        "path": os.path.join(MODELS_DIR, "ch_PP-OCRv4_det_infer.onnx"),
        "url": "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.10.0/onnx/PP-OCRv4/det/ch_PP-OCRv4_det_mobile.onnx",
        "alt_url": "https://huggingface.co/SWHL/RapidOCR/resolve/main/PP-OCRv4/ch_PP-OCRv4_det_infer.onnx",
        "canvases": [(640, 384), (960, 544)],
    },
    {
        "key": "ml_dyn",
        "name": "multi_PP-OCRv3_det_mobile",
        "path": os.path.join(MODELS_DIR, "multi_PP-OCRv3_det_mobile.onnx"),
        "url": "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.10.0/onnx/PP-OCRv4/det/multi_PP-OCRv3_det_mobile.onnx",
        "alt_url": None,
        "canvases": [(640, 384), (960, 544), (960, 960)],
    },
    {
        "key": "ml_960",
        "name": "Multilingual_PP-OCRv3_det_infer",
        "path": os.path.join(MODELS_DIR, "Multilingual_PP-OCRv3_det_infer.onnx"),
        "url": "cached in /tmp/auto-roi-spike/models (fixed 960x960 export of multi_PP-OCRv3_det)",
        "alt_url": None,
        "canvases": [(960, 960)],
    },
    {
        "key": "v5",
        "name": "ch_PP-OCRv5_det_mobile",
        "path": os.path.join(MODELS_DIR, "ch_PP-OCRv5_det_mobile.onnx"),
        "url": "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.10.0/onnx/PP-OCRv5/det/ch_PP-OCRv5_det_mobile.onnx",
        "alt_url": None,
        "canvases": [(640, 384), (960, 544)],
    },
]

# Ground-truth text lines in normalized coordinates (x, y, w, h) for samples/{zh,ko,ko2,ja_en_synth}.png
GT_LINES = {
    "zh": [
        ("zh", "zh_top", "糯糯会把师兄们都带回来", 0.258, 0.630, 0.486, 0.068),
        ("zh", "zh_mid", "的", 0.478, 0.720, 0.055, 0.088),
        ("zh", "zh_bottom", "糯糯会把师兄们都带回来的", 0.275, 0.858, 0.455, 0.064),
    ],
    "ko": [
        ("zh", "ko_center", "点击输入文字", 0.465, 0.472, 0.440, 0.145),
        ("zh", "ko_bottom_zh", "所有故事都有始有终", 0.405, 0.896, 0.230, 0.055),
        ("ko", "ko_bottom_ko", "모든 이야기에는 시작이 있고 끝이 있다", 0.382, 0.960, 0.270, 0.040),
    ],
    "ko2": [
        ("zh", "ko2_top", "看来我儿子 似乎是怪物", 0.405, 0.015, 0.240, 0.055),
        ("ko", "ko2_hand1", "아무래도", 0.425, 0.275, 0.190, 0.150),
        ("ko", "ko2_hand2", "내 아들이", 0.650, 0.370, 0.250, 0.165),
        ("ko", "ko2_hand3", "괴물인 거 같다", 0.485, 0.525, 0.365, 0.215),
        ("zh", "ko2_bottom_zh", "似乎是怪物", 0.445, 0.865, 0.165, 0.072),
        ("ko", "ko2_bottom_ko", "괴물인 거 같다", 0.455, 0.930, 0.145, 0.050),
    ],
    "ja_en_synth": [
        ("ja", "ja_line1", "これは自動字幕のテストです", 0.205, 0.712, 0.590, 0.088),
        ("ja", "ja_line2", "字幕の検出精度を確認します", 0.273, 0.810, 0.452, 0.074),
        ("en", "en_line", "Auto subtitle detection test 123", 0.180, 0.912, 0.638, 0.065),
    ],
}

SAMPLES = ["zh", "ko", "ko2", "ja_en_synth"]


def generate_ja_en_synth(out_path: str):
    """Verify or synthesize JA+EN stroked subtitle test image using DroidSansFallbackFull.ttf."""
    font_path = "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf"
    if not os.path.exists(font_path):
        raise FileNotFoundError(f"Missing font: {font_path}")
    w, h = 1280, 720
    # Dark slate gradient background
    grad = np.linspace(38, 68, h, dtype=np.uint8)[:, None]
    bg = np.zeros((h, w, 3), dtype=np.uint8)
    bg[:, :, 0] = grad
    bg[:, :, 1] = (grad * 0.85).astype(np.uint8)
    bg[:, :, 2] = (grad * 0.72).astype(np.uint8)
    img = Image.fromarray(cv2.cvtColor(bg, cv2.COLOR_BGR2RGB))
    draw = ImageDraw.Draw(img)

    lines = [
        ("これは自動字幕のテストです", 58, 515, (255, 255, 255), 5),
        ("字幕の検出精度を確認します", 44, 585, (245, 225, 140), 4),
        ("Auto subtitle detection test 123", 40, 652, (255, 255, 255), 4),
    ]
    for text, size, y_top, fill, stroke in lines:
        font = ImageFont.truetype(font_path, size)
        bbox = draw.textbbox((0, 0), text, font=font, stroke_width=stroke)
        tw = bbox[2] - bbox[0]
        x = (w - tw) // 2 - bbox[0]
        draw.text((x, y_top), text, font=font, fill=fill, stroke_width=stroke, stroke_fill=(0, 0, 0))
    img.save(out_path)


def inspect_model(spec):
    path = spec["path"]
    with open(path, "rb") as f:
        data = f.read()
    sha = hashlib.sha256(data).hexdigest()
    m = onnx.load(path)
    inputs = [
        {
            "name": i.name,
            "dtype": onnx.TensorProto.DataType.Name(i.type.tensor_type.elem_type),
            "shape": [d.dim_param or d.dim_value for d in i.type.tensor_type.shape.dim],
        }
        for i in m.graph.input
    ]
    outputs = [
        {
            "name": o.name,
            "dtype": onnx.TensorProto.DataType.Name(o.type.tensor_type.elem_type),
            "shape": [d.dim_param or d.dim_value for d in o.type.tensor_type.shape.dim],
        }
        for o in m.graph.output
    ]
    return {
        "key": spec["key"],
        "name": spec["name"],
        "path": path,
        "url": spec["url"],
        "alt_url": spec["alt_url"],
        "size_bytes": len(data),
        "size_mb": round(len(data) / (1024 * 1024), 2),
        "sha256": sha,
        "opset": [(o.domain or "ai.onnx", o.version) for o in m.opset_import],
        "inputs": inputs,
        "outputs": outputs,
    }


def preprocess(img_path: str, cw: int, ch: int):
    img = cv2.imread(img_path)  # BGR
    h0, w0 = img.shape[:2]
    scale = min(cw / w0, ch / h0)
    nw = min(cw, max(32, int(round(w0 * scale / 32)) * 32))
    nh = min(ch, max(32, int(round(h0 * scale / 32)) * 32))
    resized = cv2.resize(img, (nw, nh), interpolation=cv2.INTER_LINEAR)
    canvas = np.zeros((ch, cw, 3), dtype=np.uint8)
    canvas[:nh, :nw] = resized
    x = canvas.astype(np.float32) / 255.0
    x = (x - MEAN) / STD
    x = x.transpose(2, 0, 1)[None]
    return np.ascontiguousarray(x, dtype=np.float32), {
        "w0": w0,
        "h0": h0,
        "cw": cw,
        "ch": ch,
        "nw": nw,
        "nh": nh,
        "sx": nw / w0,
        "sy": nh / h0,
    }


def db_postprocess(prob: np.ndarray, meta: dict, thresh=0.3, box_thresh=0.5, unclip=1.6):
    mask = (prob > thresh).astype(np.uint8)
    contours, _ = cv2.findContours(mask, cv2.RETR_LIST, cv2.CHAIN_APPROX_SIMPLE)
    boxes = []
    sx, sy = meta["sx"], meta["sy"]
    for c in contours:
        area = cv2.contourArea(c)
        peri = cv2.arcLength(c, True)
        if area < 20 or peri <= 0:
            continue
        cm = np.zeros_like(mask)
        cv2.drawContours(cm, [c], -1, 1, -1)
        score = float((prob * cm).sum() / max(1, cm.sum()))
        if score < box_thresh:
            continue
        d = area * unclip / peri
        x, y, w, h = cv2.boundingRect(c)
        if w < 6 or h < 6:
            continue
        x0 = max(0.0, x - d)
        y0 = max(0.0, y - d)
        x1 = min(float(meta["cw"]), x + w + d)
        y1 = min(float(meta["ch"]), y + h + d)
        if x0 >= meta["nw"] or y0 >= meta["nh"]:
            continue
        x1 = min(x1, float(meta["nw"]))
        y1 = min(y1, float(meta["nh"]))
        ox0 = max(0.0, min(meta["w0"], x0 / sx))
        oy0 = max(0.0, min(meta["h0"], y0 / sy))
        ox1 = max(0.0, min(meta["w0"], x1 / sx))
        oy1 = max(0.0, min(meta["h0"], oy1 := y1 / sy))
        if ox1 - ox0 < 2 or oy1 - oy0 < 3:
            continue
        boxes.append({
            "x": round(ox0 / meta["w0"], 4),
            "y": round(oy0 / meta["h0"], 4),
            "w": round((ox1 - ox0) / meta["w0"], 4),
            "h": round((oy1 - oy0) / meta["h0"], 4),
            "score": round(score, 3),
        })
    boxes.sort(key=lambda b: (round(b["y"], 1), b["x"]))
    return boxes


def eval_gt(sample: str, boxes: list):
    gts = GT_LINES[sample]
    matched = [False] * len(boxes)
    per_gt = []
    for lang, gid, text, gx, gy, gw, gh in gts:
        res = 200
        m = np.zeros((res, res), dtype=bool)
        gx1, gy1 = gx + gw, gy + gh
        frags = 0
        for i, b in enumerate(boxes):
            bx0, by0, bw, bh = b["x"], b["y"], b["w"], b["h"]
            bx1, by1 = bx0 + bw, by0 + bh
            cx, cy = bx0 + bw / 2, by0 + bh / 2
            if (gx - 0.015) <= cx <= (gx1 + 0.015) and (gy - 0.015) <= cy <= (gy1 + 0.015):
                matched[i] = True
            ix0, iy0 = max(bx0, gx), max(by0, gy)
            ix1, iy1 = min(bx1, gx1), min(by1, gy1)
            if ix1 > ix0 and iy1 > iy0:
                inter = (ix1 - ix0) * (iy1 - iy0)
                b_area = bw * bh
                if b_area > 0 and inter / b_area >= 0.3:
                    frags += 1
                x0 = max(0, int(np.floor((ix0 - gx) / gw * res)))
                x1 = min(res, int(np.ceil((ix1 - gx) / gw * res)))
                y0 = max(0, int(np.floor((iy0 - gy) / gh * res)))
                y1 = min(res, int(np.ceil((iy1 - gy) / gh * res)))
                m[y0:y1, x0:x1] = True
        cov = float(m.sum() / (res * res))
        per_gt.append({
            "lang": lang,
            "id": gid,
            "text": text,
            "coverage": round(cov, 4),
            "detected": cov >= 0.55,
            "fragments": frags,
        })
    extras = [boxes[i] for i in range(len(boxes)) if not matched[i]]
    return per_gt, extras


def ort_session(model_path: str, threads: int):
    so = ort.SessionOptions()
    so.intra_op_num_threads = threads
    so.inter_op_num_threads = 1
    so.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL
    so.log_severity_level = 3  # suppress shape-mismatch warning noise on ml_dyn
    t0 = time.perf_counter()
    sess = ort.InferenceSession(model_path, sess_options=so, providers=["CPUExecutionProvider"])
    load_ms = (time.perf_counter() - t0) * 1000
    return sess, load_ms


def run_timed(sess, x: np.ndarray, runs=5):
    iname = sess.get_inputs()[0].name
    sess.run(None, {iname: x})  # warmup
    ts = []
    out = None
    for _ in range(runs):
        t0 = time.perf_counter()
        out = sess.run(None, {iname: x})[0]
        ts.append((time.perf_counter() - t0) * 1000)
    return out.astype(np.float32), ts


def draw_vis(vis_rows):
    """vis_rows: list of (row_title, [(sample, boxes), ...])."""
    cw, ch = 480, 270
    header_h = 34
    pad = 6
    grid_rows = []
    for title, cols in vis_rows:
        cells = []
        for s, boxes in cols:
            im = cv2.imread(os.path.join(SAMPLES_DIR, f"{s}.png"))
            h, w = im.shape[:2]
            for i, b in enumerate(boxes):
                x0, y0 = int(b["x"] * w), int(b["y"] * h)
                x1, y1 = int((b["x"] + b["w"]) * w), int((b["y"] + b["h"]) * h)
                cv2.rectangle(im, (x0, y0), (x1, y1), (0, 230, 0), 2)
                cv2.putText(
                    im,
                    f"{i}:{b['score']:.2f}",
                    (x0 + 2, max(14, y0 - 4)),
                    cv2.FONT_HERSHEY_SIMPLEX,
                    0.45,
                    (0, 230, 0),
                    1,
                    cv2.LINE_AA,
                )
            # aspect-preserving fit inside cw x ch
            sc = min(cw / w, ch / h)
            nw, nh = int(w * sc), int(h * sc)
            rs = cv2.resize(im, (nw, nh), interpolation=cv2.INTER_AREA)
            cell = np.zeros((ch + header_h, cw, 3), dtype=np.uint8)
            cell[:header_h] = (24, 24, 24)
            cell[header_h : header_h + nh, :nw] = rs
            cv2.putText(
                cell,
                f"{title} | {s} ({len(boxes)} boxes)",
                (8, 23),
                cv2.FONT_HERSHEY_SIMPLEX,
                0.52,
                (255, 255, 255),
                1,
                cv2.LINE_AA,
            )
            cells.append(np.pad(cell, ((0, 0), (0, pad), (0, 0))))
        row_img = np.hstack(cells)
        grid_rows.append(np.pad(row_img, ((0, pad), (0, 0), (0, 0))))
    grid = np.vstack(grid_rows)
    out_vis = os.path.join(ROOT, "vis_result.png")
    cv2.imwrite(out_vis, grid)
    return out_vis, grid.shape


def main():
    synth_path = os.path.join(SAMPLES_DIR, "ja_en_synth.png")
    generate_ja_en_synth(synth_path)

    models_meta = []
    runs_out = []
    vis_selection = {}

    for spec in MODEL_SPECS:
        info = inspect_model(spec)
        sess1, load_ms = ort_session(spec["path"], threads=1)
        sess4, _ = ort_session(spec["path"], threads=4)
        info["ort_load_ms"] = round(load_ms, 2)
        models_meta.append(info)
        print(
            f"[MODEL] {info['name']:30s} {info['size_mb']:.2f}MB sha256={info['sha256'][:12]}... "
            f"in={info['inputs']} out={info['outputs']} load={load_ms:.1f}ms"
        )

        for cw, ch in spec["canvases"]:
            for s in SAMPLES:
                tag = f"{spec['key']}_{s}_{cw}x{ch}"
                img_path = os.path.join(SAMPLES_DIR, f"{s}.png")
                x, meta = preprocess(img_path, cw, ch)
                prob4d, ts1 = run_timed(sess1, x, runs=5)
                _, ts4 = run_timed(sess4, x, runs=5)
                prob = prob4d[0, 0]
                boxes = db_postprocess(prob, meta)
                per_gt, extras = eval_gt(s, boxes)

                # Save baseline artifacts for Spike 0B
                np.save(os.path.join(BASE_DIR, f"{tag}_in.npy"), x)
                np.save(os.path.join(BASE_DIR, f"{tag}_prob.npy"), prob)
                meta_rec = {
                    **meta,
                    "tag": tag,
                    "model_key": spec["key"],
                    "model_name": spec["name"],
                    "model_path": spec["path"],
                    "sample": s,
                    "ort_1t_ms": [round(t, 2) for t in ts1],
                    "ort_1t_mean_ms": round(float(np.mean(ts1)), 2),
                    "ort_4t_mean_ms": round(float(np.mean(ts4)), 2),
                    "out_shape": list(prob4d.shape),
                    "boxes": boxes,
                    "gt_eval": per_gt,
                    "extras_count": len(extras),
                }
                with open(os.path.join(BASE_DIR, f"{tag}_meta.json"), "w") as f:
                    json.dump(meta_rec, f, indent=2, ensure_ascii=False)

                runs_out.append(meta_rec)
                vis_selection[(spec["key"], f"{cw}x{ch}", s)] = boxes

                hits = sum(1 for g in per_gt if g["detected"])
                mean_cov = float(np.mean([g["coverage"] for g in per_gt]))
                print(
                    f"  {tag:28s} 1T={np.mean(ts1):6.1f}ms 4T={np.mean(ts4):5.1f}ms "
                    f"hit={hits}/{len(per_gt)} cov={mean_cov:.3f} boxes={len(boxes)} extra={len(extras)}"
                )

    # Language aggregation
    print("\n=== Per-language Summary ===")
    lang_summary = []
    for spec in MODEL_SPECS:
        for cw, ch in spec["canvases"]:
            canvas = f"{cw}x{ch}"
            subset = [r for r in runs_out if r["model_key"] == spec["key"] and r["canvas"] == canvas]
            by_lang = {}
            for r in subset:
                for g in r["gt_eval"]:
                    by_lang.setdefault(g["lang"], []).append(g)
            row = {
                "model": spec["name"],
                "key": spec["key"],
                "canvas": canvas,
                "mean_1t_ms": round(float(np.mean([r["ort_1t_mean_ms"] for r in subset])), 2),
                "mean_4t_ms": round(float(np.mean([r["ort_4t_mean_ms"] for r in subset])), 2),
                "total_extras": sum(r["extras_count"] for r in subset),
                "langs": {},
            }
            parts = []
            for lang in ["zh", "ko", "ja", "en"]:
                gs = by_lang.get(lang, [])
                hits = sum(1 for g in gs if g["detected"])
                cov = float(np.mean([g["coverage"] for g in gs])) if gs else 0.0
                frags = sum(g["fragments"] for g in gs)
                row["langs"][lang] = {
                    "hits": hits,
                    "total": len(gs),
                    "mean_cov": round(cov, 4),
                    "fragments": frags,
                }
                parts.append(f"{lang}:{hits}/{len(gs)}(cov={cov:.3f},frag={frags})")
            lang_summary.append(row)
            print(
                f"{spec['name']:30s} {canvas:8s} 1T={row['mean_1t_ms']:6.1f}ms 4T={row['mean_4t_ms']:5.1f}ms "
                f"extra={row['total_extras']:2d} | " + " ".join(parts)
            )

    vis_specs = [
        ("v4 @960x544", "v4", "960x544"),
        ("ml_dyn @960x544", "ml_dyn", "960x544"),
        ("ml_960 @960x960", "ml_960", "960x960"),
        ("v5 @960x544", "v5", "960x544"),
    ]
    vis_rows = [(title, [(s, vis_selection[(mk, canvas, s)]) for s in SAMPLES]) for title, mk, canvas in vis_specs]
    vis_path, vis_shape = draw_vis(vis_rows)
    print(f"\nWrote {vis_path} shape={vis_shape}")

    summary_path = os.path.join(ROOT, "spike0a_summary.json")
    with open(summary_path, "w") as f:
        json.dump(
            {
                "models": models_meta,
                "lang_summary": lang_summary,
                "runs": runs_out,
                "vis_result": {"path": vis_path, "shape": list(vis_shape)},
            },
            f,
            indent=2,
            ensure_ascii=False,
        )
    print(f"Wrote {summary_path}")


if __name__ == "__main__":
    main()
