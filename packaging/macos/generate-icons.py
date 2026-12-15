#!/usr/bin/env python3
"""Generate Rustbird app-icon assets from the 1254x1254 artwork.

Source artwork is a rounded-square icon composited on a black canvas.
Crop to the square's bounding box, extend the navy background into the
rounded corners (radial projection) so macOS's squircle mask
clips a full-bleed 1024x1024 image instead of a double-rounded one,
then emit crates/rustbird-gui/assets/{icon.png,icon.icns,icon.ico}.

Usage: generate-icons.py /path/to/artwork.png
Requires: Pillow, numpy, and macOS `iconutil`.
"""
import subprocess
import sys
import tempfile
from pathlib import Path

import numpy as np
from PIL import Image

REPO = Path(__file__).resolve().parents[2]
OUT = REPO / "crates/rustbird-gui/assets"
# Artwork square inside the 1254x1254 canvas (measured edge transitions).
CROP = (82, 83, 1159, 1160)  # left, upper, right, lower -> 1077x1077
CORNER = 330  # corner patches where off-square (black) pixels can occur
RADIUS = 257  # corner circle radius in the 1077px crop (measured from edge transitions)
DARK = 30  # channel-sum threshold for "off-square black" vs navy artwork


def fill_corners(img: Image.Image) -> Image.Image:
    """Replace black off-square corner pixels by extending the background."""
    a = np.asarray(img).astype(np.int32)
    dark = a.sum(axis=2) < DARK
    h, w = dark.shape
    mask = np.zeros_like(dark)
    for y0, x0 in [(0, 0), (0, w - CORNER), (h - CORNER, 0), (h - CORNER, w - CORNER)]:
        mask[y0 : y0 + CORNER, x0 : x0 + CORNER] |= dark[y0 : y0 + CORNER, x0 : x0 + CORNER]
    if not mask.any():
        return img
    # Radial projection: for each masked pixel, sample along the ray from
    # its corner-circle centre through the pixel, compressed to just
    # inside the curve. Continuous at the boundary, extends the gradient.
    src = a.astype(np.float32)
    out = src.copy()
    centers = [(RADIUS, RADIUS), (w - 1 - RADIUS, RADIUS), (RADIUS, h - 1 - RADIUS), (w - 1 - RADIUS, h - 1 - RADIUS)]
    ys, xs = np.nonzero(mask)
    for cx, cy in centers:
        sel = (np.abs(xs - cx) <= CORNER) & (np.abs(ys - cy) <= CORNER)
        if not sel.any():
            continue
        px, py = xs[sel].astype(np.float32), ys[sel].astype(np.float32)
        dx, dy = px - cx, py - cy
        dist = np.hypot(dx, dy)
        # Map distance outside the curve to a compressed distance inside.
        sdist = np.maximum(RADIUS - 6 - (dist - RADIUS) * 0.25, 1.0)
        sx = cx + dx / dist * sdist
        sy = cy + dy / dist * sdist
        x0 = np.clip(np.floor(sx).astype(int), 0, w - 2)
        y0 = np.clip(np.floor(sy).astype(int), 0, h - 2)
        fx, fy = sx - x0, sy - y0
        val = (
            src[y0, x0] * ((1 - fx) * (1 - fy))[:, None]
            + src[y0, x0 + 1] * (fx * (1 - fy))[:, None]
            + src[y0 + 1, x0] * ((1 - fx) * fy)[:, None]
            + src[y0 + 1, x0 + 1] * (fx * fy)[:, None]
        )
        out[py.astype(int), px.astype(int)] = val
    return Image.fromarray(np.clip(np.rint(out), 0, 255).astype(np.uint8))


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    src = Image.open(sys.argv[1]).convert("RGB").crop(CROP)
    master = fill_corners(src).resize((1024, 1024), Image.LANCZOS)
    OUT.mkdir(parents=True, exist_ok=True)
    master.save(OUT / "icon.png", optimize=True)
    # In-app display icon (128px); the GUI embeds this, not the master.
    master.resize((128, 128), Image.LANCZOS).save(OUT / "icon-small.png", optimize=True)

    iconset = {
        "icon_16x16.png": 16,
        "icon_16x16@2x.png": 32,
        "icon_32x32.png": 32,
        "icon_32x32@2x.png": 64,
        "icon_128x128.png": 128,
        "icon_128x128@2x.png": 256,
        "icon_256x256.png": 256,
        "icon_256x256@2x.png": 512,
        "icon_512x512.png": 512,
        "icon_512x512@2x.png": 1024,
    }
    with tempfile.TemporaryDirectory() as tmp:
        iconset_dir = Path(tmp) / "Rustbird.iconset"
        iconset_dir.mkdir()
        for name, size in iconset.items():
            master.resize((size, size), Image.LANCZOS).save(iconset_dir / name)
        subprocess.run(
            ["iconutil", "-c", "icns", str(iconset_dir), "-o", str(OUT / "icon.icns")],
            check=True,
        )
    master.save(
        OUT / "icon.ico",
        format="ICO",
        sizes=[(16, 16), (20, 20), (24, 24), (32, 32), (40, 40), (48, 48), (64, 64), (128, 128), (256, 256)],
    )
    print(f"wrote {OUT}/icon.png, icon.icns, icon.ico")


if __name__ == "__main__":
    main()
