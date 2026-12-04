#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
# pop.py video...: one-frame pops. Decodes at 1512 wide, drops duplicate frames (the game runs slower than 60 fps),
# then marks pixels that differ (luma > T) from BOTH neighbours while the neighbours agree (< T/2): something that is
# there for one rendered frame only. Counts 8x8 tiles with >= 25% such pixels ("pop tiles") per frame, ignores the
# HUD corner (top-right 25% x 25%). Saves the 6 worst frames as prev|this|next strips for inspection.
import sys, subprocess, numpy as np
T = 40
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
for path in sys.argv[1:]:
    f, w, h = frames(path)
    mask_hud = np.ones((h, w), bool); mask_hud[: h // 4, 3 * w // 4 :] = False
    counts = []
    for i in range(1, len(f) - 1):
        a, b, c = (x.astype(np.int16) for x in (f[i - 1], f[i], f[i + 1]))
        m = (np.abs(b - a) > T) & (np.abs(b - c) > T) & (np.abs(a - c) < T // 2) & mask_hud
        hh, ww = (h // 8) * 8, (w // 8) * 8
        tiles = m[:hh, :ww].reshape(hh // 8, 8, ww // 8, 8).mean((1, 3)) >= 0.25
        counts.append((int(tiles.sum()), i))
    n = np.array([c for c, _ in counts])
    dur = float(subprocess.check_output(["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", path]))
    name = path.rsplit("/", 1)[-1].rsplit(".", 1)[0]
    print(f"{name:18} rendered frames {len(f):4} ({len(f)/dur:4.1f}/s)  pop tiles total {n.sum():5}  frames with >=3 pop tiles {int((n >= 3).sum()):3}  worst {n.max() if len(n) else 0}")
    for k, (c, i) in enumerate(sorted(counts, reverse=True)[:6]):
        if c < 3: break
        strip = np.concatenate([f[i - 1], f[i], f[i + 1]], 1)
        out = path.rsplit(".", 1)[0] + f"_pop{k}.png"
        subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "gray", "-s", f"{3*w}x{h}", "-i", "-", "-vf", "scale=1800:-2", out], input=strip.tobytes())
