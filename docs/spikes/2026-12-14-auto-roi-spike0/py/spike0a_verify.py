#!/usr/bin/env python3
"""Spike 0A: PaddleOCR det ONNX model verification, DBNet pre/post-processing,
multilingual (zh/ko/ja/en) detection & timing benchmark, and baseline export.
Pure Python + ONNX Runtime (no Rust compilation).
"""
import hashlib
import json
import os
import time
import cv2
import numpy as np
import onnx
import onnxruntime as ort

ROOT = '/tmp/auto-roi-spike'
BASELINE_DIR = os.path.join(ROOT, 'baseline')
os.makedirs(BASELINE_DIR, exist_ok=True)

MEAN = np.array([0.485, 0.456, 0.406], dtype=np.float32)
STD = np.array([0.229, 0.224, 0.225], dtype=np.float32)

SAMPLES = [
    ('video1_zh', 'samples/video1_zh.png', 'ZH anim'),
    ('video2_ko', 'samples/video2_ko.png', 'ZH+KO BD + watermark'),
    ('video3_ko2', 'samples/video3_ko2.png', 'ZH+KO + top + handwriting'),
    ('ja_en_synth', 'samples/ja_en_synth.png', 'JA(kana/kanji)+EN synth'),
]

MODELS = [
    {
        'key': 'v4',
        'name': 'ch_PP-OCRv4_det',
        'path': 'models/ch_PP-OCRv4_det_infer.onnx',
        'url': 'https://huggingface.co/SWHL/RapidOCR/resolve/main/PP-OCRv4/ch_PP-OCRv4_det_infer.onnx',
        'canvases': [(640, 384), (960, 544)],
    },
    {
        'key': 'ml',
        'name': 'Multilingual_PP-OCRv3_det',
        'path': 'models/Multilingual_PP-OCRv3_det_infer.onnx',
        'url': 'https://huggingface.co/cycloneboy/Multilingual_PP-OCRv3_det_infer/resolve/main/model.onnx',
        'canvases': [(960, 960)],
    },
    {
        'key': 'v5',
        'name': 'PP-OCRv5_mobile_det',
        'path': 'models/ppocrv5_mobile_det.onnx',
        'url': 'https://huggingface.co/bukuroo/PPOCRv5-ONNX/resolve/main/ppocrv5-mobile-det.onnx',
        'canvases': [(640, 384), (960, 544)],
    },
]


def inspect_model(m):
    fpath = os.path.join(ROOT, m['path'])
    data = open(fpath, 'rb').read()
    sha256 = hashlib.sha256(data).hexdigest()
    model = onnx.load(fpath)
    inputs = [
        {
            'name': i.name,
            'dtype': int(i.type.tensor_type.elem_type),
            'shape': [d.dim_param or d.dim_value for d in i.type.tensor_type.shape.dim],
        }
        for i in model.graph.input
    ]
    outputs = [
        {
            'name': o.name,
            'dtype': int(o.type.tensor_type.elem_type),
            'shape': [d.dim_param or d.dim_value for d in o.type.tensor_type.shape.dim],
        }
        for o in model.graph.output
    ]
    return {
        'key': m['key'],
        'name': m['name'],
        'local_path': fpath,
        'url': m['url'],
        'size_bytes': len(data),
        'size_mib': round(len(data) / (1024 * 1024), 2),
        'size_mb': round(len(data) / 1e6, 2),
        'sha256': sha256,
        'inputs': inputs,
        'outputs': outputs,
    }


def preprocess(path, cw, ch):
    img = cv2.imread(path)  # BGR, matching PaddleOCR DecodeImage(img_mode='BGR')
    h0, w0 = img.shape[:2]
    scale = min(cw / w0, ch / h0)
    nw = max(32, int(round(w0 * scale / 32)) * 32)
    nh = max(32, int(round(h0 * scale / 32)) * 32)
    nw, nh = min(nw, cw), min(nh, ch)
    resized = cv2.resize(img, (nw, nh), interpolation=cv2.INTER_LINEAR)
    canvas = np.zeros((ch, cw, 3), dtype=np.uint8)
    canvas[:nh, :nw] = resized
    x = canvas.astype(np.float32) / 255.0
    x = (x - MEAN) / STD
    x = x.transpose(2, 0, 1)[None]
    meta = {
        'w0': w0, 'h0': h0,
        'cw': cw, 'ch': ch,
        'nw': nw, 'nh': nh,
        'sx': nw / w0, 'sy': nh / h0,
    }
    return np.ascontiguousarray(x, dtype=np.float32), meta


