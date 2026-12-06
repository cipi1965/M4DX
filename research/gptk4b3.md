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

## Earlier attempt (invalid)

The first series (#242) ran on battery, with other agents' vkd3d runs and builds loading the machine (load
average 20-110) and someone using the desktop. Every arm ran 2-5x slower than here. Those numbers are void.
The one useful finding from it: a fixed wait isn't enough to reach gameplay, so check the HUD and take a
screenshot.

The driver scripts (`gptk4b3-run2.sh` / `-run3.sh`, `-series2.sh`, `-agg.py`, `-hudgpu.py`) are
`record-hzd.sh` speed mode plus the HUD log, the gpufreq sampler and the gameplay check above. They were kept in
the session scratchpad, not in git.
