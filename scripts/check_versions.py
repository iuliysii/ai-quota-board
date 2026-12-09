#!/usr/bin/env python3
"""Fail CI if package.json, Cargo.toml, tauri.conf.json (and the git tag, when
building one) disagree on the app version."""
import json
import os
import re
import sys
from pathlib import Path

root = Path(__file__).resolve().parent.parent
versions = {
    "package.json": json.loads((root / "package.json").read_text())["version"],
    "tauri.conf.json": json.loads((root / "src-tauri/tauri.conf.json").read_text())["version"],
}
cargo = (root / "src-tauri/Cargo.toml").read_text()
m = re.search(r'(?ms)^\[package\].*?^version\s*=\s*"([^"]+)"', cargo)
versions["Cargo.toml"] = m.group(1) if m else None

ref = os.environ.get("GITHUB_REF", "")
if ref.startswith("refs/tags/v"):
    versions["git tag"] = ref.removeprefix("refs/tags/v")

unique = set(versions.values())
if len(unique) != 1 or None in unique:
    print(f"version mismatch: {versions}", file=sys.stderr)
    sys.exit(1)
print(f"version consistent: {unique.pop()} ({versions})")