def make_session(fpath, threads):
    so = ort.SessionOptions()
    so.intra_op_num_threads = threads
    so.inter_op_num_threads = 1
    so.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL
    t0 = time.perf_counter()
    sess = ort.InferenceSession(fpath, sess_options=so, providers=['CPUExecutionProvider'])
    load_ms = (time.perf_counter() - t0) * 1000.0
    return sess, load_ms


def run_bench(sess, x, warmup=2, runs=8):
    in_name = sess.get_inputs()[0].name
    for _ in range(warmup):
        sess.run(None, {in_name: x})
    ts = []
    out = None
    for _ in range(runs):
        t0 = time.perf_counter()
        out = sess.run(None, {in_name: x})[0]
        ts.append((time.perf_counter() - t0) * 1000.0)
    return out.astype(np.float32), ts


def db_postprocess(prob, meta, thresh=0.3, box_thresh=0.5, unclip=1.6):
    mask = (prob > thresh).astype(np.uint8)
    contours, _ = cv2.findContours(mask, cv2.RETR_LIST, cv2.CHAIN_APPROX_SIMPLE)
    boxes = []
    sx, sy = meta['sx'], meta['sy']
    for c in contours:
        area = cv2.contourArea(c)
        peri = cv2.arcLength(c, True)
        if area < 16 or peri <= 0:
            continue
        cm = np.zeros_like(mask)
        cv2.drawContours(cm, [c], -1, 1, -1)
        score = float((prob * cm).sum() / max(1, cm.sum()))
        if score < box_thresh:
            continue
        d = area * unclip / peri
        x, y, w, h = cv2.boundingRect(c)
        if w < 5 or h < 5:
            continue
        x0 = max(0.0, x - d)
        y0 = max(0.0, y - d)
        x1 = min(float(meta['cw']), x + w + d)
        y1 = min(float(meta['ch']), y + h + d)
        if x0 >= meta['nw'] or y0 >= meta['nh']:
            continue
        x1 = min(x1, float(meta['nw']))
        y1 = min(y1, float(meta['nh']))
        ox0 = max(0.0, min(float(meta['w0']), x0 / sx))
        ox1 = max(0.0, min(float(meta['w0']), x1 / sx))
        oy0 = max(0.0, min(float(meta['h0']), y0 / sy))
        oy1 = max(0.0, min(float(meta['h0']), y1 / sy))
        if ox1 - ox0 < 2 or oy1 - oy0 < 3:
            continue
        boxes.append({
            'x': round(ox0 / meta['w0'], 4),
            'y': round(oy0 / meta['h0'], 4),
            'w': round((ox1 - ox0) / meta['w0'], 4),
            'h': round((oy1 - oy0) / meta['h0'], 4),
            'score': round(score, 3),
        })
    boxes.sort(key=lambda b: (round(b['y'], 1), b['x']))
    return boxes


