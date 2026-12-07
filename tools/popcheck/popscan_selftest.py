#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
# popscan_selftest.py [--walk] [--seeds N] clean_clip...: measures popscan.py on synthetic events injected into clips
# that have no pops (D3DMetal). Each trial pastes square patches taken from elsewhere in the same frame (an object
# replaced by what is behind it, or by something else) over a spot for L rendered frames, in three shapes:
#   step    out at once, back at once (a pop of L frames; L = 1 is popcheck's case)
#   hzd     out at once, fades back over min(L, 8) frames (HZD's forced hide + fade-in, #m4dx 2026-12-07)
#   dissolve fades out over L/2 and back over L/2 (no abrupt edge at all: the worst case)
# Prints recall per size x duration x shape, binned by the patch's contrast (mean |luma diff|), and the false
# positives: counted events that overlap no injection. In walk mode the patch moves with the scene is not modelled:
# it stays at a fixed screen spot, like a HUD-locked artefact, which is a harder case for flow warping.
import argparse, os, sys
import numpy as np
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import popscan

SIZES = (16, 32, 64, 128)
DURS = (1, 2, 4, 8, 16, 32)
SHAPES = ("step", "hzd", "dissolve")


def alpha(shape, L):
    if shape == "step":
        return np.ones(L)
    if shape == "hzd":
        k = min(L, 8)
        a = np.ones(L)
        a[L - k:] = np.linspace(1, 1.0 / (k + 1), k) if k > 1 else 1
        return a
    h = max(1, L // 2)
    up = np.linspace(1.0 / (h + 1), 1, h)
    return np.concatenate([up, up[::-1]])[:L] if L > 1 else np.ones(1)


def inject(F, rng, walk):
    n, h, w = F.shape
    G = F.copy()
    truth = []
    t = 4
    cases = [(s, L, sh) for s in SIZES for L in DURS for sh in SHAPES]
    rng.shuffle(cases)
    for s, L, sh in cases:
        if t + L + 4 >= n:
            break
        for _ in range(50):
            x = int(rng.integers(0, w - s)); y = int(rng.integers(0, h - s))
            if not (y < int(0.3 * h) + s and x > 3 * w // 4 - s):     # keep off the masked HUD corner
                break
        dx = int(rng.choice([-1, 1]) * rng.integers(s + 40, max(s + 41, w // 3)))
        sx = min(max(0, x + dx), w - s)
        dy = int(rng.integers(-h // 6, h // 6)); sy = min(max(0, y + dy), h - s)
        a = alpha(sh, L)
        con = []
        for i in range(L):
            fr = G[t + i]
            src = F[t + i, sy: sy + s, sx: sx + s].astype(np.float32)
            dst = fr[y: y + s, x: x + s].astype(np.float32)
            fr[y: y + s, x: x + s] = np.clip(dst * (1 - a[i]) + src * a[i], 0, 255).astype(np.uint8)
            con.append(float(np.abs(src - dst).mean()))
        truth.append({"size": s, "L": L, "shape": sh, "t0": t, "t1": t + L - 1, "box": (x, y, x + s, y + s),
                      "contrast": float(np.mean(con))})
        t += L + int(rng.integers(6, 14))
    return G, truth


def overlap(e, tr):
    x0, y0, x1, y1 = e["box_px"]; a0, b0, a1, b1 = tr["box"]
    return e["start"] <= tr["t1"] + 1 and e["end"] >= tr["t0"] - 1 and x0 < a1 and a0 < x1 and y0 < b1 and b0 < y1


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("clips", nargs="+")
    ap.add_argument("--walk", action="store_true")
    ap.add_argument("--seeds", type=int, default=3)
    a = ap.parse_args()
    rows, fps_total, base_fp = [], 0, 0
    for path in a.clips:
        F, _ = popscan.decode(path)
        s0, ev0, _, _ = popscan.analyse(F, a.walk)
        base_fp += s0["events"]
        print(f"{os.path.basename(path)}: clean-clip events {s0['events']} (worst area {s0['worst_area']})", flush=True)
        for seed in range(a.seeds):
            rng = np.random.default_rng(seed * 7919 + len(path))
            G, truth = inject(F, rng, a.walk)
            s, ev, _, _ = popscan.analyse(G, a.walk)
            good = [e for e in ev if popscan.counted(e)]
            for tr in truth:
                tr["hit"] = any(overlap(e, tr) for e in good)
                tr["major"] = any(overlap(e, tr) and e["max_area"] >= popscan.MAJOR_AREA for e in good)
                rows.append(tr)
            fp = [e for e in good if not any(overlap(e, tr) for tr in truth)]
            fps_total += len(fp)
            print(f"  seed {seed}: injected {len(truth)}, found {sum(t['hit'] for t in truth)}, false positives "
                  f"{len(fp)}", flush=True)
    print(f"\nclean clips: {base_fp} events; injected runs: {fps_total} events away from any injection")
    for sh in SHAPES:
        big = [r for r in rows if r["size"] >= 64 and r["shape"] == sh]
        print(f"size >= 64 px, {sh:8}: found {sum(r['hit'] for r in big)}/{len(big)}, as major "
              f"{sum(r['major'] for r in big)}/{len(big)}")
    for lo, hi in ((0, 15), (15, 30), (30, 255)):
        sub = [r for r in rows if lo <= r["contrast"] < hi]
        if not sub:
            continue
        print(f"\ncontrast {lo}-{hi} (mean |luma diff| of the patch): {sum(r['hit'] for r in sub)}/{len(sub)}")
        print("size  shape    " + " ".join(f"L={L:<4}" for L in DURS))
        for s in SIZES:
            for sh in SHAPES:
                cells = []
                for L in DURS:
                    c = [r for r in sub if r["size"] == s and r["shape"] == sh and r["L"] == L]
                    cells.append(f"{sum(r['hit'] for r in c)}/{len(c)}".ljust(6) if c else "-".ljust(6))
                print(f"{s:<5} {sh:8} " + " ".join(cells))


if __name__ == "__main__":
    main()
