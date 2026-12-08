<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# stutterscan

Stutter metrics for a test run, from two views:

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

**Measure stutter untraced.** On the M2 Pro (macOS 27.0.1), Hellblade under M4DX showed two ~300 ms freezes in every
xctrace-recorded window, at the same offsets after the recording started (D3DMetal: none or one); the untraced stretch
before it has none (max 25–30 ms). xctrace's attach costs M4DX's Metal 4 path more than D3DMetal.

Checked on a synthetic recording (60 Hz, ~39 fps cadence, a 100 ms and a 250 ms freeze): fps 39.0, max 250 ms,
freezes 12/min (2 in 10 s).