# Ground-truth text regions (normalized x, y, w, h) verified per clean video image.
# Note: Only subtitle/handwritten text targets are scored for recall; UI pills / timestamps / watermarks
# are tracked separately as non-subtitle detections or extras.
GT = {
    'video1_zh': [
        ('zh', 'overlay line1 糯糯会把师兄们都带回来', 0.278, 0.681, 0.445, 0.068),
        ('zh', 'overlay line2 的', 0.483, 0.768, 0.036, 0.072),
        ('zh', 'bottom subtitle 糯糯会把师兄们都带回来的', 0.292, 0.903, 0.415, 0.064),
    ],
    'video2_ko': [
        ('zh', 'center overlay 点击输入文字', 0.464, 0.453, 0.452, 0.145),
        ('zh', 'bottom zh 所有故事都有始有终', 0.376, 0.869, 0.246, 0.061),
        ('ko', 'bottom ko 모든 이야기에는 시작이 있고 끝이 있다', 0.351, 0.941, 0.298, 0.044),
    ],
    'video3_ko2': [
        ('zh', 'top zh 看来我儿子 似乎是怪物', 0.392, 0.036, 0.218, 0.044),
        ('zh', 'bottom zh 似乎是怪物', 0.435, 0.883, 0.137, 0.060),
        ('ko', 'bottom ko 괴물인 것 같다', 0.443, 0.947, 0.125, 0.039),
        ('ko', 'handwriting 아무래도', 0.411, 0.293, 0.164, 0.132),
        ('ko', 'handwriting 내 아들이', 0.625, 0.395, 0.112, 0.137),
        ('ko', 'handwriting 괴물인 거 같다', 0.468, 0.546, 0.356, 0.185),
    ],
    'ja_en_synth': [
        ('ja', 'kana これは自動字幕のテストです', 0.207, 0.714, 0.585, 0.087),
        ('ja', 'kanji 字幕の検出精度を確認します', 0.275, 0.812, 0.449, 0.072),
        ('en', 'en Auto subtitle detection test 123', 0.182, 0.915, 0.634, 0.062),
    ],
}


def iou(a, b):
    ax0, ay0, ax1, ay1 = a[0], a[1], a[0] + a[2], a[1] + a[3]
    bx0, by0, bx1, by1 = b[0], b[1], b[0] + b[2], b[1] + b[3]
    ix0, iy0 = max(ax0, bx0), max(ay0, by0)
    ix1, iy1 = min(ax1, bx1), min(ay1, by1)
    inter = max(0.0, ix1 - ix0) * max(0.0, iy1 - iy0)
    union = a[2] * a[3] + b[2] * b[3] - inter
    return inter / union if union > 0 else 0.0


def coverage(gt, boxes):
    gx0, gy0, gw, gh = gt
    gx1, gy1 = gx0 + gw, gy0 + gh
    res = 200
    m = np.zeros((res, res), dtype=bool)
    for b in boxes:
        bx0, by0, bw, bh = b
        bx1, by1 = bx0 + bw, by0 + bh
        if min(bx1, gx1) <= max(bx0, gx0) or min(by1, gy1) <= max(by0, gy0):
            continue
        x0 = int(np.floor((max(bx0, gx0) - gx0) / gw * res))
        x1 = int(np.ceil((min(bx1, gx1) - gx0) / gw * res))
        y0 = int(np.floor((max(by0, gy0) - gy0) / gh * res))
        y1 = int(np.ceil((min(by1, gy1) - gy0) / gh * res))
        m[max(0, y0):min(res, y1), max(0, x0):min(res, x1)] = True
    return float(m.sum() / (res * res))


def evaluate(sample_key, boxes):
    gts = GT[sample_key]
    b_rects = [[b['x'], b['y'], b['w'], b['h']] for b in boxes]
    matched = [False] * len(b_rects)
    details = []
    by_lang = {}
    for lang, desc, x, y, w, h in gts:
        cov = coverage((x, y, w, h), b_rects)
        best_iou = max((iou((x, y, w, h), br) for br in b_rects), default=0.0)
        hit = bool(cov >= 0.6)
        for i, br in enumerate(b_rects):
            if iou((x, y, w, h), br) >= 0.25 or coverage((x, y, w, h), [br]) >= 0.85:
                matched[i] = True
        details.append({
            'lang': lang, 'desc': desc, 'cov': round(cov, 3),
            'best_iou': round(best_iou, 3), 'hit': hit,
        })
        by_lang.setdefault(lang, []).append(cov)
    extras = [boxes[i] for i in range(len(boxes)) if not matched[i]]
    return {
        'n_gt': len(gts),
        'hits': int(sum(1 for d in details if d['hit'])),
        'mean_cov': round(float(np.mean([d['cov'] for d in details])), 3),
        'n_boxes': len(boxes),
        'n_extras': len(extras),
        'extras': extras,
        'details': details,
        'by_lang': {k: [round(v, 3) for v in vs] for k, vs in by_lang.items()},
    }


