#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""stutterscan: stutter metrics from a game log (Metal HUD frame intervals) and/or a screen recording.

Two views of the same run:
  app      Metal HUD log lines (MTL_HUD_LOG_ENABLED=1): per-frame present interval as the app paces it.
  display  the screen recording: when the picture on screen actually changed, from the stream's own timestamps.
           Only meaningful when the camera moves (walk clips): on a still scene an unchanged frame looks the same
           as a repeated one.

Metrics (both views):
  p50/p95/p99/p99.9/max frame time, 1 % low fps (mean fps of the slowest 1 % of frames),
  hitches: frames > 2x the median; stutters: frames >= 50 ms; freezes: frames >= 100 ms (per minute),
  lost: sum of (frame - median) over hitch frames, in ms per second of play ("time spent stuttering"),
  jitter: median |frame_i - frame_{i-1}| in ms (pacing unevenness without big hitches).

Usage:
  stutterscan.py --log game.log [--range A:B | --meta run.meta --window still|walk] [--name X]
  stutterscan.py --clip walk.mkv [--name X]
  --json out.json writes everything (frame times included); --plot out.png draws the frame-time graph.
"""
import argparse, json, re, subprocess, sys

try:
    import numpy as np
except ImportError:
    sys.exit("stutterscan: needs numpy (pip3 install numpy, or run it with a python3 that has it)")


def hud_frames(path, a=0, b=None):
    """Per-frame present intervals (ms) from metal-HUD lines between byte offsets a and b."""
    with open(path, "rb") as f:
        f.seek(a)
        txt = f.read(None if b is None else max(0, b - a)).decode(errors="replace")
    ft = []
    for line in txt.splitlines():
        if "metal-HUD:" not in line:
            continue
        x = line.split("metal-HUD: ", 1)[1].split(",")[3:]
        for i in range(0, len(x) - 1, 2):
            try:
                v = float(x[i])
            except ValueError:
                continue
            if v > 0:
                ft.append(v)
    return np.array(ft)


def meta_range(meta, window):
    """Byte offsets of the still/walk window: live.sh/cap2 'offsets a b c' or hb.sh 's0= s1= w0= w1='."""
    t = open(meta).read()
    m = re.search(r"offsets\s+(\d+)\s+(\d+)\s+(\d+)", t)
    if m:
        a, b, c = map(int, m.groups())
        return (a, b) if window == "still" else (b, c)
    k = dict(re.findall(r"\b(s0|s1|w0|w1)=(\d+)", t))
    if k:
        return (int(k["s0"]), int(k["s1"])) if window == "still" else (int(k["w0"]), int(k["w1"]))
    sys.exit(f"{meta}: no window offsets")


def clip_frames(path, width=256, thr=None):
    """Displayed-frame durations (ms): a new picture starts where the frame differs from the previous one."""
    pts = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "v", "-show_entries", "frame=pts_time",
                          "-of", "csv=p=0", path], capture_output=True, text=True).stdout.split()
    pts = np.array([float(p.split(",")[0]) for p in pts if p.strip()])
    raw = subprocess.run(["ffmpeg", "-v", "error", "-i", path, "-fps_mode", "passthrough",
                          "-vf", f"scale={width}:-2,format=gray", "-f", "rawvideo", "-"], capture_output=True).stdout
    W, H = map(int, subprocess.run(["ffprobe", "-v", "error", "-select_streams", "v", "-show_entries",
                                    "stream=width,height", "-of", "csv=p=0", path],
                                   capture_output=True, text=True).stdout.strip().split(",")[:2])
    h = int(round(H * width / W / 2)) * 2
    n = len(raw) // (width * h)
    fr = np.frombuffer(raw[: n * width * h], np.uint8).reshape(n, h, width).astype(np.int16)
    pts = pts[:n]
    d = np.abs(np.diff(fr, axis=0)).mean(axis=(1, 2))
    # noise floor: encoder noise between identical game frames is tiny compared with a moving camera
    if thr is None:
        thr = max(0.15, float(np.percentile(d, 10)) * 0.5) if len(d) else 0.15
    new = np.concatenate([[True], d > thr])
    starts = pts[new]
    return np.diff(starts) * 1000.0, dict(threshold=thr, recorded=n, distinct=int(new.sum()))


def metrics(ft):
    if len(ft) < 10:
        return None
    s = np.sort(ft)
    med = float(np.median(ft))
    dur_s = ft.sum() / 1000.0
    k = max(1, len(ft) // 100)
    hitch = ft > 2 * med
    return dict(
        frames=int(len(ft)), seconds=round(dur_s, 2), fps=round(len(ft) / dur_s, 1),
        p50=round(med, 2), p95=round(float(np.percentile(ft, 95)), 2), p99=round(float(np.percentile(ft, 99)), 2),
        p999=round(float(np.percentile(ft, 99.9)), 2), max=round(float(s[-1]), 1),
        low1=round(1000.0 / float(s[-k:].mean()), 1),
        hitches_pm=round(hitch.sum() / dur_s * 60, 1),
        stutters_pm=round((ft >= 50).sum() / dur_s * 60, 1),
        freezes_pm=round((ft >= 100).sum() / dur_s * 60, 1),
        lost_ms_per_s=round(float((ft[hitch] - med).sum()) / dur_s, 2),
        jitter=round(float(np.median(np.abs(np.diff(ft)))), 2),
    )


def line(name, view, m):
    if not m:
        return f"{name:22s} {view:7s} too few frames"
    return (f"{name:22s} {view:7s} fps={m['fps']} p50={m['p50']} p99={m['p99']} p99.9={m['p999']} max={m['max']} "
            f"1%low={m['low1']} hitch/min={m['hitches_pm']} stutter/min={m['stutters_pm']} "
            f"freeze/min={m['freezes_pm']} lost={m['lost_ms_per_s']}ms/s jitter={m['jitter']}")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--log"); ap.add_argument("--range"); ap.add_argument("--meta")
    ap.add_argument("--window", choices=["still", "walk", "pre"], default="walk",
                    help="pre: the --pre-lines HUD lines that end 5 lines before the still window (untraced in hb.sh)")
    ap.add_argument("--pre-lines", type=int, default=30)
    ap.add_argument("--clip"); ap.add_argument("--threshold", type=float)
    ap.add_argument("--name", default=""); ap.add_argument("--json"); ap.add_argument("--plot")
    a = ap.parse_args()
    out = {}
    if a.log:
        rng = (0, None)
        if a.range:
            x, y = a.range.split(":"); rng = (int(x), int(y) if y else None)
        elif a.meta and a.window == "pre":
            s0 = meta_range(a.meta, "still")[0]
            offs, pos = [], 0
            with open(a.log, "rb") as f:
                for raw in f:
                    if pos >= s0:
                        break
                    if b"metal-HUD:" in raw:
                        offs.append(pos)
                    pos += len(raw)
            offs = offs[-(a.pre_lines + 5):-5] if len(offs) > a.pre_lines + 5 else offs
            rng = (offs[0], offs[-1]) if offs else (0, s0)
        elif a.meta:
            rng = meta_range(a.meta, a.window)
        ft = hud_frames(a.log, *rng)
        out["app"] = dict(metrics=metrics(ft), frames=[round(float(v), 3) for v in ft])
        print(line(a.name or a.log.split("/")[-1], "app", out["app"]["metrics"]))
    if a.clip:
        ft, info = clip_frames(a.clip, thr=a.threshold)
        out["display"] = dict(metrics=metrics(ft), info=info, frames=[round(float(v), 3) for v in ft])
        print(line(a.name or a.clip.split("/")[-1], "display", out["display"]["metrics"]))
    if a.json:
        json.dump(out, open(a.json, "w"))
    if a.plot:
        import matplotlib
        matplotlib.use("Agg")
        import matplotlib.pyplot as plt
        fig, ax = plt.subplots(figsize=(10, 3))
        for view, d in out.items():
            ft = np.array(d["frames"])
            ax.plot(np.cumsum(ft) / 1000.0, ft, lw=0.8, label=view)
        ax.set_xlabel("s"); ax.set_ylabel("frame ms"); ax.set_yscale("log"); ax.legend(); ax.grid(alpha=0.3)
        fig.tight_layout(); fig.savefig(a.plot, dpi=110)


if __name__ == "__main__":
    main()
