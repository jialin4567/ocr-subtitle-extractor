#!/usr/bin/env python3
"""Draw detection boxes from run_spike2 outputs into per-model images + a montage."""
import json, os
import cv2
import numpy as np

ROOT = '/tmp/auto-roi-spike'
WORK = os.path.join(ROOT, 'work')
SAMPLES = ['frame1', 'frame2', 'frame3', 'ja_en_synth']
MODELS = [('v4', '960x544', 'ch_PP-OCRv4_det'),
          ('ml', '960x960', 'Multilingual_PP-OCRv3_det'),
          ('v5', '960x544', 'PP-OCRv5_mobile_det')]
COLORS = [(0, 200, 0), (0, 165, 255), (255, 80, 0), (255, 0, 255), (0, 255, 255)]


def draw(sample, tag):
    img = cv2.imread(f'{ROOT}/samples/{sample}.png')
    h, w = img.shape[:2]
    pred = json.load(open(f'{WORK}/{tag}_cmp.json'))
    for i, b in enumerate(pred['rec']['ref_boxes']):
        c = COLORS[i % len(COLORS)]
        x0, y0 = int(b['x'] * w), int(b['y'] * h)
        x1 = int((b['x'] + b['w']) * w); y1 = int((b['y'] + b['h']) * h)
        cv2.rectangle(img, (x0, y0), (x1, y1), c, 2)
        cv2.putText(img, f"{i}:{b['score']:.2f}", (x0 + 2, max(12, y0 - 5)),
                    cv2.FONT_HERSHEY_SIMPLEX, 0.45, c, 1, cv2.LINE_AA)
    return img


def label(img, text):
    out = np.zeros((img.shape[0] + 34, img.shape[1], 3), dtype=np.uint8)
    out[34:] = img
    cv2.putText(out, text, (8, 24), cv2.FONT_HERSHEY_SIMPLEX, 0.65, (255, 255, 255), 2, cv2.LINE_AA)
    return out


def main():
    for s in SAMPLES:
        for mk, canvas, name in MODELS:
            tag = f'{mk}_{s}_{canvas}'
            img = draw(s, tag)
            cv2.imwrite(f'{WORK}/vis_{tag}.png', img)
            print('wrote', f'work/vis_{tag}.png')
    # montage: rows=models, cols=samples (resize each to 480x270)
    tw, th = 480, 270
    pad = 6
    rows = []
    for mk, canvas, name in MODELS:
        cells = []
        for s in SAMPLES:
            p = f'{WORK}/vis_{mk}_{s}_{canvas}.png'
            im = cv2.imread(p)
            im = cv2.resize(im, (tw, th), interpolation=cv2.INTER_AREA)
            im = label(im, f'{name} @{canvas}')
            cells.append(im)
        rows.append(np.hstack([np.pad(c, ((0, 0), (0, pad), (0, 0))) for c in cells]))
    grid = np.vstack([np.pad(r, ((0, pad), (0, 0), (0, 0))) for r in rows])
    cv2.imwrite(f'{ROOT}/vis_result.png', grid)
    print('wrote vis_result.png', grid.shape)


if __name__ == '__main__':
    main()
