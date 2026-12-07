<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# M2 Pro live HZD, main 91ab1af: the four Apple8 opt-in flags together (2026-12-07)

**Machine:** M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, CrossOver 26.3.
**Build:** M4DX main 91ab1af (build id `91ab1af8cdf8`), built on the M5 Max and copied to the M2 Pro.
MSC 4.0b3 through `M4DX_MSC_PATH`, `M4DX_PSO_ARCHIVE=1` on every M4DX arm, direct launch.
**Series:** run-20261207-212445 (live.sh with proposals 01–04), 21:24–22:28.

## Arms

- **D:** D3DMetal 3.0 (GPTK 3.0 in CrossOver 26.3).
- **M:** M4DX main defaults, which since #266 includes `M4DX_TS_MODE=cpu`.
- **F:** M plus the four opt-in fixes from the Apple8 cost study ([m3vm4.md](m3vm4.md)):
  - `M4DX_ENC_FOLD=1` (#268);
  - `M4DX_TS_INLINE=1` (#269);
  - `M4DX_GPU_EVENT=1` (#272);
  - `M4DX_TEX_USAGE_NARROW=1` (#267).

## Speed A/B

Uncapped, V-sync off, standard ini. 3 runs per arm, interleaved. Every run was within 0.5 % of the 1391 MHz median
GPU clock, so no run was dropped.

| arm | fps still (runs) | vs D | fps still+walk | vs D | HUD GPU ms p50 | vs D | Mcycles/frame |
|---|---|---|---|---|---|---|---|
| D | **50.1** (49.3, 50.1, 50.4) | — | 49.3 | — | 19.69 | — | n/a |
| M | **43.1** (45.1, 43.1, 42.9) | −13.9 % | 43.0 | −12.8 % | 24.25 | +23.2 % | 23.44 |
| F | **46.6** (47.6, 43.8, 46.6) | −7.1 % | 46.1 | −6.5 % | 21.84 | +10.9 % | 21.94 |

**F vs M:**
- fps: +8.1 % still, +7.2 % still+walk;
- HUD GPU time: −9.9 %;
- Mcycles/frame: −6.4 %;
- p99 frame time about equal (29.3–33.3 ms vs 31.7–33.5 ms).

The four flags together halve M4DX's gap to D3DMetal 3.0 on Apple8. That is about what the replay predicted: the
M2 Pro hzd4 replay showed −3.7 % (ENC_FOLD), −1.1 % (TS_INLINE) and −1.5 % (GPU_EVENT) of GPU time, plus TEX_USAGE_NARROW.

Neither M nor F resolved any timestamps on the GPU (`ts_resolves` 0, TS cpu). Compared with the 16:50 series on
000a3f5 ([m2pro_live_2026-12-07.md](m2pro_live_2026-12-07.md)), M's 43.1 fps (−13.9 %) is close to that series'
TS cpu arm (46.0 fps, −9.0 %). D was 50.6 fps there and 50.1 here.

| run | fps still | frame p50 / p99 ms | HUD GPU ms | MHz | Mcycles/frame |
|---|---|---|---|---|---|
| s01-D ¹ | 49.3 | 19.92 / 32.52 | 19.92 | 1390 | n/a |
| s02-M | 45.1 | 21.87 / 33.47 | 22.56 | 1390 | 21.81 |
| s03-F | 47.6 | 20.99 / 29.33 | 21.67 | 1395 | 21.91 |
| s04-F | 43.8 | 23.09 / 33.33 | 23.72 | 1398 | 22.79 |
| s05-M | 43.1 | 23.41 / 32.28 | 24.26 | 1398 | 23.44 |
| s06-D | 50.1 | 19.72 / 26.90 | 19.69 | 1391 | n/a |
| s07-D | 50.4 | 19.65 / 29.85 | 19.69 | 1391 | n/a |
| s08-M | 42.9 | 23.40 / 31.74 | 24.25 | 1398 | 23.62 |
| s09-F | 46.6 | 21.19 / 31.75 | 21.84 | 1391 | 21.94 |

¹ A ~0.9 s background OCR test on the M2 Pro overlapped the first seconds of s01-D's window. Its result is in line
with s06/s07.

## Popcheck (canyon, V-sync on, 10 s still clip)

| run | fps | pop tiles total | frames ≥ 3 tiles | worst | solid total |
|---|---|---|---|---|---|
| p1-M | 41.7 | 494 | 58 | 27 | 158 |
| p2-D | 44.1 | 133 | 4 | 4 | 0 |
| p3-F | 41.4 | **26738** | 32 | 2467 | 13743 |
| p4-F | 43.9 | 81 | 22 | 4 | 14 |
| p5-D | 46.7 | 143 | 3 | 4 | 0 |
| p6-M | 41.0 | **33105** | 31 | 1751 | 15051 |
| p7-M | 41.1 | **38177** | 27 | 1923 | 17243 |
| p8-F-retry ² | 44.5 | 186 | 14 | 22 | 41 |
| p9-D | 42.9 | 94 | 9 | 5 | 0 |

- **The flags neither cause nor fix the canyon popping.**
  - Large bursts (worst frame ≥ 1.7 k tiles): 2 of 3 M runs and 1 of 3 F runs.
  - D3DMetal: 0 of 3.
- The popping is a separate correctness bug. The current lead is HZD's depth pre-pass followed by
  `D3D12_COMPARISON_FUNC_EQUAL` draws with a different vertex shader. Without MSC's position-invariance flag, Apple8 may
  compile the two `precise` SV_Position chains differently, so EQUAL fails. That is being tested live as
  `M4DX_POSITION_INVARIANCE=1` (fix-popping).

² p8-F voided once because the game wasn't frontmost: under direct launch the process is named `wineloader`, so
live.sh's name-based `front()` did nothing (fixed in proposal 05). On the retry, one Continue press was sent by hand
in the menu phase, before any measurement.

## Notes

- results.md's header line in this run dir still names 000a3f5. The preflight log confirms 91ab1af8cdf8 for every
  M4DX arm, and that each F flag string is present in the unix build.
- Not measured here: whether the flags change Hellblade on the M2 Pro (the "after" run is next), or the M5 Max live
  popcheck of F.
