#!/usr/bin/env python3
"""Spike 0: PaddleOCR DB det models — tract-onnx vs onnxruntime alignment +
multi-language (zh/ko/ja/en) detection quality.

Preprocessing follows PaddleOCR/RapidOCR (BGR, ImageNet mean/std, letterbox).
"""
import os, json, subprocess, time
import numpy as np
import cv2
import onnxruntime as ort

ROOT = '/tmp/auto-roi-spike'
WORK = os.path.join(ROOT, 'work')
BIN = os.path.join(ROOT, 'rust-spike/target/release/tract_run')
os.makedirs(WORK, exist_ok=True)

MEAN = np.array([0.485, 0.456, 0.406], dtype=np.float32)
STD = np.array([0.229, 0.224, 0.225], dtype=np.float32)

SAMPLES = ['frame1', 'frame2', 'frame3', 'ja_en_synth']
MODELS = {
    'v4': ('models/ch_PP-OCRv4_det_infer.onnx', 'ch_PP-OCRv4_det', [(640, 384), (960, 544)]),
    'ml': ('models/Multilingual_PP-OCRv3_det_infer.onnx', 'Multilingual_PP-OCRv3_det', [(960, 960)]),
    'v5': ('models/ppocrv5_mobile_det.onnx', 'PP-OCRv5_mobile_det', [(640, 384), (960, 544)]),
}


def preprocess(path, cw, ch):
    img = cv2.imread(path)  # BGR, same as PaddleOCR
    h0, w0 = img.shape[:2]
    scale = min(cw / w0, ch / h0)
    nw = max(32, int(round(w0 * scale / 32)) * 32)
    nh = max(32, int(round(h0 * scale / 32)) * 32)
    nw, nh = min(nw, cw), min(nh, ch)
    r = cv2.resize(img, (nw, nh), interpolation=cv2.INTER_LINEAR)
    canvas = np.zeros((ch, cw, 3), dtype=np.uint8)
    canvas[:nh, :nw] = r
    x = canvas.astype(np.float32) / 255.0
    x = (x - MEAN) / STD
    x = x.transpose(2, 0, 1)[None]
    # NOTE: rounding nw/nh to a multiple of 32 makes the real scale anisotropic;
    # map x and y with their own factors (a single `scale` skews box coordinates).
    return np.ascontiguousarray(x, dtype=np.float32), dict(
        w0=w0, h0=h0, cw=cw, ch=ch, nw=nw, nh=nh,
        sx=nw / w0, sy=nh / h0)


def ort_session(model_path, threads=1):
    so = ort.SessionOptions()
    so.intra_op_num_threads = threads
    so.inter_op_num_threads = 1
    so.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL
    t = time.perf_counter()
    s = ort.InferenceSession(os.path.join(ROOT, model_path), sess_options=so,
                             providers=['CPUExecutionProvider'])
    return s, (time.perf_counter() - t) * 1000


def run_ort(sess, x, runs):
    name = sess.get_inputs()[0].name
    sess.run(None, {name: x})
    ts = []
    for _ in range(runs):
        t = time.perf_counter()
        out = sess.run(None, {name: x})[0]
        ts.append((time.perf_counter() - t) * 1000)
    return out.astype(np.float32), ts


def db_postprocess(prob, meta, thresh=0.3, box_thresh=0.5, unclip=1.6):
    """prob: HxW canvas coords -> normalized boxes in original image coords."""
    mask = (prob > thresh).astype(np.uint8)
    contours, _ = cv2.findContours(mask, cv2.RETR_LIST, cv2.CHAIN_APPROX_SIMPLE)
    boxes = []
    sx, sy = meta['sx'], meta['sy']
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
        x0 = max(0.0, x - d); y0 = max(0.0, y - d)
        x1 = min(float(meta['cw']), x + w + d); y1 = min(float(meta['ch']), y + h + d)
        if x0 >= meta['nw'] or y0 >= meta['nh']:
            continue
        x1 = min(x1, float(meta['nw'])); y1 = min(y1, float(meta['nh']))
        ox0, oy0 = x0 / sx, y0 / sy
        ox1, oy1 = x1 / sx, y1 / sy
        ox0 = max(0, min(meta['w0'], ox0)); ox1 = max(0, min(meta['w0'], ox1))
        oy0 = max(0, min(meta['h0'], oy0)); oy1 = max(0, min(meta['h0'], oy1))
        if ox1 - ox0 < 2 or oy1 - oy0 < 3:
            continue
        boxes.append(dict(x=round(ox0 / meta['w0'], 4), y=round(oy0 / meta['h0'], 4),
                          w=round((ox1 - ox0) / meta['w0'], 4),
                          h=round((oy1 - oy0) / meta['h0'], 4),
                          score=round(score, 3)))
    boxes.sort(key=lambda b: (round(b['y'], 1), b['x']))
    return boxes


