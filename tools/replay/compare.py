#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Compare two frame-replay outputs (m4dx-replay OUT dirs, or a capture's live/ dir as the base).

Usage: compare.py BASE_DIR PR_DIR [--tol 8] [--max-changed 0.5] [--max-gpu 5] [--quiet]

Per frame: max and mean absolute RGB difference, and the % of pixels where some channel differs by more than
--tol. GPU time: median per-frame GPU busy time (frames.csv) of both runs and the delta. Exits 1 when a frame
has more than --max-changed % of pixels changed, or the median GPU time got more than --max-gpu % slower.
Needs numpy. Reads the PNGs m4dx-replay writes (8-bit RGBA, any filter) with zlib alone.
"""
import argparse
import csv
import os
import struct
import sys
import zlib

import numpy as np


def read_png(path):
    with open(path, "rb") as f:
        data = f.read()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError(f"{path}: not a PNG")
    pos, idat, w = 8, [], None
    while pos < len(data):
        n, typ = struct.unpack(">I4s", data[pos:pos + 8])
        body = data[pos + 8:pos + 8 + n]
        if typ == b"IHDR":
            w, h, depth, ctype, _, _, interlace = struct.unpack(">IIBBBBB", body)
            if depth != 8 or ctype not in (2, 6) or interlace:
                raise ValueError(f"{path}: only 8-bit RGB/RGBA, non-interlaced")
            bpp = 4 if ctype == 6 else 3
        elif typ == b"IDAT":
            idat.append(body)
        elif typ == b"IEND":
            break
        pos += 12 + n
    raw = np.frombuffer(zlib.decompress(b"".join(idat)), dtype=np.uint8).reshape(h, 1 + w * bpp)
    filters, rows = raw[:, 0], raw[:, 1:].astype(np.int32)
    if filters.any():  # undo PNG filters row by row (m4dx-replay writes none)
        out = np.zeros_like(rows)
        for y in range(h):
            f, r = filters[y], rows[y]
            up = out[y - 1] if y else np.zeros_like(r)
            if f == 0:
                out[y] = r
            elif f == 2:
                out[y] = (r + up) & 255
            else:
                cur = np.zeros_like(r)
                for x in range(len(r)):
                    a = cur[x - bpp] if x >= bpp else 0
                    b = up[x]
                    c = up[x - bpp] if x >= bpp else 0
                    if f == 1:
                        p = a
                    elif f == 3:
                        p = (a + b) // 2
                    else:
                        pa, pb, pc = abs(b - c), abs(a - c), abs(a + b - 2 * c)
                        p = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                    cur[x] = (r[x] + p) & 255
                out[y] = cur
        rows = out
    return rows.reshape(h, w, bpp)[:, :, :3].astype(np.int16)


def frames(d):
    return sorted(f for f in os.listdir(d) if f.startswith("frame_") and f.endswith(".png"))


def gpu_times(d):
    p = os.path.join(d, "frames.csv")
    if not os.path.exists(p):
        return None
    with open(p) as f:
        return [float(r["gpu_busy_ms"]) for r in csv.DictReader(f)]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("base")
    ap.add_argument("pr")
    ap.add_argument("--tol", type=int, default=8, help="per-channel difference that counts as a changed pixel")
    ap.add_argument("--max-changed", type=float, default=0.5, help="max %% of changed pixels in any frame")
    ap.add_argument("--max-gpu", type=float, default=5.0, help="max %% slower median GPU time per frame")
    ap.add_argument("--quiet", action="store_true")
    a = ap.parse_args()

    bad = []
    fb, fp = frames(a.base), frames(a.pr)
    common = [f for f in fb if f in set(fp)]
    if len(common) != len(fb) or len(common) != len(fp):
        bad.append(f"frame count differs: base {len(fb)}, pr {len(fp)}")
    worst = (0.0, None)
    if not a.quiet:
        print(f"{'frame':>16} {'max':>5} {'mean':>8} {'changed%':>9}")
    for f in common:
        x, y = read_png(os.path.join(a.base, f)), read_png(os.path.join(a.pr, f))
        if x.shape != y.shape:
            bad.append(f"{f}: size {x.shape[1]}x{x.shape[0]} vs {y.shape[1]}x{y.shape[0]}")
            continue
        d = np.abs(x - y)
        changed = 100.0 * np.count_nonzero(d.max(axis=2) > a.tol) / (d.shape[0] * d.shape[1])
        if changed > worst[0]:
            worst = (changed, f)
        if not a.quiet:
            print(f"{f:>16} {int(d.max()):5d} {d.mean():8.4f} {changed:9.4f}")
        if changed > a.max_changed:
            bad.append(f"{f}: {changed:.3f}% of pixels changed by more than {a.tol}")
    print(f"images: {len(common)} frames compared, worst {worst[0]:.4f}% changed ({worst[1]})")

    gb, gp = gpu_times(a.base), gpu_times(a.pr)
    if gb and gp:
        mb, mp = float(np.median(gb)), float(np.median(gp))
        delta = 100.0 * (mp - mb) / mb if mb > 0 else 0.0
        print(f"gpu: median busy per frame {mb:.3f} ms -> {mp:.3f} ms ({delta:+.1f}%), total {sum(gb):.1f} -> {sum(gp):.1f} ms")
        if delta > a.max_gpu:
            bad.append(f"GPU time {delta:+.1f}% (limit {a.max_gpu}%)")
    for b in bad:
        print("REGRESSION:", b)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
