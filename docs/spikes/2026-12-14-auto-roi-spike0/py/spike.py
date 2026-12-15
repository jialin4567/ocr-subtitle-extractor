#!/usr/bin/env python3
"""Spike 0: PaddleOCR det models, tract-onnx vs onnxruntime alignment + multilingual detection."""
import os, json, subprocess, sys, time
import numpy as np
import cv2
import onnxruntime as ort

ROOT = '/tmp/auto-roi-spike'
WORK = os.path.join(ROOT, 'work')
BIN = os.path.join(ROOT, 'rust-spike/target/release/rust-spike')
os.makedirs(WORK, exist_ok=True)

MEAN = np.array([0.485, 0.456, 0.406], dtype=np.float32)
STD = np.array([0.229, 0.224, 0.225], dtype=np.float32)

SAMPLES = ['zh', 'ko', 'ko2', 'ja_en_synth']
MODELS = {
    'v4': ('models_roi/ch_PP-OCRv4_det_infer.onnx', 'ch_PP-OCRv4_det', [(640, 384), (960, 544)]),
    'ml': ('models_roi/Multilingual_PP-OCRv3_det_infer.onnx', 'Multilingual_PP-OCRv3_det', [(960, 960)]),
    'v5': ('models_roi/PP-OCRv5_mobile_det.onnx', 'PP-OCRv5_mobile_det', [(640, 384), (960, 544)]),
}

def preprocess(path, cw, ch):
    img = cv2.cvtColor(cv2.imread(path), cv2.COLOR_BGR2RGB)
    h0, w0 = img.shape[:2]
    scale = min(cw / w0, ch / h0)
    nw = max(32, int(round(w0 * scale / 32)) * 32)
    nh = max(32, int(round(h0 * scale / 32)) * 32)
    nw = min(nw, cw); nh = min(nh, ch)
    r = cv2.resize(img, (nw, nh), interpolation=cv2.INTER_LINEAR)
    canvas = np.zeros((ch, cw, 3), dtype=np.uint8)
    canvas[:nh, :nw] = r
    x = canvas.astype(np.float32) / 255.0
    x = (x - MEAN) / STD
    x = x.transpose(2, 0, 1)[None]  # 1,3,H,W
    return np.ascontiguousarray(x, dtype=np.float32), dict(w0=w0, h0=h0, cw=cw, ch=ch, nw=nw, nh=nh, scale=scale)

def ort_session(model_path, threads=1):
    so = ort.SessionOptions()
    so.intra_op_num_threads = threads
    so.inter_op_num_threads = 1
    so.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL
    return ort.InferenceSession(os.path.join(ROOT, model_path), sess_options=so, providers=['CPUExecutionProvider'])

def run_ort(sess, x, runs):
    name = sess.get_inputs()[0].name
    sess.run(None, {name: x})
    ts = []
    for _ in range(runs):
        t = time.perf_counter()
        out = sess.run(None, {name: x})[0]
        ts.append((time.perf_counter() - t) * 1000)
    return out.astype(np.float32), ts

def db_postprocess(prob, meta, thresh=0.3, box_thresh=0.55, unclip=1.5):
    """prob: HxW in canvas coords -> boxes in original image coords (normalized)."""
    mask = (prob > thresh).astype(np.uint8)
    contours, _ = cv2.findContours(mask, cv2.RETR_LIST, cv2.CHAIN_APPROX_SIMPLE)
    boxes = []
    sc = meta['scale']
    for c in contours:
        area = cv2.contourArea(c)
        peri = cv2.arcLength(c, True)
        if area < 12 or peri <= 0:
            continue
        cm = np.zeros_like(mask)
        cv2.drawContours(cm, [c], -1, 1, -1)
        score = float((prob * cm).sum() / max(1, cm.sum()))
        if score < box_thresh:
            continue
        d = area * unclip / peri
        x, y, w, h = cv2.boundingRect(c)
        if w < 4 or h < 5:
            continue
        x0 = max(0.0, x - d); y0 = max(0.0, y - d)
        x1 = min(float(meta['cw']), x + w + d); y1 = min(float(meta['ch']), y + h + d)
        # ignore boxes entirely inside padding
        if x0 >= meta['nw'] or y0 >= meta['nh']:
            continue
        x1 = min(x1, float(meta['nw'])); y1 = min(y1, float(meta['nh']))
        # to original coords
        ox0, oy0, ox1, oy1 = x0 / sc, y0 / sc, x1 / sc, y1 / sc
        ox0 = max(0, min(meta['w0'], ox0)); ox1 = max(0, min(meta['w0'], ox1))
        oy0 = max(0, min(meta['h0'], oy0)); oy1 = max(0, min(meta['h0'], oy1))
        if ox1 - ox0 < 2 or oy1 - oy0 < 3:
            continue
        boxes.append(dict(x=ox0 / meta['w0'], y=oy0 / meta['h0'],
                          w=(ox1 - ox0) / meta['w0'], h=(oy1 - oy0) / meta['h0'],
                          score=score))
    boxes.sort(key=lambda b: (round(b['y'], 1), b['x']))
    return boxes

