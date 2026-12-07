<!-- SPDX-License-Identifier: LGPL-3.0-or-later -->
# popcheck: video flicker / pop check

Still screenshots miss one-frame flicker: a pop lasts one rendered frame and often covers a few hundred pixels.
popcheck records the game at 60 fps and finds what is on screen for exactly one rendered frame.

**Rule (#m4dx, 2026-12-04):** every game we test gets a popcheck against D3DMetal on the same machine (and native
D3D12 on Windows where possible), reported next to FPS. Renderer changes that touch `queue.rs` sync, barriers or pass
structure get a popcheck on at least one game before merge.

## Record (HZD)
```sh
export KEYSAFE=/path/to/keysafe POPCHECK_OUT=~/popcheck   # see "Key sender"
tools/popcheck/record-hzd.sh m4dx                          # the M4DX build installed by tools/hzd.sh install
tools/popcheck/record-hzd.sh d3dm "WINEDLLOVERRIDES=d3d12,dxgi=b;nvapi64,nvapi=d"   # D3DMetal, same bottle
tools/popcheck/record-hzd.sh sync M4DX_SYNC=1              # any M4DX_* knob
tools/popcheck/record-hzd.sh pr_r1 --mode speed            # a speed run for the gate (below)
```
Each run launches the game, presses Continue (keycode 3), waits until the game is in gameplay, then 10 s with the
camera still and 8 s holding W (keycode 13). There are two kinds of run (`--mode`, or `POPCHECK_MODE`):
- **pop** (default): presents are display-synced, as the game asks for (`M4DX_ALLOW_TEARING=0`), and the two phases
  are recorded as `NAME_still.mkv` and `NAME_walk.mkv` for popcheck. Never score pops on a tearing run: tearing
  alone gives hundreds of pop tiles per clip and hides real one-frame pops.
- **speed**: uncapped (`M4DX_ALLOW_TEARING=1`), same phases, nothing recorded (ffmpeg's CPU load would skew the
  numbers). For the speed gate. Needs ffmpeg with avfoundation and Screen Recording
permission for the terminal. Set `POPCHECK_DEV` (capture device index) and `POPCHECK_CROP` (ffmpeg crop/scale) for
other displays.

### Waiting for gameplay, void runs
`record-hzd.sh` runs the game with `M4DX_STATS=1` and, after Continue, waits for real gameplay instead of a fixed
time (`wait-gameplay.py`): three stats windows in a row with no pipeline or shader compiles and at least 100 barriers
per presented frame (menus and loading screens: 30-50; HZD gameplay: ~560, on the M2 Pro and the M5 Max alike).
A first load after a shader-cache change can take minutes. If gameplay isn't reached within `POPCHECK_LOAD_MAX`
seconds (600), the run is **void**: `NAME.void` is written and nothing is recorded. Without M4DX stats (D3DMetal)
it falls back to the old fixed 75 s wait. Each run also saves `NAME.stats`, the stats windows logged during the two
phases; its first line names the mode.

## Speed gate
```sh
tools/popcheck/gate.py ~/popcheck/base_r*.stats -- ~/popcheck/pr_r*.stats   # speed runs
```
Compares the median presented fps of the PR's runs with the base's (void runs skipped, 2 valid runs per side
needed) and **fails when the PR is more than 3 % slower** (`POPCHECK_GATE_PCT`). When either side's run-to-run spread
is as large as the limit it says **INCONCLUSIVE** (exit 3): run more rounds. Only speed runs count: they are uncapped
(`M4DX_ALLOW_TEARING=1`), otherwise presents stop at the refresh rate and hide regressions. Pop runs' `.stats` are
skipped. Merge-pipeline rule from #m4dx (2026-12-05): a PR that fails the gate doesn't merge, even with a clean
popcheck. It also takes whole `M4DX_STATS` logs (last 9 windows).

## Key sender
`$KEYSAFE PID KEYCODE HOLD_MS COUNT` must press a macOS virtual keycode in the game, and must send nothing when the
game isn't frontmost, so keys never land in a terminal. `keysafe.swift` here does that (checks
`NSWorkspace.frontmostApplication` before every press and release): `swiftc -O -o ~/Developer/toolchains/keysafe
tools/popcheck/keysafe.swift`. It needs Accessibility permission for the terminal. `keysafe PID click@X,Y ...` clicks
at a screen point instead.

