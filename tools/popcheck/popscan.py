#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
# popscan.py [options] clip...: finds objects that pop, flicker or fade in and out in a game recording, as events.
#
# popcheck.py only sees one-frame pops (A-B-A: one rendered frame differs from both neighbours while they agree).
# HZD's canyon wall on the M2 Pro (#m4dx 2026-12-07) dissolves out and back in over ~8-12 rendered frames, several
# times a second, so popcheck scored it as clean or "3 of 6 runs" while it happened in every run. popscan looks for
# any region that leaves its usual look for a while and then comes back:
#
#   still clips (default): every 8x8 tile is compared with its own temporal median (per pixel, so a texture change
#   with the same mean brightness still counts), after a per-frame gain correction (auto exposure). A tile is "out"
#   in a frame when that difference is above a threshold that grows with the tile's own frame-to-frame noise. An
#   out-run of a tile counts only when (1) it starts or ends abruptly: within 1-2 rendered frames the tile changes
#   by at least half the run's peak difference, (2) the tile is quiet around that jump (the jump is >= 4x the tile's
#   median change in the 12 frames before or after), (3) runs longer than one frame change the same pixels the
#   same way throughout (cosine >= 0.8 against the peak frame), and (4) runs of 4+ frames hold: their median
#   frame-to-frame change inside is at most a third of the edge jump. A pop, a forced hide (HZD hides at once and fades
#   back in over ~8 frames) or a flicker passes all three; an idle animation, a swinging arm, drifting smoke or
#   clouds fail at least one. Counted runs are joined into events (8-connected per frame, linked between
#   consecutive frames when they overlap). Events whose tiles travel across the screen are "moving", events
#   covering 40 % of the screen "global" (a lighting change): neither counts. A pure slow dissolve with no abrupt
#   edge (fade out over 4+ frames and back over 4+) is mostly missed; POPSCAN_DISSOLVE=1 tries it but lets animation
#   through.
#
#   walk clips (--walk, or a name containing _walk): the camera moves, so a tile's history means nothing. Each
#   rendered frame t is compared with frames t-1 and t+L (L = 1..POPSCAN_WALK_SPAN, default 6) warped onto it with
#   optical flow (OpenCV DIS, at half resolution). A pixel is out when it differs from both warped neighbours while
#   they agree with each other: something is on screen for L frames that is there neither before nor after.
#   Disocclusions don't count (the neighbours disagree there). Same grouping. ~1.5 min per 8 s clip on the M2 Pro.
#
# Output: one line per clip, key=value after the name: verdict, major (events >= 40 tiles, ~50x50 px at 1512
# wide), events (>= 10 tiles), pops (1 frame) / fades (2+ frames), affected frames, worst area, longest event,
# volume (tile-frames), and the moving / gradual / global events that were not counted. --json FILE writes every
# event (frame range, seconds into the clip, box, area, kind); --strips DIR writes before | worst | after strips of
# the 6 largest events with the box drawn, and a heat map. Verdict: POPS with any major event, minor with only
# small ones, else clean.
#
# Calibration (M2 Pro, macOS 27.0, canyon save, 1512x950 clips, 2026-12-07): D3DMetal 3.0 still clips: 0 major
# events (worst 17 tiles, character animation), walk clips 0 major (worst 27). Synthetic events injected into those
# clips (popscan_selftest.py, 8 seeds x 2 clips): objects >= 64 px that pop or hide-and-fade-back are found 102/102
# (86 as major); slow dissolves 32/64; 16 px objects are below the floor. Every M4DX still clip of A/B #1-#3 but
# one scores POPS.
#
# Needs numpy and opencv-python (cv2). Decodes with ffmpeg at 1512 wide, like popcheck, and drops duplicate frames
# (the game renders below the 60 fps of the recording).
import argparse, json, os, subprocess, sys
import numpy as np

