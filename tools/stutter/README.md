<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# stutterscan

Stutter metrics for a test run, from two views. Needs a python3 with **numpy** (e.g. Homebrew's `/opt/homebrew/bin/python3`
after `pip3 install numpy`); the display view also needs `ffmpeg`/`ffprobe` on PATH, and `--plot` needs matplotlib.

Views:

- **app**: the Metal HUD log (`MTL_HUD_LOG_ENABLED=1`, as live.sh/cap2/hb.sh run every arm): per-frame present intervals.
  `--meta <run>.meta --window still|walk|pre` picks a window by the byte offsets the scripts record; `pre` is the
  untraced stretch just before the still window.
- **display**: a screen recording: when the picture actually changed, from the stream's timestamps. It needs camera
  motion (walk clips); a still scene can't tell a repeated frame from an unchanged one.

Metrics: p50/p95/p99/p99.9/max frame time, 1 % low fps, hitches (> 2x median), stutters (>= 50 ms) and freezes
(>= 100 ms) per minute, `lost` (ms per second spent beyond the median in hitch frames), `jitter` (median frame-to-frame
change; ~1 vblank means alternating 1/2-vblank frames under V-sync).

```
python3 -I tools/stutter/stutterscan.py --log run/s02-M.log --meta run/s02-M.meta --window pre --pre-lines 60
python3 -I tools/stutter/stutterscan.py --clip run/p1-F_walk.mkv --plot ft.png --json ft.json
```

**Overhead: none at run time.** It only reads what every run already writes (the HUD log, and the clips popcheck
records anyway), after the game has exited. So it can go into every test on every Mac: add its line to the run's
results next to fps. Short windows (the 8 s walk) give per-minute rates from one or two events; report the event
count and max with them, and use a longer traversal to rank arms.

**Measure stutter untraced.** On the M2 Pro (macOS 27.0.1), Hellblade under M4DX showed two ~300 ms freezes in every
xctrace-recorded window, at the same offsets after the recording started (D3DMetal: none or one); the untraced stretch
before it has none (max 25–30 ms). xctrace's attach costs M4DX's Metal 4 path more than D3DMetal.

Checked on a synthetic recording (60 Hz, ~39 fps cadence, a 100 ms and a 250 ms freeze): fps 39.0, max 250 ms,
freezes 12/min (2 in 10 s).

First real use (M2 Pro 16-core GPU, macOS 27.0.1, CrossOver 26.3; HZD canyon, 1814x1178, V-sync off, run-20261208-152646):
no hitch in any still window of D3DMetal 3.0, 4.0b3 or M4DX 96c0858 (one 2x hitch in one 3.0 run); single 50-90 ms
hitches in the 8 s walks of 2/5 M4DX, 1/4 D3DMetal 3.0 and 1/3 4.0b3 runs.
