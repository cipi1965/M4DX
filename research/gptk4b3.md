<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Live HZD: D3DMetal 3.0 vs D3DMetal 4.0b3 vs M4DX (2026-12-06)

All numbers: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, on AC power. Bottle m4dx-hzd (APFS clone of the
play bottle, msync on), same save and scene as every HZD run. Settings are `tools/hzd-settings/graphicsconfig.ini`
(1814x1178, no upscaling, no FPS cap), with V-sync as stated per round. D3DMetal was observed only through the Metal
HUD, the list of images mapped by our own game process and the GPU clock. Nothing inside D3DMetal was disassembled.

**Summary.**
- With the standard settings (V-sync on, 120 Hz panel), all three arms run at the refresh cap: 118-120 fps
  displayed. 4.0b3 alone misses a vsync now and then (p99 16.7 ms, 118 fps).
- With in-game V-sync off, every arm runs uncapped. M4DX (main f6372c6, defaults) is **+4.6 % fps over D3DMetal 3.0**
  (still camera, 143.2 vs 137.0) and **-1.0 % against D3DMetal 4.0b3** (144.7), which is within run-to-run noise.
  4.0b3 is ~5-8 % faster than 3.0 here.
- The per-frame GPU time on the HUD is lowest for 3.0 (5.9-6.0 ms). M4DX and 4.0b3 are about equal (6.6-7.0 ms),
  even though M4DX runs at a 3-7 % lower GPU clock.

## Arms

| arm | what | how it is selected |
|---|---|---|
| A | D3DMetal 3.0 (CrossOver 26.3 as shipped) | `CX_GRAPHICS_BACKEND=d3dmetal WINEDLLOVERRIDES="d3d12,dxgi,d3d11=b;nvapi64,nvapi=d"` |
| B | D3DMetal 4.0b3 (GPTK 4.0 beta 3 redist) | as A, plus `CX_ROOT=<clone>` (below) |
| C | M4DX main f6372c6, defaults (UAV_TRACK, LIST_CARRY, PRODUCER_NARROW, QUEUE_THREADS=2) | installed with `tools/hzd.sh install`, launched with `M4DX_STATS=1 M4DX_ALLOW_TEARING=1` (as the speed gate) |

