#!/usr/bin/env python3
"""Per-language subtitle-line recall / extras for each model, using hand-labeled GT lines."""
import json, os
import numpy as np

ROOT = '/tmp/auto-roi-spike'
WORK = os.path.join(ROOT, 'work')

# Hand-labeled subtitle lines (normalized x,y,w,h) on the cropped video frames.
GT = {
    'frame1': [
        ('zh', 'ghost subtitle 糯糯会把师兄们都带回来', 0.2897, 0.7086, 0.4321, 0.0571),
        ('zh', 'subtitle 的', 0.4824, 0.7905, 0.0445, 0.0679),
        ('zh', 'bottom subtitle 糯糯会把师兄们都带回来的', 0.3005, 0.9135, 0.4081, 0.0553),
    ],
    'frame2': [
        ('zh', 'overlay 点击输入文字 (right-cropped)', 0.5993, 0.4553, 0.4007, 0.1280),
        ('zh', 'bottom 所有故事都有始有终', 0.5190, 0.8562, 0.2602, 0.0487),
        ('ko', 'bottom 모든 이야기에는 시작이 있고 끝이 있다', 0.4870, 0.9150, 0.2980, 0.0330),
    ],
    'frame3': [
        ('zh', 'top 看来我儿子 似乎是怪物', 0.3922, 0.0360, 0.2178, 0.0444),
        ('zh', 'bottom 似乎是怪物', 0.4347, 0.8832, 0.1368, 0.0597),
        ('ko', 'bottom 괴물인 것 같다', 0.4426, 0.9470, 0.1251, 0.0392),
        ('ko', 'handwriting 아무것도', 0.4113, 0.2933, 0.1639, 0.1317),
        ('ko', 'handwriting 나 앉아', 0.6248, 0.3947, 0.1119, 0.1374),
        ('ko', 'handwriting 괴물은 그 끝나', 0.4684, 0.5458, 0.3560, 0.1850),
    ],
    'ja_en_synth': [
        ('ja', 'kana これは自動字幕のテストです', 0.2068, 0.7139, 0.5854, 0.0870),
        ('ja', 'kanji 字幕の検出精度を確認します', 0.2752, 0.8115, 0.4485, 0.0715),
        ('en', 'Auto subtitle detection test 123', 0.1822, 0.9146, 0.6335, 0.0615),
    ],
}

RUNS = [('v4', '640x384'), ('v4', '960x544'), ('ml', '960x960'),
        ('v5', '640x384'), ('v5', '960x544')]


def clip(b):
    return max(0.0, b[0]), max(0.0, b[1]), max(0.0, b[2]), max(0.0, b[3])


def iou(a, b):
    ax0, ay0, ax1, ay1 = a[0], a[1], a[0] + a[2], a[1] + a[3]
    bx0, by0, bx1, by1 = b[0], b[1], b[0] + b[2], b[1] + b[3]
    ix0, iy0 = max(ax0, bx0), max(ay0, by0)
    ix1, iy1 = min(ax1, bx1), min(ay1, by1)
    iw, ih = max(0.0, ix1 - ix0), max(0.0, iy1 - iy0)
    inter = iw * ih
    u = a[2] * a[3] + b[2] * b[3] - inter
    return inter / u if u > 0 else 0.0


def coverage(gt, boxes):
    """Union of detected boxes intersected with GT / GT area (supports merged & split)."""
    gx0, gy0, gw, gh = gt
    gx1, gy1 = gx0 + gw, gy0 + gh
    mask_area = 0.0
    # rasterize coarsely
    res = 200
    m = np.zeros((res, res), dtype=bool)
    for b in boxes:
        bx0, by0, bw, bh = b
        bx1, by1 = bx0 + bw, by0 + bh
        # skip boxes with negligible overlap
        if min(bx1, gx1) <= max(bx0, gx0) or min(by1, gy1) <= max(by0, gy0):
            continue
        x0 = int(np.floor((max(bx0, gx0) - gx0) / gw * res))
        x1 = int(np.ceil((min(bx1, gx1) - gx0) / gw * res))
        y0 = int(np.floor((max(by0, gy0) - gy0) / gh * res))
        y1 = int(np.ceil((min(by1, gy1) - gy0) / gh * res))
        m[max(0, y0):min(res, y1), max(0, x0):min(res, x1)] = True
    return m.sum() / (res * res)


def main():
    lines = []
    for mk, canvas in RUNS:
        model = {'v4': 'ch_PP-OCRv4_det', 'ml': 'Multilingual_PP-OCRv3_det',
                 'v5': 'PP-OCRv5_mobile_det'}[mk]
        for s in ['frame1', 'frame2', 'frame3', 'ja_en_synth']:
            p = f'{WORK}/{mk}_{s}_{canvas}_cmp.json'
            if not os.path.exists(p):
                continue
            rec = json.load(open(p))['rec']
            boxes = [[b['x'], b['y'], b['w'], b['h']] for b in rec['ref_boxes']]
            gts = GT[s]
            matched = [False] * len(boxes)
            covs, hits, missed = [], 0, []
            for lang, name, x, y, w, h in gts:
                c = coverage((x, y, w, h), boxes)
                covs.append(c)
                ok = c >= 0.6
                hits += ok
                if not ok:
                    missed.append(name)
                for i, b in enumerate(boxes):
                    cx, cy = b[0] + b[2] / 2, b[1] + b[3] / 2
                    if (x - 0.01) <= cx <= (x + w + 0.01) and (y - 0.01) <= cy <= (y + h + 0.01):
                        matched[i] = True
            extras = [boxes[i] for i in range(len(boxes)) if not matched[i]]
            langs = {}
            for lang, name, x, y, w, h in gts:
                idx = gts.index((lang, name, x, y, w, h))
                langs.setdefault(lang, []).append(covs[idx])
            lines.append(dict(model=model, mkey=mk, canvas=canvas, sample=s,
                              n_gt=len(gts), hits=hits,
                              mean_cov=float(np.mean(covs)) if covs else 0.0, missed=missed,
                              extras=len(extras), boxes=rec['ref_boxes'],
                              by_lang={k: [round(float(v), 3) for v in vs] for k, vs in langs.items()}))
            print(f"{model:26s} {canvas:8s} {s:12s} gt={len(gts)} hit={hits} "
                  f"meanCov={np.mean(covs):.3f} extra={len(extras)} missed={missed}")
    json.dump(lines, open(f'{ROOT}/eval_lang.json', 'w'), indent=1, default=float)

    # aggregate per model/canvas/language
    print('\n== per language (mean coverage of GT lines, hit/total) ==')
    for mk, canvas in RUNS:
        row = []
        for lang in ['zh', 'ko', 'ja', 'en']:
            cs = []
            for l in lines:
                if l['mkey'] == mk and l['canvas'] == canvas:
                    cs += l['by_lang'].get(lang, [])
            if cs:
                row.append(f"{lang}:{sum(1 for c in cs if c>=.6)}/{len(cs)} cov={np.mean(cs):.3f}")
        tot_h = sum(l['hits'] for l in lines if l['mkey'] == mk and l['canvas'] == canvas)
        tot_g = sum(l['n_gt'] for l in lines if l['mkey'] == mk and l['canvas'] == canvas)
        ex = sum(l['extras'] for l in lines if l['mkey'] == mk and l['canvas'] == canvas)
        print(f"{mk:3s} {canvas:8s} hit={tot_h}/{tot_g} extras={ex} | " + ' '.join(row))


if __name__ == '__main__':
    main()
