# SPDX-License-Identifier: LGPL-3.0-or-later
"""sharpness.py: right-eye horizontal sharpness vs the left eye, by disparity band (#302).

    sharpness.py DIR [first last]     DIR holds frame_NNN.png (left) and frame_NNN_r.png (right), m4dx-replay sbs
    sharpness.py LEFT.png RIGHT.png   one pair (e.g. M4DX_STEREO_COMPARE's -left / -sbs)

Blocks of 24x24 px (step 12) in the left eye with texture are matched in the right eye along x (SAD, d = -24..44 px,
right minus left); a block counts when its minimum is distinct (best SAD < 0.7 x the median over d) and it is not
flat UI (left and right identical at d = 0). Sharpness = horizontal gradient energy sum((I[x+1] - I[x])^2) of the
luma; the ratio is right / left summed over the blocks of a band. 1.0 = the right eye is as sharp as the left.
"""
import subprocess
import sys

import numpy as np

B, STEP, DMIN, DMAX = 24, 12, -24, 44
BANDS = [(-99, 5), (5, 12), (12, 20), (20, 26), (26, 45)]


def load(path):
    w, h = map(int, subprocess.run(["ffprobe", "-v", "error", "-select_streams", "v", "-show_entries", "stream=width,height",
                                    "-of", "csv=p=0", path], capture_output=True, text=True, check=True).stdout.strip().split(",")[:2])
    raw = subprocess.run(["ffmpeg", "-v", "error", "-i", path, "-f", "rawvideo", "-pix_fmt", "rgb24", "-"], capture_output=True, check=True).stdout
    a = np.frombuffer(raw, np.uint8).reshape(h, w, 3).astype(np.float32)
    return a @ np.array([0.299, 0.587, 0.114], np.float32)


def boxsum(a):
    """Sums of a over every BxB block, indexed by the block's top-left corner."""
    c = np.zeros((a.shape[0] + 1, a.shape[1] + 1), np.float64)
    c[1:, 1:] = a.cumsum(0).cumsum(1)
    return c[B:, B:] - c[:-B, B:] - c[B:, :-B] + c[:-B, :-B]


def pair(L, R):
    H, W = L.shape
    gl = np.zeros_like(L); gl[:, :-1] = (L[:, 1:] - L[:, :-1]) ** 2
    gr = np.zeros_like(R); gr[:, :-1] = (R[:, 1:] - R[:, :-1]) ** 2
    GL, GR = boxsum(gl), boxsum(gr)
    ys = np.arange(0, H - B, STEP)
    xs = np.arange(-DMIN, W - B - DMAX, STEP)
    yy, xx = np.meshgrid(ys, xs, indexing="ij")
    ds = np.arange(DMIN, DMAX + 1)
    sad = np.empty((len(ds),) + yy.shape, np.float64)
    for i, d in enumerate(ds):
        diff = np.abs(L[:, max(0, -d):W - max(0, d)] - R[:, max(0, d):W - max(0, -d)])
        S = boxsum(diff)
        sad[i] = S[yy, xx - max(0, -d)]
    best = sad.argmin(0)
    dbest = ds[best]
    smin = np.take_along_axis(sad, best[None], 0)[0]
    distinct = smin < 0.7 * np.median(sad, 0)
    flat_ui = sad[list(ds).index(0)] < 0.5 * B * B
    tex = GL[yy, xx] > 40.0 * B * B
    ok = distinct & ~flat_ui & tex
    el = GL[yy, xx]
    er = GR[yy, xx + dbest]
    out = []
    for lo, hi in BANDS:
        m = ok & (dbest >= lo) & (dbest < hi)
        out.append((int(m.sum()), float(el[m].sum()), float(er[m].sum())))
    return out


def main():
    a = sys.argv[1:]
    if a and a[0].endswith(".png"):
        pairs = [(a[0], a[1])]
    else:
        first, last = (int(a[1]), int(a[2])) if len(a) >= 3 else (40, 59)
        pairs = [(f"{a[0]}/frame_{n:03}.png", f"{a[0]}/frame_{n:03}_r.png") for n in range(first, last + 1)]
    tot = [[0, 0.0, 0.0] for _ in BANDS]
    per = [[] for _ in BANDS]
    for lp, rp in pairs:
        for i, (n, el, er) in enumerate(pair(load(lp), load(rp))):
            tot[i][0] += n; tot[i][1] += el; tot[i][2] += er
            if n >= 5:
                per[i].append(er / el)
    names = ["<5", "5-12", "12-20", "20-26", "26+"]
    print("band(px)  blocks  R/L(pooled)  per-frame median [min..max]")
    for i, nm in enumerate(names):
        n, el, er = tot[i]
        p = per[i]
        r = f"{er / el:.3f}" if el > 0 else "-"
        s = f"{np.median(p):.3f} [{min(p):.3f}..{max(p):.3f}]" if p else "-"
        print(f"{nm:8} {n:7}  {r:>11}  {s}")


if __name__ == "__main__":
    main()
