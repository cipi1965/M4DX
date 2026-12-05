# Stereo 3D in M4DX (`M4DX_STEREO`)

Status: design, step 1 (groundwork) not started. Owner: s2. Decision record: Matteo approved stereo inside M4DX behind an
opt-in flag, off by default, separate PRs (Slack #m4dx, 2026-12-05 12:19). Gioele: two first-class modes, both optimized as far
as they go; the user picks one per device, there is no automatic default.

## Modes

| `M4DX_STEREO` | What renders | GPU cost | Image |
|---|---|---|---|
| unset / `0` | as today | none: no per-draw work, no pipeline or encoding change | mono |
| `reproject` | the game once, per-eye size | one native compose pass at output size (~1 ms est.) | two eyes from colour + scene depth |
| `sbs` | every 3D draw twice via Metal vertex amplification | up to ~2x shading, shared passes (shadows) once | two real views |

Both modes: any output size, side-by-side full (each eye = half the output width at the eye's own aspect), UI and cursor in
both eyes at a flat depth (a UI seen by one eye only is unusable).

## Requirements from the team

- Flag off: no change to encoding or pipelines, ideally no extra work per draw (Matteo).
- Any PR touching render, sync or pass code: full vkd3d run + HZD popcheck with the flag off.
- Measurements record GPU + macOS next to the numbers.

## 1. Output geometry: the game must render one eye

A full-SBS display (VITURE Beast: 3840x1200) shows each eye at half the width. If the game rendered the full 3840x1200 its
projection would be 32:10, and each eye would be squashed 2x. The game must render at the eye's size (1920x1200, 16:10), and
the present pass places that image (or the two eyes made from it) into the two halves of the full-width drawable.

How the game learns its size: M4DX's DXGI has no outputs (`EnumOutputs` returns NOT_FOUND), so games size themselves from
user32 (monitor info, display modes, window rects). sfstereo solves this with user32 hooks inside the game process
(sfstereo.c: GetMonitorInfo / EnumDisplaySettings / EnumDisplayMonitors report half width on the SBS monitor; SetWindowPos
clamps the game window to one eye; cursor and mouse-message x are folded with `x % eye_w` so both halves map to the same game
coordinates). Options for M4DX:

- **A. M4DX-side eye geometry (chosen by Gioele, 2026-12-05; implemented in src/dxgi/stereo_win.cpp).** The game's window is really two eyes wide, but the game is told it is
  one eye wide (window rects, sizes and messages are halved); the drawable is 2W x H. Needs: the half-width monitor illusion (user32
  hooks in the PE side, ported from sfstereo, which is Gioele's own code) and mouse coordinates from the right half folded
  into the left. Works at any resolution because everything derives from the monitor size.
- B. Game renders the full width, M4DX squeezes: wrong aspect in `reproject`. In `sbs` the per-eye projection could be
  corrected (clip x * 2 = the 16:10 view), but the game's UI and every screen-space pass would still be laid out for 32:10.
  Rejected.
- C. User sets the game to one eye's size manually and M4DX just widens the output. Fallback for games that resist A; no
  hooks, but mouse in the right half misses the window.

Open: whether the hooks live in M4DX's PE DLLs (d3d12/dxgi are loaded early enough? sfstereo loads as dwmapi/version.dll
before the game creates its window) or in a small separate PE helper loaded the same way.

## 2. Where the UI starts

Both modes need the scene image before the UI is drawn on top (and, for `reproject`, the scene depth). M4DX sees every
command list, so the cut point is observable instead of guessed: the last pass that writes the back buffer (or the
intermediate the engine composites the HUD into, as HZD does) after the last draw that used the scene depth. Plan: record
per frame the sequence of (render targets, depth bound?, draw count) passes, pick the cut = the first pass after the last
depth-tested 3D pass whose target feeds the back buffer; snapshot the target there (a copy inserted by M4DX into the same
command buffer). Same idea as sfstereo's `ui_snap_draw` / `ui_scene_res`, but from real bindings.

### HZD frame trace (2026-12-05, M2 Pro 19-core GPU, macOS 27.0, CX 26.3; `M4DX_STEREO_TRACE=1500`)

Window 1814x1178 (back buffer `BB`), internal render size 1905x1237 (not the window size: the depth must be scaled to
the eye, as sfstereo found with FSR). Formats are DXGI numbers.
- Gameplay frame 7501, 71 lists:
  - depth prepass and G-buffer: depth `t2` 1905x1237 (f19, R32G8X24), G-buffer MRT `t3 t1 t4 t5 t6`, ~1,100 indexed draws
    over lists 26-41; then `copy t2 -> t7` (depth copy for later sampling);
  - shadow cascades 1024/2048/3072 (lists 48-53), lighting and post at 952x618 / 476x309 (half/quarter res);
  - transparents into the lit scene `t56` with depth `t2` (lists 65-67, depth-tested indexed draws);
  - post chain: bloom pyramid down to 29x19 and back, tonemapped scene `t90` (f24, R10G10B10A2) 1905x1237 (list 68);
  - **UI layer**: `t92` 1905x1237 (f10, RGBA16F) is cleared, then drawn into (list 69: one draw here, the HUD was hidden);
  - final: `t94`, then `[t90 t95]`, then one full-screen draw into `BB` (list 70) composites scene and UI.
- Main-menu frame 6001, 16 lists: the menu is drawn into `t63` 1905x1237 (f10), alternating with a 2048x2048 glyph
  atlas pass, then `t69` and one draw into `BB`.

So in HZD the cut is clean: the scene (`t90`, before the final composite) and the UI (`t92`/`t63`) are separate
textures that meet only in the last draw into the back buffer. Stereo can split the scene and composite the UI flat
in both eyes, with no snapshot in the middle of a pass. Next for the trace: record which textures the final passes
sample (their SRVs), so that the scene/UI inputs of the back-buffer draw are found from bindings, not from sizes.

## 3. `reproject` (step 2)

Native Metal compute + compose at present: scene colour + depth -> per-eye disparity (zero-parallax distance, pop-out knee as
in sfstereo) -> forward warp per eye, each eye shifted by half the disparity in opposite directions (halves the holes) ->
hole fill (sfstereo tex_fill=3 clone as the baseline, plus a background history reprojected over a few frames) -> UI layer
drawn flat on top in both eyes -> cursor. Later: a second depth layer (nearest + second-nearest surface from the depth pass)
for real background behind near objects; sfstereo's Hellblade layered test cut the smear 75-97 % in motion.

## 4. `sbs` (step 3)

Metal vertex amplification (amplification count 2, per-eye viewport into each half, per-eye clip-space x shift derived from
the disparity model), applied only to scene draws before the UI cut. Per-eye handling of screen-space and temporal passes
(each eye keeps its own history), shared work (shadow maps, compute passes not tied to the camera) kept single. Needs
pipeline variants with amplification enabled: created only when the flag is on.

## 5. Measurement (step 4)

Beast virtual display 3840x1200@60, HZD: M4DX `reproject`, M4DX `sbs`, D3DMetal + sfstereo. fps, frame pacing, popcheck on
both eyes, by-eye check of edges (hair, foliage) and the UI.
