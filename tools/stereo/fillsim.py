#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""fillsim.py: reproject's right eye in numpy, for trying hole fills offline against the real right eye.

    fillsim.py <prefix> [--fill 3 | --fill all] [--maxdisp 0.0162 --popout 0.35] [--out right.png]

<prefix> is an M4DX_STEREO_COMPARE output (e.g. out/m3vm4/stcmp/hzd-fill-2700): -left.png, -sbs.png,
-reproject.png, -env.npy (the per-eye envelope the compose marches; r = left, g = right).

Re-does the compose's right eye (src/unix/src/stereo_reproject.metal, sfs_compose with k = 1, sgn = -1): the
16-step march + 6-step bisection on the envelope, then a hole fill. --fill 3 is the shader's (clone the background
strip just outside the foreground edge); first check `gpu` vs `sim3` agree, then compare the other fills. Each is
scored like haze.py (error vs the real right eye inside the parallax mask, divided by the left eye's error there).
The UI cut isn't modelled: the HUD sits at screen depth in both real eyes, so it falls outside the mask.
"""
import argparse
import os
import sys

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from haze import dilate, load  # noqa: E402


def sample_lin(row_map, u):
    """Linear sample along x (clamp to edge) of row_map (H, W) at u (H, W) in 0..1: the compose's sampler."""
    H, W = row_map.shape
    t = np.clip(u * W - 0.5, 0, W - 1)
    x0 = np.floor(t).astype(np.int64)
    x1 = np.minimum(x0 + 1, W - 1)
    f = t - x0
    r = np.arange(H)[:, None]
    return row_map[r, x0] * (1 - f) + row_map[r, x1] * f


def sample_img(img, u, nearest=False):
    H, W, _ = img.shape
    r = np.arange(H)[:, None]
    if nearest:
        x = np.clip((u * W).astype(np.int64), 0, W - 1)
        return img[r, x].astype(np.float32)
    t = np.clip(u * W - 0.5, 0, W - 1)
    x0 = np.floor(t).astype(np.int64)
    x1 = np.minimum(x0 + 1, W - 1)
    f = (t - x0)[..., None]
    return img[r, x0] * (1 - f) + img[r, x1] * f


def march(E, max_disp, pop, steps=16, bis=6):
    """The right eye's source u per pixel: first o in [oMin, oMax] with E(u - o) - o <= 0, refined."""
    H, W = E.shape
    u = (np.arange(W)[None, :] + 0.5) / W + np.zeros((H, 1))
    o_min, o_max = -max_disp * pop, max_disp
    off = np.full((H, W), o_max)
    hit = np.zeros((H, W), bool)
    prev_f = np.ones((H, W))
    prev_o = np.full((H, W), o_min)
    hit_o = np.zeros((H, W))
    hk = np.zeros((H, W), int)
    for k in range(steps + 1):
        o = o_min + (o_max - o_min) * k / steps
        f = sample_lin(E, u - o) - o
        new = (f <= 0) & ~hit
        t = np.clip(prev_f / np.maximum(prev_f - f, 1e-6), 0, 1)
        off = np.where(new, o if k == 0 else prev_o + (o - prev_o) * t, off)
        hit_o = np.where(new, o, hit_o)
        hk = np.where(new, k, hk)
        hit |= new
        upd = ~hit
        prev_f = np.where(upd, f, prev_f)
        prev_o = np.where(upd, o, prev_o)
    ref = hit & (hk > 0)
    lo, hi, flo = prev_o.copy(), hit_o.copy(), prev_f.copy()
    for _ in range(bis):
        m = 0.5 * (lo + hi)
        fm = sample_lin(E, u - m) - m
        pos = fm > 0
        lo = np.where(pos, m, lo)
        flo = np.where(pos, fm, flo)
        hi = np.where(pos, hi, m)
    fhi = sample_lin(E, u - hi) - hi
    off = np.where(ref, lo + (hi - lo) * np.clip(flo / np.maximum(flo - fhi, 1e-6), 0, 1), off)
    return u, u - off


def ramps(E, su):
    """Where the march landed on a steep part of the envelope (the disocclusion next to a near object), the
    background anchor ax (first flat texel on the background side, +x for the right eye) and the foreground edge ex
    (first flat texel on the other side), as in the shader. -1 where not found."""
    H, W = E.shape
    T2 = 2.0 / W
    r = np.arange(H)[:, None]
    xi = np.clip((su * W).astype(np.int64), 0, W - 1)
    at = lambda x: E[r, np.clip(x, 0, W - 1)]  # noqa: E731
    steep = (at(xi + 1) - at(xi - 1)) > T2
    ax = np.full((H, W), -1)
    pB, pA = at(xi), at(xi + 1)
    for j in range(1, 49):
        q = np.clip(xi + j, 0, W - 1)
        n2 = at(q + 1)
        ok = steep & (ax < 0) & ((n2 - pB) <= T2)
        ax = np.where(ok, q, ax)
        pB, pA = pA, n2
    ex = np.full((H, W), -1)
    efg = at(xi)
    hi2, mid2 = at(xi), at(xi - 1)
    for j in range(1, 49):
        q = np.clip(xi - j, 0, W - 1)
        lo2 = at(q - 1)
        ok = steep & (ex < 0) & ((hi2 - lo2) <= T2)
        ex = np.where(ok, q, ex)
        efg = np.where(ok, mid2, efg)
        hi2, mid2 = mid2, lo2
    return steep, xi, ax, ex, efg


def fill3(E, u, su):
    """The shader's tex_fill 3: clone the background strip just outside the foreground edge."""
    H, W = E.shape
    r = np.arange(H)[:, None]
    steep, xi, ax, ex, efg = ramps(E, su)
    e0 = E[r, xi]
    dbg = E[r, np.clip(ax, 0, W - 1)]
    use = steep & (ax >= 0) & ((dbg - e0) > 2.0 / W) & (ex >= 0)
    px = u - dbg
    return np.where(use, np.clip(px + (dbg - efg) + 1.0 / W, 0, 1), su), use


FILLS = {}


def fill(name):
    def reg(f):
        FILLS[name] = f
        return f
    return reg


@fill("none")
def f_none(left, E, u, su):
    return sample_img(left, su)


@fill("sim3")
def f_sim3(left, E, u, su):
    s, _ = fill3(E, u, su)
    return sample_img(left, s)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("prefix")
    ap.add_argument("--fill", default="all")
    ap.add_argument("--maxdisp", type=float, default=0.0162)
    ap.add_argument("--popout", type=float, default=0.35)
    ap.add_argument("--thr", type=float, default=12.0)
    ap.add_argument("--out")
    a = ap.parse_args()
    left, sbs = load(a.prefix + "-left.png"), load(a.prefix + "-sbs.png")
    rep = load(a.prefix + "-reproject.png")
    H, W, _ = left.shape
    gpu = rep[:, W:].astype(np.float32)
    E = np.load(a.prefix + "-env.npy").astype(np.float32)[..., 1]
    u, su = march(E, a.maxdisp, a.popout)
    mask = dilate((np.abs(sbs - left).max(2) > a.thr), 2)
    base = np.abs(left - sbs).mean(2)[mask].mean()
    print(f"{a.prefix}: eye {W}x{H}, mask {100 * mask.mean():.1f} %, left-eye err in mask {base:.2f}")

    def score(name, img):
        e = np.abs(img - sbs).mean(2)
        print(f"  {name:10s} err {e[mask].mean():6.2f}  haze {e[mask].mean() / base:.3f}  p99 {np.percentile(e[mask], 99):6.1f}  whole {e.mean():5.2f}")
        return e

    score("gpu", gpu)
    names = list(FILLS) if a.fill == "all" else [a.fill]
    for n in names:
        img = FILLS[n](left.astype(np.float32), E, u, su)
        score(n, img)
        if a.out and len(names) == 1:
            import subprocess
            subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{W}x{H}", "-i", "-", a.out],
                           input=np.clip(img + 0.5, 0, 255).astype(np.uint8).tobytes(), check=True)


if __name__ == "__main__":
    main()
