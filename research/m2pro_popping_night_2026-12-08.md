<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# M2 Pro, night of 2026-12-07/08: HZD popping A/Bs and a speed A/B

**Machine:** M2 Pro 16-core GPU (Apple8), 32 GB, macOS 27.0.1, CrossOver 26.3, AC power (A/B #5 on battery, 69–81 %).
**Scene:** canyon save, standing still (10 s still clip + 8 s walk), V-sync on, standard ini (1814x1178).
**Scoring:** `tools/popcheck/popscan.py` (#278/#279) on the still clips. "Major" = events of 40+ tiles. D3DMetal 3.0
scores 0 major events at this spot.
**Launch:** cap2.sh / live.sh with PSO archive, direct launch, OCR Continue: 60–77 s from launch to gameplay.
Series #5 and #6 were set up by Matteo's M5 Max session. #7–#9 and the speed A/B were run by the M2 Pro session while that
session was away.

## Popping: the result in one line

Each launch lands in either a **good mode** (0–50 major events, ~42–43 fps) or a **bad mode** (hundreds of major
events, ~39.5–41 fps), whatever the arm. 18 of the 42 M4DX launches scored in A/B #5–#9 were bad (150+ major events). (That count uses popscan's default 10-tile floor. Rescored at a 2-tile floor, *every* M4DX launch pops, from
5 to ~4000 abrupt pops per 10 s clip vs 0–1 for D3DMetal, so "good" launches are the low end of a continuum; see the
rescore in #m4dx, 2026-12-08.) No knob tried so far changes
the odds.

## A/Bs (major events per launch, in run order)

| A/B | run dir | build | arms |
|---|---|---|---|
| X | run-20261207-235755 | bd08370 | X (`M4DX_SDIAG=1`): 11, 18, 23, 25 |
| Y | run-20261208-000808 | 799bb93 | Y (`M4DX_SDIAG_FLAGS=1`): 474, 351, 461, 89 |
| #5 | run-20261208-012659 | 29d8bf5 | D0 0 / 12; BB 19 / 197; BS 582 / 36; XN 476 / 49; HZ 0 / 447 |
| #6 | run-20261208-025913 | 29d8bf5 | D0 279, 97, 63, 8; IS 151, 34, 11, 11 (each IS after a D0) |
| #7 | run-20261208-032110 | 29d8bf5 + PE `M4DX_DIAG_NO_ALIAS` | NA 427, 215, 23, 421; D0 98, 12, 216, 568 |
| #8 | run-20261208-041018 | 29d8bf5 + PE `M4DX_DIAG_TS_FREQ_MUL` | TF (×4) 0, 17, 3, 412; D0 572, 36, 17, 563 |
| #9 | run-20261208-042928 | 29d8bf5 | IS 174, 104, 341, 347; D0 168, 635, 17, 30 (IS first) |
| #10 | run-20261208-063426 | 29d8bf5 | INVALID: A ran without the adapter switches (install copies `out/`, not `build/`); 27, 534, 2, 0, 507, 22; D0 28, 29, 460 |
| #10b | run-20261208-070344 | 29d8bf5 + PE adapter + stall diagnostics (installed DLLs checked) | A 17, 279, 17, 363, 509; ST 413, 355, 186, 392 |
| (Matteo, 22:30) | run-20261207-223010 | 430f954 | I 34, 22; D0 22, 270 (scored with popscan afterwards) |
| (Matteo, 22:41) | run-20261207-224154 | 032b32b | I 26, 455; T 12, 0; S 291, 125 (34–36 fps); D0 465, 14 |
| (Matteo, 23:10) | run-20261207-231018 | 032b32b | T 530, 15, 524, 17; D0 34, 159; D3DMetal 0, 0 |

Arms:
- BB / BS: `M4DX_DIAG_BARRIER_BEFORE=feb6265633153e2d[:split]`, an encoder barrier (or a new encoder) before every
  culling dispatch.
- XN: SDIAG's CPU side without its GPU copy.
- HZ: `M4DX_SDIAG_HZ=1`. `ahead 0` in every frame of both runs, so q2 never culls against an unfinished Hi-Z
  pyramid.
- IS: `M4DX_INPASS_SPLIT=1` (#263).
- NA: placed resources in DEFAULT heaps created as committed resources, so nothing aliases. Caveat: this build has no
  counter that proves HZD's placed resources took that path.
- I: `M4DX_POSITION_INVARIANCE=1`; T: `M4DX_TG_COHERENCY=1`; S: `M4DX_QUEUE_SERIAL` (all origin/fix-popping).
- A: the adapter D3DMetal reports (see below): `M4DX_DIAG_UMA=0 M4DX_DIAG_VENDOR=amd M4DX_DIAG_BUDGET_MUL=2`
  (D3D12 ARCHITECTURE UMA/CacheCoherentUMA/IsolatedMMU FALSE, DXGI vendor/device 1002:66af, local budget × 2).
  Checked with a probe exe that the PE build reports these values with the env set, and (#10b) that the installed
  DLLs carry the switches. #10 is void: cap2's install copies `$ROOT/out/x86_64-windows`, which still held the
  previous build. #7's NA did take effect (HUD Metal memory 12.1–12.3 GB vs 7.3–7.6 for D0).
- ST: `M4DX_DIAG_STALL_FILE=<path> M4DX_DIAG_STALL_MS=3000`: one Present sleeps 3 s when the file appears; a watcher
  touched it 2–5 s into each still clip. Major events per second before / after the stall: 62.6/60.0, 52.9/54.9,
  22.7/32.5, 58.6/56.2.
- TF: GetTimestampFrequency × 4, so every GPU duration HZD measures looks 4× shorter. AdaptiveFPS is 0 in the
  ini.

## Ruled out

- The SDIAG copy damping X: Y's copy in the same encoder didn't damp, and XN without the copy didn't either. X's
  four good launches fit a run of good modes.
- Barriers before the culling dispatch (BB, BS).
- A Hi-Z race between queues (HZ probe).
- The Streaming bitmask (Matteo: `ab 0` and almost no CPU changes).
- Aliasing of placed DEFAULT-heap resources (NA; see the caveat).
- A GPU-time feedback loop in HZD (TF).
- In-pass UAV barriers (IS): A/B #6's 4/4 pairs didn't hold with IS first (#9).
- MSC position invariance (I), threadgroup memory coherency (T), serialized queues (S): each has bad launches.
- The adapter M4DX reports (A, #10b): vendor, UMA and budget made D3DMetal-like still give 3 bad launches of 5.
- A long stall (ST): the bad mode carries on at the same rate after a 3 s stall. Matteo's 23:03 capture
  (canyon-20261207-2303) shows the cliff dithered in its live frames 0–6 and solid from frame 7 on, but the capture
  window runs at ~1.5 fps, so each restarted fade-in completes within a frame: probably a bad-mode capture.
- Camera pose per launch: phase correlation on the arch region of every clip's frame at 2 s gives the same offset
  within ±0.1 px for good and bad launches.
- Frames-in-flight depth. In the 8 launches with sdiag `fences` columns, every fence's mean lag (actual − polled,
  frames 200+) is the same in good and bad launches: the busiest fence 1.47–1.58 vs 1.60, the others 0.4–0.6 and
  0.65–0.9.
- The typed-pad rewrite falling back. There is no "MSC rejected the DXIL rewrite" line in any live log, and the
  counts of unaligned typed views don't track the mode. Warm caches could hide a cold-compile fallback.

## What differs between the modes (sdiagh, A/B #5: ab5-HZ good, ab10-HZ bad, frames 300+)

| | good | bad |
|---|---|---|
| visible list (mean) | 622 | 931 |
| fade-in starts / frame | 33 | 49 |
| fade-outs / frame | 0.6 | 0.7 |
| Hi-Z mip 3 changed texels / frame, p50 / p95 | 2 / 5 | 3 / 83 |

In one frame (5 s into the still clip) the bad launch shows the big near cliff on the left dithered,
half-transparent and with less detail; the good launch shows it solid. HUD memory is higher in the bad launch
(app 11.45 vs 11.00 GB, Metal 7.56 vs 7.28 GB). The culling samples the latest Hi-Z pyramid in both modes
(sdiagh `m` seen = encoded in every frame from 300 on).

With a still camera, the bad mode's Hi-Z has bursts of large changes. Whether they cause the fade-ins or follow from
them is open: lag correlations are weak (0.14 / 0.17 at lag 0, about 0 at ±1–3).

## Speed A/B (run-20261208-034101, live2.sh)

Uncapped, V-sync off, still camera, all runs at 1392–1398 MHz. live2.sh is live.sh plus `M_FLAGS` on the M arm.
The tree is wt-91ab1af, so M = the four #280 flags, which match today's defaults.

| arm | fps (runs) | vs D3DMetal 3.0 | HUD GPU ms | Mcycles/frame |
|---|---|---|---|---|
| D3DMetal 3.0 | 50.6 (50.7, 50.5, 50.6) | — | 19.56 | n/a |
| M (today's defaults) | 46.5 (47.7, 45.6, 46.5) | −8.1 % | 21.91 | 22.01 |
| F = M + RR_NARROW + PRESENT_ASYNC + QUEUE_THREADS=1 | 45.7 (48.0, 45.7, 43.1) | −9.7 % | 23.05 | 22.22 |

- Round 4's "G" set (+8 % on the M5 Max) doesn't carry over to Apple8.
- The spread between runs looks like the popping mode. Good-mode runs are about −5.5 % from D3DMetal, so fixing the
  bad mode is also worth about 3–5 % fps here.

## Adapter: D3DMetal vs M4DX (probe exe, bottle m4dx-test)

| | D3DMetal 3.0 | M4DX |
|---|---|---|
| vendor:device | 1002:66af "AMD Compatibility Mode" | 106b:4d34 "Apple M2 Pro" |
| Dedicated / DedicatedSystem / Shared MB | 25559 / 25559 / 25559 | 25559 / 0 / 25559 |
| local budget / non-local budget MB | 51118 / 25559 | 25559 / 25559 |
| AvailableForReservation (local) MB | 51118 | 0 |
| UMA / CacheCoherentUMA / IsolatedMMU | 0 / 0 / 0 | 1 / 1 / 1 |
| TiledResourcesTier | 2 | 0 |
| GPU VA bits per resource / process | 64 / 64 | 40 / 40 |

## Hellblade (run-20261208-055344, hb2.sh)

D3DMetal 3.0 88.4 fps (86.6, 90.1), M4DX 91ab1af defaults 61.8 (60.6, 63.1): −30.0 % still, −28.3 % walk,
HUD GPU ms 10.72 vs 15.17 (+41 %), 1 % low 41.5 vs 9.3. Uncapped, V-sync off, 1814x1178, ~1395 MHz both. Two runs
per arm (the free-disk guard stopped the series; hb2.sh now exports each run's traces right after it).
Where the GPU time goes (xctrace metal-gpu-intervals, still window, per frame; s01/s04 D, s02/s03 M):

| | D3DMetal | M4DX |
|---|---|---|
| render passes / compute encoders | 56 / 14 | 99 / 44 |
| fragment / compute / vertex ms | 8.7 / 1.9 / 1.9 | 11.0 / 2.7 / 2.3 |
| GPU busy | 95–96 % | 89 % |
| fragment passes < 200 µs | 44 (1.6 ms) | 86 (3.7 ms) |
| fragment passes ≥ 2 ms | 1 (2.6 ms) | 0 |

M4DX_STATS pass-end reasons per frame: set_rts 40, **barrier 31.6**, end_of_list 9, clear_dsv 2.5, clear_rtv 2,
copy_buffer 1.5, dispatch 1. Most of the extra passes end at a D3D12 barrier that D3DMetal keeps inside one pass.

hb2.sh also needed a fullscreen fix: `winshot` finds no window for the fullscreen game, so `grab()` falls back to
`screencapture -x -m` (on_menu has checked the game is in front).

## Practical notes

- This Mac has only MSC 3.x headers (`/usr/local/include/metal_irconverter`), so main's unix side doesn't build here
  (`IRCompatibilityFlagEnsureTGMemoryCoherency` is missing). PE-only diagnostics were built on a copy of
  wt-29d8bf5bdcad, with `M4DX_BUILD_ID` exported for both `meson setup` and `meson compile`, so they pair with the
  deployed .so. Without the export, vcs_tag regenerates the id from git.
- cap2.sh doesn't run popscan, so the clips were scored afterwards. live.sh does it in `score()`.

## Next candidates

- Find what HZD decides at load time: streaming and LOD state, budgets read through DXGI (M4DX reports a fixed
  Budget and CurrentUsage 0), and resource placement per launch. A per-launch dump of the culling inputs (Instances,
  PerFrame, FadeStates) in the first frames after load, compared between good and bad launches, would narrow it.
- A capture of a bad-mode launch, for replay on the M5 Max. Does the bad mode survive replay?
