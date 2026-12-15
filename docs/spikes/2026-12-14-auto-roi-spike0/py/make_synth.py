#!/usr/bin/env python3
"""Generate a 1280x720 frame with Japanese kana/kanji + stroked English subtitle.

The machine has no dedicated Japanese font; Droid Sans Fallback (CJK, includes
kana) is used for Japanese, DejaVu Sans Bold for English.
"""
import numpy as np
from PIL import Image, ImageDraw, ImageFont

W, H = 1280, 720
out = np.zeros((H, W, 3), dtype=np.uint8)
# simple vertical gradient background (dark slate -> dim blue), like a night scene
for y in range(H):
    t = y / H
    out[y, :, 0] = int(24 + 10 * t)
    out[y, :, 1] = int(30 + 8 * t)
    out[y, :, 2] = int(44 + 20 * t)
img = Image.fromarray(out)
d = ImageDraw.Draw(img)

JP = "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf"
EN = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"
lines = [
    ("これは自動字幕のテストです", JP, 58, 520),
    ("字幕の検出精度を確認します", JP, 46, 590),
    ("Auto subtitle detection test 123", EN, 44, 660),
]
for text, path, size, y in lines:
    f = ImageFont.truetype(path, size)
    tw = d.textlength(text, font=f)
    d.text(((W - tw) / 2, y), text, font=f, fill=(245, 245, 245),
           stroke_width=3, stroke_fill=(10, 10, 10))

img.save("/tmp/auto-roi-spike/samples/ja_en_synth.png")
print("wrote samples/ja_en_synth.png", img.size)
