#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
# pop.py video...: one-frame pops. Decodes at 1512 wide, drops duplicate frames (the game runs slower than 60 fps),
# then marks pixels that differ (luma > T) from BOTH neighbours while the neighbours agree (< T/2): something that is
# there for one rendered frame only. Counts 8x8 tiles with >= 25% such pixels ("pop tiles") per frame, ignores the
# HUD corner (top-right 25% x 25%). Saves the 6 worst frames as prev|this|next strips for inspection.
# A second score, "solid", counts the tiles after eroding the pixel mask with a (2R+1)x(2R+1) minimum filter
# (R = POPCHECK_ERODE, default 1 = 3x3): thin outlines of an animation swinging back and forth (A -> B -> A; HZD:
# Aloy's idle sway) score 0 there, and a filled pop (an object missing for one frame) stays. It is not the main
# score: a pop of fine texture detail (#134's ground patch, a speckled mask) also erodes to 0 (Mac mini, #m4dx
# 2026-12-05). Read both: a high total with a solid score near 0 is usually animation; check the worst frames.
import os, sys, subprocess, numpy as np
T = 40
R = max(1, int(os.environ.get("POPCHECK_ERODE", "1")))
def erode(m, r):
    # Binary erosion with a square window; outside the image counts as unset.
    if r <= 0:
        return m
    h, w = m.shape
    p = np.zeros((h + 2 * r, w + 2 * r), bool)
    p[r : r + h, r : r + w] = m
    out = m.copy()
    for dy in range(2 * r + 1):
        for dx in range(2 * r + 1):
            out &= p[dy : dy + h, dx : dx + w]
    return out
def frames(path):
    # Streams the decode (a 60 s 1080p clip is ~7 GB of raw frames) and keeps only distinct rendered frames, as uint8.
    pr = subprocess.check_output(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height", "-of", "csv=p=0", path]).decode().split(",")
    w, h = int(pr[0]), int(pr[1])
    p = subprocess.Popen(["ffmpeg", "-loglevel", "error", "-i", path, "-f", "rawvideo", "-pix_fmt", "gray", "-"], stdout=subprocess.PIPE)
    keep = []
    while True:
        buf = p.stdout.read(w * h)
        if len(buf) < w * h: break
        f = np.frombuffer(buf, np.uint8).reshape(h, w)
        if not keep or np.abs(f.astype(np.int16) - keep[-1]).mean() > 0.3:
            keep.append(f)
    p.wait()
    return keep, w, h
def pop_tiles(a, b, c):
    # (pop tiles, solid pop tiles) of frame b between its neighbours a and c (uint8 luma, same shape).
    h, w = b.shape
    a, b, c = (x.astype(np.int16) for x in (a, b, c))
    mask_hud = np.ones((h, w), bool); mask_hud[: h // 4, 3 * w // 4 :] = False
    m = (np.abs(b - a) > T) & (np.abs(b - c) > T) & (np.abs(a - c) < T // 2) & mask_hud
    hh, ww = (h // 8) * 8, (w // 8) * 8
    tiles = lambda x: int((x[:hh, :ww].reshape(hh // 8, 8, ww // 8, 8).mean((1, 3)) >= 0.25).sum())
    return tiles(m), tiles(erode(m, R))
if sys.argv[1:2] == ["--strips"]:
    # popcheck.py --strips NAME_popK.png...: re-scores saved prev|this|next strips (any size; scaled back to three
    # 1512-wide frames): pop tiles and solid pop tiles of the middle frame.
    for path in sys.argv[2:]:
        pr = subprocess.check_output(["ffprobe", "-v", "error", "-show_entries", "stream=width,height", "-of", "csv=p=0", path]).decode().split(",")
        sw, sh = int(pr[0]), int(pr[1])
        w = 1512; h = round(sh * 3 * w / sw / 2) * 2
        raw = subprocess.check_output(["ffmpeg", "-loglevel", "error", "-i", path, "-vf", f"scale={3 * w}:{h}", "-f", "rawvideo", "-pix_fmt", "gray", "-"])
        s3 = np.frombuffer(raw, np.uint8).reshape(h, 3 * w)
        a, b, c = s3[:, :w], s3[:, w : 2 * w], s3[:, 2 * w :]
        n, sol = pop_tiles(a, b, c)
        print(f"{path.rsplit('/', 1)[-1]:40} pop tiles {n:4}  solid {sol:4}")
    sys.exit(0)
for path in sys.argv[1:]:
    f, w, h = frames(path)
    counts = []
    for i in range(1, len(f) - 1):
        n, sol = pop_tiles(f[i - 1], f[i], f[i + 1])
        counts.append((n, i, sol))
    n = np.array([c[0] for c in counts])
    sol = np.array([c[2] for c in counts])
    dur = float(subprocess.check_output(["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", path]))
    name = path.rsplit("/", 1)[-1].rsplit(".", 1)[0]
    print(f"{name:18} rendered frames {len(f):4} ({len(f)/dur:4.1f}/s)  pop tiles total {n.sum():5}  frames with >=3 pop tiles {int((n >= 3).sum()):3}  worst {n.max() if len(n) else 0}  solid total {sol.sum():5} worst {sol.max() if len(sol) else 0}")
    for k, (c, i, _) in enumerate(sorted(counts, reverse=True)[:6]):
        if c < 3: break
        strip = np.concatenate([f[i - 1], f[i], f[i + 1]], 1)
        out = path.rsplit(".", 1)[0] + f"_pop{k}.png"
        subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "gray", "-s", f"{3*w}x{h}", "-i", "-", "-vf", "scale=1800:-2", out], input=strip.tobytes())