HZD's main menu can open on a different entry each launch (it wraps, and the arrow keys do nothing), so pressing F
may not pick Continua. Set `POPCHECK_SELECT=click@X,Y` to hover Continua first (`click@180,678` at 1920x1080
fullscreen); each run saves `NAME_menu.png` with the selection just before F.

## Analyse
```sh
tools/popcheck/popcheck.py ~/popcheck/m4dx_still.mkv ~/popcheck/d3dm_still.mkv
```
Duplicate frames (the game renders below 60 fps) are dropped first. A pixel pops when it differs by more than 40
(luma) from both neighbouring rendered frames while those two agree. The output counts 8x8 tiles with at least 25%
popping pixels: total pop tiles, frames with at least 3, and the worst frame. It also prints a **solid** score: the same count after eroding the
pixel mask with a 3x3 minimum filter (`POPCHECK_ERODE=R` for (2R+1)x(2R+1)). Thin outlines of an animation that
swings back and forth (HZD: Aloy's idle sway, hundreds of pop tiles per clip) score 0 there, filled pops (the rocks
drop) stay. It isn't the main score: a pop of fine texture detail (#134's ground patch) erodes to 0 as well. A high
total with a solid score near 0 is usually animation, but look at the worst frames before calling it clean.
`popcheck.py --strips NAME_popK.png...` re-scores saved worst-frame strips (both scores). The top-right HUD corner is ignored.
The 6 worst frames are saved as `NAME_popK.png` (previous | this | next).

## popscan: pops, flicker and fades as events
```sh
tools/popcheck/popscan.py ~/popcheck/m4dx_still.mkv ~/popcheck/d3dm_still.mkv --json ev.json --strips strips/
tools/popcheck/popscan.py ~/popcheck/m4dx_walk.mkv     # walk clips (name contains _walk, or --walk)
```
popcheck counts only one-frame pops (A-B-A). On the M2 Pro the canyon wall in HZD hides at once and fades back in
over ~8 frames, several times a second, in every M4DX run (#m4dx 2026-12-07). popcheck called most of those runs
clean. popscan finds any region that leaves its usual look abruptly and comes back, for 1 frame or many, and groups it
into events with a frame range, seconds into the clip, a box and an area. Animation, swinging arms, smoke and clouds
are filtered out by three tests (abrupt edge, quiet surroundings, same change throughout; details in the header).
Walk clips use optical flow to compare each frame with its warped neighbours.

One line per clip: `verdict=POPS|minor|clean major=N events=N pops=N fades=N affected=N ...`. **POPS** means at
least one event of 40+ tiles (about 50x50 px at 1512 wide); **minor** means only events of 10-39 tiles. `--strips`
saves before | worst | after strips of the largest events with the box drawn, plus a heat map: check them before
calling a result.

Calibration (M2 Pro, macOS 27.0, canyon save): D3DMetal 3.0 clips score 0 major events, still and walk. Synthetic
pops injected into D3DMetal clips (`popscan_selftest.py CLEAN_CLIP...`) measure recall: objects of 64 px and up that
pop or hide and fade back are found 102 of 102 times. Slow dissolves with no abrupt edge are found half the time,
and objects under ~25 px are below the floor. Re-run the self-test after changing a threshold (`POPSCAN_*`, see the
header).

## Reading the numbers
- Use the **still** clip. With the camera moving, ordinary motion counts too, and D3DMetal scores high as well.
- Pops are intermittent: run **at least 3 interleaved runs** per config (A, B, A, B, ...). One run proves nothing.
- Check the rendered fps in the output. A run far below normal (shader compilation after a rebuild, a background
  copy) isn't comparable.
- Two symptoms seen in HZD so far: small pops (under 50 tiles per frame, many frames) and rare huge drops (thousands
  of tiles, e.g. a whole cliff missing for one frame). Report both: frames with pops, and the worst frame.