def box_iou(a, b):
    ax0, ay0, ax1, ay1 = a['x'], a['y'], a['x'] + a['w'], a['y'] + a['h']
    bx0, by0, bx1, by1 = b['x'], b['y'], b['x'] + b['w'], b['y'] + b['h']
    ix0, iy0 = max(ax0, bx0), max(ay0, by0)
    ix1, iy1 = min(ax1, bx1), min(ay1, by1)
    inter = max(0.0, ix1 - ix0) * max(0.0, iy1 - iy0)
    union = a['w'] * a['h'] + b['w'] * b['h'] - inter
    return inter / union if union > 0 else 0.0


def compare_maps(ref, got):
    d = np.abs(ref - got)
    out = dict(max_abs=float(d.max()), mean_abs=float(d.mean()))
    for th in (0.3, 0.5):
        a, b = ref > th, got > th
        inter = np.logical_and(a, b).sum(); union = np.logical_or(a, b).sum()
        out[f'fg_iou_{th}'] = float(inter / union) if union else 1.0
    return out


def compare_boxes(ref_boxes, got_boxes):
    if not ref_boxes:
        return dict(n_ref=0, n_got=len(got_boxes), mean_best_iou=0.0, matched=0)
    ious, matched = [], 0
    for rb in ref_boxes:
        best = max((box_iou(rb, gb) for gb in got_boxes), default=0.0)
        ious.append(best)
        matched += best >= 0.5
    return dict(n_ref=len(ref_boxes), n_got=len(got_boxes),
                mean_best_iou=float(np.mean(ious)), matched=matched)


def main():
    meta_models = {}
    manifest = []
    for mk, (mpath, mname, canvases) in MODELS.items():
        sess, load_ms = ort_session(mpath)
        meta_models[mk] = dict(ort_load_ms=load_ms, path=mpath, name=mname)
        for (cw, ch) in canvases:
            for s in SAMPLES:
                imgp = f'{ROOT}/samples/{s}.png'
                if not os.path.exists(imgp):
                    continue
                tag = f'{mk}_{s}_{cw}x{ch}'
                x, meta = preprocess(imgp, cw, ch)
                meta.update(sample=s, model=mname, tag=tag)
                x.tofile(f'{WORK}/{tag}_in.f32')
                out, ts = run_ort(sess, x, 5)
                out.tofile(f'{WORK}/{tag}_ort.f32')
                r = subprocess.run([BIN, os.path.join(ROOT, mpath), f'{WORK}/{tag}_in.f32',
                                    str(cw), str(ch), '5', f'{WORK}/{tag}_tract.f32'],
                                   capture_output=True, text=True)
                rec = dict(tag=tag, model=mname, mkey=mk, sample=s,
                           canvas=f'{cw}x{ch}', ort_ms=float(np.mean(ts)),
                           ort_ms_all=ts, tract_rc=r.returncode,
                           tract_log=r.stdout, tract_err=r.stderr[-1000:])
                for line in r.stdout.splitlines():
                    for k in ('tract_parse_ms', 'tract_optimize_ms', 'mean_ms'):
                        if line.startswith(k):
                            rec[k] = float(line.split()[1])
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
                        np.save(f'{WORK}/{tag}_prob.npy', out[0, 0])
                    else:
                        rec['map'] = dict(error=f'size {tr.size} vs {out.size}')
                json.dump(dict(rec=rec, meta=meta), open(f'{WORK}/{tag}_cmp.json', 'w'), indent=1)
                manifest.append(rec)
                mm = rec.get('map', {})
                bc = rec.get('box_cmp', {})
                print(f"{tag:26s} ort={np.mean(ts):6.1f}ms tract={rec.get('mean_ms',-1):6.1f}ms "
                      f"parse={rec.get('tract_parse_ms',-1):6.1f} opt={rec.get('tract_optimize_ms',-1):7.1f} "
                      f"maxdiff={mm.get('max_abs',-1):.2e} meandiff={mm.get('mean_abs',-1):.2e} "
                      f"iou@.3={mm.get('fg_iou_0.3',-1):.4f} boxes={bc.get('n_ref',-1)}/{bc.get('n_got',-1)} "
                      f"boxIoU={bc.get('mean_best_iou',-1):.3f} rc={r.returncode}", flush=True)
    json.dump(dict(models=meta_models, runs=manifest), open(f'{ROOT}/results_raw.json', 'w'), indent=1)


if __name__ == '__main__':
    main()