def box_iou(a, b):
    ax0, ay0 = a['x'], a['y']; ax1, ay1 = ax0 + a['w'], ay0 + a['h']
    bx0, by0 = b['x'], b['y']; bx1, by1 = bx0 + b['w'], by0 + b['h']
    ix0, iy0 = max(ax0, bx0), max(ay0, by0)
    ix1, iy1 = min(ax1, bx1), min(ay1, by1)
    iw, ih = max(0.0, ix1 - ix0), max(0.0, iy1 - iy0)
    inter = iw * ih
    union = a['w'] * a['h'] + b['w'] * b['h'] - inter
    return inter / union if union > 0 else 0.0

def compare_maps(ref, got):
    d = np.abs(ref - got)
    out = dict(max_abs=float(d.max()), mean_abs=float(d.mean()))
    for th in (0.3, 0.5):
        a = ref > th; b = got > th
        inter = np.logical_and(a, b).sum(); union = np.logical_or(a, b).sum()
        out[f'iou_{th}'] = float(inter / union) if union else 1.0
    return out

def compare_boxes(ref_boxes, got_boxes):
    if not ref_boxes:
        return dict(n_ref=0, n_got=len(got_boxes), mean_best_iou=0.0, matched=0)
    ious = []
    matched = 0
    for rb in ref_boxes:
        best = max((box_iou(rb, gb) for gb in got_boxes), default=0.0)
        ious.append(best)
        if best >= 0.5:
            matched += 1
    return dict(n_ref=len(ref_boxes), n_got=len(got_boxes),
                mean_best_iou=float(np.mean(ious)), matched=matched,
                recall_at_iou50=matched / len(ref_boxes))

def main():
    manifest = []
    for mk, (mpath, mname, canvases) in MODELS.items():
        sess = ort_session(mpath)
        for (cw, ch) in canvases:
            for s in SAMPLES:
                tag = f'{mk}_{s}_{cw}x{ch}'
                ipath = f'{ROOT}/samples/{s}.png'
                x, meta = preprocess(ipath, cw, ch)
                x.tofile(f'{WORK}/{tag}_in.f32')
                meta['sample'] = s; meta['model'] = mname; meta['tag'] = tag
                meta['runtime'] = 'ort'
                json.dump(meta, open(f'{WORK}/{tag}_meta.json', 'w'), indent=1)
                # ORT
                out, ts = run_ort(sess, x, 5)
                out.tofile(f'{WORK}/{tag}_ort.f32')
                meta['ort_ms'] = ts
                # tract
                r = subprocess.run([BIN, os.path.join(ROOT, mpath), f'{WORK}/{tag}_in.f32',
                                    str(cw), str(ch), '5', f'{WORK}/{tag}_tract.f32'],
                                   capture_output=True, text=True)
                meta['tract_rc'] = r.returncode
                meta['tract_stdout'] = r.stdout
                meta['tract_stderr'] = r.stderr[-2000:]
                rec = dict(tag=tag, model=mname, sample=s, canvas=f'{cw}x{ch}',
                           ort_ms=ts, meta=meta)
                if r.returncode == 0:
                    tr = np.fromfile(f'{WORK}/{tag}_tract.f32', dtype=np.float32)
                    if tr.size == out.size:
                        tr = tr.reshape(out.shape)
                        rec['map'] = compare_maps(out[0, 0], tr[0, 0])
                        ref_b = db_postprocess(out[0, 0], meta)
                        got_b = db_postprocess(tr[0, 0], meta)
                        rec['box_cmp'] = compare_boxes(ref_b, got_b)
                        rec['ref_boxes'] = ref_b
                        rec['got_boxes'] = got_b
                        rec['out_shape'] = list(out.shape)
                    else:
                        rec['map'] = dict(error=f'size {tr.size} vs {out.size}')
                # timing from stdout
                meta['tract_stdout'] = r.stdout
                with open(f'{WORK}/{tag}_boxes.json', 'w') as f:
                    json.dump(dict(meta=meta,
                                   ort_boxes=rec.get('ref_boxes', []),
                                   tract_boxes=rec.get('got_boxes', []),
                                   map=rec.get('map'), box_cmp=rec.get('box_cmp')), f, indent=1)
                manifest.append(rec)
                mm = rec.get('map', {})
                bc = rec.get('box_cmp', {})
                print(f"{tag:28s} ort={np.mean(ts):6.1f}ms tract={r.returncode} "
                      f"maxdiff={mm.get("max_abs", -1):.7f} meandiff={mm.get("mean_abs", -1):.8f} "
                      f"iou03={mm.get('iou_0.3', -1):.4f} boxes={bc.get('n_ref', -1)}/{bc.get('n_got', -1)} "
                      f"boxIoU={bc.get('mean_best_iou', -1):.3f}", flush=True)
    json.dump(manifest, open(f'{ROOT}/results_raw.json', 'w'), indent=1)

if __name__ == '__main__':
    main()