S = 8                                                        # tile size in pixels at 1512 wide
T_ABS = float(os.environ.get("POPSCAN_T", "9"))              # minimum mean |diff| (luma) for a tile to be out
K_NOISE = float(os.environ.get("POPSCAN_K", "3"))            # out threshold += K * tile's median frame-to-frame diff
MIN_AREA = int(os.environ.get("POPSCAN_MIN_AREA", "10"))      # largest per-frame area of a counted event, tiles
MAJOR_AREA = int(os.environ.get("POPSCAN_MAJOR", "40"))  # events this large decide the verdict (see header)
MAX_LEN = int(os.environ.get("POPSCAN_MAX_LEN", "240"))      # longer out-runs are a lasting change, not a pop
ABRUPT = float(os.environ.get("POPSCAN_ABRUPT", "0.5"))  # see abrupt_runs()
COH = float(os.environ.get("POPSCAN_COH", "0.8"))        # abrupt runs must also be this coherent (coherence())
COH_DISSOLVE = float(os.environ.get("POPSCAN_COH_DISSOLVE", "0.9"))  # gradual runs count when this coherent
DISSOLVE = os.environ.get("POPSCAN_DISSOLVE", "0") != "0"
CTX = 12                                                 # frames of context each side for the quiet test
QUIET = float(os.environ.get("POPSCAN_QUIET", "4"))      # jump must be this many x the context's median change
HOLD = float(os.environ.get("POPSCAN_HOLD", "3"))        # edge jump >= HOLD x the run's median inner change
GLOBAL_FRAC = 0.4                                            # an event covering this much of the screen is global
WALK_SPAN = int(os.environ.get("POPSCAN_WALK_SPAN", "6"))
WALK_T = float(os.environ.get("POPSCAN_WALK_T", "30"))       # per-pixel threshold in walk mode


