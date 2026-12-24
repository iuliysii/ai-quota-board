#!/usr/bin/env python3
"""Generate the Tauri bundle icon at src-tauri/icons/icon.ico.

tauri.conf.json references icons/icon.ico (relative to src-tauri/). The .ico is
a build artifact and is not committed; CI and local builds regenerate it.
A matching PNG is written next to it as src-tauri/icons/icon.png (also
gitignored). The committed README artwork at assets/icon.png is left alone
unless --update-readme-icon is passed.

Requires Pillow for generation: pip install pillow
Path checks do not need Pillow: python scripts/make_icon.py --check
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TAURI_CONF = ROOT / "src-tauri" / "tauri.conf.json"
ICON_DIR = ROOT / "src-tauri" / "icons"
ICO_OUT = ICON_DIR / "icon.ico"
PNG_OUT = ICON_DIR / "icon.png"
README_PNG = ROOT / "assets" / "icon.png"


def tauri_icon_paths() -> list[Path]:
    conf = json.loads(TAURI_CONF.read_text(encoding="utf-8"))
    icons = conf.get("bundle", {}).get("icon") or []
    if not icons:
        raise SystemExit(f"{TAURI_CONF} has no bundle.icon entries")
    resolved = []
    for entry in icons:
        path = Path(entry)
        if not path.is_absolute():
            path = (TAURI_CONF.parent / path).resolve()
        resolved.append(path)
    return resolved


def check_paths() -> None:
    expected = ICO_OUT.resolve()
    referenced = tauri_icon_paths()
    if expected not in referenced:
        listed = ", ".join(str(p) for p in referenced)
        raise SystemExit(
            f"icon path mismatch: make_icon.py writes {expected}, "
            f"but tauri.conf.json references {listed}"
        )
    if ICO_OUT.name != "icon.ico" or ICO_OUT.parent != ICON_DIR:
        raise SystemExit(f"unexpected ico output path: {ICO_OUT}")
    print(f"icon paths ok: writes {ICO_OUT} (tauri.conf.json bundle.icon)")
    print(f"png companion: {PNG_OUT}")
    print(f"readme artwork left unchanged unless --update-readme-icon: {README_PNG}")


def render_icon():
    try:
        from PIL import Image, ImageDraw
    except ImportError:
        print("Pillow is required: pip install pillow", file=sys.stderr)
        sys.exit(1)

    size = 1024
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)

    draw.rounded_rectangle([40, 40, size - 40, size - 40], radius=210, fill=(13, 20, 32, 255))

    box = [190, 190, size - 190, size - 190]
    draw.arc(box, start=0, end=360, fill=(16, 120, 105, 255), width=64)
    draw.arc(box, start=-90, end=180, fill=(45, 245, 205, 255), width=64)

    for i, width in enumerate([250, 250, 250]):
        y = 445 + i * 78
        draw.rounded_rectangle(
            [size // 2 - width // 2, y, size // 2 + width // 2, y + 42],
            radius=21,
            fill=(45, 245, 205, 255),
        )
    return img


def generate(update_readme_icon: bool) -> None:
    check_paths()
    img = render_icon()
    ICON_DIR.mkdir(parents=True, exist_ok=True)
    img.save(ICO_OUT, sizes=[(16, 16), (24, 24), (32, 32), (48, 48),
                             (64, 64), (128, 128), (256, 256)])
    img.save(PNG_OUT)
    print(f"wrote {ICO_OUT}")
    print(f"wrote {PNG_OUT}")
    if update_readme_icon:
        README_PNG.parent.mkdir(parents=True, exist_ok=True)
        img.save(README_PNG)
        print(f"wrote {README_PNG}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check",
        action="store_true",
        help="verify output paths against tauri.conf.json without writing files",
    )
    parser.add_argument(
        "--update-readme-icon",
        action="store_true",
        help="also overwrite the committed assets/icon.png",
    )
    args = parser.parse_args()
    if args.check:
        check_paths()
        return
    generate(update_readme_icon=args.update_readme_icon)


if __name__ == "__main__":
    main()
