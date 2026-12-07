# Stereo 3D in M4DX (`M4DX_STEREO`)

Status: step 1 (groundwork) done, in review (branch `stereo-1`, "Stereo step 1" PR); steps 2-4 not started. Owner: M5 Max
session (took over from s2 on 2026-12-07; s2's branch `stereo-groundwork` is superseded by `stereo-1`). Decision record: Matteo approved stereo inside M4DX behind an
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

## What step 1 delivers

Everything is opt-in; with neither variable set nothing below runs (see "Flag off").
- `M4DX_STEREO_TRACE=N` (unix side, src/unix/src/stereo.rs): every N presented frames, the next frame's passes in GPU
  submission order are written to `M4DX_STEREO_TRACE_PATH`-<frame>.txt (default prefix /tmp/m4dx-stereo-trace): one line
  per render pass (colour targets, depth, read-only depth, draw counts), copies, resolves, clears, dispatch runs, and
  `srv <texture> (from <state>)` for every texture transitioned into a shader-readable state (the inputs of the passes that
  follow; descriptor tables hold GPU resource IDs that can't be mapped back cheaply, the barriers can). Back buffers are
  marked `BB`. Read from the command streams at ExecuteCommandLists, so independent of encoding (QT, ENC_FOLD, ...).
  The frame count is the trace's own, counted at the present pass, so it stays exact with `M4DX_PRESENT_ASYNC=1`.
- `M4DX_STEREO=mono|reproject|sbs` (output geometry, option A below):
  - PE side (src/dxgi/stereo_win.cpp, in dxgi.dll's DllMain): finds a full side-by-side monitor (width/height >= 2.8;
    `M4DX_STEREO_MIN_ASPECT10=<x10>` changes the threshold, `=0` accepts any monitor, `M4DX_STEREO_MONITOR_X=<left edge>`
    picks one) and patches the game exe's user32 imports: the monitor looks one eye wide (GetMonitorInfo,
    EnumDisplayMonitors, EnumDisplaySettings, MonitorFromRect), the game's top-level window on it is made two eyes wide
    while the game is told its own size (CreateWindowEx, SetWindowPos, Get/SetWindowPlacement, GetWindowRect,
    GetClientRect, WM_SIZE/WM_WINDOWPOSCHANGING/WM_NCCALCSIZE...), and mouse x in the right eye is folded into the left
    (window messages, GetCursorPos).
  - Handshake (wire v32, `M4DX_CALL_STEREO_OUTPUT`): before its first swapchain, dxgi.dll tells the unix side whether the
    hooks are on (and the monitor, for the log). The drawable is two back buffers wide only then, so the two sides can't
    disagree: `M4DX_STEREO` set without an SBS monitor gives a normal mono window (and a log line saying why).
  - Unix side: drawable 2W x H, the present pass draws the eye image into both halves (one viewport per eye). Every mode
    shows the same 2D image in both eyes for now; steps 2 and 3 make the eyes differ.

### Flag off

- No user32 import is patched (DllMain reads `M4DX_STEREO` once and returns), no unix call is made, the drawable and the
  present pass are main's (one draw, no viewport).
- Per ExecuteCommandLists: one relaxed atomic load (`stereo::on_submit`); per present: one relaxed load (`eyes()`) and one
  cached-env check (`on_present`, which doesn't lock anything). Nothing per draw, no pipeline or encoder change.
- Verified 2026-12-07 on M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3: vkd3d full run and tools/run-tests.sh equal to
  main (see the PR), hzd4 replay images within replay-to-replay noise of main.

### Flag on, HZD (2026-12-07, M5 Max 40-core GPU, macOS 27.2.1, CrossOver 26.3)

Built-in 3456x2234 panel, which Wine reports as 1728x1117; `M4DX_STEREO=sbs M4DX_STEREO_MIN_ASPECT10=0` (no SBS display
attached) and `M4DX_STEREO_TRACE=600`. Log: `PE side: monitor 1728x1117 at 0,0 looks 864x1117 to the game, 9 user32 imports
patched`. HZD (Borderless) made an 864x1117 back buffer, the window stayed 1728x1117 and the drawable was 1728x1117 with
the eye image in each half (menu letterboxed per eye, settings and gameplay full eye, HUD in both eyes). Mouse: clicks in
the right eye select the same menu/settings rows as the same point in the left eye; Continue clicked in the right eye
loaded the game. Traces were written every 600 frames through menu, loading and gameplay.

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
  hooks, but mouse in the right half misses the window. Not available in step 1: the unix side follows the PE side's
  decision (handshake above); `M4DX_STEREO_MIN_ASPECT10=0` is the way to force A on any monitor.

Open: whether the hooks live in M4DX's PE DLLs (d3d12/dxgi are loaded early enough? sfstereo loads as dwmapi/version.dll
before the game creates its window) or in a small separate PE helper loaded the same way. For HZD dxgi.dll is enough: it is
a static import of the exe, so its DllMain runs before the first window. Only the exe's import table is patched; of the
DLLs in HZD's folder (amd_ags_x64, steam_api64, oo2core_3_win64, nvngx_dlss) none imports user32 geometry or cursor
functions, so that is enough for HZD (other games, and anything loaded with LoadLibrary/GetProcAddress, may need more).
HZD's exe also imports user32 functions that are not hooked yet: ScreenToClient, ClientToScreen, ClipCursor, SetCursorPos,
MoveWindow, AdjustWindowRectEx, MonitorFromWindow, GetSystemMetrics (SM_CXSCREEN still reports the full width) and raw
input; none broke the menus or Continue here, but cursor clipping/centring in gameplay and windowed mode are unchecked.

## 2. Where the UI starts

Both modes need the scene image before the UI is drawn on top (and, for `reproject`, the scene depth). M4DX sees every
command list, so the cut point is observable instead of guessed: the last pass that writes the back buffer (or the
intermediate the engine composites the HUD into, as HZD does) after the last draw that used the scene depth. Plan: record
per frame the sequence of (render targets, depth bound?, draw count) passes, pick the cut = the first pass after the last
depth-tested 3D pass whose target feeds the back buffer; snapshot the target there (a copy inserted by M4DX into the same
command buffer). Same idea as sfstereo's `ui_snap_draw` / `ui_scene_res`, but from real bindings.

### HZD frame trace with SRVs (2026-12-07, M5 Max 40-core GPU, macOS 27.2.1, CX 26.3; `M4DX_STEREO=sbs`, trace=600)

First run of the `srv` lines on HZD. Eye 864x1117 (`BB`), internal render 1728x2234 (2x the back buffer on each axis
at these settings: again not the window size). Gameplay frame 42001, 56 lists (frame 44401 has the same tail):
- depth `t6` 1728x2234 (f19), G-buffer MRT `t11 t5 t12 t13 t14`, depth made readable as
  `t15` (f19, from COPY_DEST 0x400: the depth copy);
- list 53: post chain down to 27x34 and back, then `pass [t116 t117]` (t116: 1728x2234 f24 R10G10B10A2 = tonemapped
  scene, t117 f61) after `srv t108 t111 t115 t93 t118`; then `clear_rtv t119` (1728x2234 f10 RGBA16F);
- list 54: HUD markers into `t121` (864x1117 f28), then **UI layer** `pass [t119] indexed=6`; then `srv t119 t122 t116 t123
  t117`;
- list 55: `pass [t125]` (1728x2234 f24, 1 draw: reads the textures made readable at the end of list 54, i.e. scene `t116` +
  UI `t119`), `srv t125`, `pass [t116 t123]` (1 draw, writes the result back into t116), `srv t116`, then one draw into `BB`
  (the downscale to the eye).

So the M5 Max frame has the same structure as the M2 Pro one below, with one more step: scene and UI meet in `t125`, the
result goes back into `t116`, and only t116 is sampled by the back-buffer draw. The cut for stereo is the end of list 54:
scene = `t116` as written in list 53, UI = `t119`. The `srv` lines show transitions, not bindings: "made readable right
before a pass" is an inference that held in every case checked here, but a texture kept readable across passes appears
only once.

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

## Open questions for steps 2 and 3

Found while doing step 1 or raised in the review of s2's branch (M2 Pro supervisor, 2026-12-07):
- **Pass classification**: deciding automatically which passes are "scene", "UI" and "final" (HZD: by the trace above;
  in general: the last depth-tested pass, the UI target that is cleared and drawn after it, the passes sampling both).
  Per game hints vs heuristics; what to do when the frame has no clean cut (UI drawn straight into the scene target).
- **Render-target layout for two eyes** (undecided): two textures per eye-dependent target, a 2-slice array (needed by
  vertex amplification with render-target-array-index), or one double-width texture with two viewports. Affects every
  screen-space pass, the copies and the descriptors the game writes.
- **sbs and `SV_ViewID`**: MSC 4.0b3 rejects `dx.op.viewID`, so a per-eye clip-space shift can't come from the shader the
  game wrote. Options: inject it in our DXIL rewrite (the vertex shader's position output gets `x += eye * shift * w`), or a
  draw-twice fallback with a per-eye root constant/viewport. Which draws get it (scene only, before the cut).
- **Depth for reproject** (sfstereo caveats): copy the depth after its clear and after the last scene pass, not at present
  (HZD reuses it); HZD's depth is not reversed-Z (near = 0); the render size is not the window size (1728x2234 here for an
  864x1117 eye, 1905x1237 for 1814x1178 on the M2 Pro, FSR sizes below the eye), so the depth is sampled with its own
  dimensions; R32G8X24 needs a depth-only view.
- **Temporal passes in sbs**: TAA, motion blur, exposure: one history per eye, or shared (eye 2 reprojected).
- **UI and cursor**: UI flat in both eyes needs the cut above; the hardware cursor (macOS draws it once, over the real
  window) shows in one eye only; draw it ourselves in both eyes at present?
- **Unhooked user32 calls** (above) and games that create their window before dxgi.dll is loaded.
- A small vertical offset between the clicked point and the menu row selected in HZD (~20 points, the same in both eyes)
  was seen; y is not touched by the hooks, so it is probably Wine's or the click tool's, but check it without stereo.

What should carry over from sfstereo (Gioele's code, allowed into M4DX under LGPL-3.0-or-later):
- reproject: the disparity model (zero-parallax distance `zpd_cm`, max disparity, the smooth `pop_knee` instead of a hard
  pop-out clamp), depth current = nearest of 3x3 (`cur_med=0`: keeps the dark AA rim with the hair), EMA of the
  disparity, a steep fill envelope (`env_g=16`) with `tex_fill=3` (clone the background strip just outside the edge)
  instead of stretching, eyes shifted by half the disparity each, depth smaller than the eye accepted at the same aspect;
- the UI snapshot point (`ui_snap_draw`: after the first back-buffer draw in Hellblade) as the fallback when no clean
  cut exists;
- the paused layered composite (background captured without the character, matting) as the quality ceiling for
  reproject: smear -75..-97 % in motion on Hellblade, but it needs engine help (UE4SS) M4DX doesn't have; a second depth
  layer from our own depth pass is the M4DX-side analogue;
- the measurement method: sim on dumped colour+depth frames (smear %, motion-compensated shimmer, detached-contour
  count) and in-game A-B-A, always recorded on mains power.

## 5. Measurement (step 4)

Beast virtual display 3840x1200@60, HZD: M4DX `reproject`, M4DX `sbs`, D3DMetal + sfstereo. fps, frame pacing, popcheck on
both eyes, by-eye check of edges (hair, foliage) and the UI.
