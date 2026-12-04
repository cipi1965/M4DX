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
```
Each run launches the game, presses Continue (keycode 3), waits for the scene, then records `NAME_still.mkv` (10 s,
camera still) and `NAME_walk.mkv` (8 s holding W, keycode 13). Needs ffmpeg with avfoundation and Screen Recording
permission for the terminal. Set `POPCHECK_DEV` (capture device index) and `POPCHECK_CROP` (ffmpeg crop/scale) for
other displays.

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
popping pixels: total pop tiles, frames with at least 3, and the worst frame. The top-right HUD corner is ignored.
The 6 worst frames are saved as `NAME_popK.png` (previous | this | next).

## Reading the numbers
- Use the **still** clip. With the camera moving, ordinary motion counts too, and D3DMetal scores high as well.
- Pops are intermittent: run **at least 3 interleaved runs** per config (A, B, A, B, ...). One run proves nothing.
- Check the rendered fps in the output. A run far below normal (shader compilation after a rebuild, a background
  copy) isn't comparable.
- Two symptoms seen in HZD so far: small pops (under 50 tiles per frame, many frames) and rare huge drops (thousands
  of tiles, e.g. a whole cliff missing for one frame). Report both: frames with pops, and the worst frame.
