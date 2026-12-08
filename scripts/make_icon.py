#!/usr/bin/env python3
"""Generate src-tauri/icons/icon.ico (teal quota ring on dark rounded square).

The .ico is a build artifact, not committed as a binary; CI and local builds
regenerate it from this script. Requires Pillow: pip install pillow
"""
import sys
from pathlib import Path

try:
    from PIL import Image, ImageDraw
except ImportError:
    print("Pillow is required: pip install pillow", file=sys.stderr)
    sys.exit(1)

S = 1024
img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
d = ImageDraw.Draw(img)

# Dark rounded-square background
d.rounded_rectangle([40, 40, S - 40, S - 40], radius=210, fill=(13, 20, 32, 255))

# Quota ring: dim track + bright arc (~75% remaining)
box = [190, 190, S - 190, S - 190]
d.arc(box, start=0, end=360, fill=(16, 120, 105, 255), width=64)
d.arc(box, start=-90, end=180, fill=(45, 245, 205, 255), width=64)

# Three quota bars in the centre
for i, w in enumerate([250, 250, 250]):
    y = 445 + i * 78
    d.rounded_rectangle([S // 2 - w // 2, y, S // 2 + w // 2, y + 42],
                        radius=21, fill=(45, 245, 205, 255))

out = Path(__file__).resolve().parent.parent / "src-tauri" / "icons" / "icon.ico"
out.parent.mkdir(parents=True, exist_ok=True)
png_out = out.parent.parent.parent / "assets" / "icon.png"
png_out.parent.mkdir(parents=True, exist_ok=True)
img.save(out, sizes=[(16, 16), (24, 24), (32, 32), (48, 48),
                     (64, 64), (128, 128), (256, 256)])
img.save(png_out)
print(f"wrote {out}")
