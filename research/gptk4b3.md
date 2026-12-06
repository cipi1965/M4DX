<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# Live HZD: D3DMetal 3.0 vs D3DMetal 4.0b3 vs M4DX (2026-12-06, incomplete)

Machine: **M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3**. Bottle m4dx-hzd (APFS clone of the play bottle, msync
on), `tools/hzd-settings/graphicsconfig.ini` (1814x1178, no upscaling, V-sync on, no FPS cap), the same save as every
other HZD run. D3DMetal was observed only through the Metal HUD and the list of images mapped by our own game
process. Nothing inside D3DMetal was disassembled.

**Status: the method works and is verified. The interleaved A/B is not valid and has to be rerun.** At 16:35 the
laptop switched to battery power, one minute before the measured series began. Other agents' vkd3d runs and rustc
builds then pushed the load average to 20-110, with about 40 % GPU utilisation from other processes between runs.
Someone was also using the desktop: the app switcher appears in a run's screenshot. In those conditions every arm
ran 2-5x slower than its warm-up run, and GPU time per frame almost doubled. I stopped the series after 6 of the
planned 9 runs.

## Arms

| arm | what | how it is selected |
|---|---|---|
| A | D3DMetal 3.0 (CrossOver 26.3 as shipped) | `CX_GRAPHICS_BACKEND=d3dmetal WINEDLLOVERRIDES="d3d12,dxgi,d3d11=b;nvapi64,nvapi=d"` |
| B | D3DMetal 4.0b3 (GPTK 4.0 beta 3 redist) | as A, plus `CX_ROOT=<clone>` (below) |
| C | M4DX main f6372c6, defaults | `tools/hzd.sh install` + launch (`M4DX_STATS=1 M4DX_ALLOW_TEARING=1`, as the speed gate) |

All three arms run with `MTL_HUD_ENABLED=1 MTL_HUD_LOG_ENABLED=1`. The `metal-HUD:` log lines give frame interval and
GPU time for every frame, for D3DMetal and M4DX alike. This is the same metric `tools/returnal-ab.sh` uses.
`CX_APPLEGPTK_LIBD3DSHARED_PATH` is set to the arm's own `libd3dshared.dylib`, as CrossOver's `bin/wine` would
set it. `run-in-bottle.sh` doesn't set it.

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

## Numbers

From the Metal HUD frame log: 10 s of still camera (the record-hzd.sh phase), then 8 s walking forward. fps is
frames / summed frame intervals, and p50/p99 are frame-interval percentiles. The HUD reports *displayed* intervals
("Composited"), so they are quantised to the 120 Hz refresh (8.33 / 16.67 / 25 ms ...) for every arm, including
M4DX with tearing allowed. GPU ms is the HUD's per-frame GPU time (p50).

**Warm-up runs, on AC power, one run per arm (indicative only):**

| run | phase | frames | fps | ft p50 | ft p99 | GPU ms p50 | note |
|---|---|---|---|---|---|---|---|
| A (3.0) | still | 901 | 89.3 | 8.33 | 16.67 | 6.81 | gameplay |
| A (3.0) | still+walk | 1770 | 87.5 | 8.33 | 17.96 | 6.73 | |
| B (4.0b3) | still | 1064 | 105.5 | 8.33 | 16.67 | 6.94 | **invalid: the game was in its pause menu** (first 4.0b3 run: cold shader cache, the window lost focus during the long load) |
| C (M4DX) | still | 966 | 97.5 | 8.33 | 41.67 | 7.18 | gameplay; M4DX_STATS presents 172-199 per 2 s |
| C (M4DX) | still+walk | 1865 | 93.4 | 8.33 | 41.67 | 6.98 | |

**Interleaved series (A1 B1 C1 C2 B2 A2, on battery, machine loaded): not valid:**

| run | fps (still) | ft p50 | ft p99 | GPU ms p50 | note |
|---|---|---|---|---|---|
| A1 | 66.2 | 16.67 | 25.0 | 7.49 | |
| B1 | 36.8 | 25.0 | 100 | 8.01 | |
| C1 | 40.8 | 25.0 | 41.7 | 11.13 | gameplay reached after 59 s (warm-up: 44 s) |
| C2 | 23.2 | 41.7 | 99 | 12.04 | gameplay reached after 379 s; same compile counts as the warm-up, so the M4DX caches were warm |
| B2 | 18.8 | 41.7 | 317 | 12.11 | HUD showed 15.7 fps / 27 ms GPU at the start |
| A2 | 41.9 | 16.67 | 81 | 0.64 | still on the loading screen when measured (the 90 s fixed wait wasn't enough) |

GPU time per frame almost doubled for the same scene (7 -> 12 ms) between the warm-ups and the series. That
points to GPU contention and/or a battery power state, not to anything an arm did. No conclusion about B vs A or
vs C should be drawn from these runs.

## Visual / stability

All arms rendered the scene correctly in the screenshots taken at the start and end of each phase. No crash and no
dialog appeared. HZD on 4.0b3 behaves like 3.0 (same draw/dispatch counts on the HUD: ~1350 draws and ~140
dispatches per frame). The first 4.0b3 launch compiles its shaders from scratch and loads much more slowly.

## Rerun recipe (to do)

On AC power, with no vkd3d/replay/build running and nobody at the desktop: ABC CBA ABC (>= 3 runs per arm). Use
a gameplay check for the D3DMetal arms instead of the fixed 90 s wait: HUD GPU ms > ~4, or a screenshot. The
loading screen measures ~0.6 ms and the pause menu ~6.9 ms, so also look at the screenshot. Record
`pmset -g batt` and the load average per run. The driver used here (`gptk4b3-run.sh`, `gptk4b3-series.sh`,
`gptk4b3-agg.py`) is record-hzd.sh's speed mode plus the HUD log. It was kept in the session scratchpad, not
in git.
