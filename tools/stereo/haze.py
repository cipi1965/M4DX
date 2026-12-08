#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""haze.py: score reproject's right eye against sbs's real right eye (M4DX_STEREO_COMPARE output).

    haze.py /tmp/m4dx-stereo-compare-600 [--thr 12] [--heat out.png]

Reads <prefix>-left.png (the game's eye), <prefix>-sbs.png (the right eye rendered for real) and <prefix>-reproject.png
(two eyes wide; its right half is reproject's right eye). All errors are mean absolute differences on 0..255 RGB.

- mask: pixels where the real right eye differs from the left eye by more than --thr (where parallax changes the
  picture at all: object edges, disocclusions, near geometry), dilated by 2 px. Elsewhere both eyes agree and any
  method is right.
- haze score = err(reproject, sbs) / err(left, sbs) inside the mask: 0 = perfect, 1 = no better than showing the left
  eye again, > 1 = worse than doing nothing. The number the two fixes (better fill, re-rendering the holes) must lower.
- also: error over the whole eye, the mask's share of the eye, and the 99th percentile of the per-pixel error in it.
--heat writes reproject's per-pixel error (red) over a dimmed sbs eye, mask outline in blue.
"""
import argparse
import subprocess
import sys

import numpy as np


def load(path):
    w, h = map(int, subprocess.run(["ffprobe", "-v", "error", "-select_streams", "v", "-show_entries", "stream=width,height",
                                    "-of", "csv=p=0", path], capture_output=True, text=True, check=True).stdout.strip().split(",")[:2])
    raw = subprocess.run(["ffmpeg", "-v", "error", "-i", path, "-f", "rawvideo", "-pix_fmt", "rgb24", "-"], capture_output=True, check=True).stdout
    return np.frombuffer(raw, np.uint8).reshape(h, w, 3).astype(np.int16)


def dilate(m, r):
    out = m.copy()
    for dy in range(-r, r + 1):
        for dx in range(-r, r + 1):
            out |= np.roll(np.roll(m, dy, 0), dx, 1)
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("prefix")
    ap.add_argument("--thr", type=float, default=12.0)
    ap.add_argument("--heat")
    a = ap.parse_args()
    left, sbs, rep = load(a.prefix + "-left.png"), load(a.prefix + "-sbs.png"), load(a.prefix + "-reproject.png")
    h, w = sbs.shape[:2]
    if rep.shape[1] != 2 * w or left.shape != sbs.shape:
        sys.exit(f"sizes don't match: left {left.shape} sbs {sbs.shape} reproject {rep.shape}")
    right = rep[:, w:]
    e_rep = np.abs(right - sbs).mean(axis=2)
    e_left = np.abs(left - sbs).mean(axis=2)
    mask = dilate(e_left > a.thr, 2)
    share = mask.mean() * 100
    if not mask.any():
        sys.exit("the two real eyes are identical: no parallax in this frame (sbs variants not ready yet?)")
    score = e_rep[mask].mean() / max(e_left[mask].mean(), 1e-6)
    print(f"{a.prefix}: eye {w}x{h}; mask {share:.1f} % of the eye (thr {a.thr})")
    print(f"  in mask: reproject err {e_rep[mask].mean():.2f}, left-eye err {e_left[mask].mean():.2f}, haze score {score:.3f}, "
          f"reproject p99 {np.percentile(e_rep[mask], 99):.1f}")
    print(f"  whole eye: reproject err {e_rep.mean():.2f}, left-eye err {e_left.mean():.2f}")
    if a.heat:
        base = (sbs * 0.35).astype(np.float32)
        base[..., 0] = np.minimum(255, base[..., 0] + e_rep * 3)
        edge = mask ^ dilate(mask, 1)
        base[edge] = [40, 90, 255]
        img = base.clip(0, 255).astype(np.uint8)
        subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{w}x{h}", "-i", "-", a.heat],
                       input=img.tobytes(), check=True)
        print(f"  heat map: {a.heat}")


if __name__ == "__main__":
    main()
