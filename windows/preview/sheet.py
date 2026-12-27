"""Turns the .bmp pictures of `cloudsync-preview shots <folder>` into .png:  python preview/sheet.py <folder>"""
import pathlib, sys
from PIL import Image
for f in sorted(pathlib.Path(sys.argv[1]).glob("*.bmp")):
    Image.open(f).convert("RGB").save(f.with_suffix(".png"), optimize=True)
    f.unlink()
