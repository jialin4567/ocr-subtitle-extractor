#!/usr/bin/env python3
import json, re, os
import numpy as np, cv2

ROOT = '/tmp/auto-roi-spike'
recs = json.load(open(f'{ROOT}/results_raw.json'))

def tract_times(stdout):
    m = re.search(r'mean_ms ([\d.]+) min_ms ([\d.]+) max_ms ([\d.]+)', stdout)
    return tuple(float(x) for x in m.groups()) if m else (None, None, None)

print(f"{'tag':30s} {'ORT ms':>7s} {'tract ms':>8s} {'maxdiff':>9s} {'meandiff':>10s} {'IoU@.3':>7s} {'#box':>5s} {'boxIoU':>7s}")
rows = []
for r in recs:
    tm = tract_times(r['meta']['tract_stdout'])
    mp = r.get('map', {}); bc = r.get('box_cmp', {})
    ort = float(np.mean(r['ort_ms']))
    print(f"{r['tag']:30s} {ort:7.1f} {tm[0]:8.1f} {mp.get('max_abs',-1):9.6f} {mp.get('mean_abs',-1):10.7f} {mp.get('iou_0.3',-1):7.4f} {bc.get('n_ref',-1):5d} {bc.get('mean_best_iou',-1):7.3f}")
    rows.append(dict(tag=r['tag'], model=r['model'], sample=r['sample'], canvas=r['canvas'],
                     ort_ms=ort, tract_ms=tm[0], tract_min=tm[1], tract_max=tm[2], **mp))

json.dump(rows, open(f'{ROOT}/timing_map.json','w'), indent=1)

# per-sample best-canvas boxes for each model
best = {}
for r in recs:
    key = (r['model'], r['sample'])
    # prefer largest canvas
    w = int(r['canvas'].split('x')[0])
    if key not in best or w > best[key][0]:
        best[key] = (w, r)

print("\n\n=== detected boxes (normalized x,y,w,h, score), largest canvas ===")
for model in ['ch_PP-OCRv4_det','Multilingual_PP-OCRv3_det','PP-OCRv5_mobile_det']:
    print(f"\n## {model}")
    for s in ['zh','ko','ko2','ja_en_synth']:
        r = best[(model,s)][1]
        print(f"  [{s}] canvas {r['canvas']}  ({len(r['ref_boxes'])} boxes)")
        for b in r['ref_boxes']:
            print(f"    x={b['x']:.4f} y={b['y']:.4f} w={b['w']:.4f} h={b['h']:.4f} score={b['score']:.3f}")

# visualization grid: rows = model, cols = sample, using largest canvas
COLORS = [(0,200,0)]  # boxes drawn green; tract red will overlap
def draw(img, boxes, color, thick):
    h,w = img.shape[:2]
    for b in boxes:
        x0=int(b['x']*w); y0=int(b['y']*h); x1=int((b['x']+b['w'])*w); y1=int((b['y']+b['h'])*h)
        cv2.rectangle(img,(x0,y0),(x1,y1),color,thick)

CELL_W, CELL_H = 480, 300
models = ['ch_PP-OCRv4_det','Multilingual_PP-OCRv3_det','PP-OCRv5_mobile_det']
samples = ['zh','ko','ko2','ja_en_synth']
snames = {'zh':'ZH (anim)','ko':'ZH+KO (bd)','ko2':'ZH+KO+handwriting','ja_en_synth':'JA + EN (synth)'}
grid = np.full((CELL_H*3+40*3, CELL_W*4, 3), 255, np.uint8)
for mi, model in enumerate(models):
    for si, s in enumerate(samples):
        r = best[(model,s)][1]
        img = cv2.imread(f'{ROOT}/samples/{s}.png')
        # draw tract in red thick, ort thin green -> overlap appears green inside red
        draw(img, r['got_boxes'], (0,0,255), 3)
        draw(img, r['ref_boxes'], (0,220,0), 1)
        h,w = img.shape[:2]
        sc = min(CELL_W/w, (CELL_H-28)/h)
        rs = cv2.resize(img, (int(w*sc), int(h*sc)))
        y0 = mi*(CELL_H+40)+30; x0 = si*CELL_W
        grid[y0:y0+rs.shape[0], x0:x0+rs.shape[1]] = rs
        cv2.putText(grid, f'{model.split("_")[0]} {r["canvas"]}', (x0+4, y0-8),
                    cv2.FONT_HERSHEY_SIMPLEX, 0.5, (0,0,0), 1, cv2.LINE_AA)
for si,s in enumerate(samples):
    cv2.putText(grid, snames[s], (si*CELL_W+4, 20), cv2.FONT_HERSHEY_SIMPLEX, 0.6, (0,0,0), 2, cv2.LINE_AA)
cv2.imwrite(f'{ROOT}/vis_result.png', grid)
print('\nwrote vis_result.png', grid.shape)