All three arms run with `MTL_HUD_ENABLED=1 MTL_HUD_LOG_ENABLED=1`. The `metal-HUD:` log lines give the frame interval
and GPU time of every frame for D3DMetal and M4DX alike, the same metric `tools/returnal-ab.sh` uses.
`CX_APPLEGPTK_LIBD3DSHARED_PATH` is set to each arm's own `libd3dshared.dylib`, as CrossOver's `bin/wine` would
set it (`run-in-bottle.sh` doesn't).

## Running D3DMetal 4.0b3 without touching CrossOver.app

CrossOver's `cxcompatdb.so` prepends `$CX_ROOT/lib64/apple_gptk/wine` to the DLL path when D3DMetal is the
backend. `tools/run-in-bottle.sh` takes `CX_ROOT` from the environment, and so does `hzd.sh` (pass it as a launch
argument). So an APFS clone of CrossOver's support tree, with only `apple_gptk` replaced, is enough:

```sh
CX=/Applications/CrossOver.app/Contents/SharedSupport/CrossOver
D=<scratch>/cx-gptk4b3
cp -c -R "$CX" "$D"                    # APFS clone: instant, ~0 bytes; the app itself is only read
rm -rf "$D/lib64/apple_gptk/external" "$D/lib64/apple_gptk/wine"
cp -c -R <gptk4.0b3>/redist/lib/external <gptk4.0b3>/redist/lib/wine "$D/lib64/apple_gptk/"
tools/hzd.sh launch CX_ROOT="$D" CX_GRAPHICS_BACKEND=d3dmetal \
    CX_APPLEGPTK_LIBD3DSHARED_PATH="$D/lib64/apple_gptk/external/libd3dshared.dylib" \
    "WINEDLLOVERRIDES=d3d12,dxgi,d3d11=b;nvapi64,nvapi=d"
```

The 4.0b3 redist has the same layout as CrossOver's `apple_gptk`: `external/{D3DMetal.framework,libd3dshared.dylib}`
and `wine/x86_64-{unix,windows}`, with the unix `.so` files as symlinks to `libd3dshared.dylib`. It adds `d3d10`,
`d3d12core` and `nvngx-on-metalfx`, and drops `atidxx64` and `nvngx`. The binaries in the clone keep their
embedded signatures, and `wineloader` has `disable-library-validation`, so nothing has to be re-signed. The
bottle's wineserver can be the app's or the clone's, because the binaries are identical. `hzd.sh kill` (the
app's `wineserver -k`) stops either one. The clone has to stay on the same volume as the app for `cp -c`, and it
is not used for anything other than these runs.

**Proof that arm B loaded 4.0b3:**
1. Images mapped by our own `HorizonZeroDawn.exe` (`lsof -p <pid>`, 30 s after launch and again at the menu)
   include `<clone>/lib64/apple_gptk/external/D3DMetal.framework/Versions/A/D3DMetal`, its `libdxilconv.dylib`,
   `libmetalirconverter.dylib`, `libdxccontainer.dylib`, `<clone>/.../libd3dshared.dylib` and
   `<clone>/.../x86_64-windows/{d3d12,d3d12core,dxgi}.dll`. No path under `/Applications/.../apple_gptk` appears.
   Arm A maps the `/Applications` copies and no `d3d12core.dll`.
2. The Metal HUD overlay reads "Game Porting Toolkit 4.0b3" and "D3D12 (Metal 4)" in arm B. Arm A reads "Game
   Porting Toolkit 3.0" and "D3D12". The framework's `Info.plist` versions are 4.0b3 and 3.0.

The HUD labels 4.0b3 as Metal 4, like M4DX, and 3.0 as classic Metal.

## Procedure

- **Conditions.** AC power, checked before every run and again at its end (`pmset -g batt`). The coordinator
  held a quiet window: no other agent's replay, vkd3d run, build or xctrace, and nobody at the desktop. The load
  average stayed at 6-13 during the runs, about the game's own load. `gpu.lock` and the bottle lock were held
  throughout.
- **Order.** Interleaved ABC CBA ABC (V-sync on, 3 runs per arm). Then a second round with V-sync off,
  ABC CBA (2 runs per arm). For that round only `Vsync = False` was written into the bottle's own profile
  `graphicsconfig.ini`, launched with `M4DX_HZD_SETTINGS=keep`. The standard ini was restored afterwards.
- **Getting to gameplay.** For each run: launch, main menu, Continue (F), then wait for gameplay.
  - M4DX: `wait-gameplay.py` on the M4DX stats.
  - D3DMetal: the HUD's median GPU time per frame stays above 4 ms for 3 log lines in a row. The menu is about
    1.4 ms, the loading screen about 0.6 ms, gameplay about 6-7 ms.
  - Every run took a screenshot at the start and end of the measured window. All 15 show gameplay in the same
    spot, with no pause menu and no loading screen. The D3DMetal arms reached gameplay 25-31 s after Continue,
    M4DX after 10-12 s.
- **Window.** 15 s settle, then 10 s still camera and 8 s walking forward (W), as in `record-hzd.sh` speed mode.
- **Clock.** `bench/gpufreq --ms 250` (#241, built from main) ran for the whole 18 s window of every run. MHz is
  the median of its 250 ms samples (residency-weighted mean clock while the GPU is not off).
- **Metrics.** fps = frames / sum of frame intervals. p50 and p99 are frame-interval percentiles. GPU ms is the
  HUD's per-frame GPU time (p50). Each table entry is the median over the runs.

## Results

**V-sync on (standard settings), 3 runs per arm, still camera (10 s):**

| arm | fps (median; runs) | frame p50 ms | frame p99 ms | GPU ms p50 | GPU MHz |
|---|---|---|---|---|---|
| A D3DMetal 3.0 | 119.6 (119.6, 119.8, 119.5) | 8.33 | 8.33 | 5.97 | 1616 (1597, 1616, 1618) |
| B D3DMetal 4.0b3 | 118.0 (118.0, 118.6, 118.0) | 8.33 | **16.67** | 6.66 | 1615 (1615, 1617, 1615) |
| C M4DX f6372c6 | 119.6 (119.7, 119.6, 119.3) | 8.33 | 8.33 | 6.64 | 1505 (1505, 1620, 1479) |

Still + walk (18 s) gives the same picture: A 119.4 / 5.90 ms, B 118.1 / 6.65 ms, C 119.4 / 6.56 ms. With V-sync on,
the HUD reports *displayed* intervals ("Composited"), quantised to the 120 Hz panel. M4DX's own present count
(`M4DX_STATS`) is 239 per 2 s window, so it also stops at the cap even with `M4DX_ALLOW_TEARING=1`. This round
can't rank the backends by speed. It shows that all three hold 120 Hz in this scene and that 4.0b3 alone misses a
vsync now and then.

**V-sync off (uncapped), 2 runs per arm, ABC CBA:**

| arm | phase | fps (median; runs) | frame p50 ms | frame p99 ms | GPU ms p50 | GPU MHz |
|---|---|---|---|---|---|---|
| A D3DMetal 3.0 | still | 137.0 (134.6, 139.3) | 7.17 | 11.95 | 5.88 | 1588 (1593, 1582) |
| B D3DMetal 4.0b3 | still | 144.7 (143.4, 145.9) | 6.84 | 12.30 | 7.03 | 1550 (1552, 1547) |
| C M4DX f6372c6 | still | 143.2 (140.6, 145.8) | 6.91 | 12.37 | 6.91 | 1501 (1487, 1515) |
| A | still+walk | 135.5 (133.2, 137.7) | 7.36 | 12.31 | 5.79 | |
| B | still+walk | 146.8 (146.0, 147.6) | 6.60 | 12.43 | 6.91 | |
| C | still+walk | 145.0 (142.6, 147.3) | 6.79 | 12.38 | 6.80 | |

M4DX's own present rate in this round: 282 and 292 per 2 s (141 and 146 fps), which agrees with the HUD.

**M4DX's gap:**
- **vs D3DMetal 3.0: +4.6 % fps** with the still camera, +7.0 % for still + walk. Both M4DX runs are faster than
  both 3.0 runs.
- **vs D3DMetal 4.0b3: -1.0 %** with the still camera, -1.3 % for still + walk. That is within noise: the runs
  overlap, and M4DX spreads 3.7 % between its two runs.
- With V-sync on, all three are at the cap: M4DX equals 3.0, and 4.0b3 is 1.3 % lower because of missed vsyncs.

**GPU clock:** no run differs more than 10 % from the others. The V-sync-on median across all runs is 1615 MHz.
The furthest from it are C1 (1505, -6.8 %) and C3 (1479, -8.4 %). In both rounds M4DX runs at a 3-7 % lower clock
than D3DMetal at the same or higher frame rate (DVFS settles lower). Its HUD GPU ms (about 6.6-6.9 ms, the same as
4.0b3) is therefore partly a clock effect. Scaled to the D3DMetal clock it would be 3-7 % lower, about 6.2-6.5 ms: still above 3.0's 5.9 ms.
Caveat: the HUD's GPU time comes from Metal's own command-buffer timing. 3.0 uses classic Metal, while 4.0b3 and
M4DX use Metal 4 queues, so the GPU ms column may not be strictly comparable across that line
(`research/live_gpu_vs_d3dmetal.md` saw Instruments miss part of M4DX's Metal 4 work).

## Visual / stability

All 15 measured runs reached gameplay and rendered the scene correctly at the start and end of the window. There
were no crashes, no dialogs and no hangs. 4.0b3 issues about the same work per frame as 3.0 (~1,350-1,400 draws,
~140 dispatches on the HUD). The first 4.0b3 launch on a machine builds its shader cache, so its first load is much
slower. Popcheck was not run.

## Round 3: D3DMetal 4.0b3 vs M4DX e945bd1, defaults vs new flags (2026-12-06, V-sync off)

Same machine and method as the rounds above: AC power checked before and after every run, a quiet window held by
the coordinator, `gpu.lock` and the bottle lock held throughout. In-game V-sync was off (the bottle's profile ini,
`M4DX_HZD_SETTINGS=keep`, standard ini restored afterwards). Gameplay was confirmed by HUD GPU time or M4DX stats,
plus a screenshot. `bench/gpufreq` sampled the clock over each 18 s window (10 s still camera + 8 s walking).
M4DX is origin/main **e945bd1**, built and installed into m4dx-hzd before the first run (the log banner reads
`pe e945bd1a4191 unix e945bd1a4191`). One untimed warm-up run of C came first, for the shader caches.

| arm | what |
|---|---|
| B | D3DMetal 4.0b3 via the clone (`CX_ROOT=<clone>`). Each B run mapped only clone images (8-9), none from /Applications |
| C | M4DX e945bd1 defaults (`M4DX_STATS=1 M4DX_STATS_GPUFREQ=1 M4DX_ALLOW_TEARING=1`) |
| D | as C plus `M4DX_RR_NARROW=1 M4DX_TS_MODE=cpu M4DX_PRESENT_ASYNC=1` |

Order BCD DCB BCD, 3 runs per arm; all 9 valid on the first try. The load average was 9-13 (the game itself).

**Per run, still camera (10 s), HUD frame log:**

| run | fps | frame p50 ms | frame p99 ms | HUD GPU ms p50 | gpufreq MHz |
|---|---|---|---|---|---|
| B1 | 147.4 | 6.58 | 12.89 | 6.81 | 1563 |
| C1 | 146.3 | 6.81 | 12.25 | 6.75 | 1495 |
| D1 | 150.1 | 6.46 | 12.40 | 6.33 | 1537 |
| D2 | 152.2 | 6.38 | 11.81 | 6.39 | 1516 |
| C2 | 148.8 | 6.68 | 11.81 | 6.69 | 1532 |
| B2 | 147.2 | 6.60 | 12.13 | 6.84 | 1582 |
| B3 | 144.1 | 6.60 | 12.79 | 6.93 | 1579 |
| C3 | 148.7 | 6.60 | 12.00 | 6.67 | 1505 |
| D3 | 150.0 | 6.54 | 12.11 | 6.44 | 1528 |

**Medians per arm:**

| arm | fps still (runs) | fps still+walk (runs) | p50 / p99 ms (still) | HUD GPU ms | MHz |
|---|---|---|---|---|---|
| B 4.0b3 | 147.2 (147.4, 147.2, 144.1) | 146.4 (146.4, 147.4, 145.7) | 6.60 / 12.79 | 6.84 | 1579 |
| C M4DX defaults | 148.7 (146.3, 148.8, 148.7) | 149.6 (147.9, 151.3, 149.6) | 6.68 / 12.00 | 6.69 | 1505 |
| D M4DX + flags | 150.1 (150.1, 152.2, 150.0) | 151.8 (150.5, 153.0, 151.8) | 6.46 / 12.11 | 6.39 | 1528 |

**M4DX's own counters** (`M4DX_STATS` + `M4DX_STATS_GPUFREQ`, the 2 s windows of the measured 18 s, median per
run; Mcycles/frame = GPU busy ms per presented frame x gpu_clock MHz / 1000):

| run | present fps | GPU busy ms/frame | MHz | Mcycles/frame |
|---|---|---|---|---|
| C1 | 147.8 | 5.54 | 1504 | 8.29 |
| C2 | 149.2 | 5.49 | 1533 | 8.45 |
| C3 | 149.2 | 5.47 | 1506 | 8.20 |
| D1 | 150.2 | 5.19 | 1538 | 7.98 |
| D2 | 153.2 | 5.31 | 1516 | 8.12 |
| D3 | 150.2 | 5.26 | 1528 | 8.13 |
| **C median** | 149.2 | 5.49 | 1506 | **8.29** |
| **D median** | 150.2 | 5.26 | 1528 | **8.12** |

**Gaps:**
- **D vs C:** +0.9 % fps still (every D run is at or above every C run), +1.5 % still+walk (the runs overlap). GPU
  busy -4.2 % ms/frame, and **-2.1 % Mcycles/frame**, since D ran at a 1.5 % higher clock. HUD GPU ms -4.5 %.
  D records more barrier records per frame in M4DX_STATS (~730 vs ~520 per presented frame, `M4DX_RR_NARROW`),
  yet spends fewer GPU cycles.
- **D vs B (4.0b3):** **+2.0 % fps still, +3.7 % still+walk**. Every D run beats every B run. HUD GPU ms -6.6 %,
  at a 3 % lower clock.
- **C vs B:** +1.0 % still, +2.2 % still+walk. The runs overlap (B1 147.4 vs C1 146.3), so this is within noise,
  as in round 2.
- **Clock:** no run is more than 10 % from the others (median of all 9: 1532 MHz; extremes B2 1582, +3.3 %, and
  C1 1495, -2.4 %). As before, D3DMetal settles at a slightly higher clock than M4DX.
- **Frame-time tails:** p99 is 11.8-12.9 ms in every arm, and no arm has a worse tail.

**Visual and stability:** all 10 runs (warm-up included) reached gameplay at the same spot and rendered correctly in
the start and end screenshots. No crash, dialog, hang, GPU fault or "fence value never reached" in any log. Popcheck
was not run for D's flags; they still need one before becoming defaults.

## Round 4: popcheck + timing, M4DX 32ab3d4 flag combinations vs D3DMetal 4.0b3 (2026-12-07)

**M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**, AC power checked before and after every run (`pmset`).
Disk had >= 140 GB free. M4DX is origin/main 32ab3d4, built and installed into m4dx-hzd before the first run, with
one untimed warm-up run of C. Same save, start spot and method as rounds 2-3. Gameplay was confirmed by M4DX stats
or HUD GPU time plus screenshots. All 23 measured runs were valid on the first try.

| arm | what |
|---|---|
| B | D3DMetal 4.0b3 via the CX_ROOT clone (8 clone images mapped in every run, none from /Applications) |
| C | M4DX defaults |
| E | `M4DX_RR_NARROW=1 M4DX_PRESENT_ASYNC=1` |
| F | `M4DX_QUEUE_THREADS=1 M4DX_TS_MODE=cpu` (popcheck only) |
| G | `M4DX_QUEUE_THREADS=1 M4DX_TS_MODE=cpu M4DX_RR_NARROW=1 M4DX_PRESENT_ASYNC=1` (timing only) |

M4DX arms ran with `M4DX_STATS=1 M4DX_STATS_GPUFREQ=1` and the Metal HUD log.

### Part 1: popcheck (pop mode)

V-sync on, standard ini, `M4DX_ALLOW_TEARING=0`. The clips are 10 s still + 8 s walking, recorded at 60 fps from
the screen (crop 3456x2170 at y=64, scaled to 1512 wide) and scored with `tools/popcheck/popcheck.py` right after
each run. The clips were then deleted; only the scores and the `_popK.png` strips were kept. Order: B1 C1 E1 F1 F2
E2 C2 B2 C3 E3 F3.

**Still clip** (the clip to read; walk clips score ~11-18 k tiles in every arm, D3DMetal included, from camera
motion alone):

| run | rendered fps | pop tiles total | frames >= 3 tiles | worst | solid total | solid worst |
|---|---|---|---|---|---|---|
| B1 4.0b3 | 48.4 | 297 | 32 | 10 | 4 | 1 |
| B2 4.0b3 | 45.4 | 512 | 67 | 11 | 16 | 2 |
| C1 | 47.8 | 87 | 5 | 4 | 11 | 2 |
| C2 | 49.6 | 55 | 0 | 2 | 5 | 1 |
| C3 | 50.5 | 104 | 8 | 6 | 19 | 3 |
| E1 | 48.5 | 104 | 7 | 6 | 11 | 3 |
| E2 | 50.5 | 94 | 10 | 6 | 14 | 2 |
| E3 | 48.9 | 155 | 14 | 6 | 29 | 4 |
| F1 | 50.5 | 125 | 8 | 5 | 14 | 2 |
| F2 | 50.5 | 63 | 1 | 3 | 5 | 1 |
| F3 | 52.0 | 172 | 17 | 6 | 34 | 4 |

(Rendered fps is limited by the 60 fps screen capture plus the game's display sync, not by the backend.)

- **No large pop and no missing large geometry in any arm.** The worst M4DX frame is 6 tiles, with a solid worst
  of 4. D3DMetal 4.0b3 scores higher totals (297-512, mostly thin animation: solid 4-16).
- The start and end screenshots of every arm show the same rocks, cliff face, log steps, trees and grass as 4.0b3 at
  the same spot. The worst-frame strips of the highest-scoring M4DX runs (E3, F3) show only small foliage changes.
- This start spot is a forest path, not the M2 Pro's canyon. The M2 Pro's vanishing canyon wall can't be checked
  here, only that nothing large disappears at this spot with any flag set.

### Part 2: timing (V-sync off, uncapped)

`quiet.lock` was held, with no other replay, vkd3d run or build, and the in-game ini set to `Vsync = False`
(restored afterwards). Order: BCEG GECB BCEG, 3 runs per arm, and each run measured 10 s still + 8 s walking.
`bench/gpufreq` sampled the clock at 250 ms. The load average was ~10-13 (the game itself). The coordinator asked
for a pause between blocks for another agent's build; it came after the last block, so there is no gap in this
round.

**Per run, still camera, HUD frame log:**

| run | fps | p50 ms | p99 ms | HUD GPU ms | MHz |
|---|---|---|---|---|---|
| B1 | 134.1 | 6.98 | 10.56 | 7.24 | 1484 |
| C1 | 134.2 | 7.14 | 12.15 | 7.18 | 1415 |
| E1 | 132.7 | 7.03 | 12.69 | 6.67 | 1457 |
| G1 | 144.9 | 6.38 | 12.92 | 6.12 | 1448 |
| G2 | 146.4 | 6.38 | 10.44 | 6.02 | 1453 |
| E2 | 141.5 | 6.67 | 10.18 | 6.43 | 1471 |
| C2 | 138.1 | 6.92 | 12.62 | 6.96 | 1478 |
| B2 | 137.8 | 6.92 | 12.78 | 7.19 | 1488 |
| B3 | 135.2 | 6.92 | 12.78 | 7.13 | 1500 |
| C3 | 132.6 | 7.25 | 10.97 | 7.20 | 1411 |
| E3 | 132.6 | 6.92 | 16.48 | 6.69 | 1413 |
| G3 | 139.3 | 6.60 | 12.01 | 6.37 | 1401 |

**Medians per arm:**

| arm | fps still | fps still+walk | p50 / p99 ms (still) | HUD GPU ms | MHz | Mcycles/frame |
|---|---|---|---|---|---|---|
| B 4.0b3 | 135.2 | 133.8 | 6.92 / 12.78 | 7.19 | 1488 | n/a |
| C defaults | 134.2 | 134.9 | 7.14 / 12.15 | 7.18 | 1415 | 7.76 |
| E RR_NARROW + PRESENT_ASYNC | 132.7 | 135.7 | 6.92 / 12.69 | 6.67 | 1457 | 7.56 |
| G QT=1 + TS cpu + RR_NARROW + PRESENT_ASYNC | **144.9** | **146.4** | 6.38 / 12.01 | 6.12 | 1448 | **6.98** |

Mcycles/frame is GPU busy ms per presented frame x gpu_clock MHz / 1000, from the M4DX_STATS windows of the
measured 18 s (median per run, then across runs):
- C: 7.71, 7.95, 7.76.
- E: 7.67, 7.56, 7.42.
- G: 6.98, 6.97, 7.11.

**The flags are active.** Medians per 2 s stats window:

| arm | `ts_resolves` | `ts_cpu_jobs` | `queue_par_chunks` |
|---|---|---|---|
| C | 2884-3045 | 0 | about 1050-1100 |
| E | 3212-3378 | 0 | about 1050-1100 |
| G | 0 | 3934-4104 | 0 |

So in G the timestamps resolve on the CPU and the queue runs single-threaded.

**Gaps:**
- **G vs C: +8.0 % fps (still), +8.5 % (still+walk), -10 % Mcycles/frame, -15 % HUD GPU ms.** G is the fastest
  arm in every block: block 1 by 8 %, block 2 by 3.5 %, block 3 by 3 %.
- **G vs B (4.0b3): +7.2 % / +9.4 %.** Every G run beats every B run.
- **E vs C:** -1.1 % / +0.6 %, within noise (E2 141.5 is the outlier). E's -2.6 % Mcycles/frame matches round 3,
  where these two flags plus TS cpu cost the GPU -2.1 %. So most of G's gain comes from
  `M4DX_QUEUE_THREADS=1 M4DX_TS_MODE=cpu`.
- **C vs B:** -0.7 % / +0.8 %, a tie.
- **Clock:** no run is more than 10 % from the others: median of all 12 is 1455 MHz, extremes G3 1401 (-3.7 %)
  and B3 1500 (+3.1 %). As in earlier rounds, D3DMetal settles a few % higher. The whole round ran at lower
  clocks (about 1400-1500 MHz) and lower fps (133-146) than round 3 (about 1500-1580 MHz, 147-152 fps), so compare
  arms only within a round.
- Every arm's fps rose in block 2 (a run-position effect). The interleaving cancels it.

**Visual and stability:** no crash, dialog or hang in 24 runs. Every run reached gameplay at the start spot.

## Earlier attempt (invalid)

The first series (#242) ran on battery, with other agents' vkd3d runs and builds loading the machine (load
average 20-110) and someone using the desktop. Every arm ran 2-5x slower than here. Those numbers are void.
The one useful finding from it: a fixed wait isn't enough to reach gameplay, so check the HUD and take a
screenshot.

The driver scripts (`gptk4b3-run2.sh` / `-run3.sh`, `-series2.sh`, `-agg.py`, `-hudgpu.py`) are
`record-hzd.sh` speed mode plus the HUD log, the gpufreq sampler and the gameplay check above. They were kept in
the session scratchpad, not in git.