def main():
    model_infos = [inspect_model(m) for m in MODELS]
    runs = []

    for m in MODELS:
        fpath = os.path.join(ROOT, m['path'])
        sess_1t, load_ms_1t = make_session(fpath, threads=1)
        sess_4t, load_ms_4t = make_session(fpath, threads=4)
        for (cw, ch) in m['canvases']:
            for skey, srel, sdesc in SAMPLES:
                spath = os.path.join(ROOT, srel)
                x, meta = preprocess(spath, cw, ch)
                prob_1t, ts_1t = run_bench(sess_1t, x, warmup=2, runs=8)
                _, ts_4t = run_bench(sess_4t, x, warmup=2, runs=8)

                prob2d = prob_1t[0, 0]
                boxes = db_postprocess(prob2d, meta)
                ev = evaluate(skey, boxes)

                tag = f"{m['key']}_{skey}_{cw}x{ch}"
                # Save baseline .npy & JSON for Spike 0B comparison
                in_npy = os.path.join(BASELINE_DIR, f"{tag}_input.npy")
                prob_npy = os.path.join(BASELINE_DIR, f"{tag}_prob.npy")
                meta_json = os.path.join(BASELINE_DIR, f"{tag}_ref.json")
                np.save(in_npy, x)
                np.save(prob_npy, prob2d)
                with open(meta_json, 'w') as f:
                    json.dump({
                        'tag': tag,
                        'model': m['name'],
                        'sample': skey,
                        'image_path': spath,
                        'meta': meta,
                        'input_shape': list(x.shape),
                        'prob_shape': list(prob2d.shape),
                        'prob_min': float(prob2d.min()),
                        'prob_max': float(prob2d.max()),
                        'prob_mean': float(prob2d.mean()),
                        'boxes': boxes,
                    }, f, indent=2)

                rec = {
                    'tag': tag,
                    'mkey': m['key'],
                    'model': m['name'],
                    'canvas': f'{cw}x{ch}',
                    'sample': skey,
                    'sample_desc': sdesc,
                    'ort_1t_mean_ms': round(float(np.mean(ts_1t)), 2),
                    'ort_1t_min_ms': round(float(np.min(ts_1t)), 2),
                    'ort_1t_max_ms': round(float(np.max(ts_1t)), 2),
                    'ort_4t_mean_ms': round(float(np.mean(ts_4t)), 2),
                    'ort_4t_min_ms': round(float(np.min(ts_4t)), 2),
                    'boxes': boxes,
                    'eval': ev,
                    'baseline_input_npy': in_npy,
                    'baseline_prob_npy': prob_npy,
                    'baseline_ref_json': meta_json,
                }
                runs.append(rec)
                missed = [d['desc'] for d in ev['details'] if not d['hit']]
                print(
                    f"{tag:30s} 1T={rec['ort_1t_mean_ms']:6.1f}ms 4T={rec['ort_4t_mean_ms']:6.1f}ms "
                    f"hit={ev['hits']}/{ev['n_gt']} meanCov={ev['mean_cov']:.3f} "
                    f"boxes={ev['n_boxes']} extras={ev['n_extras']} missed={missed}",
                    flush=True,
                )

    # Per-model per-language summary
    lang_summary = []
    for m in MODELS:
        for (cw, ch) in m['canvases']:
            cstr = f'{cw}x{ch}'
            sub = [r for r in runs if r['mkey'] == m['key'] and r['canvas'] == cstr]
            by_l = {}
            for r in sub:
                for l, vs in r['eval']['by_lang'].items():
                    by_l.setdefault(l, []).extend(vs)
            lang_rec = {}
            for l in ['zh', 'ko', 'ja', 'en']:
                vs = by_l.get(l, [])
                if vs:
                    lang_rec[l] = {
                        'hit': int(sum(1 for v in vs if v >= 0.6)),
                        'total': len(vs),
                        'recall': round(sum(1 for v in vs if v >= 0.6) / len(vs), 3),
                        'mean_cov': round(float(np.mean(vs)), 3),
                    }
            lang_summary.append({
                'mkey': m['key'],
                'model': m['name'],
                'canvas': cstr,
                'ort_1t_mean_ms': round(float(np.mean([r['ort_1t_mean_ms'] for r in sub])), 2),
                'ort_4t_mean_ms': round(float(np.mean([r['ort_4t_mean_ms'] for r in sub])), 2),
                'total_hit': int(sum(r['eval']['hits'] for r in sub)),
                'total_gt': int(sum(r['eval']['n_gt'] for r in sub)),
                'total_extras': int(sum(r['eval']['n_extras'] for r in sub)),
                'by_lang': lang_rec,
            })

    print('\n=== Per-Language Recall Summary (hit @ cov >= 0.60) ===')
    for s in lang_summary:
        parts = [f"{l}:{v['hit']}/{v['total']}(cov={v['mean_cov']:.3f})" for l, v in s['by_lang'].items()]
        print(
            f"{s['model']:26s} {s['canvas']:8s} "
            f"1T={s['ort_1t_mean_ms']:5.1f}ms 4T={s['ort_4t_mean_ms']:5.1f}ms "
            f"all={s['total_hit']}/{s['total_gt']} extras={s['total_extras']:2d} | " + ' '.join(parts)
        )

    summary_path = os.path.join(ROOT, 'spike0a_summary.json')
    with open(summary_path, 'w') as f:
        json.dump({
            'models': model_infos,
            'lang_summary': lang_summary,
            'runs': runs,
        }, f, indent=2)
    print('wrote', summary_path)

    # Visualization grid: 3 rows (v4 @960x544, ml @960x960, v5 @960x544) x 4 cols (4 samples)
    vis_models = [
        ('v4', '960x544', 'ch_PP-OCRv4_det'),
        ('ml', '960x960', 'Multilingual_PP-OCRv3_det'),
        ('v5', '960x544', 'PP-OCRv5_mobile_det'),
    ]
    CELL_W, CELL_H = 480, 270
    HDR_H = 34
    PAD = 6
    COLORS = [(0, 220, 0), (0, 180, 255), (255, 110, 40), (255, 0, 220), (0, 255, 255)]
    rows = []
    for mk, cstr, mname in vis_models:
        cells = []
        for skey, srel, sdesc in SAMPLES:
            rec = next(r for r in runs if r['mkey'] == mk and r['canvas'] == cstr and r['sample'] == skey)
            im = cv2.imread(os.path.join(ROOT, srel))
            h, w = im.shape[:2]
            for idx, b in enumerate(rec['boxes']):
                col = COLORS[idx % len(COLORS)]
                x0, y0 = int(b['x'] * w), int(b['y'] * h)
                x1, y1 = int((b['x'] + b['w']) * w), int((b['y'] + b['h']) * h)
                cv2.rectangle(im, (x0, y0), (x1, y1), col, 2)
                cv2.putText(im, f"{idx}:{b['score']:.2f}", (x0 + 2, max(14, y0 - 4)),
                            cv2.FONT_HERSHEY_SIMPLEX, 0.48, col, 1, cv2.LINE_AA)
            tile = cv2.resize(im, (CELL_W, CELL_H), interpolation=cv2.INTER_AREA)
            hdr = np.full((HDR_H, CELL_W, 3), 24, dtype=np.uint8)
            ev = rec['eval']
            title = f"{mname} @{cstr} | {skey} hit={ev['hits']}/{ev['n_gt']} ({rec['ort_1t_mean_ms']:.0f}ms)"
            cv2.putText(hdr, title, (6, 22), cv2.FONT_HERSHEY_SIMPLEX, 0.44, (240, 240, 240), 1, cv2.LINE_AA)
            cell = np.vstack([hdr, tile])
            cells.append(np.pad(cell, ((0, 0), (0, PAD), (0, 0)), constant_values=16))
        rows.append(np.pad(np.hstack(cells), ((0, PAD), (0, 0), (0, 0)), constant_values=16))
    grid = np.vstack(rows)
    vis_path = os.path.join(ROOT, 'vis_result.png')
    cv2.imwrite(vis_path, grid)
    print('wrote', vis_path, grid.shape)


if __name__ == '__main__':
    main()