def decode(path, width=1512):
    pr = subprocess.check_output(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
                                  "stream=width,height", "-of", "csv=p=0", path]).decode().split(",")
    w, h = int(pr[0]), int(pr[1])
    if w != width:
        h = int(round(h * width / w / 2)) * 2
        w = width
    # Frame times come from the stream (showinfo's pts_time), not from counting at 60 fps: an avfoundation
    # recording can have a fine time base, and a default (cfr) decode then duplicates frames by the thousand
    # (Mac mini, #m4dx 2026-12-08: fps=2.1 and t1_s=166 on 10 s clips). passthrough keeps one output per input.
    p = subprocess.Popen(["ffmpeg", "-hide_banner", "-nostats", "-loglevel", "info", "-i", path, "-fps_mode",
                          "passthrough", "-vf", f"scale={w}:{h},showinfo", "-f", "rawvideo", "-pix_fmt", "gray", "-"],
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    times = []

    def read_err():
        for ln in p.stderr:
            i = ln.find(b"pts_time:")
            if i >= 0:
                try:
                    times.append(float(ln[i + 9:].split()[0]))
                except ValueError:
                    pass
    import threading
    th_ = threading.Thread(target=read_err, daemon=True)
    th_.start()
    keep, total, src = [], 0, []
    while True:
        buf = p.stdout.read(w * h)
        if len(buf) < w * h:
            break
        total += 1
        f = np.frombuffer(buf, np.uint8).reshape(h, w)
        if not keep or np.abs(f.astype(np.int16) - keep[-1]).mean() > 0.3:
            keep.append(f)
            src.append(total - 1)
    p.wait()
    th_.join(5)
    if len(times) < total:                                # no timestamps: assume a 60 fps recording
        times = [i / 60.0 for i in range(total)]
    t0 = times[0] if times else 0.0
    decode.times = [times[i] - t0 for i in src]          # seconds into the clip of each rendered frame
    decode.duration = (times[total - 1] - t0 + 1 / 60.0) if total else 0.0
    return np.stack(keep) if keep else np.zeros((0, h, w), np.uint8), total


def hud_mask(th, tw):
    # Metal HUD corner. D3DMetal's HUD (with the GPTK counters) reaches ~27 % of the height, deeper than
    # popcheck's 25 %; its changing digits would count. POPSCAN_HUD=x0,y0,x1,y1 (fractions) masks another box.
    m = np.ones((th, tw), bool)
    x0, y0, x1, y1 = (float(v) for v in os.environ.get("POPSCAN_HUD", "0.75,0,1,0.3").split(","))
    m[int(y0 * th): int(np.ceil(y1 * th)), int(x0 * tw): int(np.ceil(x1 * tw))] = False
    return m


def tile_mean(x, th, tw):
    return x[: th * S, : tw * S].reshape(th, S, tw, S).mean((1, 3))


def still_out(F):
    """Per-frame boolean out-tile maps (n, th, tw) for a clip with a still camera, plus the reference frame."""
    n, h, w = F.shape
    th, tw = h // S, w // S
    R = np.empty((h, w), np.float32)
    for y in range(0, h, 32):                                # temporal median per pixel, in row chunks
        R[y: y + 32] = np.median(F[:, y: y + 32], axis=0)
    Rt = tile_mean(R, th, tw)
    D = np.empty((n, th, tw), np.float32)
    J = np.empty((n, th, tw), np.float32)
    gains = np.ones(n, np.float32)
    prev = None
    for t in range(n):
        f = F[t].astype(np.float32)
        tm = tile_mean(f, th, tw)
        ok = (tm > 16) & (Rt > 16)
        g = float(np.median(Rt[ok] / tm[ok])) if ok.sum() > 50 else 1.0   # auto-exposure gain
        f *= g
        gains[t] = g
        D[t] = tile_mean(np.abs(f - R), th, tw)
        J[t] = tile_mean(np.abs(f - prev), th, tw) if prev is not None else 0
        prev = f
    noise = np.median(J[1:], axis=0) if n > 2 else np.zeros((th, tw), np.float32)
    base = np.median(D, axis=0)
    thr = T_ABS + base + K_NOISE * noise
    out = (D > thr) & hud_mask(th, tw)
    return out, R, {"D": D - base, "J": J, "F": F, "R": R, "g": gains}


def warp(img, flow):
    import cv2
    h, w = img.shape
    gx, gy = np.meshgrid(np.arange(w, dtype=np.float32), np.arange(h, dtype=np.float32))
    return cv2.remap(img, gx + flow[..., 0], gy + flow[..., 1], cv2.INTER_LINEAR, borderMode=cv2.BORDER_REPLICATE)


def walk_out(F):
    """Out-tile maps for a clip with a moving camera (see the header)."""
    import cv2
    n, h, w = F.shape
    th, tw = h // S, w // S
    dis = cv2.DISOpticalFlow_create(cv2.DISOPTICAL_FLOW_PRESET_MEDIUM)
    half = (w // 2, h // 2)

    def flow(x, y):                                      # flow at half resolution (4x cheaper), scaled back up
        f = dis.calc(cv2.resize(x, half, interpolation=cv2.INTER_AREA), cv2.resize(y, half, interpolation=cv2.INTER_AREA), None)
        return cv2.resize(f, (w, h), interpolation=cv2.INTER_LINEAR) * 2.0

    out = np.zeros((n, th, tw), bool)
    D = np.zeros((n, th, tw), np.float32)
    hm = hud_mask(th, tw)
    for t in range(1, n - 1):
        b = F[t]
        a = warp(F[t - 1], flow(b, F[t - 1])).astype(np.int16)
        bi = b.astype(np.int16)
        da = np.abs(bi - a) > WALK_T
        best = np.zeros((h, w), bool)
        for L in range(1, WALK_SPAN + 1):
            if t + L >= n:
                break
            c = warp(F[t + L], flow(b, F[t + L])).astype(np.int16)
            m = da & (np.abs(bi - c) > WALK_T) & (np.abs(a - c) < WALK_T / 2)
            best |= m
        frac = tile_mean(best.astype(np.float32), th, tw)
        D[t] = frac
        out[t] = (frac >= 0.25) & hm
    return out, None, None


def label2d(m):
    import cv2
    n, lab, stats, _ = cv2.connectedComponentsWithStats(m.astype(np.uint8), connectivity=8)
    return n, lab


def coherence(aux, s0, e0, y, x):
    """Median cosine between the tile's per-pixel change (vs the reference) in each frame of the run and in its peak
    frame. A pop, a step or a dissolve changes the same pixels the same way and only the amount varies (cosine ~1);
    a moving or deforming thing (an animated character, smoke, clouds) changes different pixels in each frame."""
    F, R, g = aux["F"], aux["R"], aux["g"]
    X = F[s0: e0 + 1, y * S: (y + 1) * S, x * S: (x + 1) * S].astype(np.float32) * g[s0: e0 + 1, None, None]
    X = (X - R[y * S: (y + 1) * S, x * S: (x + 1) * S]).reshape(e0 - s0 + 1, -1)
    nr = np.linalg.norm(X, axis=1) + 1e-6
    p = int(np.argmax(nr))
    return float(np.median(X @ X[p] / (nr * nr[p])))


def abrupt_runs(keep, aux):
    """Per tile-frame: True when the tile's out-run starts or ends abruptly. A pop or a forced hide/show changes a
    tile within 1-2 rendered frames (jump >= ABRUPT x the run's peak difference); slow animation (an idle sway),
    drifting smoke or clouds leave their usual look gradually and are dropped. In HZD a hidden object fades back in
    over ~8 frames but disappears at once (#m4dx 2026-12-07, capture fade states 7 -> 8..15), so one abrupt end is
    enough."""
    n, th, tw = keep.shape
    A = np.zeros_like(keep)
    if aux is None:
        A[:] = keep
        return A
    D, J = aux["D"], aux["J"]
    for y in range(th):
        for x in range(tw):
            k = keep[:, y, x]
            if not k.any():
                continue
            t = 0
            while t < n:
                if not k[t]:
                    t += 1
                    continue
                s0 = t
                while t < n and k[t]:
                    t += 1
                e0 = t - 1
                peak = float(D[s0: e0 + 1, y, x].max())
                jin = max(J[s0, y, x], J[s0 + 1, y, x] if s0 + 1 <= e0 else 0) if s0 > 0 else 0
                jout = max(J[e0 + 1, y, x], J[e0 + 2, y, x] if e0 + 2 < n else 0) if e0 + 1 < n else 0
                # The tile must be quiet around the jump: a pop hits a static spot, an animated spot (Aloy's
                # hands, a cape) keeps moving before and after and its jumps are just the faster moments.
                cin = float(np.median(J[max(1, s0 - CTX): s0 - 1, y, x])) if s0 - 1 > max(1, s0 - CTX) else 0
                cout = float(np.median(J[e0 + 3: e0 + 3 + CTX, y, x])) if e0 + 3 < n else 0
                ok = (jin >= ABRUPT * peak and jin >= QUIET * cin) or (jout >= ABRUPT * peak and jout >= QUIET * cout)
                if ok and e0 - s0 >= 3:
                    # Hold-then-return: inside a pop or a hide the tile holds (or fades steadily); an animation
                    # (Aloy's idle at 720p on the M4, #m4dx 2026-12-08) keeps changing shape during the run.
                    hold = float(np.median(J[s0 + 2: e0, y, x])) if e0 > s0 + 2 else 0
                    ok = hold * HOLD <= max(jin, jout)
                if e0 > s0:                                   # longer than one frame: same change throughout
                    c = coherence(aux, s0, e0, y, x)
                    ok = (ok and c >= COH) or (DISSOLVE and c >= COH_DISSOLVE)
                if ok:
                    A[s0: e0 + 1, y, x] = True
    return A


def events(out, aux=None):
    """Groups out tiles into events (8-connected per frame, linked across frames by overlap)."""
    n, th, tw = out.shape
    # Out-runs longer than MAX_LEN are a lasting change (something that stays different), not a pop.
    run = np.zeros((th, tw), np.int32)
    keep = out.copy()
    start = np.zeros((th, tw), np.int32)
    for t in range(n + 1):
        cur = out[t] if t < n else np.zeros((th, tw), bool)
        ending = (run > 0) & ~cur
        for y, x in zip(*np.nonzero(ending & (run > MAX_LEN))):
            keep[start[y, x]: t, y, x] = False
        start = np.where(cur & (run == 0), t, start)
        run = np.where(cur, run + 1, 0)
    A = abrupt_runs(keep, aux)
    # Group abrupt, coherent runs and the rest separately, so a pop next to an animated character is not
    # swallowed by the character's gradual event.
    res = _group(keep & A, A, False) + _group(keep & ~A, A, True)
    res.sort(key=lambda e: -e["volume"])
    return res


def _group(keep, A, gradual):
    n, th, tw = keep.shape
    parent = {}

    def find(a):
        while parent[a] != a:
            parent[a] = parent[parent[a]]
            a = parent[a]
        return a

    labs = []
    prev_lab, prev_n = None, 0
    for t in range(n):
        k, lab = label2d(keep[t])
        lab = np.where(lab > 0, lab + 0, 0)
        ids = [(t, i) for i in range(1, k)]
        for i in ids:
            parent[i] = i
        if prev_lab is not None and k > 1 and prev_n > 1:
            both = (lab > 0) & (prev_lab > 0)
            pairs = set(zip(lab[both].tolist(), prev_lab[both].tolist()))
            for a, b in pairs:
                ra, rb = find((t, a)), find((t - 1, b))
                if ra != rb:
                    parent[ra] = rb
        labs.append(lab)
        prev_lab, prev_n = lab, k
    ev = {}
    for t in range(n):
        lab = labs[t]
        for i in np.unique(lab[lab > 0]).tolist():
            r = find((t, i))
            ys, xs = np.nonzero(lab == i)
            e = ev.setdefault(r, {"frames": {}, "union": set(), "onset": {}})
            fr = e["frames"].setdefault(t, [0, 10 ** 9, 10 ** 9, -1, -1])
            fr[0] += len(ys)
            e["abrupt"] = e.get("abrupt", 0) + int(A[t, ys, xs].sum())
            fr[1], fr[2] = min(fr[1], ys.min()), min(fr[2], xs.min())
            fr[3], fr[4] = max(fr[3], ys.max()), max(fr[4], xs.max())
            for y, x in zip(ys.tolist(), xs.tolist()):
                e["union"].add((y, x))
                e["onset"].setdefault((y, x), t)
    res = []
    total_tiles = int(hud_mask(th, tw).sum())
    for e in ev.values():
        fr = e["frames"]
        ts = sorted(fr)
        areas = [fr[t][0] for t in ts]
        maxa = max(areas)
        peak = ts[int(np.argmax(areas))]
        union = len(e["union"])
        y0 = min(fr[t][1] for t in ts); x0 = min(fr[t][2] for t in ts)
        y1 = max(fr[t][3] for t in ts); x1 = max(fr[t][4] for t in ts)
        onsets = np.array(list(e["onset"].values()))
        sync = float((np.abs(onsets - np.median(onsets)) <= 1).mean())
        dur = ts[-1] - ts[0] + 1
        kind = "pop" if dur == 1 else "fade"
        if maxa >= GLOBAL_FRAC * total_tiles:
            kind = "global"
        elif dur > 3 and union > 2.5 * maxa and sync < 0.5:
            kind = "moving"
        elif gradual:
            kind = "gradual"
        res.append({"kind": kind, "start": ts[0], "end": ts[-1], "frames": dur, "peak": peak,
                    "max_area": maxa, "volume": int(sum(areas)), "union": union, "sync": round(sync, 2),
                    "abrupt": round(e.get("abrupt", 0) / max(1, sum(areas)), 2),
                    "box_px": [int(x0 * S), int(y0 * S), int((x1 + 1) * S), int((y1 + 1) * S)]})
    res.sort(key=lambda e: -e["volume"])
    return res


def counted(e):
    return e["kind"] in ("pop", "fade") and e["max_area"] >= MIN_AREA


def analyse(F, walk=False):
    out, R, aux = (walk_out if walk else still_out)(F)
    ev = events(out, aux)
    good = [e for e in ev if counted(e)]
    n = len(F)
    hit = np.zeros(n, bool)
    for e in good:
        hit[e["start"]: e["end"] + 1] = True
    s = {"frames": n, "events": len(good), "pops": sum(e["kind"] == "pop" for e in good),
         "fades": sum(e["kind"] == "fade" for e in good),
         "affected": int(hit.sum()), "affected_pct": round(100.0 * hit.mean(), 1) if n else 0.0,
         "worst_area": max((e["max_area"] for e in good), default=0),
         "longest": max((e["frames"] for e in good), default=0),
         "volume": int(sum(e["volume"] for e in good)),
         "moving": sum(e["kind"] == "moving" for e in ev),
         "gradual": sum(e["kind"] == "gradual" for e in ev), "global": sum(e["kind"] == "global" for e in ev)}
    s["major"] = sum(e["max_area"] >= MAJOR_AREA for e in good)
    s["verdict"] = "POPS" if s["major"] else ("minor" if s["events"] else "clean")
    return s, ev, out, R


def strips(F, ev, out, R, prefix, nworst=6):
    import cv2
    good = [e for e in ev if counted(e)][:nworst]
    n = len(F)
    for k, e in enumerate(good):
        x0, y0, x1, y1 = e["box_px"]
        idx = [max(0, e["start"] - 1), e["peak"], min(n - 1, e["end"] + 1)]
        ims = []
        for i in idx:
            im = cv2.cvtColor(F[i], cv2.COLOR_GRAY2BGR)
            cv2.rectangle(im, (x0, y0), (x1, y1), (0, 0, 255), 3)
            cv2.putText(im, f"frame {i}", (12, 40), cv2.FONT_HERSHEY_SIMPLEX, 1.2, (0, 255, 255), 2)
            ims.append(im)
        cv2.putText(ims[1], f"{e['kind']} {e['frames']} fr, {e['max_area']} tiles", (12, 84),
                    cv2.FONT_HERSHEY_SIMPLEX, 1.2, (0, 255, 255), 2)
        cv2.imwrite(f"{prefix}_ev{k}.jpg", cv2.resize(np.concatenate(ims, 1), None, fx=0.6, fy=0.6),
                    [cv2.IMWRITE_JPEG_QUALITY, 85])
    heat = out.sum(0).astype(np.float32)                 # out-frames per tile, inside counted events' boxes
    keepmask = np.zeros_like(heat, bool)
    for e in good:
        x0, y0, x1, y1 = (v // S for v in e["box_px"])
        keepmask[y0:y1, x0:x1] = True
    heat *= keepmask
    base = R if R is not None else F[len(F) // 2].astype(np.float32)
    bg = cv2.cvtColor(base.astype(np.uint8), cv2.COLOR_GRAY2BGR)
    if heat.max() > 0:
        hm = cv2.resize((255 * heat / heat.max()).astype(np.uint8), (out.shape[2] * S, out.shape[1] * S),
                        interpolation=cv2.INTER_NEAREST)
        col = cv2.applyColorMap(hm, cv2.COLORMAP_INFERNO)
        a = (hm > 0)[..., None] * 0.6
        bg[: col.shape[0], : col.shape[1]] = (bg[: col.shape[0], : col.shape[1]] * (1 - a) + col * a).astype(np.uint8)
    cv2.imwrite(f"{prefix}_heat.jpg", cv2.resize(bg, None, fx=0.6, fy=0.6), [cv2.IMWRITE_JPEG_QUALITY, 85])


def line(name, s, fps=None):
    keys = ["verdict", "major", "frames", "events", "pops", "fades", "affected", "affected_pct", "worst_area", "longest",
            "volume", "moving", "gradual", "global"]
    return f"{name:24} " + " ".join(f"{k}={s[k]}" for k in keys) + (f" fps={fps:.1f}" if fps else "")


def main():
    ap = argparse.ArgumentParser(description="pop / flicker / fade events in game recordings")
    ap.add_argument("clips", nargs="+")
    ap.add_argument("--walk", action="store_true", help="moving camera (default: by name, *_walk* is a walk clip)")
    ap.add_argument("--still", action="store_true", help="force still mode")
    ap.add_argument("--json", help="write every event of every clip here")
    ap.add_argument("--strips", help="directory for worst-event strips and heat maps")
    a = ap.parse_args()
    allres = {}
    for path in a.clips:
        name = os.path.basename(path).rsplit(".", 1)[0]
        walk = a.walk or (not a.still and "_walk" in name)
        F, total = decode(path)
        if len(F) < 5:
            print(f"{name:24} verdict=void frames={len(F)}")
            continue
        s, ev, out, R = analyse(F, walk)
        dur = decode.duration
        print(line(name, s, len(F) / dur if dur else None) + (" mode=walk" if walk else ""), flush=True)
        for e in ev:                                      # seconds into the clip
            e["t0_s"] = round(decode.times[e["start"]], 3)
            e["t1_s"] = round(decode.times[e["end"]], 3)
        allres[name] = {"summary": s, "mode": "walk" if walk else "still", "events": ev}
        if a.strips:
            os.makedirs(a.strips, exist_ok=True)
            strips(F, ev, out, R, os.path.join(a.strips, name))
    if a.json:
        with open(a.json, "w") as fh:
            json.dump(allres, fh, indent=1)


if __name__ == "__main__":
    main()
